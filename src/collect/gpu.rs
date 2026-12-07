use std::collections::{BTreeMap, BTreeSet};

use crate::collect::{Ctx, GpuAlloc};
use crate::model::{Alert, GpuCoverage, GpuDevice, GpuPanel, Level, Val};
use crate::source::{
    GpuRaw, THROTTLE_HW_POWER_BRAKE, THROTTLE_HW_SLOWDOWN, THROTTLE_HW_THERMAL, THROTTLE_NAMES,
    THROTTLE_SLOWDOWN_MASK, THROTTLE_SW_THERMAL,
};

pub struct GpuCollector {
    stuck_secs: BTreeMap<u32, f64>,
}

impl Default for GpuCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuCollector {
    pub fn new() -> Self {
        Self {
            stuck_secs: BTreeMap::new(),
        }
    }

    pub fn sample(&mut self, raw: &GpuRaw, ctx: &Ctx) -> (GpuPanel, GpuAlloc, Vec<Alert>) {
        let devices = match &raw.devices {
            Ok(devices) => devices,
            Err(error) => {
                self.stuck_secs.clear();
                return (
                    GpuPanel {
                        devices: Val::na(error),
                    },
                    GpuAlloc {
                        per_pid: BTreeMap::new(),
                        unified_bytes: Val::na(error),
                        coverage: GpuCoverage {
                            complete: false,
                            note: Some(error.clone()),
                            ..GpuCoverage::default()
                        },
                    },
                    Vec::new(),
                );
            }
        };
        self.stuck_secs
            .retain(|index, _| devices.iter().any(|device| device.index == *index));
        let mut panel = Vec::with_capacity(devices.len());
        let mut per_pid: BTreeMap<u32, Option<u64>> = BTreeMap::new();
        let mut unknown_pids = BTreeSet::new();
        let mut query_error = None;
        let mut unified_bytes = 0_u64;
        let mut has_unified = false;
        let mut alerts = Vec::new();
        for device in devices {
            let unified = device.memory_total_bytes.is_none() && device.memory_error.is_none();
            has_unified |= unified;
            let alloc_bytes = match &device.processes {
                Ok(processes) => {
                    // Compute and graphics may both report the same allocation.
                    let mut allocations: BTreeMap<u32, Option<u64>> = BTreeMap::new();
                    for process in processes {
                        if process.used_bytes.is_none() {
                            unknown_pids.insert(process.pid);
                        }
                        allocations
                            .entry(process.pid)
                            .and_modify(|size| *size = (*size).max(process.used_bytes))
                            .or_insert(process.used_bytes);
                    }
                    let mut bytes = 0_u64;
                    for (pid, size) in allocations {
                        bytes = bytes.saturating_add(size.unwrap_or(0));
                        let complete_size = size.filter(|_| !unknown_pids.contains(&pid));
                        per_pid
                            .entry(pid)
                            .and_modify(|total| {
                                *total = match (*total, complete_size) {
                                    (Some(old), Some(new)) => Some(old.saturating_add(new)),
                                    _ => None,
                                };
                            })
                            .or_insert(complete_size);
                    }
                    if unified {
                        unified_bytes = unified_bytes.saturating_add(bytes);
                    }
                    Val::Ok(bytes)
                }
                Err(error) => {
                    query_error.get_or_insert_with(|| {
                        format!("process query failed on GPU{}: {error}", device.index)
                    });
                    Val::na(error)
                }
            };
            let throttle_reasons = device.throttle_reasons.map_or_else(
                || Val::na("not supported"),
                |reasons| Val::Ok(decode_reasons(reasons)),
            );
            if let (Some(util), Some(reasons)) = (device.util_gpu_pct, device.throttle_reasons)
                && util >= ctx.cfg.throttle_min_util_pct
                && reasons & THROTTLE_SLOWDOWN_MASK != 0
            {
                let critical = THROTTLE_HW_SLOWDOWN
                    | THROTTLE_HW_THERMAL
                    | THROTTLE_SW_THERMAL
                    | THROTTLE_HW_POWER_BRAKE;
                alerts.push(Alert {
                    level: if reasons & critical != 0 {
                        Level::Crit
                    } else {
                        Level::Warn
                    },
                    source: format!("gpu{}", device.index),
                    message: format!(
                        "GPU{} slowed: {} at {util}% util",
                        device.index,
                        decode_reasons(reasons & THROTTLE_SLOWDOWN_MASK).join(", ")
                    ),
                });
            }
            match (
                device.util_gpu_pct,
                device.sm_clock_mhz,
                device.sm_clock_max_mhz,
                device.throttle_reasons,
                ctx.dt_secs,
            ) {
                (Some(util), Some(clock), Some(max), Some(reasons), dt)
                    if util >= ctx.cfg.stuck_min_util_pct
                        && f64::from(clock) < ctx.cfg.stuck_clock_frac * f64::from(max)
                        && reasons & THROTTLE_SLOWDOWN_MASK == 0 =>
                {
                    let dt = dt.filter(|dt| dt.is_finite() && *dt > 0.0);
                    let elapsed = self
                        .stuck_secs
                        .entry(device.index)
                        .and_modify(|elapsed| *elapsed = dt.map_or(0.0, |dt| *elapsed + dt))
                        .or_default();
                    if *elapsed >= ctx.cfg.stuck_secs as f64 {
                        alerts.push(Alert {
                            level: Level::Warn,
                            source: format!("gpu{}", device.index),
                            message: format!(
                                "GPU{} clock low under load: {clock}/{max} MHz at {util}% util for {}s, no reason reported",
                                device.index,
                                elapsed.floor() as u64
                            ),
                        });
                    }
                }
                _ => {
                    self.stuck_secs.remove(&device.index);
                }
            }
            panel.push(GpuDevice {
                index: device.index,
                name: device.name.clone(),
                unified,
                vram_total_bytes: if unified {
                    Val::na("unified memory")
                } else if let Some(error) = &device.memory_error {
                    Val::na(error)
                } else {
                    measured(device.memory_total_bytes)
                },
                vram_used_bytes: if unified {
                    Val::na("unified memory")
                } else if let Some(error) = &device.memory_error {
                    Val::na(error)
                } else {
                    measured(device.memory_used_bytes)
                },
                util_pct: measured(device.util_gpu_pct),
                sm_clock_mhz: measured(device.sm_clock_mhz),
                sm_clock_max_mhz: measured(device.sm_clock_max_mhz),
                pstate: measured(device.pstate),
                temp_c: measured(device.temp_c),
                power_w: measured(device.power_mw.map(|mw| f64::from(mw) / 1000.0)),
                energy_j: measured(device.energy_mj.map(|mj| mj as f64 / 1000.0)),
                throttle_reasons,
                alloc_bytes,
            });
        }
        let coverage = GpuCoverage {
            total_procs: per_pid.len() as u32,
            visible_procs: per_pid.values().filter(|size| size.is_some()).count() as u32,
            complete: query_error.is_none() && unknown_pids.is_empty(),
            note: query_error.or_else(|| {
                (!unknown_pids.is_empty())
                    .then(|| format!("{} processes report no size", unknown_pids.len()))
            }),
        };
        (
            GpuPanel {
                devices: Val::Ok(panel),
            },
            GpuAlloc {
                per_pid,
                unified_bytes: if has_unified {
                    Val::Ok(unified_bytes)
                } else {
                    Val::na("no unified-memory GPU")
                },
                coverage,
            },
            alerts,
        )
    }
}

fn measured<T>(value: Option<T>) -> Val<T> {
    value.map_or_else(|| Val::na("not supported"), Val::Ok)
}

fn decode_reasons(mut reasons: u64) -> Vec<String> {
    let mut names = Vec::new();
    for &(bit, name) in THROTTLE_NAMES {
        if reasons & bit != 0 {
            names.push(name.into());
            reasons &= !bit;
        }
    }
    while reasons != 0 {
        let bit = 1_u64 << reasons.trailing_zeros();
        names.push(format!("0x{bit:x}"));
        reasons &= !bit;
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::source::{GpuDeviceRaw, GpuProcRaw, THROTTLE_GPU_IDLE, THROTTLE_SW_POWER_CAP};

    fn device(index: u32) -> GpuDeviceRaw {
        GpuDeviceRaw {
            index,
            name: "GB10".into(),
            uuid: None,
            memory_total_bytes: None,
            memory_used_bytes: None,
            memory_error: None,
            util_gpu_pct: Some(96),
            sm_clock_mhz: Some(2476),
            sm_clock_max_mhz: Some(3003),
            temp_c: Some(70),
            power_mw: Some(43729),
            energy_mj: Some(12500),
            throttle_reasons: Some(0),
            pstate: Some(0),
            processes: Ok(Vec::new()),
        }
    }

    fn raw(devices: Vec<GpuDeviceRaw>) -> GpuRaw {
        GpuRaw {
            driver_version: None,
            cuda_version: None,
            devices: Ok(devices),
        }
    }

    fn proc(pid: u32, used_bytes: Option<u64>, graphics: bool) -> GpuProcRaw {
        GpuProcRaw {
            pid,
            used_bytes,
            graphics,
        }
    }

    #[test]
    fn allocations_deduplicate_and_unknown_sizes_do_not_understate_a_pid() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let mut first = device(0);
        first.processes = Ok(vec![
            proc(1, Some(100), false),
            proc(1, Some(120), true),
            proc(2, None, false),
        ]);
        let mut second = device(1);
        second.processes = Ok(vec![proc(1, Some(30), false), proc(2, Some(40), false)]);
        let mut collector = GpuCollector::new();
        let (panel, allocation, alerts) =
            collector.sample(&raw(vec![first.clone(), second.clone()]), &ctx);
        assert_eq!(
            allocation.per_pid,
            BTreeMap::from([(1, Some(150)), (2, None)])
        );
        assert_eq!(allocation.unified_bytes, Val::Ok(190));
        assert_eq!(
            allocation.coverage,
            GpuCoverage {
                visible_procs: 1,
                total_procs: 2,
                complete: false,
                note: Some("1 processes report no size".into())
            }
        );
        let devices = panel.devices.ok().expect("panel available");
        assert_eq!(devices[0].alloc_bytes, Val::Ok(120));
        assert_eq!(devices[0].vram_total_bytes, Val::na("unified memory"));
        assert_eq!(devices[0].power_w, Val::Ok(43.729));
        assert_eq!(devices[0].energy_j, Val::Ok(12.5));
        assert!(alerts.is_empty());
        second.processes = Err("permission denied".into());
        let (panel, allocation, _) = collector.sample(&raw(vec![first, second]), &ctx);
        assert_eq!(allocation.unified_bytes, Val::Ok(120));
        assert!(!allocation.coverage.complete);
        assert_eq!(
            allocation.coverage.note.as_deref(),
            Some("process query failed on GPU1: permission denied")
        );
        assert_eq!(
            panel.devices.ok().expect("panel available")[1].alloc_bytes,
            Val::na("permission denied")
        );
    }

    #[test]
    fn unknown_sizes_are_order_independent_and_discrete_memory_is_separate() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let mut first = device(0);
        first.memory_total_bytes = Some(1000);
        first.memory_used_bytes = Some(400);
        first.processes = Ok(vec![proc(1, Some(100), false)]);
        let mut second = first.clone();
        second.index = 1;
        second.processes = Ok(vec![proc(1, Some(30), false), proc(1, None, true)]);
        for devices in [vec![first.clone(), second.clone()], vec![second, first]] {
            let (panel, allocation, _) = GpuCollector::new().sample(&raw(devices), &ctx);
            assert_eq!(allocation.per_pid[&1], None);
            assert_eq!(allocation.coverage.visible_procs, 0);
            assert_eq!(allocation.unified_bytes, Val::na("no unified-memory GPU"));
            assert_eq!(
                panel.devices.ok().expect("panel available")[0].vram_used_bytes,
                Val::Ok(400)
            );
        }
    }

    #[test]
    fn idle_power_cap_does_not_alert_but_loaded_slowdown_does() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: Some(1.0),
            cfg: &cfg,
        };
        let mut gpu = device(0);
        gpu.util_gpu_pct = Some(0);
        gpu.throttle_reasons = Some(THROTTLE_SW_POWER_CAP | THROTTLE_GPU_IDLE);
        let mut collector = GpuCollector::new();
        assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
        gpu.util_gpu_pct = Some(96);
        let alerts = collector.sample(&raw(vec![gpu.clone()]), &ctx).2;
        assert_eq!(
            alerts,
            [Alert {
                level: Level::Warn,
                source: "gpu0".into(),
                message: "GPU0 slowed: sw_power_cap at 96% util".into()
            }]
        );
        gpu.throttle_reasons = Some(THROTTLE_SW_POWER_CAP | THROTTLE_HW_THERMAL);
        let alerts = collector.sample(&raw(vec![gpu]), &ctx).2;
        assert_eq!(alerts[0].level, Level::Crit);
        assert_eq!(
            alerts[0].message,
            "GPU0 slowed: sw_power_cap, hw_thermal at 96% util"
        );
        assert_eq!(
            decode_reasons(THROTTLE_GPU_IDLE | (1_u64 << 63)),
            ["gpu_idle", "0x8000000000000000"]
        );
    }

    #[test]
    fn qualifying_warmup_observation_starts_low_clock_run() {
        let cfg = Config::default();
        let mut ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let mut gpu = device(0);
        gpu.sm_clock_mhz = Some(600);
        let mut collector = GpuCollector::new();
        assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
        ctx.dt_secs = Some(cfg.stuck_secs as f64);
        assert_eq!(collector.sample(&raw(vec![gpu]), &ctx).2.len(), 1);
    }

    #[test]
    fn first_low_clock_observation_does_not_credit_preceding_interval() {
        let cfg = Config {
            stuck_secs: 30,
            ..Config::default()
        };
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: Some(60.0),
            cfg: &cfg,
        };
        for idle in [false, true] {
            let mut collector = GpuCollector::new();
            let mut gpu = device(0);
            if idle {
                gpu.sm_clock_mhz = Some(600);
                gpu.util_gpu_pct = Some(0);
            }
            assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
            gpu.sm_clock_mhz = Some(600);
            gpu.util_gpu_pct = Some(96);
            assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
            let alerts = collector.sample(&raw(vec![gpu]), &ctx).2;
            assert_eq!(alerts.len(), 1);
            assert!(alerts[0].message.contains("for 60s"));
        }
    }

    #[test]
    fn stuck_clock_requires_consecutive_seconds_and_known_reasons() {
        let cfg = Config {
            stuck_secs: 3,
            ..Config::default()
        };
        let mut ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: Some(1.0),
            cfg: &cfg,
        };
        let mut gpu = device(0);
        gpu.sm_clock_mhz = Some(600);
        let mut collector = GpuCollector::new();
        for _ in 0..2 {
            assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
        }
        gpu.util_gpu_pct = Some(0);
        assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
        gpu.util_gpu_pct = Some(96);
        for _ in 0..3 {
            assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
        }
        let alerts = collector.sample(&raw(vec![gpu.clone()]), &ctx).2;
        assert_eq!(
            alerts,
            [Alert {
                level: Level::Warn,
                source: "gpu0".into(),
                message:
                    "GPU0 clock low under load: 600/3003 MHz at 96% util for 3s, no reason reported"
                        .into()
            }]
        );
        ctx.dt_secs = None;
        assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
        ctx.dt_secs = Some(2.5);
        assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
        gpu.throttle_reasons = None;
        assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
        gpu.throttle_reasons = Some(0);
        assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
        ctx.dt_secs = Some(0.5);
        assert!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.is_empty());
        ctx.dt_secs = Some(2.5);
        assert_eq!(collector.sample(&raw(vec![gpu.clone()]), &ctx).2.len(), 1);
        assert!(collector.sample(&raw(Vec::new()), &ctx).2.is_empty());
        assert!(collector.sample(&raw(vec![gpu]), &ctx).2.is_empty());
    }

    #[test]
    fn memory_query_failure_does_not_classify_discrete_gpu_as_unified() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let mut gpu = device(0);
        gpu.name = "NVIDIA RTX 4090".into();
        gpu.memory_error = Some("permission denied".into());
        gpu.processes = Ok(vec![proc(1, Some(100), false)]);
        let (panel, allocation, _) = GpuCollector::new().sample(&raw(vec![gpu]), &ctx);
        let gpu = &panel.devices.ok().unwrap()[0];
        assert!(!gpu.unified);
        assert_eq!(gpu.vram_total_bytes, Val::na("permission denied"));
        assert_eq!(gpu.vram_used_bytes, Val::na("permission denied"));
        assert_eq!(gpu.alloc_bytes, Val::Ok(100));
        assert_eq!(allocation.unified_bytes, Val::na("no unified-memory GPU"));
    }

    #[test]
    fn nvml_failure_is_not_zero_and_empty_processes_are_zero() {
        let cfg = Config::default();
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let mut collector = GpuCollector::new();
        let mut sample = raw(Vec::new());
        sample.devices = Err("NVML unavailable: absent".into());
        let (panel, allocation, alerts) = collector.sample(&sample, &ctx);
        assert!(panel.devices.ok().is_none());
        assert_eq!(
            allocation.unified_bytes,
            Val::na("NVML unavailable: absent")
        );
        assert!(!allocation.coverage.complete);
        assert!(alerts.is_empty());
        let (panel, allocation, _) = collector.sample(&raw(vec![device(0)]), &ctx);
        assert_eq!(allocation.unified_bytes, Val::Ok(0));
        assert!(allocation.coverage.complete);
        assert_eq!(
            panel.devices.ok().expect("panel available")[0].alloc_bytes,
            Val::Ok(0)
        );
    }
}
