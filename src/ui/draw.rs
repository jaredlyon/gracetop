//! Graph encodings, quantization and meter layout adapted from btop's
//! src/btop_draw.cpp (<https://github.com/aristocratos/btop>), Apache-2.0.

use std::collections::VecDeque;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Widget};

use crate::config::GraphSymbol;
use crate::model::Level;

use super::theme::{BoxKind, ColorMode, Grad, Theme};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabPos {
    Left(u16),
    Center,
    Right(u16),
}

pub fn btop_box<'a>(title: &'a str, kind: BoxKind, level: Level, t: &Theme) -> Block<'a> {
    let outline = t.outline(kind, level);
    Block::bordered()
        .border_set(t.border_set())
        .border_style(outline)
        .title_top(Line::from(vec![
            Span::styled("─┐", outline),
            Span::styled(title, t.title()),
            Span::styled("┌", outline),
        ]))
}

pub fn tab(
    buf: &mut Buffer,
    outer: Rect,
    top: bool,
    pos: TabPos,
    content: Line<'_>,
    bracket: Style,
) -> Option<Rect> {
    if outer.is_empty() {
        return None;
    }
    let offset = match pos {
        TabPos::Left(n) | TabPos::Right(n) => n,
        TabPos::Center => 0,
    };
    let available = outer.width.saturating_sub(4).saturating_sub(offset);
    if available < 5 {
        return None;
    }
    let content_width = content.width().min(usize::from(available - 2)) as u16;
    let width = content_width + 2;
    let x = match pos {
        TabPos::Left(n) => outer.x.saturating_add(2).saturating_add(n),
        TabPos::Center => outer.x.saturating_add((outer.width - width) / 2),
        TabPos::Right(n) => outer
            .right()
            .saturating_sub(2)
            .saturating_sub(n)
            .saturating_sub(width),
    };
    let y = if top { outer.y } else { outer.bottom() - 1 };
    let area = Rect::new(x, y, width, 1);
    let (left, right) = if top { ('┐', '┌') } else { ('┘', '└') };
    put(buf, x, y, left, bracket);
    content
        .left_aligned()
        .render(Rect::new(x + 1, y, content_width, 1), buf);
    put(buf, x + width - 1, y, right, bracket);
    Some(area)
}

#[allow(clippy::too_many_arguments)]
pub fn divider(
    buf: &mut Buffer,
    row: Rect,
    label: &str,
    value: &str,
    value_style: Style,
    line_style: Style,
    edges: (char, char),
    t: &Theme,
) {
    if row.is_empty() {
        return;
    }
    for x in row.intersection(buf.area).columns().map(|col| col.x) {
        put(buf, x, row.y, '─', line_style);
    }
    put(buf, row.x, row.y, edges.0, line_style);
    if row.width < 2 {
        return;
    }
    put(buf, row.right() - 1, row.y, edges.1, line_style);
    let inner_width = usize::from(row.width - 2);
    let label_width = Line::raw(label).width() + 2;
    if label_width > inner_width {
        return;
    }
    Line::from(vec![
        Span::styled("─", line_style),
        Span::styled(label, t.title()),
        Span::styled(":", t.title()),
    ])
    .render(Rect::new(row.x + 1, row.y, label_width as u16, 1), buf);
    let value_width = Line::raw(value).width() + 1;
    if label_width + value_width > inner_width {
        return;
    }
    let x = row.right() - 1 - value_width as u16;
    // Spaces are part of the divider, not the value's foreground color.
    let mut cursor = x;
    for part in value.split_inclusive(' ') {
        let text = part.strip_suffix(' ').unwrap_or(part);
        let width = Line::raw(text).width() as u16;
        Line::styled(text, value_style).render(Rect::new(cursor, row.y, width, 1), buf);
        cursor += width;
        if part.ends_with(' ') {
            put(buf, cursor, row.y, '─', line_style);
            cursor += 1;
        }
    }
    put(buf, row.right() - 2, row.y, '─', line_style);
}

const LEFT: [u32; 5] = [0, 0x40, 0x44, 0x46, 0x47];
const RIGHT: [u32; 5] = [0, 0x80, 0xa0, 0xb0, 0xb8];
const LEFT_INV: [u32; 5] = [0, 0x01, 0x03, 0x07, 0x47];
const RIGHT_INV: [u32; 5] = [0, 0x08, 0x18, 0x38, 0xb8];
const BLOCK_UP: [char; 25] = [
    ' ', '▗', '▗', '▐', '▐', '▖', '▄', '▄', '▟', '▟', '▖', '▄', '▄', '▟', '▟', '▌', '▙', '▙', '█',
    '█', '▌', '▙', '▙', '█', '█',
];
const BLOCK_DOWN: [char; 25] = [
    ' ', '▝', '▝', '▐', '▐', '▘', '▀', '▀', '▜', '▜', '▘', '▀', '▀', '▜', '▜', '▌', '▛', '▛', '█',
    '█', '▌', '▛', '▛', '█', '█',
];
const TTY: [char; 25] = [
    ' ', '░', '░', '▒', '▒', '░', '░', '▒', '▒', '█', '░', '▒', '▒', '▒', '█', '▒', '▒', '▒', '█',
    '█', '▒', '█', '█', '█', '█',
];

fn graph_cell(left: usize, right: usize, inverted: bool, symbol: GraphSymbol) -> char {
    match symbol {
        GraphSymbol::Braille => {
            let (l, r) = if inverted {
                (LEFT_INV, RIGHT_INV)
            } else {
                (LEFT, RIGHT)
            };
            char::from_u32(0x2800 | l[left] | r[right]).unwrap()
        }
        GraphSymbol::Block => {
            if inverted {
                BLOCK_DOWN[left * 5 + right]
            } else {
                BLOCK_UP[left * 5 + right]
            }
        }
        GraphSymbol::Tty => TTY[left * 5 + right],
    }
}

fn level(value: f64, row: u16, height: u16) -> usize {
    let high = (100.0 * f64::from(height - row) / f64::from(height)).round();
    let low = (100.0 * f64::from(height - row - 1) / f64::from(height)).round();
    let value = value.clamp(0.0, 1.0) * 100.0;
    if value <= low {
        0
    } else if value >= high {
        4
    } else {
        let bias = if height == 1 { 0.3 } else { 0.1 };
        ((value - low) * 4.0 / (high - low) + bias)
            .round()
            .clamp(0.0, 4.0) as usize
    }
}

pub fn graph(
    buf: &mut Buffer,
    area: Rect,
    samples: &VecDeque<f64>,
    grad: Grad,
    inverted: bool,
    t: &Theme,
) {
    if area.is_empty() || samples.is_empty() {
        return;
    }
    let per_cell = if t.symbols == GraphSymbol::Tty { 1 } else { 2 };
    let count = samples.len().min(visible_samples(area.width, t));
    let cells = count.div_ceil(per_cell);
    let first_col = usize::from(area.width) - cells;
    let start = samples.len() - count;
    let padding = count % per_cell;
    let clipped = area.intersection(buf.area);
    for y in clipped.rows().map(|row| row.y) {
        let row = y - area.y;
        let quant_row = if inverted { area.height - row - 1 } else { row };
        let row_pct = if inverted {
            u32::from(row + 1) * 100 / u32::from(area.height)
        } else {
            100 - u32::from(row) * 100 / u32::from(area.height)
        };
        for x in clipped.columns().map(|col| col.x) {
            let col = usize::from(x - area.x);
            if col < first_col {
                continue;
            }
            let index = (col - first_col) * per_cell;
            let (left, right) = if per_cell == 1 {
                let i = start + index;
                (i.checked_sub(1).map_or(0.0, |i| samples[i]), samples[i])
            } else {
                let left = index
                    .checked_sub(padding)
                    .map_or(0.0, |i| samples[start + i]);
                (left, samples[start + index + 1 - padding])
            };
            let l = level(left, quant_row, area.height);
            let r = level(right, quant_row, area.height);
            if l + r == 0 {
                continue;
            }
            let pct = if area.height == 1 {
                left.max(right).clamp(0.0, 1.0) * 100.0
            } else {
                f64::from(row_pct)
            };
            put(
                buf,
                x,
                y,
                graph_cell(l, r, inverted, t.symbols),
                t.grad(grad, pct),
            );
        }
    }
}

pub fn mini_graph(buf: &mut Buffer, area: Rect, samples: &VecDeque<f64>, grad: Grad, t: &Theme) {
    if area.is_empty() {
        return;
    }
    let row = Rect::new(area.x, area.y, area.width, 1);
    let baseline = match t.symbols {
        GraphSymbol::Braille => '⣀',
        GraphSymbol::Block => '▁',
        GraphSymbol::Tty => ' ',
    };
    for x in row.intersection(buf.area).columns().map(|col| col.x) {
        put(buf, x, row.y, baseline, t.inactive());
    }
    graph(buf, row, samples, grad, false, t);
}

pub fn meter(buf: &mut Buffer, area: Rect, frac: f64, grad: Grad, t: &Theme) {
    if area.is_empty() {
        return;
    }
    let value = (frac.clamp(0.0, 1.0) * 100.0).round();
    for x in area.intersection(buf.area).columns().map(|col| col.x) {
        let pct = f64::from(x - area.x + 1) * 100.0 / f64::from(area.width);
        let filled = pct.round() <= value;
        let glyph = if !filled && t.mode == ColorMode::Off {
            '·'
        } else {
            '■'
        };
        let style = if filled {
            t.grad(grad, pct)
        } else {
            t.meter_bg()
        };
        put(buf, x, area.y, glyph, style);
    }
}

pub fn visible_samples(width: u16, t: &Theme) -> usize {
    usize::from(width) * if t.symbols == GraphSymbol::Tty { 1 } else { 2 }
}

pub fn autoscale(samples: &VecDeque<f64>, visible: usize, floor: f64) -> (VecDeque<f64>, f64) {
    let start = samples.len().saturating_sub(visible);
    let divisor = samples.iter().skip(start).copied().fold(floor, f64::max);
    let normalized = samples
        .iter()
        .skip(start)
        .map(|v| if divisor == 0.0 { 0.0 } else { v / divisor })
        .collect();
    (normalized, divisor)
}

fn put(buf: &mut Buffer, x: u16, y: u16, glyph: char, style: Style) {
    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_char(glyph).set_style(style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbols(buf: &Buffer, y: u16) -> String {
        buf.area
            .columns()
            .map(|col| buf[(col.x, y)].symbol())
            .collect()
    }

    #[test]
    fn braille_dot_columns_match_btop() {
        for (left, right, expected) in [(4, 0, '⡇'), (0, 4, '⢸'), (4, 4, '⣿'), (1, 1, '⣀')]
        {
            assert_eq!(
                graph_cell(left, right, false, GraphSymbol::Braille),
                expected
            );
        }
        assert_eq!(graph_cell(1, 1, true, GraphSymbol::Braille), '⠉');
        assert_eq!(graph_cell(1, 4, false, GraphSymbol::Block), '▟');
        assert_eq!(graph_cell(1, 4, true, GraphSymbol::Block), '▜');
    }

    #[test]
    fn full_graph_fills_all_rows_and_uses_row_gradients() {
        let t = Theme::default_truecolor();
        let area = Rect::new(0, 0, 3, 4);
        let mut buf = Buffer::empty(area);
        graph(
            &mut buf,
            area,
            &VecDeque::from([1.0; 6]),
            Grad::Cpu,
            false,
            &t,
        );
        for y in area.rows().map(|row| row.y) {
            assert_eq!(symbols(&buf, y), "⣿⣿⣿");
            assert_eq!(
                buf[(0, y)].fg,
                t.grad(Grad::Cpu, f64::from(100 - y * 25)).fg.unwrap()
            );
        }
    }

    #[test]
    fn inverted_graph_hangs_from_top_and_reverses_gradient() {
        let t = Theme::default_truecolor();
        let area = Rect::new(0, 0, 1, 4);
        let mut normal = Buffer::empty(area);
        let mut inverted = Buffer::empty(area);
        let samples = VecDeque::from([0.125, 0.125]);
        graph(&mut normal, area, &samples, Grad::Upload, false, &t);
        graph(&mut inverted, area, &samples, Grad::Upload, true, &t);
        assert_eq!(symbols(&normal, 3), "⣤");
        assert_eq!(symbols(&inverted, 0), "⠛");
        for y in 1..4 {
            assert_eq!(symbols(&inverted, y), " ");
        }
        assert_eq!(inverted[(0, 0)].fg, t.grad(Grad::Upload, 25.0).fg.unwrap());
    }

    #[test]
    fn newest_sample_is_right_aligned_and_old_history_is_cropped() {
        let t = Theme::off();
        let area = Rect::new(0, 0, 3, 1);
        let mut buf = Buffer::empty(area);
        graph(&mut buf, area, &VecDeque::from([1.0]), Grad::Cpu, false, &t);
        assert_eq!(symbols(&buf, 0), "  ⢸");
        let area = Rect::new(0, 0, 2, 1);
        let mut buf = Buffer::empty(area);
        graph(
            &mut buf,
            area,
            &VecDeque::from([1.0, 0.0, 0.0, 0.0, 1.0]),
            Grad::Cpu,
            false,
            &t,
        );
        assert_eq!(symbols(&buf, 0), " ⢸");
    }

    #[test]
    fn tty_advances_one_sample_per_column() {
        let mut t = Theme::off();
        t.symbols = GraphSymbol::Tty;
        assert_eq!(visible_samples(3, &t), 3);
        let area = Rect::new(0, 0, 3, 1);
        let mut buf = Buffer::empty(area);
        graph(
            &mut buf,
            area,
            &VecDeque::from([0.0, 0.25, 1.0]),
            Grad::Cpu,
            false,
            &t,
        );
        assert_eq!(symbols(&buf, 0), " ░█");
    }

    #[test]
    fn mini_graph_preserves_inactive_baseline_under_zero_history() {
        let t = Theme::default_truecolor();
        let area = Rect::new(0, 0, 3, 2);
        let mut buf = Buffer::empty(area);
        mini_graph(&mut buf, area, &VecDeque::from([0.0, 1.0]), Grad::Cpu, &t);
        assert_eq!(symbols(&buf, 0), "⣀⣀⢸");
        assert_eq!(buf[(0, 0)].fg, t.inactive().fg.unwrap());
        assert_eq!(symbols(&buf, 1), "   ");
    }

    #[test]
    fn meters_use_position_gradients_and_inactive_empty_cells() {
        let t = Theme::default_truecolor();
        let area = Rect::new(0, 0, 10, 1);
        let mut buf = Buffer::empty(area);
        meter(&mut buf, area, 0.5, Grad::Cpu, &t);
        assert_eq!(symbols(&buf, 0), "■■■■■■■■■■");
        for x in 0..10 {
            let expected = if x < 5 {
                t.grad(Grad::Cpu, f64::from(x + 1) * 10.0)
            } else {
                t.meter_bg()
            };
            assert_eq!(buf[(x, 0)].fg, expected.fg.unwrap());
        }
        meter(&mut buf, area, 0.5, Grad::Cpu, &Theme::off());
        assert_eq!(symbols(&buf, 0), "■■■■■·····");
    }

    #[test]
    fn title_tab_starts_two_columns_from_corner() {
        let t = Theme::off();
        let area = Rect::new(0, 0, 12, 3);
        let mut buf = Buffer::empty(area);
        btop_box("mem", BoxKind::Mem, Level::Ok, &t).render(area, &mut buf);
        assert_eq!(symbols(&buf, 0), "╭─┐mem┌────╮");
    }

    #[test]
    fn tabs_clip_content_keep_brackets_and_stay_inside_outer() {
        let t = Theme::off();
        let bounds = Rect::new(0, 0, 20, 6);
        for pos in [
            TabPos::Left(0),
            TabPos::Center,
            TabPos::Right(0),
            TabPos::Left(2),
            TabPos::Right(2),
        ] {
            let mut buf = Buffer::filled(bounds, ratatui::buffer::Cell::new("."));
            let outer = Rect::new(3, 1, 13, 4);
            let drawn = tab(
                &mut buf,
                outer,
                false,
                pos,
                Line::raw("abcdefghijk"),
                t.main(),
            )
            .unwrap();
            assert_eq!(buf[(drawn.x, drawn.y)].symbol(), "┘");
            assert_eq!(buf[(drawn.right() - 1, drawn.y)].symbol(), "└");
            assert!(drawn.x >= outer.x + 2 && drawn.right() <= outer.right() - 2);
            for y in bounds.rows().map(|row| row.y) {
                for x in bounds.columns().map(|col| col.x) {
                    if !drawn.contains((x, y).into()) {
                        assert_eq!(buf[(x, y)].symbol(), ".");
                    }
                }
            }
        }
        let mut buf = Buffer::empty(bounds);
        let before = buf.clone();
        assert_eq!(
            tab(
                &mut buf,
                Rect::new(1, 1, 8, 3),
                true,
                TabPos::Left(0),
                Line::raw("abc"),
                t.main()
            ),
            None
        );
        assert_eq!(buf, before);
        let drawn = tab(
            &mut buf,
            Rect::new(1, 1, 12, 3),
            true,
            TabPos::Center,
            Line::raw("界界界界界"),
            t.main(),
        )
        .unwrap();
        assert_eq!(buf[(drawn.right() - 1, drawn.y)].symbol(), "┌");
    }

    #[test]
    fn divider_draws_edges_and_dashes_with_separate_value_style() {
        let t = Theme::default_truecolor();
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        divider(
            &mut buf,
            area,
            "GPU",
            "71 GiB",
            t.main(),
            t.div_line(),
            ('├', '┤'),
            &t,
        );
        assert_eq!(symbols(&buf, 0), "├─GPU:──────71─GiB─┤");
        assert_eq!(buf[(14, 0)].fg, t.div_line().fg.unwrap());
        assert_eq!(buf[(15, 0)].fg, t.main().fg.unwrap());
        let small = Rect::new(0, 0, 9, 1);
        divider(
            &mut buf,
            small,
            "GPU",
            "71 GiB",
            t.main(),
            t.div_line(),
            ('├', '┤'),
            &t,
        );
        assert_eq!(
            (0..9).map(|x| buf[(x, 0)].symbol()).collect::<String>(),
            "├─GPU:──┤"
        );
    }

    #[test]
    fn autoscale_uses_only_visible_history_and_handles_zero() {
        let samples = VecDeque::from([1000.0, 2.0, 4.0]);
        assert_eq!(
            autoscale(&samples, 2, 1.0),
            (VecDeque::from([0.5, 1.0]), 4.0)
        );
        assert_eq!(autoscale(&samples, 1, 8.0), (VecDeque::from([0.5]), 8.0));
        assert_eq!(
            autoscale(&VecDeque::from([0.0]), 2, 0.0),
            (VecDeque::from([0.0]), 0.0)
        );
        assert_eq!(autoscale(&samples, 0, 1.0), (VecDeque::new(), 1.0));
    }

    #[test]
    fn empty_areas_and_partly_outside_areas_do_not_write_outside_buffer() {
        let t = Theme::off();
        let mut buf = Buffer::empty(Rect::new(0, 0, 2, 2));
        let samples = VecDeque::from([1.0; 12]);
        for area in [
            Rect::default(),
            Rect::new(1, 1, 4, 4),
            Rect::new(10, 10, 2, 2),
        ] {
            graph(&mut buf, area, &samples, Grad::Cpu, false, &t);
            mini_graph(&mut buf, area, &samples, Grad::Cpu, &t);
            meter(&mut buf, area, 0.5, Grad::Cpu, &t);
            divider(
                &mut buf,
                area,
                "GPU",
                "1 G",
                t.main(),
                t.div_line(),
                ('├', '┤'),
                &t,
            );
            tab(
                &mut buf,
                area,
                true,
                TabPos::Left(0),
                Line::raw("abc"),
                t.main(),
            );
        }
    }
}
