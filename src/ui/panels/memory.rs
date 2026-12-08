use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::model::{Alert, History, Level, Memory, Val};
use crate::ui::draw::{self, TabPos};
use crate::ui::format::{bytes, val};
use crate::ui::theme::{BoxKind, Grad, Seg, Theme};

use super::{box_level, compact_bytes, draw_alert_tabs, local_time, throughput};

pub fn memory_height(compact: bool) -> u16 {
    if compact { 6 } else { 8 }
}

fn ledger_widths(m: &Memory, width: u16) -> [u16; 7] {
    let l = &m.ledger;
    let weights = [
        u128::from(l.gpu_bytes.get().unwrap_or(0)),
        u128::from(l.apps_bytes),
        u128::from(l.shm_bytes),
        u128::from(l.kernel_bytes),
        u128::from(l.cache_bytes),
        u128::from(l.unaccounted_bytes.max(0) as u64),
        u128::from(l.free_bytes),
    ];
    // Scale overlapping positive terms, but retain the signed residual in the headroom row.
    let total: u128 = weights.iter().sum();
    if total == 0 {
        return [0; 7];
    }
    let scaled = weights.map(|v| v * u128::from(width));
    let mut widths = scaled.map(|v| (v / total) as u16);
    let mut order = [0, 1, 2, 3, 4, 5, 6];
    order.sort_by_key(|&i| std::cmp::Reverse(scaled[i] % total));
    let left = width - widths.iter().sum::<u16>();
    for &i in order.iter().take(usize::from(left)) {
        widths[i] += 1;
    }
    widths
}

fn headroom(m: &Memory, width: u16, t: &Theme) -> Line<'static> {
    let l = &m.ledger;
    let unaccounted_style =
        if u128::from(l.unaccounted_bytes.unsigned_abs()) * 20 > u128::from(m.total_bytes) {
            t.seg(Seg::Unaccounted)
                .add_modifier(ratatui::style::Modifier::BOLD)
        } else {
            t.seg(Seg::Unaccounted)
        };
    let mut spans = vec![
        Span::styled(
            format!("{}shm {} ", Seg::Shm.fill(), compact_bytes(l.shm_bytes)),
            t.seg(Seg::Shm),
        ),
        Span::styled(
            format!(
                "{}kernel {} ",
                Seg::Kernel.fill(),
                compact_bytes(l.kernel_bytes)
            ),
            t.seg(Seg::Kernel),
        ),
        Span::styled(
            format!(
                "{}unaccounted {}{}",
                Seg::Unaccounted.fill(),
                if l.unaccounted_bytes < 0 { "-" } else { "" },
                compact_bytes(l.unaccounted_bytes.unsigned_abs()),
            ),
            unaccounted_style,
        ),
        Span::styled(
            format!(
                " · available {}",
                val(&m.available_bytes, |b| compact_bytes(*b))
            ),
            t.main(),
        ),
    ];
    let oom = match m.pressure.oom_kills_since_start {
        Val::Ok(n) if n > 0 => format!(" · OOM kills {n}"),
        _ => String::new(),
    };
    if spans.iter().map(Span::width).sum::<usize>() + Line::raw(&oom).width() > usize::from(width) {
        // Keep the complete signed residual and available value ahead of ledger details.
        drop(spans.drain(..2));
        if spans.iter().map(Span::width).sum::<usize>() + Line::raw(&oom).width()
            > usize::from(width)
        {
            spans[0].content = format!(
                "{}{}{}",
                Seg::Unaccounted.fill(),
                if l.unaccounted_bytes < 0 { "-" } else { "" },
                compact_bytes(l.unaccounted_bytes.unsigned_abs()),
            )
            .into();
            spans[1].content = format!(
                " · avail {}",
                val(&m.available_bytes, |b| compact_bytes(*b))
            )
            .into();
        }
    }
    let coverage = match &l.gpu_bytes {
        Val::Unavailable(reason) => format!("GPU n/a ({reason})"),
        Val::Ok(_) if l.gpu_coverage.complete => format!(
            "NVML {}/{} ✓",
            l.gpu_coverage.visible_procs, l.gpu_coverage.total_procs,
        ),
        Val::Ok(_) => format!(
            "partial: {}",
            l.gpu_coverage.note.as_deref().unwrap_or("coverage unknown"),
        ),
    };
    let mut optional = [
        format!(
            " · free ≥{} {}",
            compact_bytes(m.large_block_bytes),
            val(&m.large_free_bytes, |b| compact_bytes(*b)),
        ),
        format!(
            " · session low {}",
            val(&m.lowest_available, |low| format!(
                "{}@{}",
                compact_bytes(low.bytes),
                local_time(low.at_unix_ms),
            )),
        ),
        if m.swap_used_bytes == 0 {
            format!(
                " · swap {}/{}",
                compact_bytes(m.swap_used_bytes),
                compact_bytes(m.swap_total_bytes),
            )
        } else {
            String::new()
        },
        format!(" · {coverage}"),
    ];
    let mut used = spans.iter().map(Span::width).sum::<usize>() + Line::raw(&oom).width();
    let mut kept = 0;
    for (index, text) in optional.iter_mut().enumerate() {
        let mut extra = Line::raw(text.as_str()).width();
        if index == 1 && used + extra > usize::from(width) {
            *text = format!(
                " · session low {}",
                val(&m.lowest_available, |low| format!(
                    "{}@{}",
                    compact_bytes(low.bytes),
                    local_time(low.at_unix_ms)
                        .chars()
                        .take(5)
                        .collect::<String>(),
                )),
            );
            extra = Line::raw(text.as_str()).width();
        }
        if used + extra > usize::from(width) {
            break;
        }
        used += extra;
        kept += 1;
    }
    for text in optional.iter().take(kept.min(3)) {
        spans.push(Span::styled(text.clone(), t.main()));
    }
    if !oom.is_empty() {
        spans.push(Span::styled(oom, t.level(Level::Crit)));
    }
    if kept == 4 {
        spans.push(Span::styled(optional[3].clone(), t.main()));
    }
    Line::from(spans)
}

pub fn memory(f: &mut Frame, area: Rect, m: &Memory, h: &History, alerts: &[&Alert], t: &Theme) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let level = box_level(m.level, alerts);
    let border = draw::btop_box("mem", BoxKind::Mem, level, t);
    let inner = border.inner(area);
    f.render_widget(border, area);
    draw_alert_tabs(f, area, alerts, t);

    let total = Line::styled(format!("{} unified", bytes(m.total_bytes)), t.title());
    let total_width = total.width() + 2;
    // Keep a blank border column between tabs; draw::tab itself only clips to the box.
    if total_width + 9 <= usize::from(area.width) {
        let total_start = usize::from(area.width) - 2 - total_width;
        draw::tab(
            f.buffer_mut(),
            area,
            true,
            TabPos::Right(0),
            total,
            t.outline(BoxKind::Mem, level),
        );
        let psi = format!(
            "PSI some {}% full {}%",
            val(&m.pressure.some_avg10, |v| format!("{v:.1}")),
            val(&m.pressure.full_avg10, |v| format!("{v:.1}")),
        );
        let pressure = if m.swap_used_bytes > 0 {
            format!(
                "{psi} · swap {}/{} ▲{} ▼{}",
                compact_bytes(m.swap_used_bytes),
                compact_bytes(m.swap_total_bytes),
                throughput(&m.pressure.swap_in_bytes_per_s),
                throughput(&m.pressure.swap_out_bytes_per_s),
            )
        } else {
            format!(
                "{psi} · swap ▲{} ▼{}",
                throughput(&m.pressure.swap_in_bytes_per_s),
                throughput(&m.pressure.swap_out_bytes_per_s),
            )
        };
        for text in [pressure, psi] {
            let content = Line::styled(text, t.main());
            let tab_width = content.width() + 2;
            let start = usize::from(area.width).saturating_sub(tab_width) / 2;
            if start >= 8 && start + tab_width < total_start {
                draw::tab(
                    f.buffer_mut(),
                    area,
                    true,
                    TabPos::Center,
                    content,
                    t.outline(BoxKind::Mem, level),
                );
                break;
            }
        }
    }
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    // Reserve the final inner row before allocating any graph space.
    let headroom_row = Rect::new(inner.x, inner.bottom() - 1, inner.width, 1);
    f.render_widget(headroom(m, inner.width, t), headroom_row);
    if inner.height < 2 {
        return;
    }
    let bar = Seg::ALL
        .into_iter()
        .zip(ledger_widths(m, inner.width))
        .map(|(seg, n)| Span::styled(seg.fill().to_string().repeat(usize::from(n)), t.seg(seg)))
        .collect::<Vec<_>>();
    f.render_widget(Line::from(bar), Rect::new(inner.x, inner.y, inner.width, 1));
    if inner.height < 3 {
        return;
    }

    let l = &m.ledger;
    let graph_height = (inner.height - 3).min(3);
    let cells = [
        (
            if l.gpu_coverage.complete {
                "GPU alloc"
            } else {
                "GPU alloc*"
            },
            l.gpu_bytes.get(),
            Seg::Gpu,
            &h.mem_gpu_frac,
            Grad::Cpu,
        ),
        (
            "anon",
            Some(l.apps_bytes),
            Seg::Apps,
            &h.mem_apps_frac,
            Grad::Available,
        ),
        (
            "cache",
            Some(l.cache_bytes),
            Seg::Cache,
            &h.mem_cache_frac,
            Grad::Cached,
        ),
        (
            "unused",
            Some(l.free_bytes),
            Seg::Free,
            &h.mem_free_frac,
            Grad::Free,
        ),
    ];
    for (i, (label, value, seg, history, gradient)) in cells.into_iter().enumerate() {
        let start = (u32::from(area.width) * i as u32 / 4) as u16;
        let end = (u32::from(area.width) * (i as u32 + 1) / 4) as u16;
        let row = Rect::new(area.x + start, inner.y + 1, end - start, 1);
        let value = value.map_or_else(
            || "n/a".into(),
            |b| {
                let pct = if m.total_bytes == 0 {
                    0.0
                } else {
                    b as f64 / m.total_bytes as f64 * 100.0
                };
                let budget = usize::from(row.width).saturating_sub(Line::raw(label).width() + 5);
                let full = format!("{} {pct:.0}%", bytes(b));
                if full.len() <= budget {
                    return full;
                }
                let compact = compact_bytes(b);
                let with_pct = format!("{compact} {pct:.0}%");
                if with_pct.len() <= budget {
                    with_pct
                } else {
                    compact
                }
            },
        );
        let label = if i == 0
            && Line::raw(label).width() + Line::raw(&value).width() + 5 > usize::from(row.width)
        {
            if l.gpu_coverage.complete {
                "GPU"
            } else {
                "GPU*"
            }
        } else {
            label
        };
        draw::divider(
            f.buffer_mut(),
            row,
            label,
            &value,
            if seg == Seg::Free {
                t.main()
            } else {
                t.seg(seg)
            },
            t.outline(BoxKind::Mem, level),
            (
                if i == 0 { '├' } else { '─' },
                if i == 3 { '┤' } else { '─' },
            ),
            t,
        );
        if graph_height == 0 || row.width < 3 {
            continue;
        }
        let graph = Rect::new(row.x + 1, row.y + 1, row.width - 2, graph_height);
        if graph_height == 1 {
            draw::mini_graph(f.buffer_mut(), graph, history, gradient, t);
        } else {
            draw::graph(f.buffer_mut(), graph, history, gradient, false, t);
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::Modifier;

    use super::*;
    use crate::model::{GpuCoverage, Ledger, LowWater, MemPressure};

    fn sample() -> Memory {
        Memory {
            total_bytes: 128 << 30,
            ledger: Ledger {
                gpu_bytes: Val::Ok(64 << 30),
                gpu_coverage: GpuCoverage {
                    visible_procs: 1,
                    total_procs: 1,
                    complete: true,
                    note: None,
                },
                apps_bytes: 16 << 30,
                shm_bytes: 2 << 30,
                kernel_bytes: 2 << 30,
                cache_bytes: 16 << 30,
                unaccounted_bytes: 4 << 30,
                free_bytes: 24 << 30,
            },
            available_bytes: Val::Ok(40 << 30),
            large_free_bytes: Val::Ok(16 << 30),
            large_block_bytes: 4 << 20,
            lowest_available: Val::Ok(LowWater {
                bytes: 32 << 30,
                at_unix_ms: 0,
            }),
            swap_total_bytes: 16 << 30,
            swap_used_bytes: 0,
            pressure: MemPressure {
                some_avg10: Val::Ok(0.1),
                full_avg10: Val::Ok(0.0),
                swap_in_bytes_per_s: Val::Ok(0.0),
                swap_out_bytes_per_s: Val::Ok(0.0),
                major_faults_per_s: Val::Ok(0.0),
                oom_kills_since_start: Val::Ok(0),
            },
            level: Level::Ok,
        }
    }

    fn render(width: u16, height: u16, m: &Memory, alerts: &[&Alert]) -> Buffer {
        render_with_theme(width, height, m, alerts, &Theme::off())
    }

    fn render_with_theme(
        width: u16,
        height: u16,
        m: &Memory,
        alerts: &[&Alert],
        t: &Theme,
    ) -> Buffer {
        let mut h = History::default();
        for series in [
            &mut h.mem_gpu_frac,
            &mut h.mem_apps_frac,
            &mut h.mem_cache_frac,
            &mut h.mem_free_frac,
        ] {
            series.extend([1.0; 128]);
        }
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|f| memory(f, f.area(), m, &h, alerts, t))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn row(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn ledger_fills_the_inner_width_with_distinct_uncolored_glyphs() {
        for width in [80, 200] {
            let buffer = render(width, 8, &sample(), &[]);
            let bar: String = (1..width - 1).map(|x| buffer[(x, 1)].symbol()).collect();
            assert_eq!(bar.chars().count(), usize::from(width - 2));
            assert!(
                bar.chars()
                    .all(|c| Seg::ALL.iter().any(|seg| c == seg.fill()))
            );
            for seg in Seg::ALL {
                assert!(bar.contains(seg.fill()), "missing {}", seg.label());
            }
        }
    }

    #[test]
    fn ledger_rounding_preserves_overlap_and_unknown_gpu() {
        let mut m = sample();
        for width in 0..100 {
            assert_eq!(ledger_widths(&m, width).iter().sum::<u16>(), width);
        }
        m.ledger.unaccounted_bytes = -(8 << 30);
        m.ledger.gpu_bytes = Val::na("query failed");
        assert_eq!(ledger_widths(&m, 78)[0], 0);
        assert_eq!(ledger_widths(&m, 78)[5], 0);
        assert_eq!(ledger_widths(&m, 78).iter().sum::<u16>(), 78);
        let line = headroom(&m, 78, &Theme::off());
        assert!(line.to_string().contains("?unaccounted -8.0G"));
        assert!(
            line.spans
                .iter()
                .find(|span| span.content.contains("unaccounted"))
                .unwrap()
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn divider_and_graphs_have_four_named_cells() {
        let buffer = render(200, 8, &sample(), &[]);
        let divider = row(&buffer, 2);
        assert_eq!(buffer[(0, 2)].symbol(), "├");
        assert_eq!(buffer[(199, 2)].symbol(), "┤");
        for label in ["GPU alloc", "anon", "cache", "unused"] {
            assert!(divider.contains(label));
        }
        for x in [1, 51, 101, 151] {
            for y in 3..6 {
                assert!(
                    buffer[(x, y)]
                        .symbol()
                        .chars()
                        .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
                );
            }
        }
    }

    #[test]
    fn unused_label_and_value_are_readable_without_brightening_the_bar() {
        let t = Theme::default_truecolor();
        let buffer = render_with_theme(200, 8, &sample(), &[], &t);
        let divider = row(&buffer, 2);
        let unused = divider[..divider.find("unused").unwrap()].chars().count() as u16;
        let cache = divider[..divider.find("cache").unwrap()].chars().count() as u16;
        // The divider uses the same title styling for every measured label.
        assert_eq!(buffer[(unused, 2)].style(), buffer[(cache, 2)].style());
        assert_eq!(buffer[(unused, 2)].fg, t.title().fg.unwrap());
        let value = (150..199)
            .find(|&x| buffer[(x, 2)].symbol() == "2")
            .unwrap();
        assert_eq!(buffer[(value, 2)].fg, t.main().fg.unwrap());
        assert_ne!(buffer[(value, 2)].fg, t.seg(Seg::Free).fg.unwrap());
        let free = (1..199).find(|&x| buffer[(x, 1)].symbol() == "·").unwrap();
        assert_eq!(buffer[(free, 1)].fg, t.seg(Seg::Free).fg.unwrap());
    }

    #[test]
    fn residual_is_neutral_with_bold_emphasis_only_above_five_percent() {
        let t = Theme::default_truecolor();
        let mut m = sample();
        for (residual, bold) in [(4 << 30, false), (8 << 30, true), (-(8 << 30), true)] {
            m.ledger.unaccounted_bytes = residual;
            let line = headroom(&m, 300, &t);
            let span = line
                .spans
                .iter()
                .find(|span| span.content.contains("unaccounted"))
                .unwrap();
            assert_eq!(span.style.fg, t.graph_text().fg);
            assert_ne!(span.style.fg, t.hi().fg);
            assert_eq!(span.style.add_modifier.contains(Modifier::BOLD), bold);
            if residual > 0 {
                let buffer = render_with_theme(200, 8, &m, &[], &t);
                let x = (1..199).find(|&x| buffer[(x, 1)].symbol() == "?").unwrap();
                assert_eq!(buffer[(x, 1)].fg, t.graph_text().fg.unwrap());
            }
        }
    }

    #[test]
    fn narrow_divider_retains_a_value_in_every_cell() {
        for width in [64, 80, 120, 200] {
            for complete in [true, false] {
                let mut m = sample();
                m.ledger.gpu_coverage.complete = complete;
                let buffer = render(width, 8, &m, &[]);
                let gpu_label = match (width < 80, complete) {
                    (true, true) => "GPU",
                    (true, false) => "GPU*",
                    (false, true) => "GPU alloc",
                    (false, false) => "GPU alloc*",
                };
                for (i, (label, value)) in [
                    (gpu_label, 64 << 30),
                    ("anon", 16 << 30),
                    ("cache", 16 << 30),
                    ("unused", 24 << 30),
                ]
                .into_iter()
                .enumerate()
                {
                    let start = width * i as u16 / 4;
                    let end = width * (i as u16 + 1) / 4;
                    let cell: String = (start..end).map(|x| buffer[(x, 2)].symbol()).collect();
                    assert!(cell.contains(label), "{width} cols: missing {label}");
                    assert!(
                        cell.contains(&bytes(value).replace(' ', "─"))
                            || cell.contains(&compact_bytes(value)),
                        "{width} cols: {label} lost its value: {cell}"
                    );
                    assert_eq!(cell.chars().count(), usize::from(end - start));
                    if width == 64 {
                        assert!(!cell.contains('%'));
                    }
                }
            }
        }
    }

    #[test]
    fn headroom_survives_compact_and_short_layouts() {
        for width in [80, 200] {
            for height in [4, 5, 6, 8] {
                let buffer = render(width, height, &sample(), &[]);
                let last = row(&buffer, height - 2);
                for required in ["shm", "kernel", "unaccounted", "available"] {
                    assert!(
                        last.contains(required),
                        "{width}x{height}: missing {required}"
                    );
                }
                if height == 6 {
                    assert!(
                        row(&buffer, 3)
                            .chars()
                            .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
                    );
                }
            }
        }
        let mut m = sample();
        m.pressure.oom_kills_since_start = Val::Ok(2);
        let short = headroom(&m, 78, &Theme::off()).to_string();
        assert!(short.contains("OOM kills 2"));
        assert!(!short.contains("free ≥"));
        let wide = headroom(&m, 300, &Theme::off()).to_string();
        for optional in ["free ≥4M 16.0G", "session low", "swap", "NVML 1/1"] {
            assert!(wide.contains(optional));
        }
        m.large_block_bytes = 64 << 20;
        assert!(
            headroom(&m, 300, &Theme::off())
                .to_string()
                .contains("free ≥64M 16.0G")
        );
    }

    #[test]
    fn partial_and_unavailable_gpu_are_not_reported_as_zero() {
        let mut m = sample();
        m.ledger.gpu_coverage.complete = false;
        m.ledger.gpu_coverage.note = Some("one unknown allocation".into());
        assert!(row(&render(200, 8, &m, &[]), 2).contains("GPU alloc*"));
        assert!(
            headroom(&m, 300, &Theme::off())
                .to_string()
                .contains("partial: one unknown allocation")
        );
        m.ledger.gpu_bytes = Val::na("NVML missing");
        assert!(row(&render(200, 8, &m, &[]), 2).contains("n/a"));
        assert!(
            headroom(&m, 300, &Theme::off())
                .to_string()
                .contains("GPU n/a (NVML missing)")
        );
    }

    #[test]
    fn alert_uses_the_bottom_border_and_pressure_uses_top_tabs() {
        let alert = Alert {
            level: Level::Warn,
            source: "memory".into(),
            message: "memory low".into(),
        };
        let buffer = render(200, 8, &sample(), &[&alert]);
        assert!(row(&buffer, 7).contains("warn memory low"));
        let top = row(&buffer, 0);
        for text in [
            "mem",
            "128 GiB unified",
            "PSI some 0.1% full 0.0%",
            "swap ▲",
        ] {
            assert!(top.contains(text));
        }
        assert!(row(&render(80, 8, &sample(), &[]), 0).contains("mem"));
    }

    #[test]
    fn occupied_swap_is_in_the_header_once_even_when_traffic_is_zero() {
        let mut m = sample();
        m.swap_used_bytes = 779 << 20;
        for width in [120, 200, 300] {
            let buffer = render(width, 8, &m, &[]);
            let top = row(&buffer, 0);
            assert!(top.contains("swap 779M/16.0G ▲0 B/s ▼0 B/s"), "{top}");
            assert!(!row(&buffer, 6).contains("swap"));
            let panel = (0..8).map(|y| row(&buffer, y)).collect::<String>();
            assert_eq!(panel.matches("swap").count(), 1);
        }
        m.swap_used_bytes = 0;
        assert!(row(&render(200, 8, &m, &[]), 0).contains("swap ▲0 B/s ▼0 B/s"));
        assert!(
            headroom(&m, 300, &Theme::off())
                .to_string()
                .contains("swap 0B/16.0G")
        );
    }

    #[test]
    fn minimum_width_keeps_signed_residual_and_available_complete() {
        let mut m = sample();
        for residual in [4 << 30, -(4 << 30)] {
            m.ledger.unaccounted_bytes = residual;
            for height in [3, 6, 12] {
                let buffer = render(40, height, &m, &[]);
                let last = row(&buffer, height - 2);
                let signed = if residual < 0 { "-4.0G" } else { "4.0G" };
                assert!(last.contains(&format!("?unaccounted {signed}")), "{last}");
                assert!(last.contains("available 40.0G"), "{last}");
            }
        }
    }

    #[test]
    fn minimum_width_keeps_headroom_values_with_oom_count() {
        let mut m = sample();
        m.pressure.oom_kills_since_start = Val::Ok(2);
        for residual in [4 << 30, -(4 << 30)] {
            m.ledger.unaccounted_bytes = residual;
            let last = row(&render(40, 6, &m, &[]), 4);
            let signed = if residual < 0 { "-4.0G" } else { "4.0G" };
            assert!(last.contains(&format!("?{signed}")), "{last}");
            assert!(last.contains("avail 40.0G"), "{last}");
            assert!(last.contains("OOM kills 2"), "{last}");
        }
    }

    #[test]
    fn low_water_time_uses_seconds_only_when_they_fit() {
        let mut m = sample();
        m.lowest_available = Val::Ok(LowWater {
            bytes: 32 << 30,
            at_unix_ms: 37_000,
        });
        let t = Theme::off();
        let full = format!("session low 32.0G@{}", local_time(37_000));
        let wide = headroom(&m, 300, &t).to_string();
        assert!(wide.contains(&full), "{wide}");
        let short = format!(
            "session low 32.0G@{}",
            local_time(37_000).chars().take(5).collect::<String>()
        );
        let end = Line::raw(&wide[..wide.find(&full).unwrap() + full.len()]).width();
        for width in [end - 3, end - 1] {
            let line = headroom(&m, width as u16, &t).to_string();
            assert!(line.contains(&short), "{line}");
            assert!(!line.contains(&full), "{line}");
            assert!(Line::raw(line).width() <= width);
        }
    }

    #[test]
    fn tiny_and_offset_areas_stay_inside_the_panel() {
        let m = sample();
        assert_eq!(memory_height(false), 8);
        assert_eq!(memory_height(true), 6);
        let mut terminal = Terminal::new(TestBackend::new(30, 12)).unwrap();
        for area in [
            Rect::new(0, 0, 0, 0),
            Rect::new(3, 2, 10, 3),
            Rect::new(3, 2, 20, 8),
        ] {
            terminal
                .draw(|f| {
                    f.buffer_mut()
                        .set_string(0, 0, "untouched", ratatui::style::Style::default());
                    memory(f, area, &m, &History::default(), &[], &Theme::off());
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert!(row(buffer, 0).starts_with("untouched"));
            for y in 1..12 {
                for x in 0..30 {
                    if x < area.x || x >= area.right() || y < area.y || y >= area.bottom() {
                        assert_eq!(buffer[(x, y)].symbol(), " ");
                    }
                }
            }
        }
    }
}
