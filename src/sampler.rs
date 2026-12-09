use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::collect::{
    Ctx, cpu::CpuCollector, disk::DiskCollector, engines::EngineCollector, gpu::GpuCollector,
    memory::MemoryCollector, net::NetCollector, platform::PlatformCollector, procs::ProcCollector,
    thermal::ThermalCollector,
};
use crate::config::Config;
use crate::model::{HISTORY_CAP, History, PROC_HISTORY_CAP, SCHEMA_VERSION, Snapshot};
use crate::source::{GpuSource, Host, TickHost};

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
    last_dt_ms: Option<u64>,
    read_backoff: HashMap<String, (u64, std::io::ErrorKind)>,
    mono_ms: u64,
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
            history: History::new(HISTORY_CAP),
            last_tick: None,
            fixed_dt: None,
            last_unix_ms: None,
            last_dt_ms: None,
            read_backoff: HashMap::new(),
            mono_ms: 0,
        }
    }

    pub fn set_sources(&mut self, host: Box<dyn Host>, gpu: Box<dyn GpuSource>) {
        self.host = host;
        self.gpu = gpu;
    }

    pub fn reset_sources(&mut self, host: Box<dyn Host>, gpu: Box<dyn GpuSource>) {
        *self = Self::new(host, gpu, self.cfg.clone());
    }

    pub fn last_dt_ms(&self) -> Option<u64> {
        self.last_dt_ms
    }

    pub fn check_recording_errors(&mut self) -> Option<std::io::Error> {
        let host = self.host.take_error();
        let gpu = self.gpu.take_error();
        host.or(gpu)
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
        self.tick_at(Instant::now())
    }

    pub fn record_tick(&mut self) -> std::io::Result<u64> {
        self.record_tick_at(Instant::now())
    }

    fn record_tick_at(&mut self, now: Instant) -> std::io::Result<u64> {
        self.set_fixed_dt(None);
        self.tick_at(now);
        if let Some(err) = self.check_recording_errors() {
            return Err(err);
        }
        Ok(self.last_dt_ms().unwrap_or(0))
    }

    fn tick_at(&mut self, now: Instant) -> Snapshot {
        let dt_secs = self.last_tick.map(|last| {
            self.fixed_dt
                .unwrap_or_else(|| now.duration_since(last).as_secs_f64())
        });
        self.last_dt_ms = dt_secs.map(|dt| (dt * 1000.0).round() as u64);
        self.mono_ms = self.mono_ms.saturating_add(self.last_dt_ms.unwrap_or(0));
        self.last_tick = Some(now);
        let wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64;
        // Replay advances a virtual clock by the fixture's dt so period-gated collectors behave as recorded.
        let taken_unix_ms = match (self.fixed_dt, self.last_unix_ms) {
            (Some(dt), Some(last)) => last.saturating_add((dt * 1000.0).round() as u64),
            _ => wall_ms,
        };
        self.last_unix_ms = Some(taken_unix_ms);
        let ctx = Ctx {
            now_unix_ms: taken_unix_ms,
            dt_secs,
            cfg: &self.cfg,
        };
        let memo = TickHost::new(self.host.as_ref(), &mut self.read_backoff, self.mono_ms);
        let host = &memo;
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
    if s.memory.total_bytes > 0 {
        let total = s.memory.total_bytes as f64;
        if let Some(available) = s.memory.available_bytes.get() {
            History::push(
                &mut h.mem_used_frac,
                h.cap,
                (total - available as f64) / total,
            );
        }
        if let Some(gpu) = s.memory.ledger.gpu_bytes.get() {
            History::push(&mut h.mem_gpu_frac, h.cap, gpu as f64 / total);
        }
        for (series, bytes) in [
            (&mut h.mem_apps_frac, s.memory.ledger.apps_bytes),
            (&mut h.mem_cache_frac, s.memory.ledger.cache_bytes),
            (&mut h.mem_free_frac, s.memory.ledger.free_bytes),
        ] {
            History::push(series, h.cap, bytes as f64 / total);
        }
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
    h.core_busy
        .retain(|id, _| s.cpu.cores.iter().any(|core| core.id == *id));
    for core in &s.cpu.cores {
        if let Some(busy) = core.busy_pct.get() {
            History::push(h.core_busy.entry(core.id).or_default(), h.cap, busy / 100.0);
        }
    }
    let up_links = || s.net.links.iter().filter(|link| link.up);
    push_rate(
        &mut h.fabric_rx_bytes_per_s,
        h.cap,
        up_links().map(|link| {
            link.rdma_rx_bytes_per_s
                .get()
                .or_else(|| link.rx_bytes_per_s.get())
        }),
    );
    push_rate(
        &mut h.fabric_tx_bytes_per_s,
        h.cap,
        up_links().map(|link| {
            link.rdma_tx_bytes_per_s
                .get()
                .or_else(|| link.tx_bytes_per_s.get())
        }),
    );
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
    let identities: HashSet<_> = s.processes.iter().map(|p| (p.pid, p.start_ticks)).collect();
    h.proc_cpu
        .retain(|identity, _| identities.contains(identity));
    for process in &s.processes {
        if let Some(cpu) = process.cpu_pct.get() {
            History::push(
                h.proc_cpu
                    .entry((process.pid, process.start_ticks))
                    .or_default(),
                PROC_HISTORY_CAP,
                cpu / 100.0,
            );
        }
    }
    h.engine_gen_tps.retain(|(port, kind), _| {
        s.engines
            .iter()
            .any(|engine| engine.port == *port && engine.kind == *kind)
    });
    for engine in &s.engines {
        if let Some(tps) = engine.gen_tokens_per_s.get() {
            History::push(
                h.engine_gen_tps
                    .entry((engine.port, engine.kind.clone()))
                    .or_default(),
                h.cap,
                tps,
            );
        }
    }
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
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    use super::*;
    use crate::model::{Engine, Level, NetLink, Process, Val};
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
        fn http_get(
            &self,
            _: std::net::IpAddr,
            _: u16,
            _: &str,
            _: Duration,
        ) -> io::Result<String> {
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
                    memory_error: None,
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

    struct CountingHwmonHost {
        reads: Rc<RefCell<HashMap<String, usize>>>,
        temperature: Rc<Cell<Option<i64>>>,
    }

    impl Host for CountingHwmonHost {
        fn read(&self, path: &str) -> io::Result<String> {
            *self.reads.borrow_mut().entry(path.to_owned()).or_default() += 1;
            match path {
                "/sys/class/hwmon/hwmon2/name" => Ok("nvme".into()),
                "/sys/class/hwmon/hwmon2/temp1_input"
                | "/sys/class/nvme/nvme0/hwmon2/temp1_input" => self
                    .temperature
                    .get()
                    .map(|value| value.to_string())
                    .ok_or_else(|| io::Error::from_raw_os_error(40)),
                "/sys/class/hwmon/hwmon2/temp2_input" => Err(io::Error::from_raw_os_error(40)),
                "/proc/diskstats" => {
                    Ok("259 0 nvme0n1 10 11 1000 13 14 15 2000 17 0 19 20\n".into())
                }
                _ => missing(),
            }
        }
        fn list(&self, dir: &str) -> io::Result<Vec<String>> {
            Ok(match dir {
                "/sys/class/hwmon" => vec!["hwmon2".into()],
                "/sys/class/hwmon/hwmon2" => vec!["temp1_input".into()],
                "/sys/class/nvme/nvme0" => vec!["hwmon2".into()],
                _ => Vec::new(),
            })
        }
        fn read_link(&self, path: &str) -> io::Result<String> {
            if path == "/sys/class/hwmon/hwmon2/device" {
                Ok("../../../nvme/nvme0".into())
            } else {
                missing()
            }
        }
        fn statvfs(&self, _: &str) -> io::Result<FsStat> {
            missing()
        }
        fn http_get(
            &self,
            _: std::net::IpAddr,
            _: u16,
            _: &str,
            _: Duration,
        ) -> io::Result<String> {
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

    #[test]
    fn thermal_and_disk_share_nvme_input_only_within_each_tick() {
        let reads = Rc::new(RefCell::new(HashMap::new()));
        let mut sampler = Sampler::new(
            Box::new(CountingHwmonHost {
                reads: reads.clone(),
                temperature: Rc::new(Cell::new(Some(43_500))),
            }),
            Box::new(SampleGpu),
            Config::default(),
        );
        for count in 1..=2 {
            let snapshot = sampler.tick();
            assert_eq!(snapshot.thermal.sensors[0].temp_c, 43.5);
            assert_eq!(snapshot.disk.devices[0].temp_c, Val::Ok(43.5));
            assert_eq!(snapshot.disk.devices[0].smart, Val::na("needs root"));
            assert_eq!(reads.borrow()["/sys/class/hwmon/hwmon2/temp1_input"], count);
        }
    }

    #[test]
    fn failed_nvme_temperature_backoff_is_shared_and_recovers() {
        let reads = Rc::new(RefCell::new(HashMap::new()));
        let temperature = Rc::new(Cell::new(None));
        let mut sampler = Sampler::new(
            Box::new(CountingHwmonHost {
                reads: reads.clone(),
                temperature: temperature.clone(),
            }),
            Box::new(SampleGpu),
            Config::default(),
        );
        sampler.set_fixed_dt(Some(5.0));
        let start = Instant::now();
        let paths = [
            "/sys/class/hwmon/hwmon2/temp1_input",
            "/sys/class/nvme/nvme0/hwmon2/temp1_input",
        ];
        // Replay advances five seconds per tick even without elapsed wall/Instant time.
        for _ in 0..12 {
            let snapshot = sampler.tick_at(start);
            assert!(snapshot.thermal.sensors.is_empty());
            assert_eq!(snapshot.thermal.unreadable_sensors, ["nvme"]);
            assert_eq!(snapshot.disk.devices[0].temp_c, Val::na("not supported"));
            for path in paths {
                assert_eq!(reads.borrow()[path], 1);
            }
            temperature.set(Some(45_000));
        }
        let recovered = sampler.tick_at(start);
        assert_eq!(sampler.mono_ms, 60_000);
        assert_eq!(recovered.thermal.sensors[0].temp_c, 45.0);
        assert!(recovered.thermal.unreadable_sensors.is_empty());
        assert_eq!(recovered.disk.devices[0].temp_c, Val::Ok(45.0));
        assert!(!sampler.read_backoff.contains_key(paths[0]));
        assert_eq!(reads.borrow()[paths[0]], 2);
        sampler.tick_at(start);
        assert_eq!(reads.borrow()[paths[0]], 3);
    }

    #[test]
    fn sensor_retry_uses_elapsed_instants_not_wall_time_and_resets_on_wrap() {
        let reads = Rc::new(RefCell::new(HashMap::new()));
        let temperature = Rc::new(Cell::new(None));
        let make_host = || {
            Box::new(CountingHwmonHost {
                reads: reads.clone(),
                temperature: temperature.clone(),
            }) as Box<dyn Host>
        };
        let mut sampler = Sampler::new(make_host(), Box::new(SampleGpu), Config::default());
        let start = Instant::now();
        sampler.tick_at(start);
        temperature.set(Some(45_000));
        let before = sampler.tick_at(start + Duration::from_millis(59_999));
        assert_eq!(sampler.mono_ms, 59_999);
        assert_eq!(before.thermal.unreadable_sensors, ["nvme"]);
        assert_eq!(before.disk.devices[0].temp_c, Val::na("not supported"));
        let recovered = sampler.tick_at(start + Duration::from_secs(60));
        assert_eq!(recovered.thermal.sensors[0].temp_c, 45.0);
        assert_eq!(recovered.disk.devices[0].temp_c, Val::Ok(45.0));
        let path = "/sys/class/hwmon/hwmon2/temp1_input";
        assert_eq!(reads.borrow()[path], 2);
        assert!(!sampler.read_backoff.contains_key(path));

        temperature.set(None);
        sampler.tick_at(start + Duration::from_secs(61));
        temperature.set(Some(45_000));
        sampler.reset_sources(make_host(), Box::new(SampleGpu));
        let reset = sampler.tick_at(start + Duration::from_secs(62));
        assert_eq!(sampler.mono_ms, 0);
        assert_eq!(reset.thermal.sensors[0].temp_c, 45.0);
        assert_eq!(reset.disk.devices[0].temp_c, Val::Ok(45.0));
    }

    #[test]
    fn tick_host_backs_off_sensor_paths_but_not_other_reads() {
        let reads = Rc::new(RefCell::new(HashMap::new()));
        let host = CountingHwmonHost {
            reads: reads.clone(),
            temperature: Rc::new(Cell::new(None)),
        };
        let failed_inputs = [
            "/sys/class/hwmon/hwmon2/temp2_input",
            "/sys/class/hwmon/hwmon2/fan1_input",
            "/sys/class/hwmon/hwmon2/power1_input",
            "/sys/class/thermal/thermal_zone0/temp",
            "/sys/class/nvme/nvme0/hwmon2/temp1_input",
        ];
        let uncached = [
            "/proc/meminfo",
            "/sys/class/hwmon/hwmon2/name",
            "/sys/class/thermal/thermal_zone0/trip_point_0_temp",
            "/sys/class/thermal/thermal_zone0/device/temp",
            "/tmp/temp1_input",
        ];
        let mut backoff = HashMap::new();
        for (tick, (mono_ms, count)) in [(0, 1), (5_000, 1), (59_999, 1), (60_000, 2)]
            .into_iter()
            .enumerate()
        {
            let memo = TickHost::new(&host, &mut backoff, mono_ms);
            for _ in 0..2 {
                for path in failed_inputs {
                    let error = memo.read(path).unwrap_err();
                    if path.ends_with("temp2_input") && matches!(mono_ms, 0 | 60_000) {
                        assert_eq!(error.raw_os_error(), Some(40));
                    }
                }
                for path in uncached {
                    let _ = memo.read(path);
                }
            }
            for path in failed_inputs {
                assert_eq!(reads.borrow()[path], count);
            }
            for path in uncached {
                assert_eq!(reads.borrow()[path], (tick + 1) * 2);
            }
        }
    }

    #[test]
    fn source_swaps_keep_counter_baselines_and_fixed_dt() {
        let mut sampler = Sampler::new(
            host(100, 100, 8_388_608),
            Box::new(SampleGpu),
            Config::default(),
        );
        let first = sampler.tick();
        assert_eq!(sampler.history().cap, HISTORY_CAP);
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
        assert!(sampler.history().fabric_rx_bytes_per_s.is_empty());
        assert!(sampler.history().fabric_tx_bytes_per_s.is_empty());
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

    fn history_snapshot() -> Snapshot {
        let mut s = Sampler::new(host(0, 100, 0), Box::new(SampleGpu), Config::default()).tick();
        s.memory.total_bytes = 100;
        s.memory.available_bytes = Val::Ok(40);
        s.memory.ledger.gpu_bytes = Val::Ok(25);
        s.memory.ledger.apps_bytes = 20;
        s.memory.ledger.cache_bytes = 15;
        s.memory.ledger.free_bytes = 10;
        s.cpu.cores[0].busy_pct = Val::Ok(75.0);
        s.processes = vec![Process {
            pid: 123,
            start_ticks: 7,
            user: "user".into(),
            name: "vllm".into(),
            cmd: "vllm serve model".into(),
            cpu_pct: Val::Ok(150.0),
            rss_bytes: 0,
            anon_bytes: 0,
            gpu_bytes: None,
            footprint_bytes: 0,
            peak_rss_bytes: 0,
            peak_gpu_bytes: None,
            container: None,
            engine: None,
            hints: vec![],
        }];
        s.engines = vec![Engine {
            kind: "vllm".into(),
            port: 8000,
            model: None,
            running: Val::Ok(1),
            waiting: Val::Ok(0),
            kv_cache_pct: Val::Ok(50.0),
            prompt_tokens_per_s: Val::Ok(100.0),
            gen_tokens_per_s: Val::Ok(30.0),
            loaded_models: vec![],
            pid: Some(123),
            container: None,
        }];
        s
    }

    #[test]
    fn history_tracks_ledger_cores_processes_and_engines_with_bounded_samples() {
        let mut s = history_snapshot();
        let mut h = History::new(2);
        for tick in 0..PROC_HISTORY_CAP + 2 {
            s.processes[0].cpu_pct = Val::Ok(tick as f64 * 100.0);
            push_history(&mut h, &s);
        }
        for (series, expected) in [
            (&h.mem_used_frac, 0.6),
            (&h.mem_gpu_frac, 0.25),
            (&h.mem_apps_frac, 0.2),
            (&h.mem_cache_frac, 0.15),
            (&h.mem_free_frac, 0.1),
            (&h.core_busy[&0], 0.75),
            (&h.engine_gen_tps[&(8000, "vllm".into())], 30.0),
        ] {
            assert_eq!(series.iter().copied().collect::<Vec<_>>(), [expected; 2]);
        }
        assert_eq!(
            h.proc_cpu[&(123, 7)].iter().copied().collect::<Vec<_>>(),
            (2..PROC_HISTORY_CAP + 2)
                .map(|v| v as f64)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn history_skips_unknown_values_and_prunes_departed_identities() {
        let mut s = history_snapshot();
        let mut h = History::new(2);
        push_history(&mut h, &s);
        s.memory.ledger.gpu_bytes = Val::na("missing NVML");
        s.cpu.cores[0].busy_pct = Val::na("unknown");
        s.processes[0].cpu_pct = Val::na("unknown");
        s.engines[0].gen_tokens_per_s = Val::na("unknown");
        push_history(&mut h, &s);
        assert_eq!(h.mem_gpu_frac.iter().copied().collect::<Vec<_>>(), [0.25]);
        assert_eq!(h.mem_apps_frac.len(), 2);
        assert_eq!(h.core_busy[&0].iter().copied().collect::<Vec<_>>(), [0.75]);
        assert_eq!(
            h.proc_cpu[&(123, 7)].iter().copied().collect::<Vec<_>>(),
            [1.5]
        );
        assert_eq!(
            h.engine_gen_tps[&(8000, "vllm".into())]
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [30.0]
        );

        let mut no_total = History::new(2);
        s.memory.total_bytes = 0;
        s.memory.ledger.gpu_bytes = Val::Ok(25);
        push_history(&mut no_total, &s);
        assert!(no_total.mem_used_frac.is_empty());
        assert!(no_total.mem_gpu_frac.is_empty());
        assert!(no_total.mem_apps_frac.is_empty());
        assert!(no_total.mem_cache_frac.is_empty());
        assert!(no_total.mem_free_frac.is_empty());

        s.cpu.cores[0].id = 9;
        s.cpu.cores[0].busy_pct = Val::Ok(50.0);
        s.processes[0].start_ticks = 8; // A reused PID must not inherit its old graph.
        s.processes[0].cpu_pct = Val::Ok(25.0);
        s.engines[0].port = 9000;
        s.engines[0].gen_tokens_per_s = Val::Ok(12.0);
        push_history(&mut h, &s);
        assert_eq!(h.core_busy.keys().copied().collect::<Vec<_>>(), [9]);
        assert_eq!(h.proc_cpu.keys().copied().collect::<Vec<_>>(), [(123, 8)]);
        assert_eq!(
            h.engine_gen_tps.keys().cloned().collect::<Vec<_>>(),
            [(9000, "vllm".into())]
        );
        s.cpu.cores.clear();
        s.processes.clear();
        s.engines.clear();
        push_history(&mut h, &s);
        assert!(h.core_busy.is_empty());
        assert!(h.proc_cpu.is_empty());
        assert!(h.engine_gen_tps.is_empty());
    }

    #[test]
    fn fabric_history_uses_up_links_and_falls_back_per_direction() {
        let mut s = history_snapshot();
        let link = NetLink {
            iface: "cx7-0".into(),
            rdma_dev: None,
            up: true,
            speed_mbps: Val::Ok(200_000),
            rx_bytes_per_s: Val::Ok(1.0),
            tx_bytes_per_s: Val::Ok(3.0),
            rdma_rx_bytes_per_s: Val::Ok(10.0),
            rdma_tx_bytes_per_s: Val::na("unavailable"),
            errors: 0,
        };
        s.net.links = vec![
            link.clone(),
            NetLink {
                iface: "cx7-1".into(),
                rx_bytes_per_s: Val::Ok(2.0),
                rdma_rx_bytes_per_s: Val::na("unavailable"),
                rdma_tx_bytes_per_s: Val::Ok(20.0),
                ..link.clone()
            },
            NetLink { up: false, ..link },
        ];
        let mut h = History::new(2);
        push_history(&mut h, &s);
        assert_eq!(h.fabric_rx_bytes_per_s.back(), Some(&12.0));
        assert_eq!(h.fabric_tx_bytes_per_s.back(), Some(&23.0));
        for link in &mut s.net.links {
            link.up = false;
        }
        push_history(&mut h, &s);
        assert_eq!(h.fabric_rx_bytes_per_s.len(), 1);
        assert_eq!(h.fabric_tx_bytes_per_s.len(), 1);
        let link = &mut s.net.links[0];
        link.up = true;
        link.rx_bytes_per_s = Val::na("unknown");
        link.tx_bytes_per_s = Val::na("unknown");
        link.rdma_rx_bytes_per_s = Val::na("unknown");
        push_history(&mut h, &s);
        assert_eq!(h.fabric_rx_bytes_per_s.len(), 1);
        assert_eq!(h.fabric_tx_bytes_per_s.len(), 1);
        s.net.links[0].rx_bytes_per_s = Val::Ok(0.0);
        push_history(&mut h, &s);
        assert_eq!(h.fabric_rx_bytes_per_s.back(), Some(&0.0));
        assert_eq!(h.fabric_tx_bytes_per_s.len(), 1);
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

    #[test]
    fn replay_first_tick_has_no_elapsed_stuck_clock_time() {
        struct StuckGpu;
        impl GpuSource for StuckGpu {
            fn sample(&mut self) -> GpuRaw {
                let mut raw = SampleGpu.sample();
                let device = &mut raw.devices.as_mut().unwrap()[0];
                device.sm_clock_mhz = Some(100);
                device.throttle_reasons = Some(0);
                raw
            }
        }
        let mut sampler = Sampler::new(
            host(0, 100, 8_388_608),
            Box::new(StuckGpu),
            Config::default(),
        );
        sampler.set_fixed_dt(Some(30.0));
        let first = sampler.tick();
        assert_eq!(sampler.last_dt_ms(), None);
        assert!(
            !first
                .alerts
                .iter()
                .any(|alert| alert.message.contains("clock low"))
        );
        let second = sampler.tick();
        assert_eq!(sampler.last_dt_ms(), Some(30_000));
        assert!(
            second
                .alerts
                .iter()
                .any(|alert| alert.message.contains("clock low") && alert.message.contains("30s"))
        );
    }

    #[test]
    fn replay_rounds_milliseconds_and_reprobes_engines() {
        let dir = tempfile::tempdir().unwrap();
        let meta: crate::source::fixture::FixtureMeta = serde_json::from_str(
            r#"{"steps":2,"dt_ms":1001,"euid":1,"page_size":4096,"clock_ticks":100,"redacted":true}"#
        ).unwrap();
        for (step, tokens) in [(0, 0), (1, 1001)] {
            let base = dir.path().join(format!("t{step}/http/8000"));
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(
                base.join("metrics"),
                format!("vllm:generation_tokens_total {tokens}\n"),
            )
            .unwrap();
        }
        let fixture = |step| {
            Box::new(
                crate::source::fixture::FixtureHost::open(
                    &dir.path().join(format!("t{step}")),
                    &meta,
                )
                .unwrap(),
            ) as Box<dyn Host>
        };
        let mut sampler = Sampler::new(
            fixture(0),
            Box::new(SampleGpu),
            Config {
                engine_period_ms: 1001,
                ..Config::default()
            },
        );
        sampler.set_fixed_dt(Some(1.001));
        let first = sampler.tick();
        sampler.set_sources(fixture(1), Box::new(SampleGpu));
        let second = sampler.tick();
        assert_eq!(second.taken_unix_ms - first.taken_unix_ms, 1001);
        assert!((second.engines[0].gen_tokens_per_s.get().unwrap() - 1000.0).abs() < 0.001);
    }

    #[test]
    fn measured_tick_interval_includes_collection_delay() {
        use crate::source::fixture::{FixtureHost, FixtureMeta, step_dir, write_meta};
        use crate::source::record::RecordingHost;
        let dir = tempfile::tempdir().unwrap();
        let first_host = RecordingHost::new(
            SampleHost {
                swap_in: 100,
                busy: 100,
                available_kib: 8_388_608,
            },
            &step_dir(dir.path(), 0),
            false,
        )
        .unwrap();
        let mut sampler =
            Sampler::new(Box::new(first_host), Box::new(SampleGpu), Config::default());
        let start = Instant::now();
        assert_eq!(sampler.record_tick_at(start).unwrap(), 0);
        let second_host = RecordingHost::new(
            SampleHost {
                swap_in: 104,
                busy: 150,
                available_kib: 8_388_608,
            },
            &step_dir(dir.path(), 1),
            false,
        )
        .unwrap();
        sampler.set_sources(Box::new(second_host), Box::new(SampleGpu));
        sampler.set_fixed_dt(Some(1.0));
        assert_eq!(
            sampler
                .record_tick_at(start + Duration::from_millis(1570))
                .unwrap(),
            1570
        );
        let meta = FixtureMeta {
            steps: 2,
            dt_ms: 1000,
            euid: 1000,
            page_size: 4096,
            clock_ticks: 100,
            redacted: false,
            step_dt_ms: vec![0, sampler.last_dt_ms().unwrap()],
        };
        write_meta(dir.path(), &meta).unwrap();
        let fixture = |step| {
            Box::new(FixtureHost::open(&step_dir(dir.path(), step), &meta).unwrap())
                as Box<dyn Host>
        };
        let mut replay = Sampler::new(fixture(0), Box::new(SampleGpu), Config::default());
        replay.tick();
        replay.set_fixed_dt(Some(meta.step_dt_ms[1] as f64 / 1000.0));
        replay.set_sources(fixture(1), Box::new(SampleGpu));
        assert!(
            (replay
                .tick()
                .memory
                .pressure
                .swap_in_bytes_per_s
                .get()
                .unwrap()
                - 16384.0 / 1.57)
                .abs()
                < 0.001
        );
    }

    #[test]
    fn replacing_engine_kind_does_not_inherit_its_graph() {
        let mut s = history_snapshot();
        let mut h = History::new(10);
        push_history(&mut h, &s);
        s.engines[0].kind = "llama.cpp".into();
        s.engines[0].gen_tokens_per_s = Val::Ok(7.0);
        push_history(&mut h, &s);
        assert!(!h.engine_gen_tps.contains_key(&(8000, "vllm".into())));
        assert_eq!(
            h.engine_gen_tps[&(8000, "llama.cpp".into())]
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [7.0]
        );
    }

    #[test]
    fn recording_write_failures_reach_the_caller_for_both_sources() {
        use crate::source::record::{RecordingGpu, RecordingHost};
        for gpu_failure in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let host = RecordingHost::new(
                SampleHost {
                    swap_in: 0,
                    busy: 100,
                    available_kib: 8_388_608,
                },
                dir.path(),
                false,
            )
            .unwrap();
            let blocked = if gpu_failure {
                "nvml.json"
            } else {
                "root/proc/meminfo"
            };
            std::fs::create_dir_all(dir.path().join(blocked)).unwrap();
            let gpu = RecordingGpu::new(SampleGpu, dir.path(), false);
            let mut sampler = Sampler::new(Box::new(host), Box::new(gpu), Config::default());
            assert!(sampler.record_tick().is_err());
            assert!(sampler.check_recording_errors().is_none());
        }
    }
}
