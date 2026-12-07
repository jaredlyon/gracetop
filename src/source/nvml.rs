use std::path::Path;

use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::{Clock, PerformanceState, TemperatureSensor};
use nvml_wrapper::enums::device::UsedGpuMemory;

use super::{GpuDeviceRaw, GpuProcRaw, GpuRaw, GpuSource};

pub struct NvmlGpu {
    nvml: Option<Nvml>,
    init_error: String,
}

impl NvmlGpu {
    pub fn new() -> NvmlGpu {
        match Nvml::init() {
            Ok(nvml) => Self {
                nvml: Some(nvml),
                init_error: String::new(),
            },
            Err(error) => Self {
                nvml: None,
                init_error: format!("NVML unavailable: {error}"),
            },
        }
    }
}

impl Default for NvmlGpu {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuSource for NvmlGpu {
    fn sample(&mut self) -> GpuRaw {
        let Some(nvml) = &self.nvml else {
            return unavailable(&self.init_error);
        };
        let devices = nvml
            .device_count()
            .map_err(|e| e.to_string())
            .and_then(|count| {
                (0..count)
                    .map(|index| {
                        let device = nvml.device_by_index(index).map_err(|e| e.to_string())?;
                        let (memory_total_bytes, memory_used_bytes, memory_error) = memory_fields(
                            device
                                .memory_info()
                                .map(|memory| (memory.total, memory.used)),
                        );
                        let processes = merge_processes(
                            device
                                .running_compute_processes()
                                .map_err(|e| e.to_string())
                                .map(|compute| {
                                    compute.into_iter().map(|p| GpuProcRaw {
                                        pid: p.pid,
                                        used_bytes: used_bytes(p.used_gpu_memory),
                                        graphics: false,
                                    })
                                }),
                            device
                                .running_graphics_processes()
                                .map_err(|e| e.to_string())
                                .map(|graphics| {
                                    graphics.into_iter().map(|p| GpuProcRaw {
                                        pid: p.pid,
                                        used_bytes: used_bytes(p.used_gpu_memory),
                                        graphics: true,
                                    })
                                }),
                        );
                        Ok(GpuDeviceRaw {
                            index,
                            name: device.name().unwrap_or_else(|_| "NVIDIA GPU".into()),
                            uuid: device.uuid().ok(),
                            memory_total_bytes,
                            memory_used_bytes,
                            memory_error,
                            util_gpu_pct: device.utilization_rates().ok().map(|u| u.gpu),
                            sm_clock_mhz: device.clock_info(Clock::SM).ok(),
                            sm_clock_max_mhz: device.max_clock_info(Clock::SM).ok(),
                            temp_c: device.temperature(TemperatureSensor::Gpu).ok(),
                            power_mw: device.power_usage().ok(),
                            energy_mj: device.total_energy_consumption().ok(),
                            throttle_reasons: device
                                .current_throttle_reasons()
                                .ok()
                                .map(|r| r.bits()),
                            pstate: device.performance_state().ok().and_then(pstate),
                            processes,
                        })
                    })
                    .collect()
            });
        GpuRaw {
            driver_version: nvml.sys_driver_version().ok(),
            cuda_version: nvml
                .sys_cuda_driver_version()
                .ok()
                .map(|v| format!("{}.{}", v / 1000, (v % 1000) / 10)),
            devices,
        }
    }
}

fn memory_fields(
    memory: Result<(u64, u64), nvml_wrapper::error::NvmlError>,
) -> (Option<u64>, Option<u64>, Option<String>) {
    match memory {
        Ok((total, used)) => (Some(total), Some(used), None),
        Err(nvml_wrapper::error::NvmlError::NotSupported) => (None, None, None),
        Err(error) => (None, None, Some(error.to_string())),
    }
}

fn merge_processes(
    compute: Result<impl IntoIterator<Item = GpuProcRaw>, String>,
    graphics: Result<impl IntoIterator<Item = GpuProcRaw>, String>,
) -> Result<Vec<GpuProcRaw>, String> {
    Ok(compute?.into_iter().chain(graphics?).collect())
}

fn used_bytes(memory: UsedGpuMemory) -> Option<u64> {
    match memory {
        UsedGpuMemory::Used(bytes) => Some(bytes),
        UsedGpuMemory::Unavailable => None,
    }
}

fn pstate(state: PerformanceState) -> Option<u32> {
    use PerformanceState::*;
    Some(match state {
        Zero => 0,
        One => 1,
        Two => 2,
        Three => 3,
        Four => 4,
        Five => 5,
        Six => 6,
        Seven => 7,
        Eight => 8,
        Nine => 9,
        Ten => 10,
        Eleven => 11,
        Twelve => 12,
        Thirteen => 13,
        Fourteen => 14,
        Fifteen => 15,
        Unknown => return None,
    })
}

fn unavailable(reason: &str) -> GpuRaw {
    GpuRaw {
        driver_version: None,
        cuda_version: None,
        devices: Err(reason.into()),
    }
}

pub struct FixtureGpu {
    raw: GpuRaw,
}

impl FixtureGpu {
    pub fn open(step_dir: &Path) -> FixtureGpu {
        let raw = super::fixture::read_json(&step_dir.join("nvml.json"))
            .ok()
            .unwrap_or_else(|| unavailable("fixture has no nvml.json"));
        Self { raw }
    }
}

impl GpuSource for FixtureGpu {
    fn sample(&mut self) -> GpuRaw {
        self.raw.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symlinked_nvml_fixture_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.json");
        std::fs::write(
            &outside,
            serde_json::to_vec(&GpuRaw {
                driver_version: None,
                cuda_version: None,
                devices: Ok(Vec::new()),
            })
            .unwrap(),
        )
        .unwrap();
        let step = dir.path().join("t0");
        std::fs::create_dir(&step).unwrap();
        std::os::unix::fs::symlink(&outside, step.join("nvml.json")).unwrap();
        assert_eq!(
            FixtureGpu::open(&step).sample().devices,
            Err("fixture has no nvml.json".into())
        );
    }

    #[test]
    fn successful_process_queries_keep_both_compute_and_graphics() {
        let compute = GpuProcRaw {
            pid: 1,
            used_bytes: Some(100),
            graphics: false,
        };
        let graphics = GpuProcRaw {
            pid: 2,
            used_bytes: Some(200),
            graphics: true,
        };
        assert_eq!(
            merge_processes(Ok(vec![compute.clone()]), Ok(vec![graphics.clone()])),
            Ok(vec![compute, graphics])
        );
        assert_eq!(
            merge_processes(
                Err::<Vec<GpuProcRaw>, _>("compute failed".into()),
                Ok(Vec::new())
            ),
            Err("compute failed".into())
        );
    }

    #[test]
    fn graphics_query_failure_never_becomes_complete_zero_allocation() {
        let processes = merge_processes(
            Ok(Vec::new()),
            Err::<Vec<GpuProcRaw>, _>("permission denied".into()),
        );
        let mut gpu: GpuDeviceRaw = serde_json::from_value(serde_json::json!({
            "index": 0,
            "name": "GB10",
            "processes": {"Ok": []}
        }))
        .unwrap();
        gpu.processes = processes;
        let cfg = crate::config::Config::default();
        let ctx = crate::collect::Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        let (panel, allocation, _) = crate::collect::gpu::GpuCollector::new().sample(
            &GpuRaw {
                driver_version: None,
                cuda_version: None,
                devices: Ok(vec![gpu]),
            },
            &ctx,
        );
        assert!(!allocation.coverage.complete);
        assert_eq!(
            panel.devices.ok().unwrap()[0].alloc_bytes,
            crate::model::Val::na("permission denied")
        );
    }

    #[test]
    fn memory_errors_distinguish_not_supported_from_query_failure() {
        use nvml_wrapper::error::NvmlError;
        assert_eq!(
            memory_fields(Err(NvmlError::NotSupported)),
            (None, None, None)
        );
        let (total, used, error) = memory_fields(Err(NvmlError::NoPermission));
        assert_eq!((total, used), (None, None));
        assert!(error.is_some());
        assert_eq!(
            memory_fields(Ok((1000, 250))),
            (Some(1000), Some(250), None)
        );
    }

    #[test]
    fn failed_initialization_remains_unavailable() {
        let mut gpu = NvmlGpu {
            nvml: None,
            init_error: "NVML unavailable: test".into(),
        };
        assert_eq!(gpu.sample().devices, Err("NVML unavailable: test".into()));
        assert_eq!(gpu.sample().devices, Err("NVML unavailable: test".into()));
    }
    #[test]
    fn missing_or_bad_fixture_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            FixtureGpu::open(dir.path()).sample().devices,
            Err("fixture has no nvml.json".into())
        );
        std::fs::write(dir.path().join("nvml.json"), "bad").unwrap();
        assert_eq!(
            FixtureGpu::open(dir.path()).sample().devices,
            Err("fixture has no nvml.json".into())
        );
    }
}
