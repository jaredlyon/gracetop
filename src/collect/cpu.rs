use std::collections::BTreeMap;
use std::io;

use crate::collect::Ctx;
use crate::model::{Core, CoreCluster, Cpu, Val};
use crate::source::Host;

#[derive(Clone, Copy)]
struct Ticks {
    busy: u64,
    total: u64,
    counters: [u64; 8],
}

pub struct CpuCollector {
    previous: BTreeMap<String, Ticks>,
}

impl Default for CpuCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuCollector {
    pub fn new() -> Self {
        Self {
            previous: BTreeMap::new(),
        }
    }

    pub fn sample(&mut self, host: &dyn Host, _ctx: &Ctx) -> Cpu {
        let mut load_avg = [0.0; 3];
        if let Ok(text) = host.read("/proc/loadavg") {
            for (slot, value) in load_avg.iter_mut().zip(text.split_whitespace()) {
                if let Ok(value) = value.parse::<f64>()
                    && value.is_finite()
                    && value >= 0.0
                {
                    *slot = value;
                }
            }
        }
        let text = match host.read("/proc/stat") {
            Ok(text) => text,
            Err(error) => {
                self.previous.clear();
                return Cpu {
                    total_pct: Val::na(error.to_string()),
                    cores: Vec::new(),
                    clusters: Vec::new(),
                    load_avg,
                    pinned_cores: 0,
                };
            }
        };
        let current = parse_stat(&text);
        let total_pct = current
            .get("cpu")
            .map(|ticks| busy_pct(self.previous.get("cpu"), *ticks))
            .unwrap_or_else(|| Val::na("not supported"));
        let mut cores = Vec::new();
        for (name, ticks) in &current {
            let Some(id) = name.strip_prefix("cpu").and_then(|id| id.parse().ok()) else {
                continue;
            };
            let root = format!("/sys/devices/system/cpu/cpu{id}");
            let kind = host
                .read(&format!("{root}/regs/identification/midr_el1"))
                .ok()
                .and_then(|midr| core_kind(&midr))
                .unwrap_or_else(|| "cpu".into());
            let freq = match host.read(&format!("{root}/cpufreq/cpuinfo_avg_freq")) {
                Ok(text) => Val::from(parse_khz(&text)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    Val::from(read_khz(host, &format!("{root}/cpufreq/scaling_cur_freq")))
                }
                Err(error) => Val::na(freq_error(error)),
            };
            cores.push(Core {
                id,
                kind,
                busy_pct: busy_pct(self.previous.get(name), *ticks),
                freq_mhz: freq,
            });
        }
        self.previous = current;
        cores.sort_by_key(|core| core.id);
        let pinned_cores = cores
            .iter()
            .filter(|core| core.busy_pct.get().is_some_and(|busy| busy >= 95.0))
            .count() as u32;
        let mut groups: BTreeMap<&str, Vec<&Core>> = BTreeMap::new();
        for core in &cores {
            groups.entry(&core.kind).or_default().push(core);
        }
        let mut clusters = Vec::with_capacity(groups.len());
        for (kind, members) in groups {
            let mut busy_sum = 0.0;
            let mut busy_count = 0;
            let mut freq_sum = 0_u64;
            let mut freq_count = 0_u64;
            let mut max_freq = None;
            for core in &members {
                if let Some(busy) = core.busy_pct.get() {
                    busy_sum += busy;
                    busy_count += 1;
                }
                if let Some(freq) = core.freq_mhz.get() {
                    freq_sum += u64::from(freq);
                    freq_count += 1;
                }
                if let Ok(freq) = read_khz(
                    host,
                    &format!(
                        "/sys/devices/system/cpu/cpu{}/cpufreq/cpuinfo_max_freq",
                        core.id
                    ),
                ) {
                    max_freq = Some(max_freq.map_or(freq, |old: u32| old.max(freq)));
                }
            }
            clusters.push(CoreCluster {
                kind: kind.into(),
                perf: kind == "X925",
                core_ids: members.iter().map(|core| core.id).collect(),
                busy_pct: if busy_count > 0 {
                    Val::Ok(busy_sum / f64::from(busy_count))
                } else {
                    Val::na("warming up")
                },
                avg_freq_mhz: freq_sum.checked_div(freq_count).map_or_else(
                    || {
                        let reason = members.iter().find_map(|core| match &core.freq_mhz {
                            Val::Unavailable(reason) if reason != "idle" => Some(reason.as_str()),
                            _ => None,
                        });
                        Val::na(reason.unwrap_or("idle"))
                    },
                    |f| Val::Ok(f as u32),
                ),
                freq_cores: freq_count as u32,
                max_freq_mhz: max_freq.map_or_else(|| Val::na("not supported"), Val::Ok),
            });
        }
        clusters.sort_by(|a, b| b.perf.cmp(&a.perf).then_with(|| a.kind.cmp(&b.kind)));
        Cpu {
            total_pct,
            cores,
            clusters,
            load_avg,
            pinned_cores,
        }
    }
}

fn parse_stat(text: &str) -> BTreeMap<String, Ticks> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let name = fields.next()?;
            if name != "cpu" && name.strip_prefix("cpu")?.parse::<u32>().is_err() {
                return None;
            }
            let mut values = [0_u64; 8];
            let mut count = 0;
            // guest and guest_nice are already included in user and nice.
            for (slot, value) in values.iter_mut().zip(fields.take(8)) {
                *slot = value.parse().ok()?;
                count += 1;
            }
            if count < 4 {
                return None;
            }
            let busy = [0, 1, 2, 5, 6, 7]
                .into_iter()
                .try_fold(0_u64, |sum, index| sum.checked_add(values[index]))?;
            let total = busy.checked_add(values[3])?.checked_add(values[4])?;
            Some((
                name.into(),
                Ticks {
                    busy,
                    total,
                    counters: values,
                },
            ))
        })
        .collect()
}

fn busy_pct(previous: Option<&Ticks>, current: Ticks) -> Val<f64> {
    let Some(previous) = previous else {
        return Val::na("warming up");
    };
    if current
        .counters
        .iter()
        .zip(previous.counters)
        .any(|(current, previous)| *current < previous)
    {
        return Val::na("warming up");
    }
    match (
        current.busy.checked_sub(previous.busy),
        current.total.checked_sub(previous.total),
    ) {
        (Some(busy), Some(total)) if total > 0 && busy <= total => {
            Val::Ok(busy as f64 / total as f64 * 100.0)
        }
        _ => Val::na("warming up"),
    }
}

fn core_kind(text: &str) -> Option<String> {
    let value = text.trim();
    let value = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    let part = (u64::from_str_radix(value, 16).ok()? >> 4) & 0xfff;
    Some(match part {
        0xd85 => "X925".into(),
        0xd87 => "A725".into(),
        _ => format!("part 0x{part:03x}"),
    })
}

fn read_khz(host: &dyn Host, path: &str) -> Result<u32, String> {
    let text = host.read(path).map_err(freq_error)?;
    parse_khz(&text)
}

fn freq_error(error: io::Error) -> String {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted => {
            "idle".into()
        }
        io::ErrorKind::PermissionDenied => "needs root".into(),
        io::ErrorKind::NotFound => "not supported".into(),
        _ => error.to_string(),
    }
}

fn parse_khz(text: &str) -> Result<u32, String> {
    text.trim()
        .parse::<u64>()
        .ok()
        .and_then(|khz| u32::try_from(khz / 1000).ok())
        .ok_or_else(|| "not supported".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::model::Smart;
    use crate::source::FsStat;
    use std::time::Duration;

    struct FakeHost(BTreeMap<String, String>, BTreeMap<String, io::ErrorKind>);

    impl Host for FakeHost {
        fn read(&self, path: &str) -> io::Result<String> {
            if let Some(kind) = self.1.get(path) {
                return Err((*kind).into());
            }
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

    #[test]
    fn stat_deltas_exclude_guest_and_build_midr_clusters() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: Some(1.0),
            cfg: &cfg,
        };
        let mut host = FakeHost(BTreeMap::from([
            ("/proc/stat".into(), "cpu 100 10 20 200 10 5 5 0 70 5\ncpu0 50 5 10 100 5 2 3 0 30 2\ncpu1 50 5 10 100 5 3 2 0 40 3\nintr 100\n".into()),
            ("/proc/loadavg".into(), "1.25 2.50 3.75 1/100 12".into()),
            ("/sys/devices/system/cpu/cpu0/regs/identification/midr_el1".into(), "0x410fd871\n".into()),
            ("/sys/devices/system/cpu/cpu1/regs/identification/midr_el1".into(), "0x410fd851\n".into()),
            ("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq".into(), "2000000\n".into()),
            ("/sys/devices/system/cpu/cpu1/cpufreq/cpuinfo_avg_freq".into(), "2800000\n".into()),
            ("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq".into(), "2500000\n".into()),
            ("/sys/devices/system/cpu/cpu1/cpufreq/cpuinfo_max_freq".into(), "3900000\n".into()),
        ]), BTreeMap::new());
        let mut collector = CpuCollector::new();
        let first = collector.sample(&host, &ctx);
        assert_eq!(first.total_pct, Val::na("warming up"));
        assert!(
            first
                .cores
                .iter()
                .all(|core| core.busy_pct == Val::na("warming up"))
        );
        host.0.insert("/proc/stat".into(), "cpu 200 10 20 300 10 5 5 0 170 5\ncpu0 100 5 10 150 5 2 3 0 80 2\ncpu1 100 5 10 150 5 3 2 0 90 3\n".into());
        let second = collector.sample(&host, &ctx);
        assert_eq!(second.total_pct, Val::Ok(50.0));
        assert_eq!(second.cores[0].busy_pct, Val::Ok(50.0));
        assert_eq!(second.cores[0].kind, "A725");
        assert_eq!(second.cores[0].freq_mhz, Val::Ok(2000));
        assert_eq!(second.clusters[0].kind, "X925");
        assert!(second.clusters[0].perf);
        assert_eq!(second.clusters[0].core_ids, [1]);
        assert_eq!(second.clusters[0].avg_freq_mhz, Val::Ok(2800));
        assert_eq!(second.clusters[0].freq_cores, 1);
        assert_eq!(second.clusters[1].avg_freq_mhz, Val::Ok(2000));
        assert_eq!(second.clusters[1].freq_cores, 1);
        assert_eq!(second.clusters[0].max_freq_mhz, Val::Ok(3900));
        assert_eq!(second.load_avg, [1.25, 2.5, 3.75]);
        host.0.insert(
            "/proc/stat".into(),
            "cpu 300 10 20 300 10 5 5 0 170 5\ncpu0 200 5 10 150 5 2 3 0 80 2\n".into(),
        );
        let third = collector.sample(&host, &ctx);
        assert_eq!(third.pinned_cores, 1);
        assert_eq!(third.cores.len(), 1);
    }

    #[test]
    fn idle_frequency_reads_are_excluded_and_only_missing_reads_fall_back() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let mut host = FakeHost(
            BTreeMap::from([
                (
                    "/proc/stat".into(),
                    "cpu 3 0 0 15\ncpu0 1 0 0 5\ncpu1 1 0 0 5\ncpu2 1 0 0 5".into(),
                ),
                (
                    "/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq".into(),
                    "3900000".into(),
                ),
                (
                    "/sys/devices/system/cpu/cpu1/cpufreq/cpuinfo_avg_freq".into(),
                    "3000000".into(),
                ),
                (
                    "/sys/devices/system/cpu/cpu2/cpufreq/scaling_cur_freq".into(),
                    "2000000".into(),
                ),
            ]),
            BTreeMap::from([(
                "/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_avg_freq".into(),
                io::ErrorKind::WouldBlock,
            )]),
        );
        let mut collector = CpuCollector::new();
        let sample = collector.sample(&host, &ctx);
        assert_eq!(sample.cores[0].freq_mhz, Val::na("idle"));
        assert_eq!(sample.cores[1].freq_mhz, Val::Ok(3000));
        assert_eq!(sample.cores[2].freq_mhz, Val::Ok(2000));
        assert_eq!(sample.clusters[0].avg_freq_mhz, Val::Ok(2500));
        assert_eq!(sample.clusters[0].freq_cores, 2);

        host.0
            .insert("/proc/stat".into(), "cpu 1 0 0 5\ncpu0 1 0 0 5".into());
        for (kind, reason) in [
            (io::ErrorKind::WouldBlock, "idle".to_string()),
            (io::ErrorKind::TimedOut, "idle".to_string()),
            (io::ErrorKind::Interrupted, "idle".to_string()),
            (io::ErrorKind::PermissionDenied, "needs root".to_string()),
            (
                io::ErrorKind::Other,
                io::Error::from(io::ErrorKind::Other).to_string(),
            ),
        ] {
            host.1.insert(
                "/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_avg_freq".into(),
                kind,
            );
            let sample = collector.sample(&host, &ctx);
            assert_eq!(sample.cores[0].freq_mhz, Val::na(&reason));
            assert_eq!(sample.clusters[0].avg_freq_mhz, Val::na(&reason));
            assert_eq!(sample.clusters[0].freq_cores, 0);
        }

        host.1.clear();
        host.1.insert(
            "/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq".into(),
            io::ErrorKind::PermissionDenied,
        );
        let sample = collector.sample(&host, &ctx);
        assert_eq!(sample.cores[0].freq_mhz, Val::na("needs root"));
        assert_eq!(sample.clusters[0].avg_freq_mhz, Val::na("needs root"));
        assert_eq!(sample.clusters[0].freq_cores, 0);
    }

    #[test]
    fn unmeasured_cluster_keeps_first_non_idle_frequency_reason() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let mut host = FakeHost(
            BTreeMap::from([(
                "/proc/stat".into(),
                "cpu 3 0 0 15\ncpu0 1 0 0 5\ncpu1 1 0 0 5\ncpu2 1 0 0 5".into(),
            )]),
            BTreeMap::new(),
        );
        let other = io::Error::from(io::ErrorKind::Other).to_string();
        for (kinds, expected) in [
            (
                [
                    io::ErrorKind::WouldBlock,
                    io::ErrorKind::PermissionDenied,
                    io::ErrorKind::Other,
                ],
                "needs root",
            ),
            (
                [
                    io::ErrorKind::Other,
                    io::ErrorKind::PermissionDenied,
                    io::ErrorKind::WouldBlock,
                ],
                other.as_str(),
            ),
            (
                [
                    io::ErrorKind::WouldBlock,
                    io::ErrorKind::TimedOut,
                    io::ErrorKind::Interrupted,
                ],
                "idle",
            ),
        ] {
            for (id, kind) in kinds.into_iter().enumerate() {
                host.1.insert(
                    format!("/sys/devices/system/cpu/cpu{id}/cpufreq/cpuinfo_avg_freq"),
                    kind,
                );
            }
            let sample = CpuCollector::new().sample(&host, &ctx);
            assert_eq!(sample.clusters[0].avg_freq_mhz, Val::na(expected));
            assert_eq!(sample.clusters[0].freq_cores, 0);
        }
    }

    #[test]
    fn decreasing_iowait_invalidates_total_core_and_cluster_until_next_interval() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: Some(1.0),
            cfg: &cfg,
        };
        let mut host = FakeHost(
            BTreeMap::from([(
                "/proc/stat".into(),
                "cpu 100 0 0 100 100 0 0 0\ncpu0 100 0 0 100 100 0 0 0".into(),
            )]),
            BTreeMap::new(),
        );
        let mut collector = CpuCollector::new();
        collector.sample(&host, &ctx);
        host.0.insert(
            "/proc/stat".into(),
            "cpu 110 0 0 110 95 0 0 0\ncpu0 110 0 0 110 95 0 0 0".into(),
        );
        let reset = collector.sample(&host, &ctx);
        assert!(matches!(reset.total_pct, Val::Unavailable(_)));
        assert!(matches!(reset.cores[0].busy_pct, Val::Unavailable(_)));
        assert!(matches!(reset.clusters[0].busy_pct, Val::Unavailable(_)));
        host.0.insert(
            "/proc/stat".into(),
            "cpu 120 0 0 120 95 0 0 0\ncpu0 120 0 0 120 95 0 0 0".into(),
        );
        let recovered = collector.sample(&host, &ctx);
        assert_eq!(recovered.total_pct, Val::Ok(50.0));
        assert_eq!(recovered.cores[0].busy_pct, Val::Ok(50.0));
        assert_eq!(recovered.clusters[0].busy_pct, Val::Ok(50.0));
    }

    #[test]
    fn unsupported_and_reset_data_stays_unavailable() {
        assert_eq!(core_kind("0x410fd4f0"), Some("part 0xd4f".into()));
        assert_eq!(core_kind("garbage"), None);
        assert!(
            parse_stat("cpu0 1 2 invalid 4\ncpu1 1 2 3\ncpu2 18446744073709551615 1 0 0")
                .is_empty()
        );
        let old = parse_stat("cpu 100 0 0 100")["cpu"];
        assert_eq!(
            busy_pct(Some(&old), parse_stat("cpu 99 0 0 102")["cpu"]),
            Val::na("warming up")
        );
        assert_eq!(busy_pct(Some(&old), old), Val::na("warming up"));
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let host = FakeHost(
            BTreeMap::from([("/proc/stat".into(), "cpu 1 0 0 5\ncpu0 1 0 0 5".into())]),
            BTreeMap::new(),
        );
        let sample = CpuCollector::new().sample(&host, &ctx);
        assert_eq!(sample.cores[0].kind, "cpu");
        assert!(matches!(sample.cores[0].freq_mhz, Val::Unavailable(_)));
        assert_eq!(sample.clusters[0].avg_freq_mhz, Val::na("not supported"));
        assert_eq!(sample.clusters[0].freq_cores, 0);
    }
}
