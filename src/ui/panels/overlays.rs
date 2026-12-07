use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};

use crate::model::{Disk, Level, Thermal};
use crate::ui::draw;
use crate::ui::format::val;
use crate::ui::theme::{BoxKind, Seg, Theme};

use super::strip::{smart_text, temperature};

fn overlay(f: &mut Frame, area: Rect, title: &str, lines: Vec<Line<'static>>, t: &Theme) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let width = area.width.min(100);
    let content_width = usize::from(width - 2).max(1);
    let rows = lines
        .iter()
        .map(|l| l.width().div_ceil(content_width).max(1))
        .sum::<usize>();
    let height = area
        .height
        .min(rows.saturating_add(2).min(usize::from(u16::MAX)) as u16);
    let centered = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    f.render_widget(Clear, centered);
    f.render_widget(
        Paragraph::new(lines)
            .style(t.main())
            .wrap(Wrap { trim: false })
            .block(draw::btop_box(title, BoxKind::Thermal, Level::Ok, t)),
        centered,
    );
}

pub fn help_overlay(f: &mut Frame, area: Rect, t: &Theme) {
    let mut lines = [
        "q / Ctrl-C  quit",
        "s  cycle process sort",
        "/  filter · Enter keeps · Esc clears",
        "t  full thermals / SMART",
        "h / ?  help · Esc closes overlay",
        "+  longer refresh interval · -  shorter refresh interval",
        "",
    ]
    .into_iter()
    .map(|s| Line::styled(s, t.main()))
    .collect::<Vec<_>>();
    let meanings = [
        "NVML unified-memory process allocations",
        "anonymous host application memory",
        "shared memory",
        "non-reclaimable kernel, stacks and page tables",
        "reclaimable file cache and buffers",
        "signed residual; negative means overlap",
        "completely unused physical memory",
    ];
    for (seg, meaning) in Seg::ALL.into_iter().zip(meanings) {
        lines.push(Line::from(vec![
            Span::styled(format!("{} {}", seg.fill(), seg.label()), t.seg(seg)),
            Span::styled(format!(" — {meaning}"), t.main()),
        ]));
    }
    lines.push(Line::styled(format!("theme: {}", t.name), t.main()));
    lines.push(Line::styled(
        "Every number and its source: METRICS.md",
        t.inactive(),
    ));
    overlay(f, area, "help · h / Esc closes", lines, t);
}

pub fn thermal_overlay(f: &mut Frame, area: Rect, th: &Thermal, d: &Disk, t: &Theme) {
    let mut lines = th
        .sensors
        .iter()
        .map(|s| {
            Line::from(vec![
                Span::styled(format!("{} ", s.name), t.main()),
                Span::styled(
                    format!("{:.1}°C", s.temp_c),
                    temperature(s.temp_c, th, t).style,
                ),
            ])
        })
        .collect::<Vec<_>>();
    if lines.is_empty() {
        lines.push(Line::styled("sensors n/a", t.inactive()));
    }
    for (i, rpm) in th.fans_rpm.iter().enumerate() {
        lines.push(Line::styled(format!("fan{} {rpm} rpm", i + 1), t.main()));
    }
    for rail in &th.power_rails {
        lines.push(Line::styled(
            format!("{} {:.1} W", rail.name, rail.watts),
            t.main(),
        ));
    }
    lines.push(Line::styled(
        format!("critical {}°C", val(&th.critical_c, |v| format!("{v:.1}"))),
        t.level(th.level),
    ));
    for dev in &d.devices {
        let mut spans = vec![Span::styled(format!("{} ", dev.name), t.main())];
        match dev.temp_c.get() {
            Some(temp) => spans.push(temperature(temp, th, t)),
            None => spans.push(Span::styled("n/a", t.inactive())),
        }
        spans.push(Span::styled(
            format!(" · {}", smart_text(&dev.smart, true)),
            t.main(),
        ));
        lines.push(Line::from(spans));
    }
    overlay(f, area, "thermals / SMART · t / Esc closes", lines, t);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BlockDev, PowerRail, Sensor, Smart, Val};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn overlays_render_at_small_and_large_sizes_with_full_details_when_they_fit() {
        let th = Thermal {
            sensors: vec![Sensor {
                name: "TGPU".into(),
                temp_c: 64.0,
            }],
            fans_rpm: vec![1200],
            power_rails: vec![PowerRail {
                name: "VDD_CPU".into(),
                watts: 14.2,
            }],
            critical_c: Val::Ok(105.0),
            level: Level::Ok,
        };
        let d = Disk {
            devices: vec![BlockDev {
                name: "nvme0n1".into(),
                read_bytes_per_s: Val::Ok(0.0),
                write_bytes_per_s: Val::Ok(0.0),
                temp_c: Val::Ok(42.0),
                smart: Val::Ok(Smart {
                    critical_warning: 0,
                    percentage_used: 2,
                    available_spare_pct: 100,
                    media_errors: 0,
                }),
            }],
            filesystems: Vec::new(),
            io_pressure_some_avg10: Val::Ok(0.0),
        };
        for (width, height) in [(40, 12), (200, 50), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let t = Theme::off();
            terminal.draw(|f| help_overlay(f, f.area(), &t)).unwrap();
            if width == 200 {
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(text.contains("cycle process sort"));
                assert!(text.contains("signed residual; negative means overlap"));
                assert!(text.contains("theme: Default"));
                assert!(text.contains("Every number and its source: METRICS.md"));
            }
            terminal
                .draw(|f| thermal_overlay(f, f.area(), &th, &d, &t))
                .unwrap();
            if width == 200 {
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                for expected in [
                    "TGPU 64.0°C",
                    "fan1 1200 rpm",
                    "VDD_CPU 14.2 W",
                    "critical 105.0°C",
                    "used 2%",
                    "spare 100%",
                    "media errors 0",
                ] {
                    assert!(text.contains(expected), "missing {expected}");
                }
            }
        }
    }
}
