use std::cmp::Reverse;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::collect::{
    Ctx, cpu::CpuCollector, disk::DiskCollector, engines::EngineCollector, gpu::GpuCollector,
    memory::MemoryCollector, net::NetCollector, platform::PlatformCollector, procs::ProcCollector,
    thermal::ThermalCollector,
};
use crate::config::Config;
use crate::model::{History, SCHEMA_VERSION, Snapshot};
use crate::source::{GpuSource, Host};

pub struct Sampler {
    host: Box<dyn Host>,
    gpu: Box<dyn GpuSource>,
    cfg: Config,
    gpu_collector: GpuCollector,
    memory: MemoryCollector,
    cpu: CpuCollector,
    net: NetCollector,
    thermal: ThermalCollector,
    disk: DiskCollector,
    procs: ProcCollector,
    engines: EngineCollector,
    platform: PlatformCollector,
    history: History,
    last_tick: Option<Instant>,
    fixed_dt: Option<f64>,
    last_unix_ms: Option<u64>,
}

impl Sampler {
    pub fn new(host: Box<dyn Host>, gpu: Box<dyn GpuSource>, cfg: Config) -> Sampler {
        Sampler {
            host,
            gpu,
            cfg,
            gpu_collector: GpuCollector::new(),
            memory: MemoryCollector::new(),
            cpu: CpuCollector::new(),
            net: NetCollector::new(),
            thermal: ThermalCollector::new(),
            disk: DiskCollector::new(),
            procs: ProcCollector::new(),
            engines: EngineCollector::new(),
            platform: PlatformCollector::new(),
            history: History::new(300),
            last_tick: None,
            fixed_dt: None,
            last_unix_ms: None,
        }
    }

    pub fn set_sources(&mut self, host: Box<dyn Host>, gpu: Box<dyn GpuSource>) {
        self.host = host;
        self.gpu = gpu;
    }

    pub fn set_fixed_dt(&mut self, dt_secs: Option<f64>) {
        self.fixed_dt = dt_secs;
    }

    pub fn set_interval_ms(&mut self, ms: u64) {
        self.cfg.interval_ms = ms.clamp(100, 60_000);
    }

    pub fn interval_ms(&self) -> u64 {
        self.cfg.interval_ms
    }

    pub fn tick(&mut self) -> Snapshot {
        let now = Instant::now();
        let dt_secs = self.fixed_dt.or_else(|| {
            self.last_tick
                .map(|last| now.duration_since(last).as_secs_f64())
        });
        self.last_tick = Some(now);
        let wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64;
        // Replay advances a virtual clock by the fixture's dt so period-gated collectors behave as recorded.
        let taken_unix_ms = match (self.fixed_dt, self.last_unix_ms) {
            (Some(dt), Some(last)) => last.saturating_add((dt * 1000.0) as u64),
            _ => wall_ms,
        };
        self.last_unix_ms = Some(taken_unix_ms);
        let ctx = Ctx {
            now_unix_ms: taken_unix_ms,
            dt_secs,
            cfg: &self.cfg,
        };
        let host = self.host.as_ref();
        let raw = self.gpu.sample();
        let (gpu, alloc, gpu_alerts) = self.gpu_collector.sample(&raw, &ctx);
        let (memory, mut alerts) = self.memory.sample(host, &ctx, &alloc);
        let cpu = self.cpu.sample(host, &ctx);
        let net = self.net.sample(host, &ctx);
        let (thermal, thermal_alerts) = self.thermal.sample(host, &ctx);
        let disk = self.disk.sample(host, &ctx);
        let (processes, proc_alerts) = self.procs.sample(host, &ctx, &alloc);
        let engines = self.engines.sample(host, &ctx, &processes);
        let header = self.platform.sample(host, &ctx, &raw);
        alerts.extend(gpu_alerts);
        alerts.extend(thermal_alerts);
        alerts.extend(proc_alerts);
        alerts.sort_by_key(|alert| Reverse(alert.level));
        let snapshot = Snapshot {
            schema_version: SCHEMA_VERSION,
            taken_unix_ms,
            interval_ms: self.cfg.interval_ms,
            header,
            memory,
            gpu,
            cpu,
            net,
            thermal,
            disk,
            processes,
            engines,
            alerts,
        };
        push_history(&mut self.history, &snapshot);
        snapshot
    }

    pub fn history(&self) -> &History {
        &self.history
    }
}

fn push_history(h: &mut History, s: &Snapshot) {
    if s.memory.total_bytes > 0
        && let Some(available) = s.memory.available_bytes.get()
    {
        History::push(
            &mut h.mem_used_frac,
            h.cap,
            (s.memory.total_bytes as f64 - available as f64) / s.memory.total_bytes as f64,
        );
    }
    if let Some(util) = s
        .gpu
        .devices
        .ok()
        .and_then(|devices| devices.iter().find(|device| device.index == 0))
        .and_then(|device| device.util_pct.get())
    {
        History::push(&mut h.gpu_util, h.cap, util as f64 / 100.0);
    }
    if let Some(busy) = s.cpu.total_pct.get() {
        History::push(&mut h.cpu_busy, h.cap, busy / 100.0);
    }
    let fabric = s.net.links.iter().flat_map(|link| {
        [
            link.rdma_rx_bytes_per_s
                .get()
                .or_else(|| link.rx_bytes_per_s.get()),
            link.rdma_tx_bytes_per_s
                .get()
                .or_else(|| link.tx_bytes_per_s.get()),
        ]
    });
    push_rate(&mut h.fabric_bytes_per_s, h.cap, fabric);
    let net = s
        .net
        .other
        .iter()
        .flat_map(|iface| [iface.rx_bytes_per_s.get(), iface.tx_bytes_per_s.get()]);
    push_rate(&mut h.net_bytes_per_s, h.cap, net);
    let disk = s.disk.devices.iter().flat_map(|device| {
        [
            device.read_bytes_per_s.get(),
            device.write_bytes_per_s.get(),
        ]
    });
    push_rate(&mut h.disk_bytes_per_s, h.cap, disk);
}

fn push_rate(
    history: &mut std::collections::VecDeque<f64>,
    cap: usize,
    rates: impl Iterator<Item = Option<f64>>,
) {
    // No readable counters is unknown, not zero throughput.
    if let Some(total) = rates.flatten().reduce(|sum, value| sum + value) {
        History::push(history, cap, total);
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use super::*;
    use crate::model::{Level, Val};
    use crate::source::{FsStat, GpuDeviceRaw, GpuRaw, THROTTLE_SW_POWER_CAP};

    struct SampleHost {
        swap_in: u64,
        busy: u64,
        available_kib: u64,
    }

    fn missing<T>() -> io::Result<T> {
        Err(io::ErrorKind::NotFound.into())
    }

    impl Host for SampleHost {
        fn read(&self, path: &str) -> io::Result<String> {
            match path {
                "/proc/meminfo" => Ok(format!(
                    "MemTotal: 16777216 kB\nMemAvailable: {} kB\nMemFree: 1024 kB\n",
                    self.available_kib
                )),
                "/proc/vmstat" => Ok(format!(
                    "pswpin {}\npswpout 0\npgmajfault 0\noom_kill 0\n",
                    self.swap_in
                )),
                "/proc/stat" => Ok(format!(
                    "cpu {} 0 0 {} 0 0 0 0\ncpu0 {} 0 0 {} 0 0 0 0\n",
                    self.busy, self.busy, self.busy, self.busy
                )),
                "/sys/class/thermal/thermal_zone0/device/path" => Ok("\\_TZ_.TGPU".into()),
                "/sys/class/thermal/thermal_zone0/type" => Ok("acpitz".into()),
                "/sys/class/thermal/thermal_zone0/temp" => Ok("99000".into()),
                "/sys/class/thermal/thermal_zone0/trip_point_0_type" => Ok("critical".into()),
                "/sys/class/thermal/thermal_zone0/trip_point_0_temp" => Ok("104800".into()),
                _ => missing(),
            }
        }
        fn list(&self, dir: &str) -> io::Result<Vec<String>> {
            if dir == "/sys/class/thermal" {
                Ok(vec!["thermal_zone0".into()])
            } else if dir == "/sys/class/thermal/thermal_zone0" {
                Ok(vec!["trip_point_0_type".into(), "trip_point_0_temp".into()])
            } else {
                Ok(Vec::new())
            }
        }
        fn read_link(&self, _: &str) -> io::Result<String> {
            missing()
        }
        fn statvfs(&self, _: &str) -> io::Result<FsStat> {
            missing()
        }
        fn http_get(&self, _: u16, _: &str, _: Duration) -> io::Result<String> {
            missing()
        }
        fn docker_get(&self, _: &str) -> io::Result<String> {
            missing()
        }
        fn nvme_smart(&self, _: &str) -> io::Result<crate::model::Smart> {
            missing()
        }
        fn euid(&self) -> u32 {
            1000
        }
        fn page_size(&self) -> u64 {
            4096
        }
        fn clock_ticks(&self) -> u64 {
            100
        }
    }

    struct SampleGpu;

    impl GpuSource for SampleGpu {
        fn sample(&mut self) -> GpuRaw {
            GpuRaw {
                driver_version: None,
                cuda_version: None,
                devices: Ok(vec![GpuDeviceRaw {
                    index: 0,
                    name: "GB10".into(),
                    uuid: None,
                    memory_total_bytes: None,
                    memory_used_bytes: None,
                    util_gpu_pct: Some(96),
                    sm_clock_mhz: Some(2500),
                    sm_clock_max_mhz: Some(3000),
                    temp_c: Some(70),
                    power_mw: Some(40000),
                    energy_mj: None,
                    throttle_reasons: Some(THROTTLE_SW_POWER_CAP),
                    pstate: Some(0),
                    processes: Ok(Vec::new()),
                }]),
            }
        }
    }

    fn host(swap_in: u64, busy: u64, available_kib: u64) -> Box<dyn Host> {
        Box::new(SampleHost {
            swap_in,
            busy,
            available_kib,
        })
    }

    #[test]
    fn source_swaps_keep_counter_baselines_and_fixed_dt() {
        let mut sampler = Sampler::new(
            host(100, 100, 8_388_608),
            Box::new(SampleGpu),
            Config::default(),
        );
        let first = sampler.tick();
        assert_eq!(
            first.memory.pressure.swap_in_bytes_per_s,
            Val::na("warming up")
        );
        assert!(sampler.history().cpu_busy.is_empty());
        sampler.set_fixed_dt(Some(2.0));
        sampler.set_sources(host(104, 150, 4_194_304), Box::new(SampleGpu));
        let second = sampler.tick();
        assert_eq!(second.schema_version, SCHEMA_VERSION);
        assert_eq!(second.memory.pressure.swap_in_bytes_per_s, Val::Ok(8192.0));
        assert_eq!(second.cpu.total_pct, Val::Ok(50.0));
        assert_eq!(sampler.history().mem_used_frac.back(), Some(&0.75));
        assert_eq!(sampler.history().gpu_util.back(), Some(&0.96));
        assert_eq!(sampler.history().cpu_busy.back(), Some(&0.5));
        assert!(sampler.history().fabric_bytes_per_s.is_empty());
    }

    #[test]
    fn alerts_prioritize_severity_and_preserve_equal_severity_order() {
        let mut sampler = Sampler::new(host(0, 100, 0), Box::new(SampleGpu), Config::default());
        let snapshot = sampler.tick();
        let alerts: Vec<_> = snapshot
            .alerts
            .iter()
            .map(|alert| (alert.source.as_str(), alert.level))
            .collect();
        assert_eq!(
            alerts,
            [
                ("memory", Level::Crit),
                ("gpu0", Level::Warn),
                ("thermal", Level::Warn)
            ]
        );
    }

    #[test]
    fn rate_history_skips_unknown_and_evicts_old_samples() {
        let mut history = std::collections::VecDeque::new();
        push_rate(&mut history, 2, [None, None].into_iter());
        assert!(history.is_empty());
        push_rate(&mut history, 2, [Some(4.0), None, Some(5.0)].into_iter());
        push_rate(&mut history, 2, [Some(0.0)].into_iter());
        push_rate(&mut history, 2, [Some(12.0)].into_iter());
        assert_eq!(history.into_iter().collect::<Vec<_>>(), [0.0, 12.0]);
    }
}
