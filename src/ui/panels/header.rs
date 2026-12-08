use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::model::{Header, Platform, Snapshot};
use crate::ui::format::val;
use crate::ui::theme::Theme;

use super::amount;

pub fn header(f: &mut Frame, area: Rect, s: &Snapshot, interval_ms: u64, t: &Theme) {
    if area.is_empty() {
        return;
    }
    f.render_widget(
        Paragraph::new(header_line(&s.header, interval_ms, area.width, t)),
        Rect { height: 1, ..area },
    );
}

fn header_line(h: &Header, interval_ms: u64, available: u16, t: &Theme) -> Line<'static> {
    let parts = [
        "gracetop".to_owned(),
        h.hostname.clone(),
        val(&h.model, Clone::clone),
        match h.platform {
            Platform::Gb10 => "GB10",
            Platform::OtherNvidia => "NVIDIA",
            Platform::NoNvidia => "no GPU",
        }
        .to_owned(),
        format!("drv {}", val(&h.driver_version, Clone::clone)),
        format!("CUDA {}", val(&h.cuda_version, Clone::clone)),
        h.kernel.clone(),
        format!(
            "up {}d {}h",
            h.uptime_secs / 86_400,
            h.uptime_secs / 3_600 % 24
        ),
        format!("{interval_ms}ms"),
        format!(
            "self {}% {}",
            val(&h.self_cpu_pct, |v| format!("{v:.1}")),
            amount(&h.self_rss_bytes)
        ),
    ];
    let budget = usize::from(available).saturating_sub(if h.is_root { 7 } else { 0 });
    let mut spans = Vec::new();
    let mut width = 0;
    for (i, part) in parts.into_iter().enumerate() {
        let part_width = Line::raw(part.as_str()).width();
        let separator = if i == 0 { 0 } else { 3 };
        if i != 0 && width + separator + part_width > budget {
            break;
        }
        if i != 0 {
            spans.push(Span::styled(" · ", t.inactive()));
        }
        width += separator + part_width;
        spans.push(Span::styled(
            part,
            match i {
                0 => t.hi(),
                1 => t.title(),
                _ => t.main(),
            },
        ));
    }
    if h.is_root {
        spans.push(Span::styled(" [root]", t.hi()));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Val;

    #[test]
    fn header_keeps_identity_and_root_when_details_do_not_fit() {
        let h = Header {
            hostname: "spark".into(),
            model: Val::Ok("DGX Spark".into()),
            platform: Platform::Gb10,
            driver_version: Val::Ok("590".into()),
            cuda_version: Val::Ok("13.0".into()),
            kernel: "7.0".into(),
            uptime_secs: 90_000,
            self_cpu_pct: Val::Ok(0.1),
            self_rss_bytes: Val::Ok(1024),
            is_root: true,
        };
        let t = Theme::default_truecolor();
        let line = header_line(&h, 1000, 26, &t);
        assert_eq!(line.to_string(), "gracetop · spark [root]");
        assert_eq!(line.spans[0].style, t.hi());
        assert_eq!(line.spans[1].style, t.inactive());
        assert_eq!(line.spans[2].style, t.title());
        assert!(
            header_line(&h, 1000, 200, &t)
                .to_string()
                .contains("CUDA 13.0")
        );
    }

    #[test]
    fn detected_nvidia_hardware_keeps_its_label_without_nvml() {
        let mut snap = crate::ui::tests::snapshot();
        snap.header.platform = Platform::OtherNvidia;
        snap.header.driver_version = Val::na("NVML unavailable");
        snap.header.cuda_version = Val::na("NVML unavailable");
        let line = header_line(&snap.header, 1000, 200, &Theme::off()).to_string();
        assert!(line.contains(" · NVIDIA · drv n/a · CUDA n/a"));
        assert!(!line.contains("no GPU"));
    }
}
