//! Read-only dashboard panels in btop's visual style. Layout and keyboard state live in `ui::App`.
//! Binding contract between panel slices: change only through the design doc.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::model::{Alert, Level, Val};

use super::draw::{self, TabPos};
use super::format::{bytes, rate, val};
use super::theme::{BoxKind, Theme};

mod gpucpu;
mod header;
mod memory;
mod overlays;
mod procs;
mod strip;

pub use gpucpu::{cpu, cpu_height, gpu, gpu_height};
pub use header::header;
pub use memory::{memory, memory_height};
pub use overlays::{help_overlay, thermal_overlay};
pub use procs::{engines, engines_height, processes};
pub use strip::{STRIP_HEIGHT, strip};

/// Alerts shown on `kind`'s border: "memory" -> Mem, "gpu*" -> Gpu, "thermal" -> Thermal,
/// "disk" -> Disk, everything else (e.g. "process") -> Proc. Input order is kept (crit first).
pub fn alerts_for(alerts: &[Alert], kind: BoxKind) -> Vec<&Alert> {
    alerts
        .iter()
        .filter(|a| {
            let k = match a.source.as_str() {
                "memory" => BoxKind::Mem,
                s if s.starts_with("gpu") => BoxKind::Gpu,
                "thermal" => BoxKind::Thermal,
                "disk" => BoxKind::Disk,
                _ => BoxKind::Proc,
            };
            k == kind
        })
        .collect()
}

/// Highest level among `alerts` and `base`.
pub(super) fn box_level(base: Level, alerts: &[&Alert]) -> Level {
    alerts.iter().map(|a| a.level).fold(base, Level::max)
}

/// Draw each alert as a `┐⚠ warn message┌` tab on the outer box's bottom border, right-aligned,
/// most severe rightmost; stops when the border is full. Call after rendering the box.
pub(super) fn draw_alert_tabs(f: &mut Frame, outer: Rect, alerts: &[&Alert], t: &Theme) {
    let mut right_used = 0u16;
    for a in alerts {
        let content = Line::from(Span::styled(
            format!("{} {}", Theme::level_tag(a.level), a.message),
            t.level(a.level),
        ));
        match draw::tab(
            f.buffer_mut(),
            outer,
            false,
            TabPos::Right(right_used),
            content,
            t.level(a.level),
        ) {
            Some(drawn) => right_used += drawn.width + 1,
            None => break,
        }
    }
}

pub(super) fn amount(v: &Val<u64>) -> String {
    val(v, |b| bytes(*b))
}

pub(super) fn throughput(v: &Val<f64>) -> String {
    val(v, |v| rate(*v))
}

/// 76_437_299_200 -> "71.2G", 5_242_880 -> "5M".
pub(super) fn compact_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "K", "M", "G", "T"] {
        if value < 1024.0 || unit == "T" {
            return if matches!(unit, "G" | "T") {
                format!("{value:.1}{unit}")
            } else {
                format!("{value:.0}{unit}")
            };
        }
        value /= 1024.0;
    }
    unreachable!()
}

pub(super) fn compact_rate(value: &Val<f64>) -> String {
    val(value, |v| compact_bytes(v.max(0.0) as u64))
}

pub(super) fn integer(v: &Val<u32>) -> String {
    val(v, u32::to_string)
}

pub(super) fn rounded(v: &Val<f64>) -> String {
    val(v, |v| format!("{v:.0}"))
}

/// Fan RPM, with "?" when 1-99: no spinning fan turns that slowly and a stopped one reads 0.
/// The AI TOP ATOM firmware reports a constant 2 even at 88 °C under full GPU load.
pub(super) fn fan_rpm(rpm: u32) -> String {
    if (1..100).contains(&rpm) {
        format!("{rpm}?")
    } else {
        rpm.to_string()
    }
}

/// "HH:MM:SS" in local time, "n/a" when unrepresentable.
pub(super) fn local_time(unix_ms: u64) -> String {
    let Ok(seconds) = libc::time_t::try_from(unix_ms / 1000) else {
        return "n/a".into();
    };
    let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
    // Both pointers are valid, and localtime_r writes the result only on success.
    if unsafe { libc::localtime_r(&seconds, local.as_mut_ptr()) }.is_null() {
        return "n/a".into();
    }
    // A successful localtime_r initialized the whole tm.
    let local = unsafe { local.assume_init() };
    format!(
        "{:02}:{:02}:{:02}",
        local.tm_hour, local.tm_min, local.tm_sec
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implausible_fan_rpm_is_marked_unverified() {
        assert_eq!(fan_rpm(0), "0");
        assert_eq!(fan_rpm(2), "2?");
        assert_eq!(fan_rpm(99), "99?");
        assert_eq!(fan_rpm(100), "100");
        assert_eq!(fan_rpm(3260), "3260");
    }

    fn alert(source: &str, level: Level) -> Alert {
        Alert {
            level,
            source: source.into(),
            message: "m".into(),
        }
    }

    #[test]
    fn alerts_route_to_boxes() {
        let a = [
            alert("memory", Level::Crit),
            alert("gpu0", Level::Warn),
            alert("thermal", Level::Warn),
            alert("process", Level::Warn),
            alert("other", Level::Warn),
        ];
        assert_eq!(alerts_for(&a, BoxKind::Mem).len(), 1);
        assert_eq!(alerts_for(&a, BoxKind::Gpu).len(), 1);
        assert_eq!(alerts_for(&a, BoxKind::Thermal).len(), 1);
        assert_eq!(alerts_for(&a, BoxKind::Proc).len(), 2);
        assert_eq!(
            box_level(Level::Ok, &alerts_for(&a, BoxKind::Mem)),
            Level::Crit
        );
    }

    #[test]
    fn compact_bytes_units() {
        assert_eq!(compact_bytes(76_437_299_200), "71.2G");
        assert_eq!(compact_bytes(5_242_880), "5M");
    }
}
