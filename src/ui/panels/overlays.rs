use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use crate::model::{Disk, Level, Platform, Snapshot, Thermal, Val};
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

pub struct MissingData {
    pub metric: &'static str,
    pub why: String,
    pub fix: &'static str,
}

pub fn missing_data(snap: &Snapshot) -> Vec<MissingData> {
    let mut missing = Vec::new();
    if snap
        .disk
        .devices
        .iter()
        .any(|disk| matches!(&disk.smart, Val::Unavailable(reason) if reason == "needs root"))
    {
        missing.push(MissingData {
            metric: "SMART health",
            why: "needs root".into(),
            fix: "run gracetop with sudo (sudo \"$(command -v gracetop)\")",
        });
    }
    if snap.header.platform == Platform::Gb10 && snap.thermal.power_rails.is_empty() {
        missing.push(MissingData {
            metric: "system power",
            why: "no readable source on GB10 (NVML is GPU-only)".into(),
            fix: "optional spbm kernel driver: github.com/antheas/spark_hwmon (root; see README)",
        });
    }
    if let Val::Unavailable(reason) = &snap.gpu.devices
        && reason.starts_with("NVML unavailable:")
        && snap.header.platform != Platform::NoNvidia
    {
        missing.push(MissingData {
            metric: "GPU metrics",
            why: reason.clone(),
            fix: "install the NVIDIA driver (provides libnvidia-ml.so.1)",
        });
    }
    if snap
        .cpu
        .cores
        .iter()
        .any(|core| matches!(&core.freq_mhz, Val::Unavailable(reason) if reason == "needs root"))
    {
        missing.push(MissingData {
            metric: "CPU frequency",
            why: "needs root".into(),
            fix: "run gracetop with sudo (sudo \"$(command -v gracetop)\")",
        });
    }
    missing
}

fn wrapped_missing_lines(text: &str, prefix: &str, width: u16, style: Style) -> Vec<Line<'static>> {
    let continuation = " ".repeat(Span::raw(prefix).width());
    let available = usize::from(width).saturating_sub(continuation.len()).max(1);
    let mut lines = Vec::new();
    let mut line = prefix.to_owned();
    let mut used = 0;
    for word in text.split_whitespace() {
        if used > 0 {
            if used + 1 + Span::raw(word).width() > available {
                lines.push(Line::styled(
                    std::mem::replace(&mut line, continuation.clone()),
                    style,
                ));
                used = 0;
            } else {
                line.push(' ');
                used += 1;
            }
        }
        let word = Line::raw(word);
        for grapheme in word.styled_graphemes(style) {
            let width = Span::raw(grapheme.symbol).width();
            if used > 0 && used + width > available {
                lines.push(Line::styled(
                    std::mem::replace(&mut line, continuation.clone()),
                    style,
                ));
                used = 0;
            }
            line.push_str(grapheme.symbol);
            used += width;
        }
    }
    lines.push(Line::styled(line, style));
    lines
}

pub fn help_overlay(
    f: &mut Frame,
    area: Rect,
    snap: Option<&Snapshot>,
    offset: &mut usize,
    t: &Theme,
) -> (usize, usize) {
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
    let missing = snap.map(missing_data).unwrap_or_default();
    if missing.is_empty() {
        lines.push(Line::styled("missing data: none", t.inactive()));
    } else {
        lines.push(Line::styled("missing data:", t.title()));
        let width = area.width.min(100).saturating_sub(2);
        for entry in missing {
            lines.extend(wrapped_missing_lines(
                &format!("{}: {}", entry.metric, entry.why),
                "  ",
                width,
                t.main(),
            ));
            lines.extend(wrapped_missing_lines(
                entry.fix,
                "    → ",
                width,
                t.inactive(),
            ));
        }
    }
    lines.push(Line::from(""));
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
    use crate::model::{BlockDev, PowerRail, Sensor, Smart};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn missing_data_reports_actionable_sources_in_order() {
        let mut snap = crate::ui::tests::snapshot();
        snap.disk.devices = vec![BlockDev {
            name: "nvme0n1".into(),
            read_bytes_per_s: Val::Ok(0.0),
            write_bytes_per_s: Val::Ok(0.0),
            temp_c: Val::Ok(40.0),
            smart: Val::na("needs root"),
        }];
        snap.cpu.cores[0].freq_mhz = Val::na("needs root");
        assert_eq!(
            missing_data(&snap)
                .iter()
                .map(|entry| (entry.metric, entry.why.as_str(), entry.fix))
                .collect::<Vec<_>>(),
            vec![
                (
                    "SMART health",
                    "needs root",
                    "run gracetop with sudo (sudo \"$(command -v gracetop)\")",
                ),
                (
                    "system power",
                    "no readable source on GB10 (NVML is GPU-only)",
                    "optional spbm kernel driver: github.com/antheas/spark_hwmon (root; see README)",
                ),
                (
                    "CPU frequency",
                    "needs root",
                    "run gracetop with sudo (sudo \"$(command -v gracetop)\")",
                ),
            ],
        );
        snap.thermal.power_rails.push(PowerRail {
            name: "spbm sys_total".into(),
            watts: 60.0,
        });
        assert!(
            missing_data(&snap)
                .iter()
                .all(|entry| entry.metric != "system power")
        );
        snap.thermal.power_rails.clear();
        for platform in [Platform::OtherNvidia, Platform::NoNvidia] {
            snap.header.platform = platform;
            assert!(
                missing_data(&snap)
                    .iter()
                    .all(|entry| entry.metric != "system power")
            );
        }
        snap.disk.devices[0].smart = Val::na("not supported");
        snap.cpu.cores[0].freq_mhz = Val::na("idle");
        assert!(missing_data(&snap).is_empty());
        let reason = "NVML unavailable: libnvidia-ml.so.1: cannot open shared object file";
        snap.gpu.devices = Val::na(reason);
        assert!(missing_data(&snap).is_empty());
        snap.header.platform = Platform::OtherNvidia;
        let missing = missing_data(&snap);
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].metric, "GPU metrics");
        assert_eq!(missing[0].why, reason);
        assert_eq!(
            missing[0].fix,
            "install the NVIDIA driver (provides libnvidia-ml.so.1)"
        );
        snap.gpu.devices = Val::Ok(vec![]);
        assert!(missing_data(&snap).is_empty());
        snap.gpu.devices = Val::na("GPU enumeration failed");
        assert!(missing_data(&snap).is_empty());
    }

    #[test]
    fn help_explains_missing_sources_and_empty_state() {
        let mut snap = crate::ui::tests::snapshot();
        snap.disk.devices = vec![BlockDev {
            name: "nvme0n1".into(),
            read_bytes_per_s: Val::Ok(0.0),
            write_bytes_per_s: Val::Ok(0.0),
            temp_c: Val::Ok(40.0),
            smart: Val::na("needs root"),
        }];
        let mut terminal = Terminal::new(TestBackend::new(157, 48)).unwrap();
        terminal
            .draw(|f| {
                help_overlay(f, f.area(), Some(&snap), &mut 0, &Theme::off());
            })
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for expected in [
            "missing data:",
            "SMART health: needs root",
            "→ run gracetop with sudo (sudo \"$(command -v gracetop)\")",
            "system power: no readable source on GB10",
        ] {
            assert!(text.contains(expected), "missing {expected}");
        }
        snap.header.platform = Platform::OtherNvidia;
        snap.disk.devices.clear();
        for snapshot in [None, Some(&snap)] {
            terminal
                .draw(|f| {
                    help_overlay(f, f.area(), snapshot, &mut 0, &Theme::off());
                })
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(text.contains("missing data: none"));
        }
    }

    #[test]
    fn narrow_help_preserves_the_entire_power_fix_and_scrolls_to_the_end() {
        let snap = crate::ui::tests::snapshot();
        let fix = missing_data(&snap)[0].fix;
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        let mut offset = 0;
        terminal
            .draw(|f| {
                help_overlay(f, f.area(), Some(&snap), &mut offset, &Theme::off());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..20)
            .map(|y| (1..59).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        let text = rows
            .iter()
            .map(|row| row.trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains(fix), "missing full fix: {text}");
        assert!(
            rows.iter()
                .any(|row| row.starts_with("      github.com/antheas/spark_hwmon"))
        );
        offset = usize::MAX;
        terminal
            .draw(|f| {
                let (_, max_offset) =
                    help_overlay(f, f.area(), Some(&snap), &mut offset, &Theme::off());
                assert_eq!(offset, max_offset);
                assert!(max_offset > 0);
            })
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Every number's source: METRICS.md"));
    }

    #[test]
    fn missing_lines_split_long_unicode_words_without_dropping_text() {
        let text = "GPU metrics: NVML unavailable: /長いパス/libnvidia-ml.so.1";
        let lines = wrapped_missing_lines(text, "  ", 16, Theme::off().main());
        assert!(lines.iter().all(|line| line.width() <= 16));
        let actual: String = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .flat_map(|span| span.content.chars())
            .filter(|ch| !ch.is_whitespace())
            .collect();
        let expected: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
        assert_eq!(actual, expected);
    }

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
                    help_overlay(f, f.area(), None, &mut 0, &t);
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
