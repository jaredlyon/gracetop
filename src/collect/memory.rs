use super::{Ctx, GpuAlloc, parse_kv_numbers, parse_psi_avg10, rate};
use crate::model::{Alert, LARGE_BLOCK_ORDER, Ledger, Level, LowWater, MemPressure, Memory, Val};
use crate::source::Host;
use crate::ui::format::{bytes, rate as format_rate};

#[derive(Default)]
pub struct MemoryCollector {
    oom_baseline: Option<u64>,
    lowest_available: Option<LowWater>,
    prev_vmstat: Vmstat,
}

#[derive(Default)]
struct Vmstat {
    swap_in: Option<u64>,
    swap_out: Option<u64>,
    major_faults: Option<u64>,
}

impl MemoryCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sample(&mut self, host: &dyn Host, ctx: &Ctx, gpu: &GpuAlloc) -> (Memory, Vec<Alert>) {
        let meminfo = host.read("/proc/meminfo");
        let fields = meminfo
            .as_ref()
            .map(|s| parse_kv_numbers(s))
            .unwrap_or_default();
        let kb = |key: &str| fields.get(key).and_then(|v| v.checked_mul(1024));
        let total_bytes = kb("MemTotal").unwrap_or(0);
        let available_bytes = match &meminfo {
            Ok(_) => kb("MemAvailable")
                .map(Val::Ok)
                .unwrap_or_else(|| Val::na("not supported")),
            Err(e) => Val::na(e.to_string()),
        };
        if let Some(available) = available_bytes.get()
            && self
                .lowest_available
                .is_none_or(|low| available < low.bytes)
        {
            self.lowest_available = Some(LowWater {
                bytes: available,
                at_unix_ms: ctx.now_unix_ms,
            });
        }

        let mut ledger = Ledger {
            gpu_bytes: gpu.unified_bytes.clone(),
            gpu_coverage: gpu.coverage.clone(),
            apps_bytes: kb("AnonPages").unwrap_or(0),
            shm_bytes: kb("Shmem").unwrap_or(0),
            kernel_bytes: [
                "SUnreclaim",
                "KernelStack",
                "ShadowCallStack",
                "PageTables",
                "SecPageTables",
                "Percpu",
            ]
            .into_iter()
            .map(|key| kb(key).unwrap_or(0))
            .fold(0_u64, u64::saturating_add),
            cache_bytes: kb("Buffers")
                .unwrap_or(0)
                .saturating_add(kb("Cached").unwrap_or(0))
                .saturating_add(kb("SReclaimable").unwrap_or(0))
                .saturating_sub(kb("Shmem").unwrap_or(0)),
            free_bytes: kb("MemFree").unwrap_or(0),
            unaccounted_bytes: 0,
        };
        if kb("MemTotal").is_none() {
            ledger.gpu_bytes = Val::Ok(0);
            ledger.apps_bytes = 0;
            ledger.shm_bytes = 0;
            ledger.kernel_bytes = 0;
            ledger.cache_bytes = 0;
            ledger.free_bytes = 0;
        } else {
            ledger.unaccounted_bytes = (i128::from(total_bytes)
                - i128::from(ledger.gpu_bytes.get().unwrap_or(0))
                - i128::from(ledger.apps_bytes)
                - i128::from(ledger.shm_bytes)
                - i128::from(ledger.kernel_bytes)
                - i128::from(ledger.cache_bytes)
                - i128::from(ledger.free_bytes)) as i64;
        }

        let page_size = host.page_size();
        let large_free_bytes = match host.read("/proc/buddyinfo") {
            Ok(text) => large_free(&text, page_size),
            Err(e) => Val::na(e.to_string()),
        };
        let (some_avg10, full_avg10) = match host.read("/proc/pressure/memory") {
            Ok(text) => (psi(&text, "some"), psi(&text, "full")),
            Err(e) => (Val::na(e.to_string()), Val::na(e.to_string())),
        };
        let pressure = match host.read("/proc/vmstat") {
            Ok(text) => {
                let mut current = Vmstat::default();
                let mut oom_kill = None;
                for line in text.lines() {
                    let mut fields = line.split_whitespace();
                    let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
                        continue;
                    };
                    let value = value.parse::<u64>().ok();
                    match key {
                        "pswpin" => current.swap_in = value,
                        "pswpout" => current.swap_out = value,
                        "pgmajfault" => current.major_faults = value,
                        "oom_kill" => oom_kill = value,
                        _ => {}
                    }
                }
                let pressure = MemPressure {
                    some_avg10,
                    full_avg10,
                    swap_in_bytes_per_s: counter_rate(
                        self.prev_vmstat.swap_in,
                        current.swap_in,
                        ctx,
                    )
                    .map(|v| v * page_size as f64),
                    swap_out_bytes_per_s: counter_rate(
                        self.prev_vmstat.swap_out,
                        current.swap_out,
                        ctx,
                    )
                    .map(|v| v * page_size as f64),
                    major_faults_per_s: counter_rate(
                        self.prev_vmstat.major_faults,
                        current.major_faults,
                        ctx,
                    ),
                    oom_kills_since_start: oom_kill
                        .and_then(|cur| cur.checked_sub(*self.oom_baseline.get_or_insert(cur)))
                        .map(Val::Ok)
                        .unwrap_or_else(|| Val::na("not supported")),
                };
                self.prev_vmstat = current;
                pressure
            }
            Err(e) => {
                self.prev_vmstat = Vmstat::default();
                MemPressure {
                    some_avg10,
                    full_avg10,
                    swap_in_bytes_per_s: Val::na(e.to_string()),
                    swap_out_bytes_per_s: Val::na(e.to_string()),
                    major_faults_per_s: Val::na(e.to_string()),
                    oom_kills_since_start: Val::na(e.to_string()),
                }
            }
        };
        let alert = if kb("MemTotal").is_some() {
            memory_alert(&pressure, available_bytes.get(), total_bytes, ctx)
        } else {
            None
        };
        let level = alert.as_ref().map(|a| a.level).unwrap_or(Level::Ok);
        let swap_total_bytes = kb("SwapTotal").unwrap_or(0);
        (
            Memory {
                total_bytes,
                ledger,
                available_bytes,
                large_free_bytes,
                large_block_bytes: page_size.checked_mul(1 << LARGE_BLOCK_ORDER).unwrap_or(0),
                lowest_available: self
                    .lowest_available
                    .map(Val::Ok)
                    .unwrap_or_else(|| Val::na("not supported")),
                swap_total_bytes,
                swap_used_bytes: swap_total_bytes.saturating_sub(kb("SwapFree").unwrap_or(0)),
                pressure,
                level,
            },
            alert.into_iter().collect(),
        )
    }
}

fn psi(text: &str, kind: &str) -> Val<f64> {
    parse_psi_avg10(text, kind)
        .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
        .map(Val::Ok)
        .unwrap_or_else(|| Val::na("not supported"))
}

fn counter_rate(prev: Option<u64>, current: Option<u64>, ctx: &Ctx) -> Val<f64> {
    match current {
        Some(cur) => rate(prev, cur, ctx.dt_secs)
            .map(Val::Ok)
            .unwrap_or_else(|| Val::na("warming up")),
        None => Val::na("not supported"),
    }
}

fn large_free(text: &str, page_size: u64) -> Val<u64> {
    let sum = (|| {
        let mut total = 0_u64;
        let mut found = false;
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let mut fields = line.split_whitespace();
            if fields.next()? != "Node" {
                return None;
            }
            fields.next()?;
            if fields.next()? != "zone" {
                return None;
            }
            fields.next()?;
            let mut orders = 0;
            for (order, count) in fields.enumerate() {
                let count = count.parse::<u64>().ok()?;
                orders += 1;
                if order >= LARGE_BLOCK_ORDER as usize {
                    let block = page_size.checked_mul(1_u64.checked_shl(order as u32)?)?;
                    total = total.checked_add(count.checked_mul(block)?)?;
                }
            }
            if orders <= LARGE_BLOCK_ORDER {
                return None;
            }
            found = true;
        }
        found.then_some(total)
    })();
    sum.map(Val::Ok).unwrap_or_else(|| Val::na("not supported"))
}

fn memory_alert(p: &MemPressure, available: Option<u64>, total: u64, ctx: &Ctx) -> Option<Alert> {
    let cfg = ctx.cfg;
    let (level, message) = if let Some(full) = p.full_avg10.get()
        && full > cfg.mem_crit_psi_full_avg10
    {
        (
            Level::Crit,
            format!("memory pressure: PSI full {full:.1}% (10s)"),
        )
    } else if let Some(available) = available
        && available < cfg.mem_crit_available_bytes
    {
        (
            Level::Crit,
            format!("memory low: {} available", bytes(available)),
        )
    } else if let Some(some) = p.some_avg10.get()
        && some > cfg.mem_warn_psi_some_avg10
    {
        (
            Level::Warn,
            format!("memory pressure: PSI some {some:.1}% (10s)"),
        )
    } else if let Some(swap_in) = p.swap_in_bytes_per_s.get()
        && swap_in > 0.0
    {
        (Level::Warn, format!("swapping in {}", format_rate(swap_in)))
    } else if let Some(available) = available
        && (available as f64) < cfg.mem_warn_available_frac * total as f64
    {
        (
            Level::Warn,
            format!("memory low: {} available", bytes(available)),
        )
    } else {
        return None;
    };
    Some(Alert {
        level,
        source: "memory".into(),
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::model::{GpuCoverage, Smart};
    use crate::source::FsStat;
    use std::{collections::BTreeMap, io, time::Duration};

    struct TestHost(BTreeMap<&'static str, String>);

    impl TestHost {
        fn new(meminfo: &str) -> Self {
            Self(BTreeMap::from([
                ("/proc/meminfo", meminfo.into()),
                (
                    "/proc/buddyinfo",
                    "Node 0, zone Normal 0 0 0 0 0 0 0 0 0 0 1\n".into(),
                ),
                (
                    "/proc/pressure/memory",
                    "some avg10=0.00 avg60=0.00 total=0\nfull avg10=0.00 avg60=0.00 total=0\n"
                        .into(),
                ),
                (
                    "/proc/vmstat",
                    "pswpin 10\npswpout 20\npgmajfault 30\noom_kill 4\n".into(),
                ),
            ]))
        }
    }

    impl Host for TestHost {
        fn read(&self, path: &str) -> io::Result<String> {
            self.0
                .get(path)
                .cloned()
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        }
        fn list(&self, _: &str) -> io::Result<Vec<String>> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn read_link(&self, _: &str) -> io::Result<String> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn statvfs(&self, _: &str) -> io::Result<FsStat> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn http_get(
            &self,
            _: std::net::IpAddr,
            _: u16,
            _: &str,
            _: Duration,
        ) -> io::Result<String> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn docker_get(&self, _: &str) -> io::Result<String> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn nvme_smart(&self, _: &str) -> io::Result<Smart> {
            Err(io::ErrorKind::NotFound.into())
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

    const MEMINFO: &str = "MemTotal: 127598768 kB\nMemFree: 21945544 kB\nMemAvailable: 29888048 kB\nBuffers: 280740 kB\nCached: 8758896 kB\nSwapTotal: 16777212 kB\nSwapFree: 16776536 kB\nAnonPages: 15614616 kB\nShmem: 654980 kB\nSReclaimable: 703596 kB\nSUnreclaim: 1090052 kB\nKernelStack: 38752 kB\nShadowCallStack: 9768 kB\nPageTables: 98560 kB\nSecPageTables: 170016 kB\nPercpu: 34880 kB\n";

    #[test]
    fn full_ledger_preserves_signed_residual_and_gpu_coverage() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 1000,
            dt_secs: None,
            cfg: &cfg,
        };
        let host = TestHost::new(MEMINFO);
        for gpu_bytes in [76_447_000_000, 200_000_000_000] {
            let gpu = GpuAlloc {
                unified_bytes: Val::Ok(gpu_bytes),
                coverage: GpuCoverage {
                    visible_procs: 1,
                    total_procs: 1,
                    complete: true,
                    note: None,
                },
                ..GpuAlloc::default()
            };
            let (m, _) = MemoryCollector::new().sample(&host, &ctx, &gpu);
            let l = m.ledger;
            assert_eq!(m.total_bytes, 127_598_768 * 1024);
            assert_eq!(l.gpu_bytes, Val::Ok(gpu_bytes));
            assert_eq!(l.gpu_coverage, gpu.coverage);
            assert_eq!(l.apps_bytes, 15_614_616 * 1024);
            assert_eq!(l.shm_bytes, 654_980 * 1024);
            assert_eq!(
                l.kernel_bytes,
                (1_090_052 + 38_752 + 9_768 + 98_560 + 170_016 + 34_880) * 1024
            );
            assert_eq!(
                l.cache_bytes,
                (280_740 + 8_758_896 - 654_980 + 703_596) * 1024
            );
            assert_eq!(l.free_bytes, 21_945_544 * 1024);
            let accounted = gpu_bytes
                + l.apps_bytes
                + l.shm_bytes
                + l.kernel_bytes
                + l.cache_bytes
                + l.free_bytes;
            assert_eq!(l.unaccounted_bytes, m.total_bytes as i64 - accounted as i64);
            assert_eq!(m.total_bytes as i64, accounted as i64 + l.unaccounted_bytes);
            assert_eq!(l.unaccounted_bytes < 0, gpu_bytes == 200_000_000_000);
            assert_eq!(m.swap_used_bytes, 676 * 1024);
        }
    }

    #[test]
    fn buddyinfo_counts_large_orders_across_zones() {
        let text = "Node 0, zone DMA 99 0 0 0 0 0 0 0 0 100 2 3\nNode 1, zone Normal 0 0 0 0 0 0 0 0 0 0 4\n";
        assert_eq!(
            large_free(text, 4096),
            Val::Ok((2 + 3 * 2 + 4) * (4096 << 10))
        );
        assert_eq!(
            large_free(text, 65536),
            Val::Ok((2 + 3 * 2 + 4) * (65536 << 10))
        );
        assert_eq!(
            large_free("Node 0, zone Normal invalid", 4096),
            Val::na("not supported")
        );
        assert_eq!(large_free("", 4096), Val::na("not supported"));
    }

    #[test]
    fn pressure_rates_and_low_water_track_valid_samples() {
        let cfg = Config::default();
        let mut host = TestHost::new(MEMINFO);
        let mut collector = MemoryCollector::new();
        let gpu = GpuAlloc::default();
        let (first, _) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 1000,
                dt_secs: None,
                cfg: &cfg,
            },
            &gpu,
        );
        assert_eq!(first.pressure.swap_in_bytes_per_s, Val::na("warming up"));
        assert_eq!(first.pressure.swap_out_bytes_per_s, Val::na("warming up"));
        assert_eq!(first.pressure.major_faults_per_s, Val::na("warming up"));
        assert_eq!(first.pressure.oom_kills_since_start, Val::Ok(0));
        host.0
            .insert("/proc/meminfo", MEMINFO.replace("29888048", "20000000"));
        host.0.insert(
            "/proc/vmstat",
            "pswpin 14\npswpout 26\npgmajfault 40\noom_kill 7\n".into(),
        );
        host.0.insert(
            "/proc/pressure/memory",
            "some avg10=0.81 avg60=0 total=0\nfull avg10=0.18 avg60=0 total=0\n".into(),
        );
        let (second, _) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 3000,
                dt_secs: Some(2.0),
                cfg: &cfg,
            },
            &gpu,
        );
        assert_eq!(second.pressure.swap_in_bytes_per_s, Val::Ok(8192.0));
        assert_eq!(second.pressure.swap_out_bytes_per_s, Val::Ok(12288.0));
        assert_eq!(second.pressure.major_faults_per_s, Val::Ok(5.0));
        assert_eq!(second.pressure.oom_kills_since_start, Val::Ok(3));
        assert_eq!(second.pressure.some_avg10, Val::Ok(0.81));
        assert_eq!(second.pressure.full_avg10, Val::Ok(0.18));
        assert_eq!(
            second.lowest_available,
            Val::Ok(LowWater {
                bytes: 20_000_000 * 1024,
                at_unix_ms: 3000
            })
        );
        host.0.insert("/proc/meminfo", MEMINFO.into());
        let (third, _) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 4000,
                dt_secs: Some(1.0),
                cfg: &cfg,
            },
            &gpu,
        );
        assert_eq!(third.lowest_available, second.lowest_available);
        assert_eq!(third.large_block_bytes, 4096 << 10);
    }

    #[test]
    fn only_first_matching_alert_is_emitted_and_thresholds_are_strict() {
        let cfg = Config {
            mem_crit_available_bytes: 1024,
            ..Config::default()
        };
        for (full, some, available_kb, swap_pages, level, message) in [
            (
                6.0,
                11.0,
                0,
                1,
                Level::Crit,
                "memory pressure: PSI full 6.0% (10s)",
            ),
            (5.0, 11.0, 0, 1, Level::Crit, "memory low: 0 B available"),
            (
                5.0,
                11.0,
                1,
                1,
                Level::Warn,
                "memory pressure: PSI some 11.0% (10s)",
            ),
            (5.0, 10.0, 1, 1, Level::Warn, "swapping in 4.0 KiB/s"),
            (
                5.0,
                10.0,
                1,
                0,
                Level::Warn,
                "memory low: 1.0 KiB available",
            ),
            (5.0, 10.0, 10, 0, Level::Ok, ""),
        ] {
            let mut host = TestHost::new(&format!(
                "MemTotal: 100 kB\nMemAvailable: {available_kb} kB\n"
            ));
            let mut collector = MemoryCollector::new();
            collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 0,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &GpuAlloc::default(),
            );
            host.0.insert(
                "/proc/vmstat",
                format!(
                    "pswpin {}\npswpout 20\npgmajfault 30\noom_kill 4\n",
                    10 + swap_pages
                ),
            );
            host.0.insert(
                "/proc/pressure/memory",
                format!("some avg10={some}\nfull avg10={full}\n"),
            );
            let (m, alerts) = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 1000,
                    dt_secs: Some(1.0),
                    cfg: &cfg,
                },
                &GpuAlloc::default(),
            );
            assert_eq!(m.level, level);
            let expected = if level == Level::Ok {
                vec![]
            } else {
                vec![Alert {
                    level,
                    source: "memory".into(),
                    message: message.into(),
                }]
            };
            assert_eq!(alerts, expected);
        }
    }

    #[test]
    fn missing_fields_are_unavailable_and_missing_total_has_zero_ledger() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let mut host = TestHost::new("AnonPages: 100 kB\n");
        host.0.insert(
            "/proc/pressure/memory",
            "some avg10=99\nfull avg10=99\n".into(),
        );
        host.0.insert("/proc/vmstat", "unrelated 42\n".into());
        let gpu = GpuAlloc {
            unified_bytes: Val::Ok(1024),
            ..GpuAlloc::default()
        };
        let (m, alerts) = MemoryCollector::new().sample(&host, &ctx, &gpu);
        assert_eq!(m.total_bytes, 0);
        assert_eq!(
            m.ledger.apps_bytes
                + m.ledger.shm_bytes
                + m.ledger.kernel_bytes
                + m.ledger.cache_bytes
                + m.ledger.free_bytes,
            0
        );
        assert_eq!(m.ledger.gpu_bytes, Val::Ok(0));
        assert_eq!(m.ledger.unaccounted_bytes, 0);
        assert_eq!(m.available_bytes, Val::na("not supported"));
        assert_eq!(m.pressure.swap_in_bytes_per_s, Val::na("not supported"));
        assert_eq!(m.pressure.oom_kills_since_start, Val::na("not supported"));
        assert_eq!(m.level, Level::Ok);
        assert!(alerts.is_empty());
        let (m, _) = MemoryCollector::new().sample(
            &TestHost::new(
                "MemTotal: 100 kB\nPageTables: 2 kB\nKernelStack: 3 kB\nSUnreclaim: 4 kB\n",
            ),
            &ctx,
            &GpuAlloc::default(),
        );
        assert_eq!(m.ledger.kernel_bytes, 9 * 1024);
        assert!(matches!(m.ledger.gpu_bytes, Val::Unavailable(_)));
        assert_eq!(m.ledger.unaccounted_bytes, 91 * 1024);
    }
}
