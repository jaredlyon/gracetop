//! Snapshot model shared by collectors, the TUI and `--json`.
//! Binding contract between modules: change only through the design doc.

use std::collections::{BTreeMap, VecDeque};

use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

pub const SCHEMA_VERSION: u32 = 1;

/// A measured value, or the reason it could not be measured. Never 0 by accident.
#[derive(Debug, Clone, PartialEq)]
pub enum Val<T> {
    Ok(T),
    Unavailable(String),
}

impl<T> Val<T> {
    pub fn na(reason: impl Into<String>) -> Self {
        Val::Unavailable(reason.into())
    }
    pub fn ok(&self) -> Option<&T> {
        match self {
            Val::Ok(v) => Some(v),
            Val::Unavailable(_) => None,
        }
    }
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Val<U> {
        match self {
            Val::Ok(v) => Val::Ok(f(v)),
            Val::Unavailable(r) => Val::Unavailable(r),
        }
    }
}

impl<T: Copy> Val<T> {
    pub fn get(&self) -> Option<T> {
        self.ok().copied()
    }
}

impl<T, E: std::fmt::Display> From<Result<T, E>> for Val<T> {
    fn from(r: Result<T, E>) -> Self {
        match r {
            Ok(v) => Val::Ok(v),
            Err(e) => Val::Unavailable(e.to_string()),
        }
    }
}

/// `Ok(v)` serializes as `v`; `Unavailable(r)` as `{"unavailable": r}`.
impl<T: Serialize> Serialize for Val<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Val::Ok(v) => v.serialize(s),
            Val::Unavailable(r) => {
                let mut m = s.serialize_map(Some(1))?;
                m.serialize_entry("unavailable", r)?;
                m.end()
            }
        }
    }
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    #[default]
    Ok,
    Warn,
    Crit,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Alert {
    pub level: Level,
    /// "memory", "gpu0", "thermal", "process", "disk", ...
    pub source: String,
    pub message: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct Snapshot {
    pub schema_version: u32,
    pub taken_unix_ms: u64,
    pub interval_ms: u64,
    pub header: Header,
    pub memory: Memory,
    pub gpu: GpuPanel,
    pub cpu: Cpu,
    pub net: Net,
    pub thermal: Thermal,
    pub disk: Disk,
    /// All processes, sorted by `footprint_bytes` descending.
    pub processes: Vec<Process>,
    pub engines: Vec<Engine>,
    /// Sorted by level descending (crit first).
    pub alerts: Vec<Alert>,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Gb10,
    OtherNvidia,
    NoNvidia,
}

#[derive(Serialize, Clone, Debug)]
pub struct Header {
    pub hostname: String,
    /// DMI product_name with `_` replaced by spaces, e.g. "NVIDIA DGX Spark".
    pub model: Val<String>,
    pub platform: Platform,
    pub driver_version: Val<String>,
    /// e.g. "13.0"
    pub cuda_version: Val<String>,
    pub kernel: String,
    pub uptime_secs: u64,
    pub self_cpu_pct: Val<f64>,
    pub self_rss_bytes: Val<u64>,
    pub is_root: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct Memory {
    pub total_bytes: u64,
    pub ledger: Ledger,
    /// MemAvailable. Headroom estimate; overlaps free + cache, never a ledger segment.
    pub available_bytes: Val<u64>,
    /// Free memory in /proc/buddyinfo blocks of order >= LARGE_BLOCK_ORDER, all zones.
    pub large_free_bytes: Val<u64>,
    /// Size of one "large block" in bytes (page_size << LARGE_BLOCK_ORDER).
    pub large_block_bytes: u64,
    /// Lowest MemAvailable seen this session.
    pub lowest_available: Val<LowWater>,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub pressure: MemPressure,
    pub level: Level,
}

/// Buddy order counted as a "large block": 4 MiB with 4 KiB pages.
pub const LARGE_BLOCK_ORDER: u32 = 10;

/// Physical-pool ledger. All segments sum to MemTotal by construction
/// (`unaccounted_bytes` is the signed remainder and is never clamped).
#[derive(Serialize, Clone, Debug)]
pub struct Ledger {
    /// Σ NVML per-process allocations on unified-memory GPUs.
    /// Unavailable when NVML is missing or every GPU has its own VRAM.
    pub gpu_bytes: Val<u64>,
    pub gpu_coverage: GpuCoverage,
    /// AnonPages
    pub apps_bytes: u64,
    /// Shmem
    pub shm_bytes: u64,
    /// SUnreclaim + KernelStack + ShadowCallStack + PageTables + SecPageTables + Percpu
    pub kernel_bytes: u64,
    /// Buffers + Cached - Shmem + SReclaimable
    pub cache_bytes: u64,
    /// MemFree
    pub free_bytes: u64,
    /// MemTotal - all of the above (gpu counted only when Ok). Negative = overlap.
    pub unaccounted_bytes: i64,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct GpuCoverage {
    /// NVML process entries whose size is known.
    pub visible_procs: u32,
    /// NVML process entries in total.
    pub total_procs: u32,
    /// Process query succeeded on every device and every size is known.
    pub complete: bool,
    pub note: Option<String>,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
pub struct LowWater {
    pub bytes: u64,
    pub at_unix_ms: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct MemPressure {
    /// Percent (0-100) as the kernel reports it.
    pub some_avg10: Val<f64>,
    pub full_avg10: Val<f64>,
    pub swap_in_bytes_per_s: Val<f64>,
    pub swap_out_bytes_per_s: Val<f64>,
    pub major_faults_per_s: Val<f64>,
    /// Increase of /proc/vmstat oom_kill since gracetop started.
    pub oom_kills_since_start: Val<u64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct GpuPanel {
    /// Unavailable(reason) when NVML cannot be loaded or initialised.
    pub devices: Val<Vec<GpuDevice>>,
}

#[derive(Serialize, Clone, Debug)]
pub struct GpuDevice {
    pub index: u32,
    pub name: String,
    /// True when NVML reports no dedicated memory total (GB10): allocations live in system RAM.
    pub unified: bool,
    pub vram_total_bytes: Val<u64>,
    pub vram_used_bytes: Val<u64>,
    pub util_pct: Val<u32>,
    pub sm_clock_mhz: Val<u32>,
    pub sm_clock_max_mhz: Val<u32>,
    pub pstate: Val<u32>,
    pub temp_c: Val<u32>,
    pub power_w: Val<f64>,
    /// Energy since driver load, joules.
    pub energy_j: Val<f64>,
    /// Active clock-event reasons, decoded (see THROTTLE_* in source), e.g. ["sw_power_cap"].
    pub throttle_reasons: Val<Vec<String>>,
    /// Σ this device's process allocations (known sizes only).
    pub alloc_bytes: Val<u64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Cpu {
    pub total_pct: Val<f64>,
    /// Sorted by id.
    pub cores: Vec<Core>,
    /// One per core kind, performance kinds first.
    pub clusters: Vec<CoreCluster>,
    pub load_avg: [f64; 3],
    /// Cores at >= 95% busy.
    pub pinned_cores: u32,
}

#[derive(Serialize, Clone, Debug)]
pub struct Core {
    pub id: u32,
    /// "X925", "A725", or "part 0xNNN" / "unknown".
    pub kind: String,
    pub busy_pct: Val<f64>,
    pub freq_mhz: Val<u32>,
}

#[derive(Serialize, Clone, Debug)]
pub struct CoreCluster {
    pub kind: String,
    pub perf: bool,
    pub core_ids: Vec<u32>,
    pub busy_pct: Val<f64>,
    /// Mean over `freq_cores` cores that reported a measured (or, without
    /// cpuinfo_avg_freq, requested) frequency; idle cores answering EAGAIN are left out.
    pub avg_freq_mhz: Val<u32>,
    pub freq_cores: u32,
    pub max_freq_mhz: Val<u32>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Net {
    /// ConnectX (mlx5) ports, sorted by iface name.
    pub links: Vec<NetLink>,
    /// Everything else except lo, docker*/veth*/br-*/lxdbr*, sorted: up first, then by name.
    pub other: Vec<NetIface>,
    pub peer: Option<Peer>,
}

#[derive(Serialize, Clone, Debug)]
pub struct NetLink {
    pub iface: String,
    pub rdma_dev: Option<String>,
    pub up: bool,
    pub speed_mbps: Val<u32>,
    pub rx_bytes_per_s: Val<f64>,
    pub tx_bytes_per_s: Val<f64>,
    pub rdma_rx_bytes_per_s: Val<f64>,
    pub rdma_tx_bytes_per_s: Val<f64>,
    /// rx_errors + tx_errors (+ rdma symbol/link errors when readable), cumulative.
    pub errors: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct NetIface {
    pub iface: String,
    /// "ethernet" | "wifi" | "tailscale" | "other"
    pub kind: String,
    pub up: bool,
    pub rx_bytes_per_s: Val<f64>,
    pub tx_bytes_per_s: Val<f64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Peer {
    pub iface: String,
    pub ip: String,
    pub hostname: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Thermal {
    /// Sorted hottest first.
    pub sensors: Vec<Sensor>,
    pub fans_rpm: Vec<u32>,
    /// Real power rails only: acpi_fan's _FPS rating is excluded; the spbm
    /// (spark_hwmon) driver contributes sys_total / soc_pkg / dc_input when installed.
    pub power_rails: Vec<PowerRail>,
    /// Sensors that exist (name readable) but whose temperature read failed,
    /// e.g. "mt7925_phy0". Shown so "hottest" isn't mistaken for full coverage.
    pub unreadable_sensors: Vec<String>,
    /// Lowest "critical" trip point across thermal zones.
    pub critical_c: Val<f64>,
    pub level: Level,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Sensor {
    /// ACPI zone name ("TGPU", "TSOC", ...) or hwmon `<name> <label>` ("nvme composite", "mlx5 asic").
    pub name: String,
    pub temp_c: f64,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct PowerRail {
    pub name: String,
    pub watts: f64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Disk {
    pub devices: Vec<BlockDev>,
    pub filesystems: Vec<Filesystem>,
    pub io_pressure_some_avg10: Val<f64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct BlockDev {
    /// Whole-disk name, e.g. "nvme0n1".
    pub name: String,
    pub read_bytes_per_s: Val<f64>,
    pub write_bytes_per_s: Val<f64>,
    pub temp_c: Val<f64>,
    /// Unavailable("needs root") unless euid 0.
    pub smart: Val<Smart>,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
pub struct Smart {
    pub critical_warning: u8,
    pub percentage_used: u8,
    pub available_spare_pct: u8,
    pub media_errors: u64,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Filesystem {
    pub mount: String,
    pub total_bytes: u64,
    pub avail_bytes: u64,
    /// total − f_bfree like df's Used; root-reserved blocks are not counted as used.
    /// Falls back to total − avail when the source lacks f_bfree (old fixtures).
    pub used_bytes: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Process {
    pub pid: u32,
    /// `/proc/<pid>/stat` field 22; with pid forms the process identity.
    pub start_ticks: u64,
    pub user: String,
    /// comm
    pub name: String,
    /// argv joined by spaces (empty when unreadable).
    pub cmd: String,
    pub cpu_pct: Val<f64>,
    pub rss_bytes: u64,
    pub anon_bytes: u64,
    /// None = not using a GPU; Some(Unavailable) = GPU process of unknown size.
    pub gpu_bytes: Option<Val<u64>>,
    /// rss + known gpu bytes.
    pub footprint_bytes: u64,
    pub peak_rss_bytes: u64,
    pub peak_gpu_bytes: Option<u64>,
    pub container: Option<Container>,
    /// "lmstudio" | "mistralrs" | "lemonade" | "dynamo" | "vllm" | "ollama" |
    /// "llamacpp" | "sglang" | "trtllm" | "comfyui" | "basalt"
    pub engine: Option<String>,
    /// e.g. "loading copy?"
    pub hints: Vec<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Container {
    /// First 12 hex chars of the container id.
    pub id: String,
    pub name: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Engine {
    pub kind: String,
    pub port: u16,
    pub model: Option<String>,
    pub running: Val<u32>,
    pub waiting: Val<u32>,
    /// 0-100 (vLLM's kv_cache_usage_perc is 0-1 and is multiplied by 100).
    pub kv_cache_pct: Val<f64>,
    pub prompt_tokens_per_s: Val<f64>,
    pub gen_tokens_per_s: Val<f64>,
    /// Ollama /api/ps; ComfyUI none.
    pub loaded_models: Vec<LoadedModel>,
    pub pid: Option<u32>,
    pub container: Option<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct LoadedModel {
    pub name: String,
    pub size_bytes: u64,
}

/// Samples kept per series (R20): wide braille graphs show two samples per column.
pub const HISTORY_CAP: usize = 1000;
/// Samples kept per process for its 5-cell CPU mini graph.
pub const PROC_HISTORY_CAP: usize = 10;

/// Session graph history kept by the sampler (not serialized). Newest at back.
/// Keyed series are pruned each tick to identities present in the snapshot.
#[derive(Clone, Debug, Default)]
pub struct History {
    pub cap: usize,
    /// (MemTotal - MemAvailable) / MemTotal, 0-1
    pub mem_used_frac: VecDeque<f64>,
    /// Ledger segment / MemTotal, 0-1. GPU is pushed only while `gpu_bytes` is Ok.
    pub mem_gpu_frac: VecDeque<f64>,
    pub mem_apps_frac: VecDeque<f64>,
    pub mem_cache_frac: VecDeque<f64>,
    pub mem_free_frac: VecDeque<f64>,
    /// 0-1, first GPU
    pub gpu_util: VecDeque<f64>,
    /// 0-1
    pub cpu_busy: VecDeque<f64>,
    /// Core id -> busy 0-1.
    pub core_busy: BTreeMap<u32, VecDeque<f64>>,
    /// bytes/s, sum over up CX7 links (RDMA when Ok, else netdev)
    pub fabric_rx_bytes_per_s: VecDeque<f64>,
    pub fabric_tx_bytes_per_s: VecDeque<f64>,
    /// bytes/s, sum over other interfaces (rx + tx)
    pub net_bytes_per_s: VecDeque<f64>,
    /// bytes/s, read + write over block devices
    pub disk_bytes_per_s: VecDeque<f64>,
    /// (pid, start_ticks) -> cpu_pct / 100 (not clamped; can exceed 1), cap PROC_HISTORY_CAP.
    pub proc_cpu: BTreeMap<(u32, u64), VecDeque<f64>>,
    /// Engine port -> generated tokens/s.
    pub engine_gen_tps: BTreeMap<(u16, String), VecDeque<f64>>,
}

impl History {
    pub fn new(cap: usize) -> Self {
        History {
            cap,
            ..Default::default()
        }
    }
    pub fn push(q: &mut VecDeque<f64>, cap: usize, v: f64) {
        if q.len() == cap {
            q.pop_front();
        }
        q.push_back(v);
    }
}
