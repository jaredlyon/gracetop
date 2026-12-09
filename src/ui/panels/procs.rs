//! Process and inference-engine rows in btop's visual style.

use std::cmp::Ordering;
use std::collections::VecDeque;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::model::{Alert, Engine, History, Level, Process, Val};

use super::{box_level, compact_bytes, draw_alert_tabs, integer, rounded};
use crate::ui::draw::{TabPos, autoscale, btop_box, meter, mini_graph, tab, visible_samples};
use crate::ui::format::{ProcView, SortKey, bytes, val};
use crate::ui::theme::{BoxKind, Grad, Seg, Theme};

pub fn engines_height(e: &[Engine]) -> u16 {
    if e.is_empty() {
        0
    } else {
        e.len().saturating_add(2).min(usize::from(u16::MAX)) as u16
    }
}

/// Append a whole piece without clipping its value or unit.
fn engine_piece(f: &mut Frame, row: Rect, x: &mut u16, text: String, style: Style) -> bool {
    let line = Line::styled(text, style);
    let width = line.width();
    if width > usize::from(row.right().saturating_sub(*x)) {
        return false;
    }
    let width = width as u16;
    f.render_widget(Paragraph::new(line), Rect::new(*x, row.y, width, 1));
    *x += width;
    true
}

pub fn engines(f: &mut Frame, area: Rect, e: &[Engine], h: &History, t: &Theme) {
    if e.is_empty() || area.width < 3 || area.height < 2 {
        return;
    }
    let border = btop_box("engines", BoxKind::Engines, Level::Ok, t);
    let inner = border.inner(area);
    f.render_widget(border, area);
    let empty = VecDeque::new();
    for (i, engine) in e.iter().take(usize::from(inner.height)).enumerate() {
        let row = Rect::new(inner.x, inner.y + i as u16, inner.width, 1);
        if engine.kind == "ollama" {
            let models = engine
                .loaded_models
                .iter()
                .map(|m| format!("{} {}", m.name, bytes(m.size_bytes)))
                .collect::<Vec<_>>()
                .join(", ");
            let state = if models.is_empty() {
                "idle".into()
            } else {
                format!("loaded: {models}")
            };
            let container = engine
                .container
                .as_ref()
                .map(|c| format!(" [{c}]"))
                .unwrap_or_default();
            f.render_widget(
                Paragraph::new(format!("ollama:{} {state}{container}", engine.port))
                    .style(t.main()),
                row,
            );
            continue;
        }

        let legacy = engine.kind == "comfyui";
        let prefix = format!(
            "{}:{}{}",
            engine.kind,
            engine.port,
            if legacy { " " } else { "" }
        );
        let prefix_width = Line::from(prefix.as_str()).width();
        f.render_widget(Paragraph::new(prefix).style(t.main()), row);
        if prefix_width >= usize::from(row.width) {
            continue;
        }
        let mut x = row.x + prefix_width as u16;
        if let (
            Val::Unavailable(reason),
            Val::Unavailable(waiting),
            Val::Unavailable(kv),
            Val::Unavailable(prompt),
            Val::Unavailable(generation),
        ) = (
            &engine.running,
            &engine.waiting,
            &engine.kv_cache_pct,
            &engine.prompt_tokens_per_s,
            &engine.gen_tokens_per_s,
        ) && reason == waiting
            && reason == kv
            && reason == prompt
            && reason == generation
            && !matches!(reason.as_str(), "not supported" | "warming up")
        {
            let mut text = String::new();
            if !legacy && let Some(model) = &engine.model {
                text.push(' ');
                text.push_str(model);
            }
            text.push_str("  metrics off: ");
            text.push_str(reason);
            if let Some(container) = &engine.container {
                text.push_str(" [");
                text.push_str(container);
                text.push(']');
            }
            f.render_widget(
                Paragraph::new(text).style(t.main()),
                Rect::new(x, row.y, row.right() - x, 1),
            );
            continue;
        }
        let run = format!(
            "  run {} wait {}",
            integer(&engine.running),
            integer(&engine.waiting)
        );
        let run_width = Line::from(run.as_str()).width();
        let kv = engine.kv_cache_pct.get();
        let kv_suffix = kv.map(|kv| format!(" {kv:.0}%"));
        let kv_width = kv_suffix
            .as_ref()
            .map_or(8, |suffix| 5 + 10 + Line::from(suffix.as_str()).width());
        let mut available = usize::from(row.right() - x);
        let show_run = !legacy && run_width <= available;
        if show_run {
            available -= run_width;
        }
        let show_kv = kv_width <= available;
        if show_kv {
            available -= kv_width;
        }
        let show_run = if legacy {
            show_kv && run_width <= available
        } else {
            show_run
        };
        if legacy && show_run {
            available -= run_width;
        }
        let container = engine
            .container
            .as_deref()
            .filter(|_| !legacy)
            .map(|container| {
                if container.chars().count() > 12 {
                    format!("  [{container:.11}…]")
                } else {
                    format!("  [{container}]")
                }
            });
        let show_container = container
            .as_ref()
            .is_some_and(|text| Line::from(text.as_str()).width() <= available);
        if show_container {
            available -= Line::from(container.as_deref().unwrap()).width();
        }
        let model = engine
            .model
            .as_deref()
            .filter(|_| !legacy && available >= 8);
        let model_width = model.map_or(0, |model| 1 + Line::from(model).width());
        let rate = format!(" {} tok/s", rounded(&engine.gen_tokens_per_s));
        let rate_width = 2 + 16 + Line::from(rate.as_str()).width();
        let show_rate = (!legacy || show_run)
            && rate_width
                + if model.is_some() {
                    model_width.min(8)
                } else {
                    0
                }
                <= available;
        if show_rate {
            available -= rate_width;
        }
        if let Some(model) = model {
            let width = model_width.min(available);
            engine_piece(f, row, &mut x, " ".into(), t.main());
            let truncated = width < model_width;
            let text_width = (width - 1 - usize::from(truncated)) as u16;
            f.render_widget(
                Paragraph::new(model).style(t.main()),
                Rect::new(x, row.y, text_width, 1),
            );
            x += text_width;
            if truncated {
                engine_piece(f, row, &mut x, "…".into(), t.main());
            }
        }
        if show_kv {
            if let Some(kv) = kv {
                engine_piece(f, row, &mut x, "  KV ".into(), t.main());
                meter(
                    f.buffer_mut(),
                    Rect::new(x, row.y, 10, 1),
                    kv / 100.0,
                    Grad::Used,
                    t,
                );
                x += 10;
                engine_piece(f, row, &mut x, kv_suffix.unwrap(), t.grad(Grad::Used, kv));
            } else {
                engine_piece(f, row, &mut x, "  KV n/a".into(), t.inactive());
            }
        }
        if show_run {
            engine_piece(f, row, &mut x, run, t.main());
        }
        if show_container {
            engine_piece(f, row, &mut x, container.unwrap(), t.main());
        }
        if !show_rate {
            continue;
        }
        x += 2;
        let samples = h
            .engine_gen_tps
            .get(&(engine.port, engine.kind.clone()))
            .unwrap_or(&empty);
        let (samples, _) = autoscale(samples, visible_samples(16, t), 1.0);
        mini_graph(
            f.buffer_mut(),
            Rect::new(x, row.y, 16, 1),
            &samples,
            Grad::Download,
            t,
        );
        x += 16;
        engine_piece(f, row, &mut x, rate, t.main());
        if legacy && let Some(container) = &engine.container {
            engine_piece(f, row, &mut x, format!("  [{container}]"), t.main());
        }
    }
}

fn visible_processes<'a>(p: &'a [Process], view: &ProcView) -> Vec<&'a Process> {
    let filter = view.filter.to_lowercase();
    let mut rows = p
        .iter()
        .filter(|p| {
            filter.is_empty()
                || [
                    p.name.as_str(),
                    p.cmd.as_str(),
                    p.user.as_str(),
                    p.container
                        .as_ref()
                        .and_then(|c| c.name.as_deref())
                        .unwrap_or(""),
                    p.engine.as_deref().unwrap_or(""),
                ]
                .iter()
                .any(|field| field.to_lowercase().contains(&filter))
        })
        .collect::<Vec<_>>();
    rows.sort_unstable_by(|a, b| {
        let order = match view.sort {
            SortKey::Footprint => b.footprint_bytes.cmp(&a.footprint_bytes),
            SortKey::Rss => b.rss_bytes.cmp(&a.rss_bytes),
            SortKey::Pid => a.pid.cmp(&b.pid),
            SortKey::Gpu => b
                .gpu_bytes
                .as_ref()
                .and_then(Val::get)
                .cmp(&a.gpu_bytes.as_ref().and_then(Val::get))
                .then_with(|| b.gpu_bytes.is_some().cmp(&a.gpu_bytes.is_some())),
            SortKey::Cpu => match (a.cpu_pct.get(), b.cpu_pct.get()) {
                (Some(a), Some(b)) => b.total_cmp(&a),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            },
        };
        order.then_with(|| a.pid.cmp(&b.pid))
    });
    rows
}

fn cpu_sample(value: f64) -> f64 {
    if (0.001..0.05).contains(&value) {
        0.05
    } else {
        value.min(1.0)
    }
}

fn process_base_name(process: &Process) -> &str {
    if process.name.chars().count() == 15 {
        let argv0 = process
            .cmd
            .split_once(' ')
            .map_or(process.cmd.as_str(), |(name, _)| name);
        if argv0.starts_with(&process.name) {
            return argv0;
        }
    }
    &process.name
}

fn identity_cell(f: &mut Frame, cell: Rect, text: &str, tail: &str, style: Style) {
    if Line::from(text).width() <= usize::from(cell.width) {
        f.render_widget(Paragraph::new(text).style(style), cell);
    } else if cell.width > 0 {
        let tail_width = Line::from(tail).width();
        let tail = if tail_width < usize::from(cell.width) {
            tail
        } else {
            ""
        };
        let suffix = format!("…{tail}");
        let suffix_width = Line::from(suffix.as_str()).width() as u16;
        let head_width = cell.width - suffix_width;
        f.render_widget(
            Paragraph::new(text).style(style),
            Rect::new(cell.x, cell.y, head_width, 1),
        );
        f.render_widget(
            Paragraph::new(suffix).style(style),
            Rect::new(cell.x + head_width, cell.y, suffix_width, 1),
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn processes(
    f: &mut Frame,
    area: Rect,
    p: &[Process],
    view: &ProcView,
    h: &History,
    alerts: &[&Alert],
    ncores: usize,
    t: &Theme,
) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let level = box_level(Level::Ok, alerts);
    let border = btop_box("proc", BoxKind::Proc, level, t);
    let inner = border.inner(area);
    f.render_widget(border, area);
    let sort = Line::from(vec![
        Span::styled("s", t.hi()),
        Span::styled(format!("ort:{}", view.sort.label()), t.main()),
    ]);
    if let Some(sort_area) = tab(
        f.buffer_mut(),
        area,
        true,
        TabPos::Left(7),
        sort,
        t.outline(BoxKind::Proc, level),
    ) {
        tab(
            f.buffer_mut(),
            area,
            true,
            TabPos::Left(sort_area.right().saturating_sub(area.x + 2) + 1),
            Line::from(vec![
                Span::styled("/", t.hi()),
                Span::styled(
                    format!(
                        " filter:{}{}",
                        view.filter,
                        if view.editing_filter { "▏" } else { "" }
                    ),
                    t.main(),
                ),
            ]),
            t.outline(BoxKind::Proc, level),
        );
    }
    draw_alert_tabs(f, area, alerts, t);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let mut rows = visible_processes(p, view);
    rows.truncate(usize::from(inner.height.saturating_sub(1)));
    let cpu_divisor = if view.per_core {
        1.0
    } else {
        ncores.max(1) as f64
    };
    let format_bytes: fn(u64) -> String = if inner.width < 88 {
        compact_bytes
    } else {
        bytes
    };
    let mut shown = [
        true,
        true,
        true,
        true,
        true,
        true,
        area.width >= 100,
        true,
        area.width >= 90,
        true,
        true,
        true,
    ];
    let mut widths = [7, 9, 8, 6, 5, 5, 9, 5, 9, 9, 13, 0];
    for process in &rows {
        widths[0] = widths[0].max((process.pid.max(1).ilog10() + 1) as u16);
        widths[3] = widths[3]
            .max(val(&process.cpu_pct, |v| format!("{:.1}", v / cpu_divisor)).len() as u16);
        for (index, value) in [
            (5, process.rss_bytes),
            (6, process.peak_rss_bytes),
            (
                7,
                process.gpu_bytes.as_ref().and_then(Val::get).unwrap_or(0),
            ),
            (8, process.peak_gpu_bytes.unwrap_or(0)),
            (9, process.footprint_bytes),
        ] {
            widths[index] = widths[index].max(format_bytes(value).len() as u16);
        }
    }
    let used = |widths: &[u16; 12], shown: &[bool; 12]| {
        widths
            .iter()
            .zip(shown)
            .filter(|(_, show)| **show)
            .map(|(width, _)| width + 1)
            .sum::<u16>()
            .saturating_sub(1)
    };
    // Omit optional columns before allowing fixed identity/value columns to shrink.
    for index in [11, 10, 1, 6, 8, 4, 9, 5, 7] {
        if used(&widths, &shown) <= inner.width {
            break;
        }
        shown[index] = false;
    }
    widths[2] = widths[2].saturating_sub(used(&widths, &shown).saturating_sub(inner.width));
    shown[2] = widths[2] > 0;
    for index in [3, 0] {
        if used(&widths, &shown) > inner.width {
            shown[index] = false;
        }
    }
    let spare = inner.width.saturating_sub(used(&widths, &shown));
    if shown[2] {
        widths[2] += spare.min(22 - widths[2]);
    }
    widths[11] = inner.width.saturating_sub(used(&widths, &shown));
    shown[11] &= widths[11] > 0;
    let columns = Layout::horizontal(
        widths
            .into_iter()
            .zip(shown)
            .filter_map(|(width, shown)| shown.then_some(Constraint::Length(width))),
    )
    .spacing(1)
    .split(Rect::new(inner.x, inner.y, inner.width, 1));
    let headings = [
        "PID",
        "USER",
        "NAME",
        "CPU%",
        "",
        "RSS",
        "SESS PEAK",
        "GPU",
        "SESS PEAK",
        "FOOTPRINT",
        "HINT",
        "CMD",
    ];
    for (heading, cell) in headings
        .into_iter()
        .zip(shown)
        .filter_map(|(heading, shown)| shown.then_some(heading))
        .zip(columns.iter())
    {
        f.render_widget(Paragraph::new(heading).style(t.title()), *cell);
    }

    let format_gpu = |value: &Val<u64>| val(value, |v| format_bytes(*v));
    let max_footprint = rows
        .iter()
        .map(|p| p.footprint_bytes)
        .max()
        .unwrap_or(0)
        .max(1) as f64;
    let fade_denominator = rows.len().saturating_sub(1).max(1) as f64;
    let empty = VecDeque::new();
    for (i, process) in rows.iter().enumerate() {
        let base = t.fade(i as f64 / fade_denominator * 0.6);
        let y = inner.y + 1 + i as u16;
        let base_name = process_base_name(process);
        let rank = if base_name.ends_with(|c: char| c.is_ascii_digit()) {
            let start = base_name.char_indices().rev().nth(2).map_or(0, |(i, _)| i);
            &base_name[start..]
        } else {
            ""
        };
        let mut name = base_name.to_owned();
        if let Some(engine) = &process.engine
            && !base_name.to_lowercase().contains(engine)
        {
            name.push_str(&format!(" {engine}"));
        }
        if let Some(container) = &process.container {
            name.push_str(&format!(
                " [{}]",
                container.name.as_deref().unwrap_or(&container.id)
            ));
        }
        let cells = [
            (process.pid.to_string(), base),
            (process.user.clone(), base),
            (name, base),
            (
                val(&process.cpu_pct, |v| format!("{:.1}", v / cpu_divisor)),
                process
                    .cpu_pct
                    .get()
                    .map(|v| t.grad(Grad::Process, (v / cpu_divisor).min(100.0)))
                    .unwrap_or(base),
            ),
            (String::new(), base),
            (
                format_bytes(process.rss_bytes),
                t.grad(
                    Grad::Process,
                    process.rss_bytes as f64 / max_footprint * 100.0,
                ),
            ),
            (format_bytes(process.peak_rss_bytes), base),
            (
                process
                    .gpu_bytes
                    .as_ref()
                    .map(format_gpu)
                    .unwrap_or_default(),
                t.seg(Seg::Gpu),
            ),
            (
                process.peak_gpu_bytes.map(format_bytes).unwrap_or_default(),
                t.seg(Seg::Gpu),
            ),
            (
                format_bytes(process.footprint_bytes),
                t.grad(
                    Grad::Process,
                    process.footprint_bytes as f64 / max_footprint * 100.0,
                ),
            ),
            (process.hints.join(", "), t.level(Level::Warn)),
            (process.cmd.clone(), base),
        ];
        for ((index, (text, style)), cell) in cells
            .into_iter()
            .enumerate()
            .zip(shown)
            .filter_map(|(cell, shown)| shown.then_some(cell))
            .zip(columns.iter())
        {
            let cell = Rect::new(cell.x, y, cell.width, 1);
            if index == 4 {
                let samples = h
                    .proc_cpu
                    .get(&(process.pid, process.start_ticks))
                    .unwrap_or(&empty);
                let adjusted;
                let samples = if samples.iter().any(|v| cpu_sample(*v / cpu_divisor) != *v) {
                    adjusted = samples
                        .iter()
                        .map(|v| cpu_sample(*v / cpu_divisor))
                        .collect();
                    &adjusted
                } else {
                    samples
                };
                mini_graph(f.buffer_mut(), cell, samples, Grad::Process, t);
            } else if index == 1 || index == 2 {
                let tail = if index == 2
                    && Line::from(base_name).width() > usize::from(cell.width.saturating_sub(1))
                {
                    rank
                } else {
                    ""
                };
                identity_cell(f, cell, &text, tail, style);
            } else {
                f.render_widget(Paragraph::new(text).style(style), cell);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Container, LoadedModel};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;

    fn process(pid: u32, name: &str, gpu: Option<Val<u64>>, cpu: Val<f64>, rss: u64) -> Process {
        Process {
            pid,
            start_ticks: 1,
            user: "user".into(),
            name: name.into(),
            cmd: format!("/bin/{name}"),
            cpu_pct: cpu,
            rss_bytes: rss,
            anon_bytes: rss,
            footprint_bytes: rss + gpu.as_ref().and_then(Val::get).unwrap_or(0),
            gpu_bytes: gpu,
            peak_rss_bytes: rss,
            peak_gpu_bytes: None,
            container: None,
            engine: None,
            hints: Vec::new(),
        }
    }

    fn engine(kind: &str) -> Engine {
        Engine {
            kind: kind.into(),
            port: 8000,
            model: Some("test-model".into()),
            running: Val::Ok(2),
            waiting: Val::Ok(1),
            kv_cache_pct: Val::Ok(50.0),
            prompt_tokens_per_s: Val::Ok(10.0),
            gen_tokens_per_s: Val::Ok(42.0),
            loaded_models: Vec::new(),
            pid: None,
            container: Some("inference".into()),
        }
    }

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn narrow_process_tables_keep_complete_pids_and_memory_units() {
        let p = [
            process(
                3_232_763,
                "worker-a",
                Some(Val::Ok(77_202_037_145)),
                Val::Ok(20.0),
                2 << 30,
            ),
            process(
                3_232_764,
                "worker-b",
                Some(Val::Ok(77_202_037_145)),
                Val::Ok(10.0),
                2 << 30,
            ),
            process(
                3_232_765,
                "worker-c",
                Some(Val::Ok(77_202_037_145)),
                Val::Ok(5.0),
                2 << 30,
            ),
        ];
        for (width, height) in [(60, 20), (40, 12)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|f| {
                    processes(
                        f,
                        f.area(),
                        &p,
                        &ProcView::default(),
                        &History::default(),
                        &[],
                        20,
                        &Theme::off(),
                    )
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            let headings = row(buf, 1);
            for (i, process) in p.iter().enumerate() {
                let rendered = row(buf, i as u16 + 2);
                assert_eq!(
                    rendered.trim_start_matches('│').split_whitespace().next(),
                    Some(process.pid.to_string().as_str()),
                    "{rendered}"
                );
                assert!(rendered.contains(&process.name), "{rendered}");
                for (heading, value) in [("GPU", "71.9G"), ("RSS", "2.0G")] {
                    if headings.split_whitespace().any(|s| s == heading) {
                        assert!(rendered.contains(value), "{rendered}");
                    }
                }
            }
        }
    }

    #[test]
    fn process_identity_clipping_marks_user_and_preserves_worker_rank() {
        let mut p = process(7, "VLLM::Worker_TP", None, Val::Ok(0.0), 0);
        p.cmd = "VLLM::Worker_TP0 --worker".into();
        p.user = "example-operator".into();
        p.engine = Some("vllm".into());
        p.container = Some(Container {
            id: "abcdef".into(),
            name: Some("example-container".into()),
        });
        for (width, name) in [(101, "VLLM::W…TP0"), (112, "VLLM::Worker_TP0 [exa…")] {
            let mut terminal = Terminal::new(TestBackend::new(width, 5)).unwrap();
            terminal
                .draw(|f| {
                    processes(
                        f,
                        f.area(),
                        std::slice::from_ref(&p),
                        &ProcView::default(),
                        &History::default(),
                        &[],
                        20,
                        &Theme::off(),
                    )
                })
                .unwrap();
            let rendered = row(terminal.backend().buffer(), 2);
            assert!(rendered.contains(name), "{rendered}");
            assert!(rendered.contains("example-…"), "{rendered}");
        }
    }

    #[test]
    fn exact_width_process_names_keep_distinct_ranks_when_suffixes_overflow() {
        let mut p = [
            process(7, "worker00", Some(Val::Ok(4 << 30)), Val::Ok(0.0), 2 << 30),
            process(8, "worker01", Some(Val::Ok(4 << 30)), Val::Ok(0.0), 2 << 30),
        ];
        for with_container in [false, true] {
            for process in &mut p {
                process.container = with_container.then(|| Container {
                    id: "abcdef".into(),
                    name: Some("inference".into()),
                });
            }
            let mut terminal = Terminal::new(TestBackend::new(101, 5)).unwrap();
            terminal
                .draw(|f| {
                    processes(
                        f,
                        f.area(),
                        &p,
                        &ProcView::default(),
                        &History::default(),
                        &[],
                        20,
                        &Theme::off(),
                    )
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            let headings = row(buf, 1);
            let name_start = headings.find("NAME").unwrap();
            assert_eq!(headings.find("CPU%").unwrap() - name_start, 9);
            let name_x = headings[..name_start].chars().count();
            let expected = if with_container {
                ["work…r00", "work…r01"]
            } else {
                ["worker00", "worker01"]
            };
            for (i, expected) in expected.into_iter().enumerate() {
                let name: String = row(buf, i as u16 + 2)
                    .chars()
                    .skip(name_x)
                    .take(8)
                    .collect();
                assert_eq!(name, expected);
            }
        }
    }

    #[test]
    fn process_base_name_only_expands_matching_truncated_comm() {
        let mut p = process(7, "VLLM::Worker_TP", None, Val::Ok(0.0), 0);
        for (cmd, expected) in [
            ("VLLM::Worker_TP1 --worker", "VLLM::Worker_TP1"),
            ("/bin/python worker.py", "VLLM::Worker_TP"),
            ("", "VLLM::Worker_TP"),
        ] {
            p.cmd = cmd.into();
            assert_eq!(process_base_name(&p), expected);
        }
        p.name = "worker".into();
        p.cmd = "worker-longer --flag".into();
        assert_eq!(process_base_name(&p), "worker");
    }

    #[test]
    fn identity_clipping_handles_wide_text_and_tiny_columns() {
        for (text, tail, width, expected) in [
            (
                "VLLM::Worker_TP0 vllm [vllm_node]",
                "TP0",
                11,
                "VLLM::W…TP0",
            ),
            ("界界界worker", "", 5, "界界…"),
            ("worker_TP1 [container]", "TP1", 4, "…TP1"),
            ("worker_TP1", "TP1", 2, "w…"),
            ("worker", "", 1, "…"),
            ("worker", "", 0, ""),
            ("worker", "", 6, "worker"),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(30, 1)).unwrap();
            terminal
                .draw(|f| {
                    identity_cell(
                        f,
                        Rect::new(0, 0, width, 1),
                        text,
                        tail,
                        Theme::off().main(),
                    )
                })
                .unwrap();
            let rendered: String = (0..width)
                .filter_map(|x| {
                    let symbol = terminal.backend().buffer()[(x, 0)].symbol();
                    (symbol != " ").then_some(symbol)
                })
                .collect();
            assert_eq!(rendered, expected);
        }
    }

    #[test]
    fn process_cpu_display_and_graph_share_whole_cpu_scale() {
        let p = [process(7, "worker", None, Val::Ok(201.8), 0)];
        let mut h = History::default();
        h.proc_cpu.insert((7, 1), VecDeque::from([2.018; 10]));
        for (per_core, ncores, number, sample) in [
            (false, 20, "10.1", 0.1009),
            (true, 20, "201.8", 1.0),
            (false, 0, "201.8", 1.0),
        ] {
            let view = ProcView {
                per_core,
                ..Default::default()
            };
            let t = Theme::off();
            let mut terminal = Terminal::new(TestBackend::new(200, 5)).unwrap();
            terminal
                .draw(|f| processes(f, f.area(), &p, &view, &h, &[], ncores, &t))
                .unwrap();
            let rendered = row(terminal.backend().buffer(), 2);
            assert!(row(terminal.backend().buffer(), 1).contains("CPU%"));
            assert!(
                rendered.split_whitespace().any(|s| s == number),
                "{rendered}"
            );
            let mut expected = Buffer::empty(Rect::new(0, 0, 5, 1));
            mini_graph(
                &mut expected,
                Rect::new(0, 0, 5, 1),
                &VecDeque::from([sample; 10]),
                Grad::Process,
                &t,
            );
            let expected: String = expected.content.iter().map(|c| c.symbol()).collect();
            let actual: String = rendered
                .chars()
                .filter(|c| ('\u{2800}'..='\u{28ff}').contains(c))
                .collect();
            assert_eq!(actual, expected);
        }
        assert_eq!(p[0].cpu_pct.get(), Some(201.8));
        assert_eq!(h.proc_cpu[&(7, 1)][0], 2.018);
    }

    #[test]
    fn process_filter_and_all_sort_orders() {
        let mut p = vec![
            process(40, "low", None, Val::Ok(5.0), 500),
            process(30, "gpu", Some(Val::Ok(1000)), Val::Ok(10.0), 100),
            process(
                20,
                "hidden",
                Some(Val::na("unknown size")),
                Val::na("warming up"),
                200,
            ),
            process(10, "fast", Some(Val::Ok(0)), Val::Ok(90.0), 50),
        ];
        p[1].engine = Some("vllm".into());
        p[1].container = Some(Container {
            id: "abcdef".into(),
            name: Some("example-container".into()),
        });
        p[0].user = "Operator".into();
        for (sort, expected) in [
            (SortKey::Footprint, vec![30, 40, 20, 10]),
            (SortKey::Gpu, vec![30, 10, 20, 40]),
            (SortKey::Cpu, vec![10, 30, 40, 20]),
            (SortKey::Rss, vec![40, 20, 30, 10]),
            (SortKey::Pid, vec![10, 20, 30, 40]),
        ] {
            let view = ProcView {
                sort,
                ..Default::default()
            };
            assert_eq!(
                visible_processes(&p, &view)
                    .iter()
                    .map(|p| p.pid)
                    .collect::<Vec<_>>(),
                expected
            );
            let mut terminal = Terminal::new(TestBackend::new(200, 10)).unwrap();
            terminal
                .draw(|f| {
                    processes(
                        f,
                        f.area(),
                        &p,
                        &view,
                        &History::default(),
                        &[],
                        1,
                        &Theme::off(),
                    )
                })
                .unwrap();
            for (i, pid) in expected.iter().enumerate() {
                assert_eq!(
                    row(terminal.backend().buffer(), i as u16 + 2)
                        .trim_start_matches('│')
                        .split_whitespace()
                        .next(),
                    Some(pid.to_string().as_str())
                );
            }
        }
        for (filter, expected) in [
            ("EXAmple-container", vec![30]),
            ("VLLM", vec![30]),
            ("OPERATOR", vec![40]),
            ("/bin/fast", vec![10]),
            ("HIDDEN", vec![20]),
            ("missing", vec![]),
        ] {
            let view = ProcView {
                filter: filter.into(),
                ..Default::default()
            };
            assert_eq!(
                visible_processes(&p, &view)
                    .iter()
                    .map(|p| p.pid)
                    .collect::<Vec<_>>(),
                expected
            );
        }
        let view = ProcView {
            filter: "EXAMPLE-CONTAINER".into(),
            editing_filter: true,
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(200, 6)).unwrap();
        terminal
            .draw(|f| {
                processes(
                    f,
                    f.area(),
                    &p,
                    &view,
                    &History::default(),
                    &[],
                    1,
                    &Theme::off(),
                )
            })
            .unwrap();
        assert!(row(terminal.backend().buffer(), 0).contains("filter:EXAMPLE-CONTAINER▏"));
        assert!(row(terminal.backend().buffer(), 2).contains("gpu vllm [example-con…"));
        assert!(!row(terminal.backend().buffer(), 3).contains("hidden"));
    }

    #[test]
    fn process_graph_identity_zero_footprints_and_alerts() {
        let p = [process(7, "worker", None, Val::Ok(0.1), 0)];
        let mut h = History::default();
        h.proc_cpu.insert((7, 1), VecDeque::from([2.0; 10]));
        // A reused PID must not borrow the previous process's graph.
        h.proc_cpu.insert((7, 2), VecDeque::from([0.001; 10]));
        let alert = Alert {
            level: Level::Warn,
            source: "process".into(),
            message: "loading copy?".into(),
        };
        let mut terminal = Terminal::new(TestBackend::new(200, 6)).unwrap();
        terminal
            .draw(|f| {
                processes(
                    f,
                    f.area(),
                    &p,
                    &ProcView::default(),
                    &h,
                    &[&alert],
                    1,
                    &Theme::off(),
                )
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        assert!(row(buf, 2).contains("⣿⣿⣿⣿⣿"));
        assert!(!row(buf, 2).contains("⣀⣀⣀⣀⣀"));
        assert!(row(buf, 5).contains("loading copy?"));
        assert_eq!(cpu_sample(2.0), 1.0);
        assert_eq!(cpu_sample(0.0), 0.0);
        assert_eq!(cpu_sample(0.001), 0.05);
        assert_eq!(cpu_sample(0.0005), 0.0005);
    }

    #[test]
    fn process_peak_columns_keep_the_old_drop_thresholds() {
        let mut p = process(7, "worker", Some(Val::Ok(4 << 20)), Val::Ok(25.0), 2 << 20);
        p.peak_rss_bytes = 8 << 20;
        p.peak_gpu_bytes = Some(16 << 20);
        p.cmd = "command-with-a-long-tail".repeat(5);
        for width in [80, 95, 100, 120, 200] {
            let mut terminal = Terminal::new(TestBackend::new(width, 5)).unwrap();
            terminal
                .draw(|f| {
                    processes(
                        f,
                        f.area(),
                        std::slice::from_ref(&p),
                        &ProcView::default(),
                        &History::default(),
                        &[],
                        1,
                        &Theme::off(),
                    )
                })
                .unwrap();
            let header = row(terminal.backend().buffer(), 1);
            let peaks = header.matches("SESS PEAK").count();
            assert!(peaks < 2 || width >= 100);
            assert!(peaks == 0 || width >= 90);
            if width == 200 {
                assert_eq!(peaks, 2);
                let values = row(terminal.backend().buffer(), 2);
                for value in [
                    "2.0 MiB",
                    "8.0 MiB",
                    "4.0 MiB",
                    "16.0 MiB",
                    "command-with-a-long-tail",
                ] {
                    assert!(values.contains(value), "{value}");
                }
            }
        }
    }

    #[test]
    fn engine_kv_graph_and_ollama_states() {
        let mut ollama = engine("ollama");
        ollama.port = 11434;
        let mut e = vec![engine("vllm"), ollama.clone()];
        ollama.port = 11435;
        ollama.loaded_models.push(LoadedModel {
            name: "qwen".into(),
            size_bytes: 1 << 30,
        });
        e.push(ollama);
        let mut h = History::default();
        h.engine_gen_tps
            .insert((8000, "vllm".into()), VecDeque::from([21.0, 42.0]));
        let mut terminal = Terminal::new(TestBackend::new(180, engines_height(&e))).unwrap();
        terminal
            .draw(|f| engines(f, f.area(), &e, &h, &Theme::off()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let vllm = row(buf, 1);
        assert!(vllm.contains("KV ■■■■■····· 50%"));
        assert!(vllm.contains("run 2 wait 1"));
        assert!(vllm.contains("42 tok/s"));
        assert!(vllm.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)));
        assert!(row(buf, 2).contains("ollama:11434 idle"));
        assert!(row(buf, 3).contains("ollama:11435 loaded: qwen 1.0 GiB"));
        assert_eq!(engines_height(&[]), 0);
    }

    #[test]
    fn engine_shared_metrics_reason_replaces_stats_and_clips_to_row() {
        let mut e = engine("llamacpp");
        e.running = Val::na("start with --metrics");
        e.waiting = Val::na("start with --metrics");
        e.kv_cache_pct = Val::na("start with --metrics");
        e.prompt_tokens_per_s = Val::na("start with --metrics");
        e.gen_tokens_per_s = Val::na("start with --metrics");
        let expected = "llamacpp:8000 test-model  metrics off: start with --metrics [inference]";
        for width in [180, 48, 26] {
            let mut terminal = Terminal::new(TestBackend::new(width, 3)).unwrap();
            terminal
                .draw(|f| {
                    engines(
                        f,
                        f.area(),
                        std::slice::from_ref(&e),
                        &History::default(),
                        &Theme::off(),
                    )
                })
                .unwrap();
            let rendered: String = (1..width - 1)
                .map(|x| terminal.backend().buffer()[(x, 1)].symbol())
                .collect();
            assert_eq!(
                rendered.trim_end(),
                &expected[..expected.len().min(usize::from(width - 2))]
            );
            assert!(!rendered.contains("run"));
            assert!(!rendered.contains("KV"));
            assert!(!rendered.contains("tok/s"));
            assert_eq!(terminal.backend().buffer()[(width - 1, 1)].symbol(), "│");
        }
    }

    #[test]
    fn engine_unsupported_or_warming_metrics_keep_stats() {
        for reason in ["not supported", "warming up"] {
            let mut e = engine("llamacpp");
            e.running = Val::na(reason);
            e.waiting = Val::na(reason);
            e.kv_cache_pct = Val::na(reason);
            e.prompt_tokens_per_s = Val::na(reason);
            e.gen_tokens_per_s = Val::na(reason);
            let mut terminal = Terminal::new(TestBackend::new(180, 3)).unwrap();
            terminal
                .draw(|f| {
                    engines(
                        f,
                        f.area(),
                        std::slice::from_ref(&e),
                        &History::default(),
                        &Theme::off(),
                    )
                })
                .unwrap();
            let rendered = row(terminal.backend().buffer(), 1);
            assert!(rendered.contains("KV n/a  run n/a wait n/a"), "{rendered}");
            assert!(rendered.contains("n/a tok/s"), "{rendered}");
            assert!(!rendered.contains("metrics off:"), "{rendered}");
        }
    }

    #[test]
    fn engine_mixed_metrics_reasons_keep_stats() {
        for changed in 0..5 {
            let mut e = engine("llamacpp");
            e.running = Val::na("start with --metrics");
            e.waiting = Val::na("start with --metrics");
            e.kv_cache_pct = Val::na("start with --metrics");
            e.prompt_tokens_per_s = Val::na("start with --metrics");
            e.gen_tokens_per_s = Val::na("start with --metrics");
            match changed {
                0 => e.running = Val::na("not supported"),
                1 => e.waiting = Val::na("not supported"),
                2 => e.kv_cache_pct = Val::na("not supported"),
                3 => e.prompt_tokens_per_s = Val::na("not supported"),
                _ => e.gen_tokens_per_s = Val::na("not supported"),
            }
            let mut terminal = Terminal::new(TestBackend::new(180, 3)).unwrap();
            terminal
                .draw(|f| {
                    engines(
                        f,
                        f.area(),
                        std::slice::from_ref(&e),
                        &History::default(),
                        &Theme::off(),
                    )
                })
                .unwrap();
            let rendered = row(terminal.backend().buffer(), 1);
            assert!(rendered.contains("KV n/a  run n/a wait n/a"), "{rendered}");
            assert!(rendered.contains("n/a tok/s"), "{rendered}");
            assert!(!rendered.contains("metrics off:"), "{rendered}");
        }
    }

    #[test]
    fn comfyui_keeps_legacy_throughput_and_full_trailing_container() {
        let mut e = engine("comfyui");
        e.running = Val::na("not exposed");
        e.waiting = Val::na("not exposed");
        e.kv_cache_pct = Val::na("not exposed");
        e.gen_tokens_per_s = Val::na("not exposed");
        e.container = Some("long-container-name".into());
        let samples = VecDeque::from([21.0; 32]);
        let mut h = History::default();
        h.engine_gen_tps
            .insert((8000, "comfyui".into()), samples.clone());
        let t = Theme::off();
        let (samples, _) = autoscale(&samples, visible_samples(16, &t), 1.0);
        let mut graph = Buffer::empty(Rect::new(0, 0, 16, 1));
        mini_graph(
            &mut graph,
            Rect::new(0, 0, 16, 1),
            &samples,
            Grad::Download,
            &t,
        );
        let graph = row(&graph, 0);
        for width in [80, 157, 200] {
            let mut terminal = Terminal::new(TestBackend::new(width, 3)).unwrap();
            terminal
                .draw(|f| engines(f, f.area(), std::slice::from_ref(&e), &h, &t))
                .unwrap();
            let rendered: String = (1..width - 1)
                .map(|x| terminal.backend().buffer()[(x, 1)].symbol())
                .collect();
            let container = if width == 80 {
                ""
            } else {
                "  [long-container-name]"
            };
            assert_eq!(
                rendered.trim_end(),
                format!("comfyui:8000   KV n/a  run n/a wait n/a  {graph} n/a tok/s{container}")
            );
        }
    }

    #[test]
    fn long_engine_models_leave_room_for_stats_and_token_rate() {
        let mut e = engine("vllm");
        e.model = Some("m".repeat(140));
        e.running = Val::Ok(0);
        e.waiting = Val::Ok(0);
        for model in [e.model.clone(), Some("界".repeat(140)), None] {
            e.model = model;
            let mut terminal = Terminal::new(TestBackend::new(120, 3)).unwrap();
            terminal
                .draw(|f| {
                    engines(
                        f,
                        f.area(),
                        std::slice::from_ref(&e),
                        &History::default(),
                        &Theme::off(),
                    )
                })
                .unwrap();
            let rendered = row(terminal.backend().buffer(), 1);
            assert!(rendered.contains("run 0 wait 0"), "{rendered}");
            assert!(rendered.contains("KV ■■■■■····· 50%"), "{rendered}");
            assert!(rendered.contains("42 tok/s"), "{rendered}");
            assert_eq!(rendered.contains('…'), e.model.is_some(), "{rendered}");
        }
    }

    #[test]
    fn engine_container_is_reserved_before_long_models_and_token_rate() {
        let mut e = engine("vllm");
        e.model = Some("local-inference-lab/Qwen3.8-Flash-Next-NVFP4".into());
        for (container, expected, rate) in [
            ("vllm_node", "[vllm_node]", true),
            ("long-container-name", "[long-contai…]", false),
        ] {
            e.container = Some(container.into());
            let mut terminal = Terminal::new(TestBackend::new(92, 3)).unwrap();
            terminal
                .draw(|f| {
                    engines(
                        f,
                        f.area(),
                        std::slice::from_ref(&e),
                        &History::default(),
                        &Theme::off(),
                    )
                })
                .unwrap();
            let rendered = row(terminal.backend().buffer(), 1);
            assert!(rendered.contains(expected), "{rendered}");
            assert!(rendered.contains("run 2 wait 1"), "{rendered}");
            assert!(rendered.contains("KV ■■■■■····· 50%"), "{rendered}");
            assert!(rendered.contains(" local-"), "{rendered}");
            assert!(rendered.contains('…'), "{rendered}");
            assert_eq!(rendered.contains("42 tok/s"), rate, "{rendered}");
        }
    }

    #[test]
    fn narrow_engine_rows_keep_running_counts_before_kv_and_model() {
        let mut e = engine("vllm");
        e.model = Some("m".repeat(140));
        for (width, kv, model, rate) in [
            (26, false, false, false),
            (45, true, false, false),
            (60, true, false, false),
            (75, true, true, false),
            (120, true, true, true),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(width, 3)).unwrap();
            terminal
                .draw(|f| {
                    engines(
                        f,
                        f.area(),
                        std::slice::from_ref(&e),
                        &History::default(),
                        &Theme::off(),
                    )
                })
                .unwrap();
            let rendered = row(terminal.backend().buffer(), 1);
            assert!(rendered.contains("vllm:8000"), "{rendered}");
            assert!(rendered.contains("run 2 wait 1"), "{rendered}");
            assert_eq!(rendered.contains("KV "), kv, "{rendered}");
            assert_eq!(rendered.contains('…'), model, "{rendered}");
            assert_eq!(rendered.contains("tok/s"), rate, "{rendered}");
        }
    }

    #[test]
    fn tiny_panels_stay_inside_their_area() {
        let p = [process(1, "worker", None, Val::Ok(0.0), 0)];
        let e = [engine("vllm")];
        for width in [0, 1, 2, 3, 10, 40] {
            for height in [0, 1, 2, 3, 6] {
                let mut terminal = Terminal::new(TestBackend::new(50, 12)).unwrap();
                terminal
                    .draw(|f| {
                        let area = Rect::new(3, 2, width, height);
                        processes(
                            f,
                            area,
                            &p,
                            &ProcView::default(),
                            &History::default(),
                            &[],
                            1,
                            &Theme::default_truecolor(),
                        );
                        engines(
                            f,
                            area,
                            &e,
                            &History::default(),
                            &Theme::default_truecolor(),
                        );
                    })
                    .unwrap();
                let buf = terminal.backend().buffer();
                for y in 0..12 {
                    for x in 0..50 {
                        if x < 3 || x >= 3 + width || y < 2 || y >= 2 + height {
                            assert_eq!(buf[(x, y)].symbol(), " ");
                        }
                    }
                }
            }
        }
    }
}
