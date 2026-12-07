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
                        let memory = device.memory_info().ok();
                        let processes = device
                            .running_compute_processes()
                            .map_err(|e| e.to_string())
                            .map(|compute| {
                                let mut processes = compute
                                    .into_iter()
                                    .map(|p| GpuProcRaw {
                                        pid: p.pid,
                                        used_bytes: used_bytes(p.used_gpu_memory),
                                        graphics: false,
                                    })
                                    .collect::<Vec<_>>();
                                if let Ok(graphics) = device.running_graphics_processes() {
                                    processes.extend(graphics.into_iter().map(|p| GpuProcRaw {
                                        pid: p.pid,
                                        used_bytes: used_bytes(p.used_gpu_memory),
                                        graphics: true,
                                    }));
                                }
                                processes
                            });
                        Ok(GpuDeviceRaw {
                            index,
                            name: device.name().unwrap_or_else(|_| "NVIDIA GPU".into()),
                            uuid: device.uuid().ok(),
                            memory_total_bytes: memory.as_ref().map(|m| m.total),
                            memory_used_bytes: memory.as_ref().map(|m| m.used),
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
        let raw = std::fs::read(step_dir.join("nvml.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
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
