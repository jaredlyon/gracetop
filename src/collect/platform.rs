use crate::model::{Header, Platform, Val};
use crate::source::{GpuRaw, Host};

use super::{Ctx, parse_kv_numbers, rate};

pub struct PlatformCollector {
    previous_ticks: Option<u64>,
}

impl PlatformCollector {
    pub fn new() -> Self {
        Self {
            previous_ticks: None,
        }
    }

    pub fn sample(&mut self, host: &dyn Host, ctx: &Ctx, gpu: &GpuRaw) -> Header {
        let model = text(host, "/sys/class/dmi/id/product_name")
            .or_else(|| text(host, "/sys/class/dmi/id/product_family"))
            .map(|s| Val::Ok(s.replace('_', " ")))
            .unwrap_or_else(|| Val::na("not supported"));
        let platform = match &gpu.devices {
            Ok(devices) if devices.iter().any(|d| d.name.contains("GB10")) => Platform::Gb10,
            Ok(devices) if !devices.is_empty() => Platform::OtherNvidia,
            _ if host
                .list("/sys/bus/pci/devices")
                .unwrap_or_default()
                .iter()
                .any(|device| {
                    text(host, &format!("/sys/bus/pci/devices/{device}/vendor"))
                        .is_some_and(|vendor| vendor.eq_ignore_ascii_case("0x10de"))
                }) =>
            {
                Platform::OtherNvidia
            }
            _ => Platform::NoNvidia,
        };
        let ticks = host
            .read("/proc/self/stat")
            .ok()
            .and_then(|s| self_ticks(&s));
        let self_cpu_pct = match ticks {
            Some(current) if host.clock_ticks() > 0 => {
                rate(self.previous_ticks, current, ctx.dt_secs)
                    .map(|per_s| per_s / host.clock_ticks() as f64 * 100.0)
                    .filter(|v| v.is_finite())
                    .map(Val::Ok)
                    .unwrap_or_else(|| Val::na("warming up"))
            }
            _ => Val::na("not supported"),
        };
        self.previous_ticks = ticks;
        let self_rss_bytes = host
            .read("/proc/self/status")
            .ok()
            .and_then(|s| parse_kv_numbers(&s).get("VmRSS").copied())
            .and_then(|v| v.checked_mul(1024))
            .map(Val::Ok)
            .unwrap_or_else(|| Val::na("not supported"));
        let uptime_secs = host
            .read("/proc/uptime")
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v as u64)
            .unwrap_or(0);
        Header {
            hostname: text(host, "/proc/sys/kernel/hostname").unwrap_or_else(|| "unknown".into()),
            model,
            platform,
            driver_version: gpu
                .driver_version
                .clone()
                .map(Val::Ok)
                .unwrap_or_else(|| Val::na("NVML unavailable")),
            cuda_version: gpu
                .cuda_version
                .clone()
                .map(Val::Ok)
                .unwrap_or_else(|| Val::na("NVML unavailable")),
            kernel: text(host, "/proc/sys/kernel/osrelease").unwrap_or_else(|| "unknown".into()),
            uptime_secs,
            self_cpu_pct,
            self_rss_bytes,
            is_root: host.euid() == 0,
        }
    }
}

impl Default for PlatformCollector {
    fn default() -> Self {
        Self::new()
    }
}

fn text(host: &dyn Host, path: &str) -> Option<String> {
    let text = host.read(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn self_ticks(stat: &str) -> Option<u64> {
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let user = fields.nth(11)?.parse::<u64>().ok()?;
    user.checked_add(fields.next()?.parse().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::source::{
        GpuDeviceRaw,
        fixture::{FixtureHost, FixtureMeta},
    };
    use std::{fs, path::Path};

    fn put(root: &Path, path: &str, text: &str) {
        let path = root.join("root").join(path.trim_start_matches('/'));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn host(root: &Path) -> FixtureHost {
        FixtureHost::open(
            root,
            &FixtureMeta {
                steps: 2,
                dt_ms: 1000,
                euid: 1000,
                page_size: 4096,
                clock_ticks: 100,
                redacted: true,
                step_dt_ms: Vec::new(),
            },
        )
        .unwrap()
    }

    fn gpu(name: &str) -> GpuRaw {
        GpuRaw {
            driver_version: Some("580.178.04".into()),
            cuda_version: Some("13.0".into()),
            devices: Ok(vec![GpuDeviceRaw {
                index: 0,
                name: name.into(),
                uuid: None,
                memory_total_bytes: None,
                memory_used_bytes: None,
                memory_error: None,
                util_gpu_pct: None,
                sm_clock_mhz: None,
                sm_clock_max_mhz: None,
                temp_c: None,
                power_mw: None,
                energy_mj: None,
                throttle_reasons: None,
                pstate: None,
                processes: Ok(Vec::new()),
            }]),
        }
    }

    #[test]
    fn model_platform_and_self_usage() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, "/sys/class/dmi/id/product_name", "NVIDIA_DGX_Spark\n");
        put(root, "/proc/sys/kernel/hostname", "fixture-host\n");
        put(root, "/proc/sys/kernel/osrelease", "7.0.0-1019-nvidia\n");
        put(root, "/proc/uptime", "123.75 456.00\n");
        put(
            root,
            "/proc/self/status",
            "Name:\tgracetop\nVmRSS:\t1024 kB\n",
        );
        put(
            root,
            "/proc/self/stat",
            "123 (grace (top)) R 0 0 0 0 0 0 0 0 0 0 20 10 0 0\n",
        );
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: Some(2.0),
            cfg: &cfg,
        };
        let mut collector = PlatformCollector::new();
        let first = collector.sample(&host(root), &ctx, &gpu("NVIDIA GB10"));
        assert_eq!(first.model, Val::Ok("NVIDIA DGX Spark".into()));
        assert_eq!(first.platform, Platform::Gb10);
        assert_eq!(first.self_cpu_pct, Val::na("warming up"));
        assert_eq!(first.self_rss_bytes, Val::Ok(1_048_576));
        assert_eq!(first.uptime_secs, 123);
        assert!(!first.is_root);
        put(
            root,
            "/proc/self/stat",
            "123 (grace (top)) R 0 0 0 0 0 0 0 0 0 0 50 30 0 0\n",
        );
        let second = collector.sample(&host(root), &ctx, &gpu("NVIDIA H100"));
        assert_eq!(second.platform, Platform::OtherNvidia);
        assert_eq!(second.self_cpu_pct, Val::Ok(25.0));
        let unavailable = GpuRaw {
            driver_version: None,
            cuda_version: None,
            devices: Err("missing".into()),
        };
        let third = collector.sample(&host(root), &ctx, &unavailable);
        assert_eq!(third.platform, Platform::NoNvidia);
        assert_eq!(third.driver_version, Val::na("NVML unavailable"));
        assert_eq!(self_ticks("bad stat"), None);
    }

    #[test]
    fn missing_nvml_uses_pci_vendor_evidence_not_the_dmi_model() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, "/sys/class/dmi/id/product_name", "AI TOP ATOM\n");
        put(root, "/sys/bus/pci/devices/0000:00:01.0/vendor", "0x8086\n");
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: Some(1.0),
            cfg: &cfg,
        };
        let mut collector = PlatformCollector::new();
        let mut raw = GpuRaw {
            driver_version: None,
            cuda_version: None,
            devices: Err("NVML unavailable: library missing".into()),
        };
        assert_eq!(
            collector.sample(&host(root), &ctx, &raw).platform,
            Platform::NoNvidia
        );
        put(root, "/sys/bus/pci/devices/0000:01:00.0/vendor", "0x10de\n");
        assert_eq!(
            collector.sample(&host(root), &ctx, &raw).platform,
            Platform::OtherNvidia
        );
        raw.devices = Ok(Vec::new());
        assert_eq!(
            collector.sample(&host(root), &ctx, &raw).platform,
            Platform::OtherNvidia
        );
    }
}
