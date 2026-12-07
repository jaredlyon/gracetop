//! Read-only dashboard panels. Layout and keyboard state live in `ui::App`.

use std::cmp::Ordering;
use std::collections::VecDeque;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Clear, Gauge, Paragraph, Row, Sparkline, Table};

use crate::model::*;

use super::format::{ProcView, SortKey, bytes, rate, signed_bytes, val};
use super::theme::{Seg, Theme};

pub const MEMORY_HEIGHT: u16 = 6;
pub const STRIP_HEIGHT: u16 = 5;

fn block<'a>(title: impl Into<Line<'a>>, level: Level, t: &Theme) -> Block<'a> {
    Block::bordered()
        .title(title.into().style(t.title()))
        .border_style(if level == Level::Ok {
            t.dim()
        } else {
            t.level(level)
        })
}

fn line(f: &mut Frame, inner: Rect, row: u16, text: impl Into<Line<'static>>) {
    if row < inner.height && inner.width > 0 {
        f.render_widget(
            Paragraph::new(text.into()),
            Rect::new(inner.x, inner.y + row, inner.width, 1),
        );
    }
}

fn spark(f: &mut Frame, area: Rect, history: &VecDeque<f64>, scale: f64, style: Style) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let data = history
        .iter()
        .skip(history.len().saturating_sub(usize::from(area.width)))
        .map(|v| (v * scale).max(0.0) as u64);
    f.render_widget(Sparkline::default().data(data).max(1000).style(style), area);
}

fn amount(v: &Val<u64>) -> String {
    val(v, |b| bytes(*b))
}

fn throughput(v: &Val<f64>) -> String {
    val(v, |v| rate(*v))
}

fn compact_bytes(bytes: u64) -> String {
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

fn compact_rate(value: &Val<f64>) -> String {
    val(value, |v| compact_bytes(v.max(0.0) as u64))
}

fn integer(v: &Val<u32>) -> String {
    val(v, u32::to_string)
}

fn rounded(v: &Val<f64>) -> String {
    val(v, |v| format!("{v:.0}"))
}

pub fn header(f: &mut Frame, area: Rect, s: &Snapshot, interval_ms: u64, t: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let h = &s.header;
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
    let mut spans = Vec::new();
    let root_width = if h.is_root { 7 } else { 0 };
    let budget = usize::from(area.width).saturating_sub(root_width);
    let mut width = 0;
    for (i, part) in parts.into_iter().enumerate() {
        let part_width = Line::raw(part.as_str()).width();
        let separator = if i == 0 { 0 } else { 3 };
        if i != 0 && width + separator + part_width > budget {
            break;
        }
        if i != 0 {
            spans.push(Span::styled(" · ", t.dim()));
        }
        width += separator + part_width;
        spans.push(Span::styled(
            part,
            if i == 0 { t.title() } else { t.text() },
        ));
    }
    if h.is_root {
        spans.push(Span::styled(" [root]", t.title()));
    }
    f.render_widget(
        Paragraph::new(Line::from(spans)),
        Rect { height: 1, ..area },
    );
}

pub fn alerts(f: &mut Frame, area: Rect, a: &[Alert], t: &Theme) {
    for (row, alert) in a.iter().take(usize::from(area.height)).enumerate() {
        line(
            f,
            area,
            row as u16,
            Line::styled(
                format!(
                    "{} {}: {}",
                    Theme::level_tag(alert.level),
                    alert.source,
                    alert.message
                ),
                t.level(alert.level),
            ),
        );
    }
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
    // An overlapping ledger has positive terms > total: scale those terms, retain the signed legend.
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

fn local_time(unix_ms: u64) -> String {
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

pub fn memory(f: &mut Frame, area: Rect, m: &Memory, h: &History, t: &Theme) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let pressure = format!(
        "PSI some {}% full {}% │ swap in {} out {}",
        val(&m.pressure.some_avg10, |v| format!("{v:.1}")),
        val(&m.pressure.full_avg10, |v| format!("{v:.1}")),
        throughput(&m.pressure.swap_in_bytes_per_s),
        throughput(&m.pressure.swap_out_bytes_per_s),
    );
    let title = format!("MEMORY {} unified", bytes(m.total_bytes));
    let mut border = block(title.clone(), m.level, t);
    if Line::raw(title).width() + Line::raw(pressure.as_str()).width() + 4
        <= usize::from(area.width)
    {
        border = border.title_top(Line::styled(pressure, t.dim()).right_aligned());
    } else {
        border = border.title_bottom(Line::styled(pressure, t.dim()).right_aligned());
    }
    let inner = border.inner(area);
    f.render_widget(border, area);
    let bar = Seg::ALL
        .into_iter()
        .zip(ledger_widths(m, inner.width))
        .map(|(seg, n)| Span::styled(seg.fill().to_string().repeat(usize::from(n)), t.seg(seg)))
        .collect::<Vec<_>>();
    line(f, inner, 0, Line::from(bar));
    let l = &m.ledger;
    let coverage = if l.gpu_coverage.complete {
        format!(
            "(NVML {}/{} procs)",
            l.gpu_coverage.visible_procs, l.gpu_coverage.total_procs
        )
    } else {
        format!(
            "(partial: {})",
            l.gpu_coverage.note.as_deref().unwrap_or("coverage unknown")
        )
    };
    let gpu = match &l.gpu_bytes {
        Val::Ok(b) => format!("{} {coverage}", bytes(*b)),
        Val::Unavailable(reason) => format!("n/a ({reason})"),
    };
    let values = [
        gpu,
        bytes(l.apps_bytes),
        bytes(l.shm_bytes),
        bytes(l.kernel_bytes),
        bytes(l.cache_bytes),
        signed_bytes(l.unaccounted_bytes),
        bytes(l.free_bytes),
    ];
    let mut legend = Vec::new();
    for (i, (seg, value)) in Seg::ALL.into_iter().zip(values).enumerate() {
        if i != 0 {
            legend.push(Span::styled(" │ ", t.dim()));
        }
        let style = if seg == Seg::Unaccounted
            && u128::from(l.unaccounted_bytes.unsigned_abs()) * 20 > u128::from(m.total_bytes)
        {
            t.level(Level::Warn)
        } else {
            t.seg(seg)
        };
        legend.push(Span::styled(
            format!("{} {} {value}", seg.fill(), seg.label()),
            style,
        ));
    }
    let mut legend = Line::from(legend);
    let mut headroom_row = 2;
    if legend.width() > usize::from(inner.width) {
        let coverage = match l.gpu_bytes {
            Val::Unavailable(_) => "n/a",
            Val::Ok(_) if l.gpu_coverage.complete => "✓",
            Val::Ok(_) => "partial",
        };
        let values = [
            match l.gpu_bytes {
                Val::Ok(b) => format!("{} {coverage}", compact_bytes(b)),
                Val::Unavailable(_) => "n/a".into(),
            },
            compact_bytes(l.apps_bytes),
            compact_bytes(l.shm_bytes),
            compact_bytes(l.kernel_bytes),
            compact_bytes(l.cache_bytes),
            format!(
                "{}{}",
                if l.unaccounted_bytes < 0 { "-" } else { "" },
                compact_bytes(l.unaccounted_bytes.unsigned_abs())
            ),
            compact_bytes(l.free_bytes),
        ];
        let mut items = Seg::ALL
            .into_iter()
            .zip(["GPU", "apps", "shm", "kern", "cache", "unacc", "free"])
            .zip(values)
            .map(|((seg, label), value)| {
                let style = if seg == Seg::Unaccounted
                    && u128::from(l.unaccounted_bytes.unsigned_abs()) * 20
                        > u128::from(m.total_bytes)
                {
                    t.level(Level::Warn)
                } else {
                    t.seg(seg)
                };
                Span::styled(format!("{}{label} {value}", seg.fill()), style)
            })
            .collect::<Vec<_>>();
        let width = |items: &[Span<'_>]| {
            items.iter().map(Span::width).sum::<usize>() + items.len().saturating_sub(1)
        };
        let split = if width(&items) > usize::from(inner.width) {
            (1..items.len()).min_by_key(|&i| width(&items[..i]).max(width(&items[i..])))
        } else {
            None
        };
        let tail = split.map(|i| items.split_off(i));
        let join = |items: Vec<Span<'static>>| {
            let mut spans = Vec::new();
            for item in items {
                if !spans.is_empty() {
                    spans.push(Span::raw(" "));
                }
                spans.push(item);
            }
            Line::from(spans)
        };
        legend = join(items);
        if let Some(tail) = tail {
            line(f, inner, 2, join(tail));
            headroom_row = 3;
        }
    }
    line(f, inner, 1, legend);
    let low = val(&m.lowest_available, |low| {
        format!("{} @{}", bytes(low.bytes), local_time(low.at_unix_ms))
    });
    let mut headroom = format!(
        "available {} · large free blocks (≥{}) {} · lowest this session {low} · swap {}/{}",
        amount(&m.available_bytes),
        bytes(m.large_block_bytes),
        amount(&m.large_free_bytes),
        bytes(m.swap_used_bytes),
        bytes(m.swap_total_bytes),
    );
    if let Val::Ok(n) = m.pressure.oom_kills_since_start
        && n > 0
    {
        headroom.push_str(&format!(" · OOM kills {n}"));
    }
    headroom.push_str(&format!(
        " · major faults {}/s",
        rounded(&m.pressure.major_faults_per_s)
    ));
    if Line::raw(headroom.as_str()).width() > usize::from(inner.width) {
        let low = val(&m.lowest_available, |low| {
            format!(
                "{}@{}",
                compact_bytes(low.bytes),
                local_time(low.at_unix_ms)
                    .chars()
                    .take(5)
                    .collect::<String>()
            )
        });
        headroom = format!(
            "avail {} · big blocks {} · low {low} · swap {}/{}",
            val(&m.available_bytes, |b| compact_bytes(*b)),
            val(&m.large_free_bytes, |b| compact_bytes(*b)),
            compact_bytes(m.swap_used_bytes),
            compact_bytes(m.swap_total_bytes),
        );
        if let Val::Ok(n) = m.pressure.oom_kills_since_start
            && n > 0
        {
            headroom = format!("OOM kills {n} · {headroom}");
            if Line::raw(headroom.as_str()).width() > usize::from(inner.width) {
                headroom = headroom.replace(" · ", "·");
            }
        }
    }
    line(f, inner, headroom_row, Line::styled(headroom, t.text()));
    if headroom_row == 2 && inner.height >= 4 {
        spark(
            f,
            Rect::new(inner.x, inner.y + 3, inner.width, 1),
            &h.mem_used_frac,
            1000.0,
            t.seg(Seg::Apps),
        );
    }
}

pub fn gpu_height(g: &GpuPanel) -> u16 {
    match &g.devices {
        Val::Ok(devices) => {
            (devices.len().saturating_mul(2).saturating_add(3)).min(usize::from(u16::MAX)) as u16
        }
        Val::Unavailable(_) => 4,
    }
    .max(4)
}

pub fn gpu(f: &mut Frame, area: Rect, g: &GpuPanel, rails: &[PowerRail], h: &History, t: &Theme) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let border = block("GPU", Level::Ok, t);
    let inner = border.inner(area);
    f.render_widget(border, area);
    let devices = match &g.devices {
        Val::Unavailable(reason) => {
            line(
                f,
                inner,
                0,
                Line::styled(format!("GPU unavailable: {reason}"), t.dim()),
            );
            return;
        }
        Val::Ok(devices) => devices,
    };
    if devices.is_empty() {
        line(f, inner, 0, Line::styled("no GPU devices", t.dim()));
        return;
    }
    let rails_text = rails
        .iter()
        .map(|r| format!("{} {:.1} W", r.name, r.watts))
        .collect::<Vec<_>>()
        .join(" · ");
    let spare_row = usize::from(inner.height) > devices.len().saturating_mul(2) + 1;
    let mut row = 0_u16;
    for (position, dev) in devices.iter().enumerate() {
        if row >= inner.height {
            break;
        }
        let mut text = format!(
            "GPU{} {}  {}% {}/{} MHz P{}  {}°C  GPU {} W",
            dev.index,
            dev.name,
            integer(&dev.util_pct),
            integer(&dev.sm_clock_mhz),
            integer(&dev.sm_clock_max_mhz),
            integer(&dev.pstate),
            integer(&dev.temp_c),
            val(&dev.power_w, |v| format!("{v:.1}")),
        );
        if position == 0 && !rails.is_empty() && !spare_row {
            text.push_str(&format!(" · {rails_text}"));
        }
        line(f, inner, row, Line::styled(text, t.text()));
        row = row.saturating_add(1);
        let mut spans = vec![Span::styled(
            if dev.unified {
                format!("alloc {} · unified", amount(&dev.alloc_bytes))
            } else {
                format!(
                    "alloc {} · VRAM {}/{}",
                    amount(&dev.alloc_bytes),
                    amount(&dev.vram_used_bytes),
                    amount(&dev.vram_total_bytes)
                )
            },
            t.text(),
        )];
        if let Val::Ok(reasons) = &dev.throttle_reasons {
            let reasons = reasons
                .iter()
                .filter(|r| r.as_str() != "gpu_idle")
                .map(String::as_str)
                .collect::<Vec<_>>();
            if !reasons.is_empty() {
                spans.push(Span::styled(format!(" · {}", reasons.join(", ")), t.dim()));
            }
        }
        let details = Line::from(spans);
        let details_width = details.width();
        line(f, inner, row, details);
        if !dev.unified
            && row < inner.height
            && let (Val::Ok(used), Val::Ok(total)) = (&dev.vram_used_bytes, &dev.vram_total_bytes)
            && *total > 0
            && details_width + 7 < usize::from(inner.width)
        {
            let x = inner.x + details_width as u16 + 1;
            let ratio = (*used as f64 / *total as f64).clamp(0.0, 1.0);
            f.render_widget(
                Gauge::default()
                    .ratio(ratio)
                    .label("")
                    .gauge_style(t.usage(ratio)),
                Rect::new(x, inner.y + row, inner.right() - x, 1),
            );
        }
        row = row.saturating_add(1);
    }
    if !rails.is_empty() && spare_row {
        line(
            f,
            inner,
            row,
            Line::styled(format!("power: {rails_text}"), t.text()),
        );
        row = row.saturating_add(1);
    }
    if row < inner.height {
        spark(
            f,
            Rect::new(inner.x, inner.y + row, inner.width, inner.height - row),
            &h.gpu_util,
            1000.0,
            t.seg(Seg::Gpu),
        );
    }
}

pub fn cpu_height(c: &Cpu, compact: bool) -> u16 {
    let bars = if compact {
        0
    } else {
        c.clusters
            .iter()
            .map(|cluster| cluster.core_ids.len().div_ceil(2))
            .sum::<usize>()
    };
    c.clusters
        .len()
        .saturating_add(bars)
        .saturating_add(2)
        .min(usize::from(u16::MAX)) as u16
}

pub fn cpu(f: &mut Frame, area: Rect, c: &Cpu, _h: &History, t: &Theme) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let border = block(
        format!(
            "CPU {}%  load {:.2} {:.2} {:.2}  pinned {}",
            rounded(&c.total_pct),
            c.load_avg[0],
            c.load_avg[1],
            c.load_avg[2],
            c.pinned_cores
        ),
        Level::Ok,
        t,
    );
    let inner = border.inner(area);
    f.render_widget(border, area);
    let columns = usize::from(inner.width / 16).max(1);
    let needed = c.clusters.len()
        + c.clusters
            .iter()
            .map(|cluster| cluster.core_ids.len().div_ceil(columns))
            .sum::<usize>();
    let compact = usize::from(inner.height) < needed;
    let mut row = 0_u16;
    for cluster in &c.clusters {
        line(
            f,
            inner,
            row,
            Line::styled(
                format!(
                    "{}{} {}% avg {} / max {} MHz",
                    cluster.kind,
                    match cluster.kind.as_str() {
                        "X925" => " perf",
                        "A725" => " eff",
                        _ => "",
                    },
                    rounded(&cluster.busy_pct),
                    integer(&cluster.avg_freq_mhz),
                    integer(&cluster.max_freq_mhz)
                ),
                t.title(),
            ),
        );
        row = row.saturating_add(1);
        if compact {
            continue;
        }
        let cell_width = usize::from(inner.width) / columns;
        for ids in cluster.core_ids.chunks(columns) {
            for (column, id) in ids.iter().enumerate() {
                let Some(core) = c.cores.iter().find(|core| core.id == *id) else {
                    continue;
                };
                let text = match core.busy_pct {
                    Val::Ok(v) => {
                        let filled = (v.clamp(0.0, 100.0) / 100.0 * 5.0).round() as usize;
                        format!(
                            "C{id:<2} ▕{}{}▏{v:>3.0}%",
                            "█".repeat(filled),
                            " ".repeat(5 - filled)
                        )
                    }
                    Val::Unavailable(_) => format!("C{id:<2} ▕     ▏n/a"),
                };
                let cell = Rect::new(
                    inner.x + (column * cell_width) as u16,
                    inner.y,
                    cell_width as u16,
                    inner.height,
                );
                let style = core
                    .busy_pct
                    .get()
                    .map_or_else(|| t.dim(), |v| t.usage(v / 100.0));
                line(f, cell, row, Line::styled(text, style));
            }
            row = row.saturating_add(1);
        }
    }
}

fn smart_text(smart: &Val<Smart>, detailed: bool) -> String {
    match smart {
        Val::Unavailable(reason) => format!("SMART {reason}"),
        Val::Ok(s) => {
            let health =
                if s.critical_warning != 0 || s.media_errors > 0 || s.percentage_used >= 100 {
                    "⚠"
                } else {
                    "ok"
                };
            if detailed || health != "ok" {
                format!(
                    "SMART {health} warning 0x{:02x} · used {}% · spare {}% · media errors {}",
                    s.critical_warning, s.percentage_used, s.available_spare_pct, s.media_errors
                )
            } else {
                "SMART ok".into()
            }
        }
    }
}

fn network_lines(net: &Net, width: u16, height: u16, t: &Theme) -> Vec<Line<'static>> {
    let down = net
        .links
        .iter()
        .filter(|link| !link.up)
        .map(|link| link.iface.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let up_rows = usize::from(height);
    let mut lines = Vec::new();
    for link in net.links.iter().filter(|link| link.up).take(up_rows) {
        let render = |compact| {
            let rate = |value: &Val<f64>| {
                if compact {
                    compact_rate(value)
                } else {
                    throughput(value)
                }
            };
            let speed = match link.speed_mbps {
                Val::Ok(speed) => format!(" {}G", speed / 1000),
                Val::Unavailable(_) => String::new(),
            };
            format!(
                "{}{speed} rdma ↓{} ↑{} eth ↓{} ↑{}",
                link.iface,
                rate(&link.rdma_rx_bytes_per_s),
                rate(&link.rdma_tx_bytes_per_s),
                rate(&link.rx_bytes_per_s),
                rate(&link.tx_bytes_per_s),
            )
        };
        let mut text = render(false);
        if Line::raw(text.as_str()).width() > usize::from(width) {
            text = render(true);
        }
        lines.push(Line::styled(text, t.text()));
    }
    if let Some(peer) = &net.peer {
        let name = peer.hostname.as_deref().unwrap_or(&peer.ip);
        if lines.len() < usize::from(height) {
            lines.push(Line::styled(
                format!("peer {name} via {}", peer.iface),
                t.text(),
            ));
        } else if let Some(last) = lines.last_mut() {
            let suffix = format!(" · peer {name}");
            if last.width() + Line::raw(suffix.as_str()).width() <= usize::from(width) {
                last.spans.push(Span::styled(suffix, t.text()));
            }
        }
    }
    if !down.is_empty() && lines.len() < usize::from(height) {
        lines.push(Line::styled(format!("down: {down}"), t.dim()));
    }
    if lines.len() < usize::from(height) {
        let other = net
            .other
            .iter()
            .filter(|iface| iface.up)
            .map(|iface| {
                format!(
                    "{} ↓{} ↑{}",
                    iface.iface,
                    compact_rate(&iface.rx_bytes_per_s),
                    compact_rate(&iface.tx_bytes_per_s),
                )
            })
            .collect::<Vec<_>>()
            .join(" · ");
        if !other.is_empty() {
            lines.push(Line::styled(other, t.text()));
        }
    }
    if lines.is_empty() {
        lines.push(Line::styled("no network interfaces", t.dim()));
    }
    lines
}

pub fn strip(
    f: &mut Frame,
    area: Rect,
    net: &Net,
    disk: &Disk,
    th: &Thermal,
    _h: &History,
    t: &Theme,
) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let boxes = Layout::horizontal([
        Constraint::Percentage(45),
        Constraint::Percentage(25),
        Constraint::Percentage(30),
    ])
    .split(area);
    let network = network_lines(
        net,
        boxes[0].width.saturating_sub(2),
        area.height.saturating_sub(2),
        t,
    );
    let mut storage = Vec::new();
    for dev in &disk.devices {
        storage.push(Line::styled(
            format!(
                "{} r {} w {} {}°C",
                dev.name,
                throughput(&dev.read_bytes_per_s),
                throughput(&dev.write_bytes_per_s),
                rounded(&dev.temp_c),
            ),
            t.text(),
        ));
        storage.push(Line::styled(smart_text(&dev.smart, false), t.dim()));
    }
    if let Some(fs) = disk.filesystems.first() {
        storage.push(Line::styled(
            format!(
                "{} {}/{}",
                fs.mount,
                bytes(fs.total_bytes.saturating_sub(fs.avail_bytes)),
                bytes(fs.total_bytes)
            ),
            t.text(),
        ));
    }
    let mut sensors: Vec<&Sensor> = Vec::new();
    for sensor in &th.sensors {
        if let Some(previous) = sensors.iter_mut().find(|s| s.name == sensor.name) {
            if sensor.temp_c.total_cmp(&previous.temp_c).is_gt() {
                *previous = sensor;
            }
        } else {
            sensors.push(sensor);
        }
    }
    sensors.sort_by(|a, b| b.temp_c.total_cmp(&a.temp_c));
    let mut thermals = Vec::new();
    if let Some(hottest) = sensors.first() {
        thermals.push(Line::styled(
            format!("hottest {} {:.0}°C", hottest.name, hottest.temp_c),
            t.level(th.level),
        ));
    } else {
        thermals.push(Line::styled("sensors n/a", t.dim()));
    }
    let selected = sensors
        .iter()
        .skip(1)
        .filter(|s| {
            matches!(s.name.as_str(), "TGPU" | "TSOC")
                || s.name.starts_with("nvme")
                || s.name == "mlx5 asic"
        })
        .map(|s| format!("{} {:.0}°C", s.name, s.temp_c))
        .collect::<Vec<_>>()
        .join(" · ");
    if !selected.is_empty() {
        thermals.push(Line::styled(selected, t.text()));
    }
    let fans = if th.fans_rpm.is_empty() {
        "n/a".into()
    } else {
        th.fans_rpm
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join("/")
    };
    thermals.push(Line::styled(
        format!("fan {fans} rpm · critical {}°C", rounded(&th.critical_c)),
        t.text(),
    ));
    for (box_area, title, lines, level) in [
        (boxes[0], "NET", network, Level::Ok),
        (boxes[1], "DISK", storage, Level::Ok),
        (boxes[2], "THERMAL", thermals, th.level),
    ] {
        if box_area.width >= 3 && box_area.height >= 2 {
            let mut border = block(title, level, t);
            if title == "DISK" {
                border = border.title_bottom(
                    Line::styled(
                        format!(
                            "io PSI {}%",
                            val(&disk.io_pressure_some_avg10, |v| format!("{v:.1}"))
                        ),
                        t.dim(),
                    )
                    .right_aligned(),
                );
            }
            f.render_widget(Paragraph::new(lines).block(border), box_area);
        }
    }
}

pub fn engines_height(e: &[Engine]) -> u16 {
    if e.is_empty() {
        0
    } else {
        e.len().saturating_add(2).min(usize::from(u16::MAX)) as u16
    }
}

pub fn engines(f: &mut Frame, area: Rect, e: &[Engine], t: &Theme) {
    if e.is_empty() || area.width < 3 || area.height < 2 {
        return;
    }
    let border = block("ENGINES", Level::Ok, t);
    let inner = border.inner(area);
    f.render_widget(border, area);
    for (row, engine) in e.iter().take(usize::from(inner.height)).enumerate() {
        let mut text = if engine.kind == "ollama" {
            let models = engine
                .loaded_models
                .iter()
                .map(|m| format!("{} {}", m.name, bytes(m.size_bytes)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "ollama:{} {}",
                engine.port,
                if models.is_empty() {
                    "idle".into()
                } else {
                    format!("loaded: {models}")
                }
            )
        } else {
            format!(
                "{}:{} {} run {} wait {} KV {}% prompt {} tok/s gen {} tok/s",
                engine.kind,
                engine.port,
                engine.model.as_deref().unwrap_or(""),
                integer(&engine.running),
                integer(&engine.waiting),
                rounded(&engine.kv_cache_pct),
                rounded(&engine.prompt_tokens_per_s),
                rounded(&engine.gen_tokens_per_s),
            )
        };
        if let Some(container) = &engine.container {
            text.push_str(&format!(" [{container}]"));
        }
        line(f, inner, row as u16, Line::styled(text, t.text()));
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

pub fn processes(f: &mut Frame, area: Rect, p: &[Process], view: &ProcView, t: &Theme) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let title = format!(
        "PROCESSES sort:{} filter:{}{}",
        view.sort.label(),
        view.filter,
        if view.editing_filter { "▏" } else { "" }
    );
    let border = block(title, Level::Ok, t);
    let visible = usize::from(border.inner(area).height.saturating_sub(1));
    let shown = [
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
    let rows = visible_processes(p, view)
        .into_iter()
        .take(visible)
        .map(|p| {
            let mut name = p.name.clone();
            if let Some(engine) = &p.engine
                && !p.name.to_lowercase().contains(engine)
            {
                name.push_str(&format!(" {engine}"));
            }
            if let Some(container) = &p.container {
                name.push_str(&format!(
                    " [{}]",
                    container.name.as_deref().unwrap_or(&container.id)
                ));
            }
            let gpu = p.gpu_bytes.as_ref().map(amount).unwrap_or_default();
            Row::new(
                [
                    Cell::from(p.pid.to_string()),
                    Cell::from(p.user.clone()),
                    Cell::from(name),
                    Cell::from(val(&p.cpu_pct, |v| format!("{v:.1}"))),
                    Cell::from(bytes(p.rss_bytes)),
                    Cell::from(bytes(p.peak_rss_bytes)),
                    Cell::from(gpu),
                    Cell::from(p.peak_gpu_bytes.map(bytes).unwrap_or_default()),
                    Cell::from(bytes(p.footprint_bytes)),
                    Cell::from(p.hints.join(", ")).style(t.level(Level::Warn)),
                    Cell::from(p.cmd.clone()),
                ]
                .into_iter()
                .zip(shown)
                .filter_map(|(cell, shown)| shown.then_some(cell)),
            )
            .style(t.text())
        });
    let widths = [
        Constraint::Length(7),
        Constraint::Length(9),
        Constraint::Length(22),
        Constraint::Length(6),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(9),
        Constraint::Length(10),
        Constraint::Length(13),
        Constraint::Min(0),
    ]
    .into_iter()
    .zip(shown)
    .filter_map(|(width, shown)| shown.then_some(width));
    f.render_widget(
        Table::new(rows, widths)
            .header(
                Row::new(
                    [
                        "PID",
                        "USER",
                        "NAME",
                        "CPU%",
                        "RSS",
                        "PEAK RSS",
                        "GPU",
                        "PEAK GPU",
                        "FOOTPRINT",
                        "HINT",
                        "CMD",
                    ]
                    .into_iter()
                    .zip(shown)
                    .filter_map(|(title, shown)| shown.then_some(title)),
                )
                .style(t.title()),
            )
            .column_spacing(1)
            .block(border),
        area,
    );
}

fn overlay(f: &mut Frame, area: Rect, title: &str, lines: Vec<Line<'static>>, t: &Theme) {
    if area.width < 3 || area.height < 2 {
        return;
    }
    let width = area.width.min(100);
    let height = area
        .height
        .min(lines.len().saturating_add(2).min(usize::from(u16::MAX)) as u16);
    let centered = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    f.render_widget(Clear, centered);
    f.render_widget(
        Paragraph::new(lines)
            .style(t.text())
            .block(block(title.to_owned(), Level::Ok, t)),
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
    .map(|s| Line::styled(s, t.text()))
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
        lines.push(Line::styled(
            format!("{} {} — {meaning}", seg.fill(), seg.label()),
            t.seg(seg),
        ));
    }
    lines.push(Line::styled(
        "Every number and its source: METRICS.md",
        t.dim(),
    ));
    overlay(f, area, "HELP · h / Esc closes", lines, t);
}

pub fn thermal_overlay(f: &mut Frame, area: Rect, th: &Thermal, d: &Disk, t: &Theme) {
    let mut lines = th
        .sensors
        .iter()
        .map(|s| Line::styled(format!("{} {:.1}°C", s.name, s.temp_c), t.text()))
        .collect::<Vec<_>>();
    if lines.is_empty() {
        lines.push(Line::styled("sensors n/a", t.dim()));
    }
    for (i, rpm) in th.fans_rpm.iter().enumerate() {
        lines.push(Line::styled(format!("fan{} {rpm} rpm", i + 1), t.text()));
    }
    for rail in &th.power_rails {
        lines.push(Line::styled(
            format!("{} {:.1} W", rail.name, rail.watts),
            t.text(),
        ));
    }
    lines.push(Line::styled(
        format!("critical {}°C", val(&th.critical_c, |v| format!("{v:.1}"))),
        t.level(th.level),
    ));
    for dev in &d.devices {
        lines.push(Line::styled(
            format!(
                "{} {}°C · {}",
                dev.name,
                rounded(&dev.temp_c),
                smart_text(&dev.smart, true)
            ),
            t.text(),
        ));
    }
    overlay(f, area, "THERMALS / SMART · t / Esc closes", lines, t);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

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

    fn snapshot() -> Snapshot {
        Snapshot {
            schema_version: SCHEMA_VERSION,
            taken_unix_ms: 0,
            interval_ms: 1000,
            header: Header {
                hostname: "test-host".into(),
                model: Val::Ok("DGX Spark".into()),
                platform: Platform::Gb10,
                driver_version: Val::Ok("590".into()),
                cuda_version: Val::Ok("13.0".into()),
                kernel: "7.0".into(),
                uptime_secs: 90000,
                self_cpu_pct: Val::Ok(0.1),
                self_rss_bytes: Val::Ok(1024),
                is_root: false,
            },
            memory: Memory {
                total_bytes: 140,
                ledger: Ledger {
                    gpu_bytes: Val::Ok(20),
                    gpu_coverage: GpuCoverage {
                        visible_procs: 1,
                        total_procs: 1,
                        complete: true,
                        note: None,
                    },
                    apps_bytes: 20,
                    shm_bytes: 20,
                    kernel_bytes: 20,
                    cache_bytes: 20,
                    unaccounted_bytes: 20,
                    free_bytes: 20,
                },
                available_bytes: Val::Ok(40),
                large_free_bytes: Val::Ok(20),
                large_block_bytes: 4 << 20,
                lowest_available: Val::Ok(LowWater {
                    bytes: 40,
                    at_unix_ms: 0,
                }),
                swap_total_bytes: 100,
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
            },
            gpu: GpuPanel {
                devices: Val::Ok(vec![GpuDevice {
                    index: 0,
                    name: "GB10".into(),
                    unified: true,
                    vram_total_bytes: Val::na("unified memory"),
                    vram_used_bytes: Val::na("unified memory"),
                    util_pct: Val::Ok(96),
                    sm_clock_mhz: Val::Ok(2476),
                    sm_clock_max_mhz: Val::Ok(3003),
                    pstate: Val::Ok(0),
                    temp_c: Val::Ok(70),
                    power_w: Val::Ok(43.7),
                    energy_j: Val::Ok(100.0),
                    throttle_reasons: Val::Ok(vec!["gpu_idle".into()]),
                    alloc_bytes: Val::Ok(20),
                }]),
            },
            cpu: Cpu {
                total_pct: Val::Ok(50.0),
                cores: (0..4)
                    .map(|id| Core {
                        id,
                        kind: "X925".into(),
                        busy_pct: Val::Ok(50.0),
                        freq_mhz: Val::Ok(2000),
                    })
                    .collect(),
                clusters: vec![CoreCluster {
                    kind: "X925".into(),
                    perf: true,
                    core_ids: vec![0, 1, 2, 3],
                    busy_pct: Val::Ok(50.0),
                    avg_freq_mhz: Val::Ok(2000),
                    max_freq_mhz: Val::Ok(3000),
                }],
                load_avg: [1.0, 2.0, 3.0],
                pinned_cores: 0,
            },
            net: Net {
                links: vec![NetLink {
                    iface: "cx7".into(),
                    rdma_dev: Some("roce".into()),
                    up: true,
                    speed_mbps: Val::Ok(200000),
                    rx_bytes_per_s: Val::Ok(1024.0),
                    tx_bytes_per_s: Val::Ok(2048.0),
                    rdma_rx_bytes_per_s: Val::Ok(4096.0),
                    rdma_tx_bytes_per_s: Val::Ok(8192.0),
                    errors: 0,
                }],
                other: vec![NetIface {
                    iface: "wifi".into(),
                    kind: "wifi".into(),
                    up: true,
                    rx_bytes_per_s: Val::Ok(100.0),
                    tx_bytes_per_s: Val::Ok(200.0),
                }],
                peer: Some(Peer {
                    iface: "cx7".into(),
                    ip: "192.0.2.2".into(),
                    hostname: Some("peer".into()),
                }),
            },
            thermal: Thermal {
                sensors: vec![
                    Sensor {
                        name: "TGPU".into(),
                        temp_c: 70.0,
                    },
                    Sensor {
                        name: "TSOC".into(),
                        temp_c: 65.0,
                    },
                ],
                fans_rpm: vec![1500],
                power_rails: vec![PowerRail {
                    name: "CPU".into(),
                    watts: 10.0,
                }],
                critical_c: Val::Ok(104.8),
                level: Level::Ok,
            },
            disk: Disk {
                devices: vec![BlockDev {
                    name: "nvme0n1".into(),
                    read_bytes_per_s: Val::Ok(1024.0),
                    write_bytes_per_s: Val::Ok(2048.0),
                    temp_c: Val::Ok(40.0),
                    smart: Val::na("needs root"),
                }],
                filesystems: vec![Filesystem {
                    mount: "/".into(),
                    total_bytes: 10000,
                    avail_bytes: 5000,
                }],
                io_pressure_some_avg10: Val::Ok(0.0),
            },
            processes: vec![
                process(1, "small", None, Val::Ok(5.0), 10),
                process(2, "worker", Some(Val::Ok(100)), Val::Ok(80.0), 20),
            ],
            engines: vec![
                Engine {
                    kind: "vllm".into(),
                    port: 8000,
                    model: Some("Qwen".into()),
                    running: Val::Ok(1),
                    waiting: Val::Ok(2),
                    kv_cache_pct: Val::Ok(50.0),
                    prompt_tokens_per_s: Val::Ok(100.0),
                    gen_tokens_per_s: Val::Ok(20.0),
                    loaded_models: vec![],
                    pid: Some(2),
                    container: Some("bench".into()),
                },
                Engine {
                    kind: "ollama".into(),
                    port: 11434,
                    model: None,
                    running: Val::na("not supported"),
                    waiting: Val::na("not supported"),
                    kv_cache_pct: Val::na("not supported"),
                    prompt_tokens_per_s: Val::na("not supported"),
                    gen_tokens_per_s: Val::na("not supported"),
                    loaded_models: vec![],
                    pid: None,
                    container: None,
                },
            ],
            alerts: vec![Alert {
                level: Level::Warn,
                source: "memory".into(),
                message: "test alert".into(),
            }],
        }
    }

    fn buffer_line(terminal: &Terminal<TestBackend>, y: u16) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn ledger_fills_exact_width_without_color() {
        let s = snapshot();
        for width in [80, 200] {
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).expect("terminal");
            terminal
                .draw(|f| {
                    memory(
                        f,
                        Rect::new(0, 0, width, 6),
                        &s.memory,
                        &History::default(),
                        &Theme { color: false },
                    )
                })
                .expect("draw");
            let bar = buffer_line(&terminal, 1);
            let chars = bar
                .chars()
                .skip(1)
                .take(usize::from(width - 2))
                .collect::<Vec<_>>();
            assert_eq!(chars.len(), usize::from(width - 2));
            assert!(
                chars
                    .iter()
                    .all(|c| Seg::ALL.iter().any(|seg| seg.fill() == *c))
            );
            for seg in Seg::ALL {
                assert!(chars.contains(&seg.fill()), "missing {}", seg.label());
            }
            if width == 200 {
                assert!(buffer_line(&terminal, 2).contains("unaccounted"));
            }
        }
    }

    #[test]
    fn ledger_rounding_covers_overlap_and_unknown_gpu() {
        let mut m = snapshot().memory;
        for width in 0..100 {
            assert_eq!(ledger_widths(&m, width).iter().sum::<u16>(), width);
        }
        m.ledger.unaccounted_bytes = -50;
        assert_eq!(ledger_widths(&m, 78)[5], 0);
        assert_eq!(ledger_widths(&m, 78).iter().sum::<u16>(), 78);
        m.ledger.gpu_bytes = Val::na("query failed");
        assert_eq!(ledger_widths(&m, 78)[0], 0);
        assert_eq!(ledger_widths(&m, 78).iter().sum::<u16>(), 78);
    }

    #[test]
    fn every_panel_handles_normal_and_tiny_areas() {
        let s = snapshot();
        let t = Theme { color: false };
        let mut h = History::new(10);
        h.mem_used_frac.extend([0.2, 0.5, 0.4]);
        h.gpu_util.extend([0.1, 0.96, 0.5]);
        for (width, height) in [(80, 24), (200, 50), (10, 3), (0, 0), (1, 1)] {
            let mut terminal =
                Terminal::new(TestBackend::new(width.max(1), height.max(1))).expect("terminal");
            for panel in 0..10 {
                terminal
                    .draw(|f| {
                        let area = Rect::new(0, 0, width, height);
                        match panel {
                            0 => header(f, area, &s, 1000, &t),
                            1 => alerts(f, area, &s.alerts, &t),
                            2 => memory(f, area, &s.memory, &h, &t),
                            3 => gpu(f, area, &s.gpu, &s.thermal.power_rails, &h, &t),
                            4 => cpu(f, area, &s.cpu, &h, &t),
                            5 => strip(f, area, &s.net, &s.disk, &s.thermal, &h, &t),
                            6 => engines(f, area, &s.engines, &t),
                            7 => processes(f, area, &s.processes, &ProcView::default(), &t),
                            8 => help_overlay(f, area, &t),
                            _ => thermal_overlay(f, area, &s.thermal, &s.disk, &t),
                        }
                    })
                    .expect("draw");
            }
        }
    }

    #[test]
    fn process_filter_and_all_sort_orders() {
        let mut p = vec![
            process(40, "low", None, Val::Ok(5.0), 500),
            process(30, "gpu", Some(Val::Ok(1000)), Val::Ok(10.0), 100),
            process(
                20,
                "hidden",
                Some(Val::na("size unavailable")),
                Val::na("warming up"),
                200,
            ),
            process(10, "fast", Some(Val::Ok(0)), Val::Ok(90.0), 50),
        ];
        p[1].engine = Some("vllm".into());
        p[1].container = Some(Container {
            id: "abcdef".into(),
            name: Some("QBench".into()),
        });
        p[0].user = "Jared".into();
        let ids = |view: &ProcView| {
            visible_processes(&p, view)
                .iter()
                .map(|p| p.pid)
                .collect::<Vec<_>>()
        };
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
            assert_eq!(ids(&view), expected);
            let mut terminal = Terminal::new(TestBackend::new(200, 10)).expect("terminal");
            terminal
                .draw(|f| processes(f, f.area(), &p, &view, &Theme { color: false }))
                .expect("draw sort");
            for (row, pid) in expected.iter().enumerate() {
                let rendered = buffer_line(&terminal, row as u16 + 2);
                assert_eq!(
                    rendered.trim_start_matches('│').split_whitespace().next(),
                    Some(pid.to_string().as_str())
                );
            }
        }
        for (filter, expected) in [
            ("QBEnch", vec![30]),
            ("VLLM", vec![30]),
            ("JARED", vec![40]),
            ("/bin/fast", vec![10]),
            ("HIDDEN", vec![20]),
            ("missing", vec![]),
        ] {
            assert_eq!(
                ids(&ProcView {
                    filter: filter.into(),
                    ..Default::default()
                }),
                expected
            );
        }
        let mut terminal = Terminal::new(TestBackend::new(200, 10)).expect("terminal");
        terminal
            .draw(|f| {
                processes(
                    f,
                    f.area(),
                    &p,
                    &ProcView {
                        sort: SortKey::Pid,
                        filter: "QBENCH".into(),
                        editing_filter: true,
                    },
                    &Theme { color: false },
                )
            })
            .expect("draw");
        assert!(buffer_line(&terminal, 0).contains("filter:QBENCH▏"));
        assert!(buffer_line(&terminal, 2).contains("QBench"));
        assert!(!buffer_line(&terminal, 3).contains("hidden"));
    }

    #[test]
    fn cpu_compacts_when_core_rows_do_not_fit() {
        let s = snapshot();
        let mut terminal = Terminal::new(TestBackend::new(80, 8)).expect("terminal");
        let t = Theme { color: false };
        terminal
            .draw(|f| {
                cpu(
                    f,
                    Rect::new(0, 0, 80, cpu_height(&s.cpu, true)),
                    &s.cpu,
                    &History::default(),
                    &t,
                )
            })
            .expect("compact");
        assert!(buffer_line(&terminal, 1).contains("X925 perf"));
        assert!(!buffer_line(&terminal, 1).contains("C0"));
        terminal
            .draw(|f| {
                cpu(
                    f,
                    Rect::new(0, 0, 80, cpu_height(&s.cpu, false)),
                    &s.cpu,
                    &History::default(),
                    &t,
                )
            })
            .expect("cores");
        assert!(buffer_line(&terminal, 2).contains("C0"));
    }

    #[test]
    fn cpu_qualifiers_only_describe_known_arm_core_kinds() {
        let mut c = snapshot().cpu;
        let mut terminal = Terminal::new(TestBackend::new(80, 3)).expect("terminal");
        for (kind, perf, expected) in [
            ("X925", false, "X925 perf 50%"),
            ("A725", true, "A725 eff 50%"),
            ("cpu", false, "cpu 50%"),
            ("part 0xd49", true, "part 0xd49 50%"),
        ] {
            c.clusters[0].kind = kind.into();
            c.clusters[0].perf = perf;
            terminal
                .draw(|f| {
                    cpu(
                        f,
                        f.area(),
                        &c,
                        &History::default(),
                        &Theme { color: false },
                    )
                })
                .expect("draw");
            let row = buffer_line(&terminal, 1);
            assert!(row.contains(expected));
            if !matches!(kind, "X925" | "A725") {
                assert!(!row.contains("perf"));
                assert!(!row.contains("eff"));
            }
        }
    }

    #[test]
    fn process_peak_columns_render_values_and_yield_to_narrow_tables() {
        let mut p = process(7, "worker", Some(Val::Ok(4 << 20)), Val::Ok(25.0), 2 << 20);
        p.peak_rss_bytes = 8 << 20;
        p.peak_gpu_bytes = Some(16 << 20);
        p.cmd = "command-with-a-long-tail".repeat(5);
        for width in [80, 95, 100, 120, 200] {
            let mut terminal = Terminal::new(TestBackend::new(width, 5)).expect("terminal");
            terminal
                .draw(|f| {
                    processes(
                        f,
                        f.area(),
                        std::slice::from_ref(&p),
                        &ProcView::default(),
                        &Theme { color: false },
                    )
                })
                .expect("draw");
            let header = buffer_line(&terminal, 1);
            let row = buffer_line(&terminal, 2);
            if width < 100 {
                assert!(!header.contains("PEAK RSS"));
            }
            if width < 90 {
                assert!(!header.contains("PEAK GPU"));
            }
            if width >= 120 {
                let rss = header.find("RSS").expect("RSS");
                let peak_rss = header.find("PEAK RSS").expect("PEAK RSS");
                let gpu = header[peak_rss + 8..].find("GPU").expect("GPU") + peak_rss + 8;
                let peak_gpu = header.find("PEAK GPU").expect("PEAK GPU");
                assert!(rss < peak_rss && peak_rss < gpu && gpu < peak_gpu);
                assert!(row[rss..peak_rss].contains("2.0 MiB"));
                assert!(row[peak_rss..gpu].contains("8.0 MiB"));
                assert!(row[gpu..peak_gpu].contains("4.0 MiB"));
                assert!(row[peak_gpu..].contains("16.0 MiB"));
                assert_eq!(row.contains("command-with-a-long-tail"), width == 200);
            }
        }
    }

    #[test]
    fn network_prioritizes_up_links_and_peer_over_down_summary() {
        let mut s = snapshot();
        let mut up = s.net.links[0].clone();
        up.iface = "cx0".into();
        up.rdma_rx_bytes_per_s = Val::Ok(359.0 * 1024.0 * 1024.0);
        let mut other_up = up.clone();
        other_up.iface = "cx1".into();
        let mut down = up.clone();
        down.iface = "cx2".into();
        down.up = false;
        down.speed_mbps = Val::na("link down");
        let mut other_down = down.clone();
        other_down.iface = "cx3".into();
        s.net.links = vec![down, up, other_down, other_up];
        s.net.peer.as_mut().expect("peer").iface = "cx0".into();
        let mut terminal = Terminal::new(TestBackend::new(80, 6)).expect("terminal");
        for height in [5, 6] {
            terminal
                .draw(|f| {
                    strip(
                        f,
                        Rect::new(0, 0, 80, height),
                        &s.net,
                        &s.disk,
                        &s.thermal,
                        &History::default(),
                        &Theme { color: false },
                    )
                })
                .expect("draw");
            let rows = (1..height - 1)
                .map(|y| {
                    buffer_line(&terminal, y)
                        .chars()
                        .take(36)
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            let text = rows.join("\n");
            assert!(rows[0].contains("cx0 200G rdma ↓359M"));
            assert!(text.contains("peer peer via cx0"));
            assert!(rows[1].contains("cx1 200G rdma"));
            if height == 5 {
                assert!(!text.contains("down:"));
            } else {
                assert_eq!(text.matches("down:").count(), 1);
                assert!(text.contains("down: cx2, cx3"));
            }
            assert!(!text.contains("n/aG"));
        }
        assert_eq!(compact_rate(&Val::na("warming up")), "n/a");
        let mut terminal = Terminal::new(TestBackend::new(200, 2)).expect("terminal");
        terminal
            .draw(|f| {
                let lines = network_lines(&s.net, 200, 2, &Theme { color: false });
                f.render_widget(Paragraph::new(lines), f.area());
            })
            .expect("draw inline peer");
        assert!(buffer_line(&terminal, 0).contains("cx0 200G rdma"));
        let last = buffer_line(&terminal, 1);
        assert!(last.contains("cx1 200G rdma"));
        assert!(last.contains(" · peer peer"));
        assert!(!last.contains("down:"));
    }

    #[test]
    fn thermal_names_are_unique_and_keep_the_hottest_reading() {
        let mut s = snapshot();
        s.thermal.sensors = vec![
            Sensor {
                name: "mlx5 asic".into(),
                temp_c: 40.0,
            },
            Sensor {
                name: "TSOC".into(),
                temp_c: 55.0,
            },
            Sensor {
                name: "mlx5 asic".into(),
                temp_c: 64.0,
            },
            Sensor {
                name: "TSOC".into(),
                temp_c: 50.0,
            },
        ];
        let mut terminal = Terminal::new(TestBackend::new(200, 5)).expect("terminal");
        terminal
            .draw(|f| {
                strip(
                    f,
                    f.area(),
                    &s.net,
                    &s.disk,
                    &s.thermal,
                    &History::default(),
                    &Theme { color: false },
                )
            })
            .expect("draw");
        let text = (1..4)
            .map(|y| buffer_line(&terminal, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches("mlx5 asic").count(), 1);
        assert!(text.contains("mlx5 asic 64°C"));
        assert_eq!(text.matches("TSOC").count(), 1);
        assert!(text.contains("TSOC 55°C"));
    }

    #[test]
    fn memory_keeps_the_full_ledger_at_narrow_widths() {
        let mut m = snapshot().memory;
        m.total_bytes = 122 << 30;
        m.ledger.gpu_bytes = Val::Ok(72 << 30);
        m.ledger.apps_bytes = 15 << 30;
        m.ledger.shm_bytes = 640 << 20;
        m.ledger.kernel_bytes = 1400 << 20;
        m.ledger.cache_bytes = 9 << 30;
        m.ledger.unaccounted_bytes = 3 << 30;
        m.ledger.free_bytes = 20 << 30;
        m.available_bytes = Val::Ok(28 << 30);
        m.large_free_bytes = Val::Ok(17 << 30);
        m.lowest_available = Val::Ok(LowWater {
            bytes: 27 << 30,
            at_unix_ms: 0,
        });
        m.swap_total_bytes = 16 << 30;
        let mut h = History::default();
        h.mem_used_frac.push_back(1.0);
        for width in [80, 120, 200] {
            let mut terminal = Terminal::new(TestBackend::new(width, 6)).expect("terminal");
            terminal
                .draw(|f| memory(f, f.area(), &m, &h, &Theme { color: false }))
                .expect("draw");
            let legend = format!(
                "{}\n{}",
                buffer_line(&terminal, 2),
                buffer_line(&terminal, 3)
            );
            assert!(legend.contains(if width == 200 { "unaccounted" } else { "unacc" }));
            assert!(legend.contains("free"));
            if width == 80 {
                assert!(buffer_line(&terminal, 3).contains("free"));
                assert!(buffer_line(&terminal, 4).contains("swap 0B/16.0G"));
            } else if width == 120 {
                assert!(buffer_line(&terminal, 2).contains("free"));
                assert!(buffer_line(&terminal, 4).contains('█'));
            }
        }
        for (gpu, complete, expected) in [
            (Val::Ok(72 << 30), true, "✓"),
            (Val::Ok(72 << 30), false, "partial"),
            (Val::na("query failed"), false, "n/a"),
        ] {
            m.ledger.gpu_bytes = gpu;
            m.ledger.gpu_coverage.complete = complete;
            m.ledger.unaccounted_bytes = -(3 << 30);
            m.pressure.oom_kills_since_start = Val::Ok(2);
            let mut terminal = Terminal::new(TestBackend::new(80, 6)).expect("terminal");
            terminal
                .draw(|f| memory(f, f.area(), &m, &h, &Theme { color: false }))
                .expect("draw");
            let text = (2..5)
                .map(|y| buffer_line(&terminal, y))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains(expected));
            assert!(text.contains("?unacc -3.0G"));
            assert!(text.contains("free"));
            assert!(text.contains("OOM kills 2"));
        }
    }

    #[test]
    fn gpu_history_fills_remaining_rows_after_devices_and_power() {
        let mut s = snapshot();
        let mut h = History::default();
        h.gpu_util.push_back(1.0);
        for devices in [1, 2] {
            if devices == 2 {
                let Val::Ok(gpus) = &mut s.gpu.devices else {
                    panic!("devices")
                };
                let mut second = gpus[0].clone();
                second.index = 1;
                gpus.push(second);
            }
            let mut terminal = Terminal::new(TestBackend::new(100, 12)).expect("terminal");
            terminal
                .draw(|f| {
                    gpu(
                        f,
                        f.area(),
                        &s.gpu,
                        &s.thermal.power_rails,
                        &h,
                        &Theme { color: false },
                    )
                })
                .expect("draw");
            let first_spark_row = 2 * devices + 2;
            assert!(buffer_line(&terminal, first_spark_row - 1).contains("power: CPU"));
            for row in first_spark_row..11 {
                assert_eq!(terminal.backend().buffer()[(1, row)].symbol(), "█");
            }
            if devices == 2 {
                assert!(buffer_line(&terminal, 3).contains("GPU1"));
            }
        }
    }

    #[test]
    fn panels_do_not_write_outside_their_rectangles() {
        let mut s = snapshot();
        s.memory.pressure.swap_in_bytes_per_s = Val::Ok(1e15);
        s.engines[0].model = Some("=".repeat(300));
        let Val::Ok(devices) = &mut s.gpu.devices else {
            panic!("devices")
        };
        devices[0].unified = false;
        devices[0].vram_total_bytes = Val::Ok(100);
        devices[0].vram_used_bytes = Val::Ok(50);
        let t = Theme { color: false };
        let h = History::default();
        for width in [80, 120, 200] {
            let area = Rect::new(2, 2, width - 4, 10);
            let mut terminal = Terminal::new(TestBackend::new(width, 16)).expect("terminal");
            for panel in 0..7 {
                terminal
                    .draw(|f| {
                        for y in 0..16 {
                            f.render_widget(
                                Paragraph::new("=".repeat(usize::from(width))),
                                Rect::new(0, y, width, 1),
                            );
                        }
                        match panel {
                            0 => memory(f, area, &s.memory, &h, &t),
                            1 => gpu(f, area, &s.gpu, &[], &h, &t),
                            2 => cpu(f, area, &s.cpu, &h, &t),
                            3 => strip(f, area, &s.net, &s.disk, &s.thermal, &h, &t),
                            4 => engines(f, area, &s.engines, &t),
                            5 => processes(f, area, &s.processes, &ProcView::default(), &t),
                            _ => alerts(f, area, &s.alerts, &t),
                        }
                    })
                    .expect("draw");
                for y in 0..16 {
                    for x in 0..width {
                        if x < area.x || x >= area.right() || y < area.y || y >= area.bottom() {
                            assert_eq!(
                                terminal.backend().buffer()[(x, y)].symbol(),
                                "=",
                                "panel {panel} at {x},{y}"
                            );
                        }
                    }
                }
                if panel == 4 {
                    let border = buffer_line(&terminal, area.y);
                    assert!(
                        !border
                            .chars()
                            .skip(2)
                            .take(usize::from(width - 4))
                            .any(|c| c == '=')
                    );
                }
            }
        }
    }
}
