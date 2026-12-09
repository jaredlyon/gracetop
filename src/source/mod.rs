//! Everything gracetop reads goes through `Host` (files, sockets, syscalls) or `GpuSource` (NVML),
//! so the same collectors run against the live system, a recorded fixture, or a recording wrapper.
//! Binding contract between modules: change only through the design doc.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::Smart;

pub mod fixture;
pub mod nvml;
pub mod real;
pub mod record;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsStat {
    pub total_bytes: u64,
    pub avail_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
}

/// Read-only view of the host. Paths are absolute ("/proc/meminfo").
pub trait Host {
    /// Whole file as UTF-8 (lossy). NotFound / PermissionDenied pass through.
    fn read(&self, path: &str) -> io::Result<String>;
    /// Entry names of a directory, sorted ascending.
    fn list(&self, dir: &str) -> io::Result<Vec<String>>;
    /// Target of a symlink, e.g. `/proc/123/fd/4` -> `socket:[5555]`.
    fn read_link(&self, path: &str) -> io::Result<String>;
    fn statvfs(&self, mount: &str) -> io::Result<FsStat>;
    /// HTTP/1.1 GET http://{ip}:{port}{path}; ip is loopback or an address this host listens on. Body for 2xx, Err otherwise.
    fn http_get(&self, ip: IpAddr, port: u16, path: &str, timeout: Duration) -> io::Result<String>;
    /// HTTP GET over /var/run/docker.sock (e.g. "/containers/json"). Err when not accessible.
    fn docker_get(&self, path: &str) -> io::Result<String>;
    /// NVMe SMART / health log for a controller ("nvme0"). Needs root.
    fn nvme_smart(&self, ctrl: &str) -> io::Result<Smart>;
    fn euid(&self) -> u32;
    fn page_size(&self) -> u64;
    /// sysconf(_SC_CLK_TCK)
    fn clock_ticks(&self) -> u64;
    /// First persistence error of a recording wrapper (taken once); always None for live/fixture hosts.
    fn take_error(&self) -> Option<io::Error> {
        None
    }
}

/// Hex address column of /proc/net/tcp{,6} ("0100007F" or 32 hex digits) to an IP.
pub(crate) fn proc_net_ip(encoded: &str) -> Option<IpAddr> {
    if !encoded.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(match encoded.len() {
        8 => IpAddr::V4(Ipv4Addr::from(
            u32::from_str_radix(encoded, 16).ok()?.to_le_bytes(),
        )),
        32 => {
            let mut bytes = [0; 16];
            for (word, chunk) in encoded.as_bytes().as_chunks::<8>().0.iter().enumerate() {
                bytes[word * 4..word * 4 + 4].copy_from_slice(
                    &u32::from_str_radix(std::str::from_utf8(chunk).ok()?, 16)
                        .ok()?
                        .to_le_bytes(),
                );
            }
            IpAddr::V6(Ipv6Addr::from(bytes))
        }
        _ => return None,
    })
}

pub(crate) const FAILED_SENSOR_RETRY_MS: u64 = 60_000;

/// Shares sensor reads per tick and backs off failed paths across ticks.
pub(crate) struct TickHost<'a> {
    inner: &'a dyn Host,
    inputs: RefCell<HashMap<String, io::Result<String>>>,
    read_backoff: RefCell<&'a mut HashMap<String, (u64, io::ErrorKind)>>,
    mono_ms: u64,
}

impl<'a> TickHost<'a> {
    pub(crate) fn new(
        inner: &'a dyn Host,
        read_backoff: &'a mut HashMap<String, (u64, io::ErrorKind)>,
        mono_ms: u64,
    ) -> Self {
        Self {
            inner,
            inputs: RefCell::new(HashMap::new()),
            read_backoff: RefCell::new(read_backoff),
            mono_ms,
        }
    }
}

impl Host for TickHost<'_> {
    fn read(&self, path: &str) -> io::Result<String> {
        let sensor_path = ((path.starts_with("/sys/class/hwmon/")
            || (path.starts_with("/sys/class/nvme/") && path.contains("/hwmon")))
            && path.ends_with("_input"))
            || path
                .strip_prefix("/sys/class/thermal/thermal_zone")
                .and_then(|zone| zone.strip_suffix("/temp"))
                .is_some_and(|zone| !zone.contains('/'));
        if !sensor_path {
            return self.inner.read(path);
        }
        let mut inputs = self.inputs.borrow_mut();
        if !inputs.contains_key(path) {
            let mut backoff = self.read_backoff.borrow_mut();
            if let Some(&(retry_at, kind)) = backoff.get(path)
                && retry_at > self.mono_ms
            {
                return Err(kind.into());
            }
            let result = self.inner.read(path);
            match &result {
                Ok(_) => {
                    backoff.remove(path);
                }
                Err(error) => {
                    backoff.insert(
                        path.to_owned(),
                        (
                            self.mono_ms.saturating_add(FAILED_SENSOR_RETRY_MS),
                            error.kind(),
                        ),
                    );
                }
            }
            inputs.insert(path.to_owned(), result);
        }
        match &inputs[path] {
            Ok(value) => Ok(value.clone()),
            Err(error) => Err(match error.raw_os_error() {
                Some(code) => io::Error::from_raw_os_error(code),
                None => io::Error::new(error.kind(), error.to_string()),
            }),
        }
    }
    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        self.inner.list(dir)
    }
    fn read_link(&self, path: &str) -> io::Result<String> {
        self.inner.read_link(path)
    }
    fn statvfs(&self, mount: &str) -> io::Result<FsStat> {
        self.inner.statvfs(mount)
    }
    fn http_get(&self, ip: IpAddr, port: u16, path: &str, timeout: Duration) -> io::Result<String> {
        self.inner.http_get(ip, port, path, timeout)
    }
    fn docker_get(&self, path: &str) -> io::Result<String> {
        self.inner.docker_get(path)
    }
    fn nvme_smart(&self, ctrl: &str) -> io::Result<Smart> {
        self.inner.nvme_smart(ctrl)
    }
    fn euid(&self) -> u32 {
        self.inner.euid()
    }
    fn page_size(&self) -> u64 {
        self.inner.page_size()
    }
    fn clock_ticks(&self) -> u64 {
        self.inner.clock_ticks()
    }
    fn take_error(&self) -> Option<io::Error> {
        self.inner.take_error()
    }
}

/// NVML clock-event reason bits (nvmlClocksEventReason*).
pub const THROTTLE_GPU_IDLE: u64 = 0x1;
pub const THROTTLE_APP_CLOCKS: u64 = 0x2;
pub const THROTTLE_SW_POWER_CAP: u64 = 0x4;
pub const THROTTLE_HW_SLOWDOWN: u64 = 0x8;
pub const THROTTLE_SYNC_BOOST: u64 = 0x10;
pub const THROTTLE_SW_THERMAL: u64 = 0x20;
pub const THROTTLE_HW_THERMAL: u64 = 0x40;
pub const THROTTLE_HW_POWER_BRAKE: u64 = 0x80;
pub const THROTTLE_DISPLAY_CLOCKS: u64 = 0x100;

/// Bit -> name used in `GpuDevice::throttle_reasons`.
pub const THROTTLE_NAMES: &[(u64, &str)] = &[
    (THROTTLE_GPU_IDLE, "gpu_idle"),
    (THROTTLE_APP_CLOCKS, "app_clocks"),
    (THROTTLE_SW_POWER_CAP, "sw_power_cap"),
    (THROTTLE_HW_SLOWDOWN, "hw_slowdown"),
    (THROTTLE_SYNC_BOOST, "sync_boost"),
    (THROTTLE_SW_THERMAL, "sw_thermal"),
    (THROTTLE_HW_THERMAL, "hw_thermal"),
    (THROTTLE_HW_POWER_BRAKE, "hw_power_brake"),
    (THROTTLE_DISPLAY_CLOCKS, "display_clocks"),
];

/// Reasons that mean "work is being slowed" (alert-worthy under load).
pub const THROTTLE_SLOWDOWN_MASK: u64 = THROTTLE_SW_POWER_CAP
    | THROTTLE_HW_SLOWDOWN
    | THROTTLE_SW_THERMAL
    | THROTTLE_HW_THERMAL
    | THROTTLE_HW_POWER_BRAKE;

/// One NVML sample. Serialized as `nvml.json` in fixtures.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuRaw {
    pub driver_version: Option<String>,
    /// e.g. "13.0"
    pub cuda_version: Option<String>,
    /// Err(reason) when NVML cannot be loaded/initialised or devices cannot be enumerated.
    pub devices: Result<Vec<GpuDeviceRaw>, String>,
}

/// `None` = the call failed or is not supported on this device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuDeviceRaw {
    pub index: u32,
    pub name: String,
    pub uuid: Option<String>,
    /// None on GB10 (NotSupported): unified memory.
    pub memory_total_bytes: Option<u64>,
    pub memory_used_bytes: Option<u64>,
    /// `memory_info()` failed with something other than NotSupported (so the GPU is NOT assumed unified).
    #[serde(default)]
    pub memory_error: Option<String>,
    pub util_gpu_pct: Option<u32>,
    pub sm_clock_mhz: Option<u32>,
    pub sm_clock_max_mhz: Option<u32>,
    pub temp_c: Option<u32>,
    pub power_mw: Option<u32>,
    pub energy_mj: Option<u64>,
    /// Active clock-event reason bits.
    pub throttle_reasons: Option<u64>,
    /// P-state number (0 = P0).
    pub pstate: Option<u32>,
    /// Compute + graphics processes; Err(reason) when the query failed.
    pub processes: Result<Vec<GpuProcRaw>, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuProcRaw {
    pub pid: u32,
    /// None when NVML reports the size as unavailable.
    pub used_bytes: Option<u64>,
    pub graphics: bool,
}

pub trait GpuSource {
    fn sample(&mut self) -> GpuRaw;
    /// First persistence error of a recording wrapper (taken once); always None otherwise.
    fn take_error(&mut self) -> Option<std::io::Error> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::proc_net_ip;

    #[test]
    fn proc_net_addresses_decode_little_endian_words() {
        assert_eq!(
            proc_net_ip("0364A8C0"),
            Some("192.168.100.3".parse().unwrap())
        );
        assert_eq!(
            proc_net_ip("00000000000000000000000001000000"),
            Some("::1".parse().unwrap())
        );
        for invalid in [
            "",
            "0000000",
            "GG000000",
            "é000000",
            "0000000000000000000000000000000Z",
        ] {
            assert_eq!(proc_net_ip(invalid), None);
        }
    }
}
