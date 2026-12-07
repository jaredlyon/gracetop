//! GPU history and clustered CPU meters in btop's visual style.

use std::collections::VecDeque;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;

use crate::model::{Alert, Cpu, GpuDevice, GpuPanel, History, Level, PowerRail, Val};

use super::super::draw::{self, TabPos};
use super::super::format::val;
use super::super::theme::{BoxKind, Grad, Theme};
use super::{box_level, compact_bytes, draw_alert_tabs, integer, rounded};

fn row(area: Rect, index: u16) -> Rect {
    Rect::new(
        area.x,
        area.y.saturating_add(index.min(area.height)),
        area.width,
        u16::from(index < area.height),
    )
}

fn text(f: &mut Frame, area: Rect, line: Line<'_>) {
    if !area.is_empty() {
        f.render_widget(line, area);
    }
}

// Leave the title tab untouched when a right-side tab is truncated.
fn title_space(area: Rect) -> Rect {
    let used = area.width.min(7);
    Rect::new(area.x + used, area.y, area.width - used, area.height)
}

pub fn gpu_height(g: &GpuPanel) -> u16 {
    match &g.devices {
        Val::Unavailable(_) => 3,
        Val::Ok(devices) => devices
            .len()
            .saturating_mul(7)
            .saturating_add(2)
            .clamp(8, usize::from(u16::MAX)) as u16,
    }
}

pub fn gpu(
    f: &mut Frame,
    area: Rect,
    g: &GpuPanel,
    rails: &[PowerRail],
    h: &History,
    alerts: &[&Alert],
    t: &Theme,
) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let level = box_level(Level::Ok, alerts);
    let border = draw::btop_box("gpu", BoxKind::Gpu, level, t);
    let inner = border.inner(area);
    f.render_widget(border, area);
    if let Val::Ok(devices) = &g.devices
        && let Some(device) = devices.first()
    {
        draw::tab(
            f.buffer_mut(),
            title_space(area),
            true,
            TabPos::Right(0),
            Line::styled(device.name.as_str(), t.title()),
            t.outline(BoxKind::Gpu, level),
        );
    }

    match &g.devices {
        Val::Unavailable(reason) => text(
            f,
            row(inner, 0),
            Line::styled(format!("GPU unavailable: {reason}"), t.inactive()),
        ),
        Val::Ok(devices) if devices.is_empty() => text(
            f,
            row(inner, 0),
            Line::styled("no GPU devices", t.inactive()),
        ),
        Val::Ok(devices) => {
            let stats_width = inner.width.min(if inner.width > 45 { 27 } else { 19 });
            let graph_width = inner.width.saturating_sub(stats_width).saturating_sub(1);
            let graph_area = Rect::new(inner.x, inner.y, graph_width, inner.height);
            draw::graph(f.buffer_mut(), graph_area, &h.gpu_util, Grad::Cpu, false, t);
            text(
                f,
                row(graph_area, 0),
                Line::styled(
                    format!("{}%", integer(&devices[0].util_pct)),
                    t.graph_text(),
                ),
            );
            let x = inner.right().saturating_sub(stats_width);
            let mut y = inner.y;
            for device in devices {
                if y >= inner.bottom() {
                    break;
                }
                let stats = Rect::new(x, y, stats_width, (inner.bottom() - y).min(7));
                gpu_stats(f, stats, device, t);
                y = y.saturating_add(stats.height);
            }
        }
    }

    if !rails.is_empty() {
        let reserved = alerts
            .iter()
            .map(|alert| {
                Line::raw(format!(
                    "{} {}",
                    Theme::level_tag(alert.level),
                    alert.message
                ))
                .width()
                .saturating_add(3)
            })
            .sum::<usize>()
            .min(usize::from(area.width)) as u16;
        let rails_area = Rect::new(area.x, area.y, area.width - reserved, area.height);
        let rails = rails
            .iter()
            .map(|rail| format!("{} {:.1} W", rail.name, rail.watts))
            .collect::<Vec<_>>()
            .join(" · ");
        draw::tab(
            f.buffer_mut(),
            rails_area,
            false,
            TabPos::Left(0),
            Line::styled(format!("power {rails}"), t.main()),
            t.outline(BoxKind::Gpu, level),
        );
    }
    draw_alert_tabs(f, area, alerts, t);
}

fn gpu_stats(f: &mut Frame, area: Rect, device: &GpuDevice, t: &Theme) {
    if area.is_empty() {
        return;
    }
    let inner = if area.height >= 7 && area.width >= 3 {
        let border = Block::bordered()
            .border_set(t.border_set())
            .border_style(t.div_line());
        let inner = border.inner(area);
        f.render_widget(border, area);
        draw::tab(
            f.buffer_mut(),
            area,
            true,
            TabPos::Left(0),
            Line::styled(format!("GPU{}", device.index), t.title()),
            t.div_line(),
        );
        inner
    } else {
        area
    };
    let util = val(&device.util_pct, |v| format!("{v:>3}%"));
    value_meter(
        f,
        row(inner, 0),
        "util ",
        &util,
        device.util_pct.get().map(|v| f64::from(v) / 100.0),
        t,
    );
    text(
        f,
        row(inner, 1),
        Line::styled(
            format!(
                "clk {}/{}{} P{}",
                integer(&device.sm_clock_mhz),
                integer(&device.sm_clock_max_mhz),
                if inner.width >= 20 { " MHz" } else { "" },
                integer(&device.pstate)
            ),
            t.main(),
        ),
    );
    text(
        f,
        row(inner, 2),
        Line::from(vec![
            Span::styled("temp ", t.main()),
            Span::styled(
                format!("{}°C", integer(&device.temp_c)),
                device.temp_c.get().map_or_else(
                    || t.inactive(),
                    |v| t.grad(Grad::Temp, f64::from(v) / 105.0 * 100.0),
                ),
            ),
            Span::styled(
                format!(" · pwr {} W", val(&device.power_w, |v| format!("{v:.1}"))),
                t.main(),
            ),
        ]),
    );
    let allocation = if device.unified {
        format!(
            "alloc {} unified",
            val(&device.alloc_bytes, |v| compact_bytes(*v))
        )
    } else {
        format!(
            "VRAM {}/{}",
            val(&device.vram_used_bytes, |v| compact_bytes(*v)),
            val(&device.vram_total_bytes, |v| compact_bytes(*v))
        )
    };
    text(f, row(inner, 3), Line::styled(allocation, t.main()));
    if let Val::Ok(reasons) = &device.throttle_reasons {
        let reasons = reasons
            .iter()
            .filter(|reason| reason.as_str() != "gpu_idle")
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        if !reasons.is_empty() {
            text(
                f,
                row(inner, 4),
                Line::styled(reasons, t.level(Level::Warn)),
            );
        }
    }
}

pub fn cpu_height(c: &Cpu, compact: bool) -> u16 {
    let cores = if compact {
        0
    } else {
        c.clusters
            .iter()
            .map(|cluster| cluster.core_ids.len().div_ceil(2))
            .sum::<usize>()
    };
    c.clusters
        .len()
        .saturating_add(cores)
        .saturating_add(3)
        .min(usize::from(u16::MAX)) as u16
}

pub fn cpu(f: &mut Frame, area: Rect, c: &Cpu, h: &History, t: &Theme) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let border = draw::btop_box("cpu", BoxKind::Cpu, Level::Ok, t);
    let inner = border.inner(area);
    f.render_widget(border, area);
    draw::tab(
        f.buffer_mut(),
        title_space(area),
        true,
        TabPos::Right(0),
        Line::styled(
            format!(
                "load {:.2} {:.2} {:.2}",
                c.load_avg[0], c.load_avg[1], c.load_avg[2]
            ),
            t.main(),
        ),
        t.outline(BoxKind::Cpu, Level::Ok),
    );
    if c.pinned_cores > 0 {
        draw::tab(
            f.buffer_mut(),
            area,
            false,
            TabPos::Left(0),
            Line::styled(format!("pinned {}", c.pinned_cores), t.main()),
            t.outline(BoxKind::Cpu, Level::Ok),
        );
    }
    value_meter(
        f,
        row(inner, 0),
        "CPU ",
        &format!("{}%", rounded(&c.total_pct)),
        c.total_pct.get().map(|v| v / 100.0),
        t,
    );
    let columns = ((usize::from(inner.width) + 1) / 19)
        .max(1)
        .min(c.cores.len().max(1));
    let cell_width = (usize::from(inner.width).saturating_sub(columns - 1)) / columns;
    let needed = 1
        + c.clusters.len()
        + c.clusters
            .iter()
            .map(|cluster| cluster.core_ids.len().div_ceil(columns))
            .sum::<usize>();
    let compact = usize::from(inner.height) < needed;
    let empty = VecDeque::new();
    let mut y = 1_u16;
    for cluster in &c.clusters {
        if y >= inner.height {
            break;
        }
        let kind = match cluster.kind.as_str() {
            "X925" => "X925 perf".to_string(),
            "A725" => "A725 eff".to_string(),
            _ => cluster.kind.clone(),
        };
        let label = format!(
            "{kind}  avg {} / max {} MHz",
            integer(&cluster.avg_freq_mhz),
            integer(&cluster.max_freq_mhz)
        );
        if compact {
            let label = if label.len() + 10 <= usize::from(inner.width) {
                label
            } else {
                kind
            };
            value_meter(
                f,
                row(inner, y),
                &format!("{label} "),
                &format!("{}%", rounded(&cluster.busy_pct)),
                cluster.busy_pct.get().map(|v| v / 100.0),
                t,
            );
            y += 1;
            continue;
        }
        text(
            f,
            row(inner, y),
            Line::styled(
                format!("{label}  {}%", rounded(&cluster.busy_pct)),
                t.title(),
            ),
        );
        y += 1;
        for ids in cluster.core_ids.chunks(columns) {
            for (column, id) in ids.iter().enumerate() {
                let Some(core) = c.cores.iter().find(|core| core.id == *id) else {
                    continue;
                };
                let start = (cell_width + 1) * column;
                let cell = Rect::new(inner.x + start as u16, inner.y + y, cell_width as u16, 1);
                text(
                    f,
                    Rect::new(cell.x, cell.y, cell.width.min(4), 1),
                    Line::styled(format!("C{id:<3}"), t.main()),
                );
                let graph_width = cell.width.saturating_sub(9);
                draw::mini_graph(
                    f.buffer_mut(),
                    Rect::new(cell.x + cell.width.min(4), cell.y, graph_width, 1),
                    h.core_busy.get(id).unwrap_or(&empty),
                    Grad::Cpu,
                    t,
                );
                if cell.width >= 9 {
                    text(
                        f,
                        Rect::new(cell.right() - 5, cell.y, 5, 1),
                        Line::styled(
                            val(&core.busy_pct, |v| format!(" {v:>3.0}%")),
                            core.busy_pct
                                .get()
                                .map_or_else(|| t.inactive(), |v| t.grad(Grad::Cpu, v)),
                        ),
                    );
                }
            }
            y += 1;
        }
    }
}

fn value_meter(f: &mut Frame, area: Rect, label: &str, value: &str, frac: Option<f64>, t: &Theme) {
    if area.is_empty() {
        return;
    }
    let label_width = Line::raw(label).width().min(usize::from(area.width)) as u16;
    text(
        f,
        Rect::new(area.x, area.y, label_width, 1),
        Line::styled(label, t.main()),
    );
    let remaining = area.width - label_width;
    let value_width = (Line::raw(value).width() + 1).min(usize::from(remaining)) as u16;
    let meter_width = remaining - value_width;
    if let Some(frac) = frac {
        draw::meter(
            f.buffer_mut(),
            Rect::new(area.x + label_width, area.y, meter_width, 1),
            frac,
            Grad::Cpu,
            t,
        );
    }
    text(
        f,
        Rect::new(area.right() - value_width, area.y, value_width, 1),
        Line::styled(
            format!(" {value}"),
            frac.map_or_else(|| t.inactive(), |v| t.grad(Grad::Cpu, v * 100.0)),
        ),
    );
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;

    use crate::model::{Core, CoreCluster};

    use super::*;

    fn render(width: u16, height: u16, draw: impl Fn(&mut Frame, Rect)) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                draw(frame, area);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn contents(buffer: &Buffer) -> String {
        buffer.content.iter().map(|cell| cell.symbol()).collect()
    }

    fn has_braille(text: &str) -> bool {
        text.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
    }

    fn device() -> GpuDevice {
        GpuDevice {
            index: 0,
            name: "NVIDIA GB10".into(),
            unified: true,
            vram_total_bytes: Val::na("unified"),
            vram_used_bytes: Val::na("unified"),
            util_pct: Val::Ok(96),
            sm_clock_mhz: Val::Ok(2476),
            sm_clock_max_mhz: Val::Ok(3003),
            pstate: Val::Ok(0),
            temp_c: Val::Ok(64),
            power_w: Val::Ok(41.9),
            energy_j: Val::Ok(1000.0),
            throttle_reasons: Val::Ok(vec!["gpu_idle".into(), "sw_power_cap".into()]),
            alloc_bytes: Val::Ok(71 << 30),
        }
    }

    fn cpu_data(kind: &str) -> Cpu {
        Cpu {
            total_pct: Val::Ok(58.0),
            cores: [5, 6]
                .map(|id| Core {
                    id,
                    kind: kind.into(),
                    busy_pct: Val::Ok(100.0),
                    freq_mhz: Val::Ok(3000),
                })
                .into(),
            clusters: vec![CoreCluster {
                kind: kind.into(),
                perf: true,
                core_ids: vec![5, 6],
                busy_pct: Val::Ok(100.0),
                avg_freq_mhz: Val::Ok(3000),
                max_freq_mhz: Val::Ok(3200),
            }],
            load_avg: [1.2, 2.3, 3.4],
            pinned_cores: 2,
        }
    }

    #[test]
    fn gpu_history_and_enclosed_device_stats() {
        let g = GpuPanel {
            devices: Val::Ok(vec![device()]),
        };
        let mut h = History::new(1000);
        h.gpu_util = [0.5, 1.0, 0.8, 0.9].into();
        let rails = [PowerRail {
            name: "VDD".into(),
            watts: 41.9,
        }];
        let b = render(80, gpu_height(&g), |f, area| {
            gpu(f, area, &g, &rails, &h, &[], &Theme::default_truecolor())
        });
        let output = contents(&b);
        assert!(has_braille(&output));
        for expected in [
            "NVIDIA GB10",
            "GPU0",
            "clk 2476/3003 MHz P0",
            "temp 64°C",
            "pwr 41.9 W",
            "alloc 71.0G unified",
            "sw_power_cap",
            "power VDD 41.9 W",
        ] {
            assert!(output.contains(expected), "missing {expected}: {output}");
        }
        assert!(!output.contains("gpu_idle"));
        assert_eq!(b[(52, 7)].symbol(), "╰");
        assert_eq!(gpu_height(&g), 9);
    }

    #[test]
    fn short_gpu_keeps_stats_without_nested_border() {
        let g = GpuPanel {
            devices: Val::Ok(vec![device()]),
        };
        for height in [4, 5] {
            let b = render(80, height, |f, area| {
                gpu(
                    f,
                    area,
                    &g,
                    &[],
                    &History::default(),
                    &[],
                    &Theme::default_truecolor(),
                )
            });
            let output = contents(&b);
            assert!(output.contains("util"));
            assert!(output.contains("clk 2476/3003 MHz P0"));
            for y in 1..height - 1 {
                for x in 1..79 {
                    assert_ne!(b[(x, y)].symbol(), "╭");
                }
            }
            if height == 5 {
                assert!(output.contains("temp 64°C"));
            }
        }
    }

    #[test]
    fn unavailable_gpu_retains_reason_and_alert() {
        let g = GpuPanel {
            devices: Val::na("NVML missing"),
        };
        let alert = Alert {
            level: Level::Warn,
            source: "gpu0".into(),
            message: "clock low".into(),
        };
        let b = render(80, 3, |f, area| {
            gpu(
                f,
                area,
                &g,
                &[],
                &History::default(),
                &[&alert],
                &Theme::off(),
            )
        });
        let output = contents(&b);
        assert!(output.contains("GPU unavailable: NVML missing"));
        assert!(output.contains("warn clock low"));
        assert_eq!(gpu_height(&g), 3);
    }

    #[test]
    fn cpu_core_history_and_cluster_titles() {
        let c = cpu_data("X925");
        let mut h = History::new(1000);
        h.core_busy.insert(5, [0.5, 1.0].into());
        let output = contents(&render(80, cpu_height(&c, false), |f, area| {
            cpu(f, area, &c, &h, &Theme::default_truecolor())
        }));
        for expected in ["X925 perf", "C5", "C6", "load 1.20 2.30 3.40", "pinned 2"] {
            assert!(output.contains(expected), "missing {expected}: {output}");
        }
        assert!(output.contains("100% C6"));
        assert!(!output.contains("%C"));
        assert!(has_braille(&output));
        assert_eq!(cpu_height(&c, false), 5);
    }

    #[test]
    fn compact_clusters_have_meters_without_arm_labels_on_other_cpus() {
        let c = cpu_data("cpu");
        let b = render(80, cpu_height(&c, true), |f, area| {
            cpu(f, area, &c, &History::default(), &Theme::off())
        });
        let cluster: String = (0..80).map(|x| b[(x, 2)].symbol()).collect();
        assert!(cluster.contains("cpu"));
        assert!(cluster.contains('■'));
        assert!(!cluster.contains("perf"));
        assert!(!cluster.contains("eff"));
        assert!(!contents(&b).contains("C5"));
    }

    #[test]
    fn narrow_cpu_falls_back_to_cluster_meter() {
        let c = cpu_data("A725");
        let output = contents(&render(24, 4, |f, area| {
            cpu(f, area, &c, &History::default(), &Theme::off())
        }));
        assert!(output.contains("A725 eff"));
        assert!(output.contains('■'));
        assert!(!output.contains("C5"));
    }

    #[test]
    fn tiny_panels_stay_inside_their_area() {
        let g = GpuPanel {
            devices: Val::Ok(vec![device()]),
        };
        let c = cpu_data("X925");
        for (width, height) in [(0, 0), (1, 1), (2, 2), (10, 3), (24, 8)] {
            let area = Rect::new(2, 2, width, height);
            let b = render(30, 12, |f, _| {
                gpu(f, area, &g, &[], &History::default(), &[], &Theme::off());
                cpu(f, area, &c, &History::default(), &Theme::off());
            });
            for y in 0..12 {
                for x in 0..30 {
                    if !area.contains((x, y).into()) {
                        assert_eq!(b[(x, y)].symbol(), " ");
                    }
                }
            }
        }
    }
}
