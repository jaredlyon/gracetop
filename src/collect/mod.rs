//! Collectors turn raw host/NVML reads into the snapshot model.
//! Binding contract between modules: change only through the design doc.

use std::collections::BTreeMap;

use crate::config::Config;
use crate::model::{GpuCoverage, Val};

pub mod cpu;
pub mod disk;
pub mod engines;
pub mod gpu;
pub mod memory;
pub mod net;
pub mod platform;
pub mod procs;
pub mod thermal;

/// Per-tick context handed to every collector.
pub struct Ctx<'a> {
    pub now_unix_ms: u64,
    /// Seconds since the previous tick; None on the first tick (rates are then Unavailable("warming up")).
    pub dt_secs: Option<f64>,
    pub cfg: &'a Config,
}

/// GPU allocation facts the memory, process and engine collectors need. Produced by `gpu::GpuCollector`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GpuAlloc {
    /// Every PID NVML reported on any device; value None = size unavailable.
    /// A PID on several devices / in both compute and graphics lists: sizes summed across devices,
    /// max() within one device.
    pub per_pid: BTreeMap<u32, Option<u64>>,
    /// Σ known sizes on unified-memory devices. Unavailable when NVML failed, or when no device is unified.
    pub unified_bytes: Val<u64>,
    pub coverage: GpuCoverage,
}

impl Default for Val<u64> {
    fn default() -> Self {
        Val::Unavailable("no GPU data".into())
    }
}

/// Parse "Key:   123 kB" style files (`/proc/meminfo`, `/proc/<pid>/status`) into key -> first number.
/// Values keep the file's unit (kB stays kB).
pub fn parse_kv_numbers(text: &str) -> BTreeMap<String, u64> {
    text.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            let n = v.split_whitespace().next()?.parse().ok()?;
            Some((k.trim().to_string(), n))
        })
        .collect()
}

/// Parse a PSI file line ("some avg10=0.18 avg60=... total=...") into (avg10) for "some"/"full".
pub fn parse_psi_avg10(text: &str, kind: &str) -> Option<f64> {
    text.lines()
        .find(|l| l.starts_with(kind))?
        .split_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// Rate of a monotonic counter; None when dt is unknown, non-positive, or the counter went backwards.
pub fn rate(prev: Option<u64>, cur: u64, dt_secs: Option<f64>) -> Option<f64> {
    let (p, dt) = (prev?, dt_secs?);
    (dt > 0.0 && cur >= p).then(|| (cur - p) as f64 / dt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_numbers_keep_units_and_skip_garbage() {
        let m = parse_kv_numbers("MemTotal:  127598768 kB\nHugePages_Total:       0\nbad line\n");
        assert_eq!(m["MemTotal"], 127_598_768);
        assert_eq!(m["HugePages_Total"], 0);
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn psi_avg10() {
        let t = "some avg10=0.18 avg60=0.03 avg300=0.00 total=1\nfull avg10=0.05 avg60=0.00 avg300=0.00 total=2\n";
        assert_eq!(parse_psi_avg10(t, "some"), Some(0.18));
        assert_eq!(parse_psi_avg10(t, "full"), Some(0.05));
    }

    #[test]
    fn rate_rejects_resets_and_missing_dt() {
        assert_eq!(rate(Some(10), 30, Some(2.0)), Some(10.0));
        assert_eq!(rate(Some(30), 10, Some(2.0)), None);
        assert_eq!(rate(None, 10, Some(2.0)), None);
        assert_eq!(rate(Some(1), 10, None), None);
    }
}
