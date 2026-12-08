use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use crate::model::{Disk, Level, Thermal};
use crate::ui::draw;
use crate::ui::format::val;
use crate::ui::theme::{BoxKind, Seg, Theme};

use super::fan_rpm;
use super::strip::{smart_text, temperature};

fn overlay(
    f: &mut Frame,
    area: Rect,
    title: &str,
    mut lines: Vec<Line<'static>>,
    offset: &mut usize,
    t: &Theme,
) -> (usize, usize) {
    if area.width < 3 || area.height < 3 {
        *offset = 0;
        return (1, 0);
    }
    let width = area.width.min(100);
    let rows = lines.len();
    let height = area
        .height
        .min(rows.saturating_add(2).min(usize::from(u16::MAX)) as u16);
    let page = usize::from(height.saturating_sub(2));
    let max_offset = rows.saturating_sub(page);
    *offset = (*offset).min(max_offset);
    drop(lines.drain(..*offset));
    lines.truncate(page);
    let centered = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    f.render_widget(Clear, centered);
    f.render_widget(
        Paragraph::new(lines).style(t.main()).block(draw::btop_box(
            title,
            BoxKind::Thermal,
            Level::Ok,
            t,
        )),
        centered,
    );
    (page.max(1), max_offset)
}

pub fn help_overlay(f: &mut Frame, area: Rect, offset: &mut usize, t: &Theme) -> (usize, usize) {
    let mut lines = [
        "q / Ctrl-C  quit",
        "s  cycle process sort",
        "/  filter · Enter keeps · Esc clears",
        "t  full thermals / SMART",
        "h / ?  help · Esc closes overlay",
        "↑ / ↓ / PgUp / PgDn / Home / End",
        "  scroll overlay",
        "+  longer refresh interval",
        "-  shorter refresh interval",
        "",
    ]
    .into_iter()
    .map(|s| Line::styled(s, t.main()))
    .collect::<Vec<_>>();
    let meanings = [
        ("NVML unified-memory", "process allocations"),
        ("anonymous host application", "memory"),
        ("shared memory", ""),
        ("non-reclaimable kernel,", "stacks and page tables"),
        ("reclaimable file cache", "and buffers"),
        ("signed residual;", "negative means overlap"),
        ("completely unused", "physical memory"),
    ];
    for (seg, (meaning, rest)) in Seg::ALL.into_iter().zip(meanings) {
        lines.push(Line::from(vec![
            Span::styled(format!("{} {}", seg.fill(), seg.label()), t.seg(seg)),
            Span::styled(format!(" — {meaning}"), t.main()),
        ]));
        if !rest.is_empty() {
            lines.push(Line::styled(format!("  {rest}"), t.main()));
        }
    }
    lines.push(Line::styled(format!("theme: {}", t.name), t.main()));
    lines.push(Line::styled(
        "Every number's source: METRICS.md",
        t.inactive(),
    ));
    overlay(f, area, "help · h / Esc closes", lines, offset, t)
}

pub fn thermal_overlay(
    f: &mut Frame,
    area: Rect,
    th: &Thermal,
    d: &Disk,
    offset: &mut usize,
    t: &Theme,
) -> (usize, usize) {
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
    for name in &th.unreadable_sensors {
        lines.push(Line::styled(format!("unreadable {name}"), t.inactive()));
    }
    for (i, rpm) in th.fans_rpm.iter().enumerate() {
        lines.push(Line::styled(
            format!("fan{} {} rpm", i + 1, fan_rpm(*rpm)),
            t.main(),
        ));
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
    overlay(
        f,
        area,
        "thermals / SMART · t / Esc closes",
        lines,
        offset,
        t,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BlockDev, PowerRail, Sensor, Smart, Val};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn overlay_counts_logical_rows_and_clamps_scroll_after_resize() {
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        let mut offset = usize::MAX;
        terminal
            .draw(|f| {
                let (page, max_offset) = overlay(
                    f,
                    f.area(),
                    "details",
                    vec![Line::from("界".repeat(40)), Line::from("final row")],
                    &mut offset,
                    &Theme::off(),
                );
                assert_eq!(page, 2);
                assert_eq!(max_offset, 0);
            })
            .unwrap();
        assert_eq!(offset, 0);
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("final row"));
    }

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
            unreadable_sensors: vec!["mt7925_phy0".into(), "nvme composite".into()],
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
            terminal
                .draw(|f| {
                    help_overlay(f, f.area(), &mut 0, &t);
                })
                .unwrap();
            if width == 200 {
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(text.contains("cycle process sort"));
                for label in ["GPU alloc", "anon", "cache", "unused"] {
                    assert!(text.contains(label), "missing {label}");
                }
                assert!(text.contains("signed residual;"));
                assert!(text.contains("negative means overlap"));
                assert!(text.contains("theme: Default"));
                assert!(text.contains("Every number's source: METRICS.md"));
            }
            terminal
                .draw(|f| {
                    thermal_overlay(f, f.area(), &th, &d, &mut 0, &t);
                })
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
                    "unreadable mt7925_phy0",
                    "unreadable nvme composite",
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
            if width >= 40 {
                let buffer = terminal.backend().buffer();
                let rows: Vec<String> = (0..height)
                    .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
                    .collect();
                let unreadable_rows: Vec<_> = rows
                    .iter()
                    .filter(|row| row.contains("unreadable "))
                    .collect();
                assert_eq!(unreadable_rows.len(), 2);
                assert!(unreadable_rows[0].contains("unreadable mt7925_phy0"));
                assert!(unreadable_rows[1].contains("unreadable nvme composite"));
            }
        }
    }
}
