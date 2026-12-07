//! Formatting helpers and view state shared by the UI modules.
//! Binding contract between UI modules: change only through the design doc.

use crate::model::Val;

const KIB: f64 = 1024.0;

/// 1536 -> "1.5 KiB", 76_437_299_200 -> "71.2 GiB". Under 1 KiB: "512 B".
pub fn bytes(b: u64) -> String {
    let mut v = b as f64;
    if v < KIB {
        return format!("{b} B");
    }
    for unit in ["KiB", "MiB", "GiB", "TiB"] {
        v /= KIB;
        if v < KIB || unit == "TiB" {
            return if v < 100.0 {
                format!("{v:.1} {unit}")
            } else {
                format!("{v:.0} {unit}")
            };
        }
    }
    unreachable!()
}

/// Signed bytes, e.g. -3.2 GiB for an overlapping residual.
pub fn signed_bytes(b: i64) -> String {
    if b < 0 {
        format!("-{}", bytes(b.unsigned_abs()))
    } else {
        bytes(b as u64)
    }
}

/// Bytes per second, e.g. "12.3 MiB/s".
pub fn rate(bps: f64) -> String {
    format!("{}/s", bytes(bps.max(0.0) as u64))
}

/// "n/a" for Unavailable, else `f(v)`.
pub fn val<T>(v: &Val<T>, f: impl FnOnce(&T) -> String) -> String {
    v.ok().map(f).unwrap_or_else(|| "n/a".into())
}

/// Process list sort order; `s` cycles in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    #[default]
    Footprint,
    Gpu,
    Cpu,
    Rss,
    Pid,
}

impl SortKey {
    pub fn next(self) -> SortKey {
        match self {
            SortKey::Footprint => SortKey::Gpu,
            SortKey::Gpu => SortKey::Cpu,
            SortKey::Cpu => SortKey::Rss,
            SortKey::Rss => SortKey::Pid,
            SortKey::Pid => SortKey::Footprint,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            SortKey::Footprint => "footprint",
            SortKey::Gpu => "gpu",
            SortKey::Cpu => "cpu",
            SortKey::Rss => "rss",
            SortKey::Pid => "pid",
        }
    }
}

/// Process-list view state owned by the App and read by `panels::processes`.
#[derive(Debug, Clone, Default)]
pub struct ProcView {
    pub sort: SortKey,
    /// Case-insensitive substring over name, cmd, user, container name and engine. Empty = no filter.
    pub filter: String,
    /// True while the user is typing the filter (show a cursor).
    pub editing_filter: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_units() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(76_437_299_200), "71.2 GiB");
        assert_eq!(bytes(3_435_973_837), "3.2 GiB");
        assert_eq!(signed_bytes(-3_435_973_837), "-3.2 GiB");
    }
}
