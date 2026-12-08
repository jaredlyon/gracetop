use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::model::{Alert, Disk, History, Level, Net, Sensor, Smart, Thermal, Val};
use crate::ui::draw::{self, TabPos};
use crate::ui::format::val;
use crate::ui::theme::{BoxKind, Grad, Theme};

use super::{box_level, compact_bytes, compact_rate, draw_alert_tabs, fan_rpm, rounded};

pub const STRIP_HEIGHT: u16 = 6;

#[allow(clippy::too_many_arguments)]
pub fn strip(
    f: &mut Frame,
    area: Rect,
    net: &Net,
    disk: &Disk,
    th: &Thermal,
    h: &History,
    thermal_alerts: &[&Alert],
    t: &Theme,
) {
    if area.is_empty() {
        return;
    }
    let boxes = Layout::horizontal([
        Constraint::Percentage(45),
        Constraint::Percentage(25),
        Constraint::Percentage(30),
    ])
    .split(area);
    network(f, boxes[0], net, h, t);
    storage(f, boxes[1], disk, t);
    thermals(f, boxes[2], th, thermal_alerts, t);
}

fn network(f: &mut Frame, area: Rect, net: &Net, h: &History, t: &Theme) {
    let border = draw::btop_box("net", BoxKind::Net, Level::Ok, t);
    let inner = border.inner(area);
    f.render_widget(border, area);
    // Leave the title's seven columns free before adding a second top tab.
    if area.width >= 18 {
        let rdma = net
            .links
            .iter()
            .any(|l| l.rdma_rx_bytes_per_s.ok().is_some() || l.rdma_tx_bytes_per_s.ok().is_some());
        draw::tab(
            f.buffer_mut(),
            area,
            true,
            TabPos::Right(0),
            Line::styled(if rdma { "rdma" } else { "eth" }, t.main()),
            t.outline(BoxKind::Net, Level::Ok),
        );
    }
    let text_cap = if inner.width < 30 {
        inner.width
    } else {
        inner.width - 12
    };
    let lines = network_lines(net, text_cap, inner.height, t);
    let text_width = if inner.width < 30 {
        inner.width
    } else {
        lines
            .iter()
            .map(Line::width)
            .max()
            .unwrap_or(0)
            .min(usize::from(text_cap)) as u16
    };
    // One blank column separates the graph from the text, as in btop's net box.
    let graph_width = inner.width.saturating_sub(text_width).saturating_sub(1);
    let text = Rect::new(
        inner.right() - text_width,
        inner.y,
        text_width,
        inner.height,
    );
    f.render_widget(Paragraph::new(lines), text);
    if graph_width == 0 || inner.height == 0 {
        return;
    }
    let graph_area = Rect::new(inner.x, inner.y, graph_width, inner.height);
    if net.links.is_empty() {
        let (samples, _) = draw::autoscale(
            &h.net_bytes_per_s,
            draw::visible_samples(graph_width, t),
            1.0,
        );
        draw::graph(
            f.buffer_mut(),
            graph_area,
            &samples,
            Grad::Download,
            false,
            t,
        );
        let label = match h.net_bytes_per_s.back() {
            Some(current) => format!("▼ {}/s", compact_bytes(*current as u64)),
            None => "▼ n/a".into(),
        };
        graph_label(f, graph_area, label, t);
    } else {
        let rx_height = inner.height.div_ceil(2);
        for (area, history, grad, inverted, arrow) in [
            (
                Rect::new(inner.x, inner.y, graph_width, rx_height),
                &h.fabric_rx_bytes_per_s,
                Grad::Download,
                false,
                '▼',
            ),
            (
                Rect::new(
                    inner.x,
                    inner.y + rx_height,
                    graph_width,
                    inner.height - rx_height,
                ),
                &h.fabric_tx_bytes_per_s,
                Grad::Upload,
                true,
                '▲',
            ),
        ] {
            let label = match history.back() {
                Some(current) => format!("{arrow} {}/s", compact_bytes(*current as u64)),
                None => format!("{arrow} n/a"),
            };
            let (samples, _) = draw::autoscale(history, draw::visible_samples(graph_width, t), 1.0);
            draw::graph(f.buffer_mut(), area, &samples, grad, inverted, t);
            graph_label(f, area, label, t);
        }
    }
}

fn graph_label(f: &mut Frame, area: Rect, label: String, t: &Theme) {
    if area.is_empty() {
        return;
    }
    let width = Line::raw(label.as_str())
        .width()
        .min(usize::from(area.width)) as u16;
    f.render_widget(
        Paragraph::new(Line::styled(label, t.graph_text())),
        Rect::new(area.x, area.y, width, 1),
    );
}

fn network_lines(net: &Net, width: u16, height: u16, t: &Theme) -> Vec<Line<'static>> {
    let up_count = net.links.iter().filter(|l| l.up).count();
    let down = net
        .links
        .iter()
        .filter(|l| !l.up)
        .map(|l| l.iface.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let room = usize::from(height);
    let management = net.other.iter().any(|i| i.up);
    let can_expand =
        up_count * 2 + usize::from(net.peer.is_some()) + usize::from(management) <= room;
    let mut lines = Vec::new();
    let mut omitted = up_count.saturating_sub(room) + net.other.iter().filter(|i| i.up).count();
    let mut last_interfaces = 0;
    for link in net.links.iter().filter(|l| l.up).take(room) {
        let speed = link
            .speed_mbps
            .get()
            .map(|v| format!(" {}G", v / 1000))
            .unwrap_or_default();
        let rx = link
            .rdma_rx_bytes_per_s
            .ok()
            .map(|_| &link.rdma_rx_bytes_per_s)
            .unwrap_or(&link.rx_bytes_per_s);
        let tx = link
            .rdma_tx_bytes_per_s
            .ok()
            .map(|_| &link.rdma_tx_bytes_per_s)
            .unwrap_or(&link.tx_bytes_per_s);
        let rx_kind = if link.rdma_rx_bytes_per_s.ok().is_some() {
            "rdma"
        } else {
            "eth"
        };
        let tx_kind = if link.rdma_tx_bytes_per_s.ok().is_some() {
            "rdma"
        } else {
            "eth"
        };
        let mixed = rx_kind != tx_kind;
        let mut rates = if width >= 44 {
            format!(
                "rdma ▼{} ▲{} eth ▼{} ▲{}",
                compact_rate(&link.rdma_rx_bytes_per_s),
                compact_rate(&link.rdma_tx_bytes_per_s),
                compact_rate(&link.rx_bytes_per_s),
                compact_rate(&link.tx_bytes_per_s),
            )
        } else if mixed {
            format!(
                "▼{} {rx_kind} ▲{} {tx_kind}",
                compact_rate(rx),
                compact_rate(tx)
            )
        } else {
            format!("▼{} ▲{} {rx_kind}", compact_rate(rx), compact_rate(tx))
        };
        let mut text = format!("{}{speed} {rates}", link.iface);
        if Line::raw(text.as_str()).width() > usize::from(width) && !mixed && width < 44 {
            rates.truncate(rates.len() - rx_kind.len() - 1);
            text = format!("{}{speed} {rates}", link.iface);
        }
        if Line::raw(text.as_str()).width() > usize::from(width) && can_expand {
            let mut name = format!("{}{speed}", link.iface);
            if Line::raw(name.as_str()).width() > usize::from(width) {
                name.clone_from(&link.iface);
            }
            lines.push(Line::styled(name, t.main()));
            lines.push(Line::styled(rates, t.main()));
            last_interfaces = 0;
        } else {
            if Line::raw(text.as_str()).width() > usize::from(width) {
                text = format!("{} {rates}", link.iface);
            }
            if Line::raw(text.as_str()).width() > usize::from(width) {
                text = if !mixed && width < 44 {
                    format!("{} ▼{} ▲{}", link.iface, compact_rate(rx), compact_rate(tx))
                } else if Line::raw(rates.as_str()).width() <= usize::from(width) {
                    rates
                } else {
                    link.iface.clone()
                };
            }
            lines.push(Line::styled(text, t.main()));
            last_interfaces = 1;
        }
    }
    if let Some(peer) = &net.peer {
        let name = peer.hostname.as_deref().unwrap_or(&peer.ip);
        if lines.len() < room {
            lines.push(Line::styled(format!("peer {name}"), t.main()));
            last_interfaces = 0;
        } else if let Some(last) = lines.last_mut() {
            let suffix = format!(" · peer {name}");
            if last.width() + Line::raw(suffix.as_str()).width() <= usize::from(width) {
                last.spans.push(Span::styled(suffix, t.main()));
            }
        }
    }
    if management && lines.len() < room {
        let mut text = String::new();
        last_interfaces = 0;
        for iface in net.other.iter().filter(|i| i.up) {
            let piece = format!(
                "{} ▼{} ▲{}",
                iface.iface,
                compact_rate(&iface.rx_bytes_per_s),
                compact_rate(&iface.tx_bytes_per_s)
            );
            if Line::raw(text.as_str()).width()
                + usize::from(!text.is_empty())
                + Line::raw(piece.as_str()).width()
                <= usize::from(width)
            {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&piece);
                omitted -= 1;
                last_interfaces += 1;
            }
        }
        if text.is_empty() {
            text = net.other.iter().find(|i| i.up).unwrap().iface.clone();
            omitted -= 1;
            last_interfaces = 1;
        }
        lines.push(Line::styled(text, t.main()));
    }
    if !down.is_empty() && lines.len() < room {
        lines.push(Line::styled(format!("down: {down}"), t.inactive()));
        last_interfaces = 0;
    }
    if omitted > 0
        && let Some(last) = lines.last_mut()
    {
        let suffix = format!(" +{omitted} more");
        if last.width() + Line::raw(suffix.as_str()).width() <= usize::from(width) {
            last.spans.push(Span::styled(suffix, t.inactive()));
        } else {
            omitted += last_interfaces;
            *last = Line::styled(format!("+{omitted} more"), t.inactive());
        }
    }
    if lines.is_empty() {
        lines.push(Line::styled("no network interfaces", t.inactive()));
    }
    lines
}

fn storage(f: &mut Frame, area: Rect, disk: &Disk, t: &Theme) {
    let border = draw::btop_box("disk", BoxKind::Disk, Level::Ok, t);
    let inner = border.inner(area);
    f.render_widget(border, area);
    let mut row = 0;
    for dev in disk.devices.iter().take(usize::from(inner.height)) {
        f.render_widget(
            Paragraph::new(Line::styled(
                format!(
                    "{} ▼{} ▲{} {}°C",
                    dev.name,
                    compact_rate(&dev.read_bytes_per_s),
                    compact_rate(&dev.write_bytes_per_s),
                    rounded(&dev.temp_c)
                ),
                t.main(),
            )),
            Rect::new(inner.x, inner.y + row, inner.width, 1),
        );
        row += 1;
    }
    for fs in disk
        .filesystems
        .iter()
        .take(usize::from(inner.height - row))
    {
        let used = fs.used_bytes;
        let prefix = format!("{} ", fs.mount);
        let suffix = format!(" {}/{}", compact_bytes(used), compact_bytes(fs.total_bytes));
        let prefix_width = Line::raw(prefix.as_str())
            .width()
            .min(usize::from(inner.width)) as u16;
        let suffix_width = Line::raw(suffix.as_str()).width() as u16;
        let meter_width = inner.width.saturating_sub(prefix_width + suffix_width);
        let y = inner.y + row;
        f.render_widget(
            Paragraph::new(Line::styled(prefix, t.main())),
            Rect::new(inner.x, y, prefix_width, 1),
        );
        draw::meter(
            f.buffer_mut(),
            Rect::new(inner.x + prefix_width, y, meter_width, 1),
            if fs.total_bytes == 0 {
                0.0
            } else {
                used as f64 / fs.total_bytes as f64
            },
            Grad::Used,
            t,
        );
        let suffix_x = inner.x + prefix_width + meter_width;
        f.render_widget(
            Paragraph::new(Line::styled(suffix, t.main())),
            Rect::new(suffix_x, y, inner.right() - suffix_x, 1),
        );
        row += 1;
    }
    for dev in disk.devices.iter().take(usize::from(inner.height - row)) {
        let level = match &dev.smart {
            Val::Ok(s)
                if s.critical_warning != 0 || s.media_errors > 0 || s.percentage_used >= 100 =>
            {
                Level::Warn
            }
            _ => Level::Ok,
        };
        f.render_widget(
            Paragraph::new(Line::styled(smart_text(&dev.smart, false), t.level(level))),
            Rect::new(inner.x, inner.y + row, inner.width, 1),
        );
        row += 1;
    }
    draw::tab(
        f.buffer_mut(),
        area,
        false,
        TabPos::Right(0),
        Line::styled(
            format!(
                "io PSI {}%",
                val(&disk.io_pressure_some_avg10, |v| format!("{v:.1}"))
            ),
            t.main(),
        ),
        t.outline(BoxKind::Disk, Level::Ok),
    );
}

pub(super) fn smart_text(smart: &Val<Smart>, detailed: bool) -> String {
    match smart {
        Val::Unavailable(reason) => format!("SMART {reason}"),
        Val::Ok(s) => {
            let health =
                if s.critical_warning != 0 || s.media_errors > 0 || s.percentage_used >= 100 {
                    "⚠ warn"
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

fn thermals(f: &mut Frame, area: Rect, th: &Thermal, alerts: &[&Alert], t: &Theme) {
    let level = box_level(th.level, alerts);
    let border = draw::btop_box("thermal", BoxKind::Thermal, level, t);
    let inner = border.inner(area);
    f.render_widget(border, area);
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
    let mut lines = Vec::new();
    let first = if let Some(hottest) = sensors.first() {
        Line::from(vec![
            Span::styled(format!("hottest {} ", hottest.name), t.main()),
            temperature(hottest.temp_c, th, t),
        ])
    } else {
        Line::styled("sensors n/a", t.inactive())
    };
    lines.push(first);
    let mut selected = Line::default();
    for sensor in sensors.iter().skip(1).filter(|s| {
        matches!(s.name.as_str(), "TGPU" | "TSOC" | "mlx5 asic") || s.name.starts_with("nvme")
    }) {
        let mut spans = vec![
            Span::styled(format!("{} ", sensor.name), t.main()),
            temperature(sensor.temp_c, th, t),
        ];
        let width = spans.iter().map(Span::width).sum::<usize>();
        if selected.width() > 0 && selected.width() + 3 + width > usize::from(inner.width) {
            lines.push(selected);
            selected = Line::default();
        }
        if selected.width() > 0 {
            selected.spans.push(Span::styled(" · ", t.inactive()));
        }
        selected.spans.append(&mut spans);
    }
    if !selected.spans.is_empty() {
        lines.push(selected);
    }
    let fans = if th.fans_rpm.is_empty() {
        "n/a".into()
    } else {
        th.fans_rpm
            .iter()
            .map(|rpm| fan_rpm(*rpm))
            .collect::<Vec<_>>()
            .join("/")
    };
    // Keep the fan row when there is room beyond the hottest sensor.
    if inner.height > 1 {
        lines.truncate(usize::from(inner.height - 1));
        let mut fan = Line::styled(format!("fan {fans} rpm"), t.main());
        if !th.unreadable_sensors.is_empty() {
            for label in ["unreadable", "n/a"] {
                let suffix = Span::styled(
                    format!(" · {} {label}", th.unreadable_sensors.len()),
                    t.inactive(),
                );
                if fan.width() + suffix.width() <= usize::from(inner.width) {
                    fan.spans.push(suffix);
                    break;
                }
            }
        }
        lines.push(fan);
    }
    f.render_widget(Paragraph::new(lines), inner);
    let critical = draw::tab(
        f.buffer_mut(),
        area,
        false,
        TabPos::Right(0),
        Line::styled(format!("crit {}°C", rounded(&th.critical_c)), t.main()),
        t.outline(BoxKind::Thermal, level),
    );
    let alert_area = Rect {
        width: area
            .width
            .saturating_sub(critical.map_or(0, |r| r.width + 1)),
        ..area
    };
    draw_alert_tabs(f, alert_area, alerts, t);
}

pub(super) fn temperature(temp: f64, th: &Thermal, t: &Theme) -> Span<'static> {
    let critical = th.critical_c.get().filter(|c| *c > 0.0).unwrap_or(105.0);
    Span::styled(
        format!("{temp:.0}°C"),
        t.grad(Grad::Temp, temp / critical * 100.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BlockDev, Filesystem, NetIface, NetLink, Peer};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn net() -> Net {
        let link = |name: &str, up| NetLink {
            iface: name.into(),
            rdma_dev: Some("mlx5_0".into()),
            up,
            speed_mbps: if up {
                Val::Ok(200_000)
            } else {
                Val::na("down")
            },
            rx_bytes_per_s: Val::Ok(1024.0),
            tx_bytes_per_s: Val::Ok(2048.0),
            rdma_rx_bytes_per_s: Val::Ok(4096.0),
            rdma_tx_bytes_per_s: Val::Ok(8192.0),
            errors: 0,
        };
        Net {
            links: vec![
                link("cx2", false),
                link("cx0", true),
                link("cx1", true),
                link("cx3", false),
            ],
            other: Vec::new(),
            peer: Some(Peer {
                iface: "cx0".into(),
                ip: "192.0.2.1".into(),
                hostname: Some("peer".into()),
            }),
        }
    }

    fn disk() -> Disk {
        Disk {
            devices: vec![BlockDev {
                name: "nvme0n1".into(),
                read_bytes_per_s: Val::Ok(1024.0),
                write_bytes_per_s: Val::Ok(2048.0),
                temp_c: Val::Ok(40.0),
                smart: Val::na("needs root"),
            }],
            filesystems: vec![Filesystem {
                mount: "/".into(),
                total_bytes: 100,
                avail_bytes: 50,
                used_bytes: 40,
            }],
            io_pressure_some_avg10: Val::Ok(1.2),
        }
    }

    fn thermal() -> Thermal {
        Thermal {
            sensors: vec![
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
            ],
            fans_rpm: vec![1200],
            power_rails: Vec::new(),
            unreadable_sensors: Vec::new(),
            critical_c: Val::Ok(105.0),
            level: Level::Ok,
        }
    }

    fn text(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn fabric_graph_keeps_both_up_links_and_peer_before_down_links() {
        let mut terminal = Terminal::new(TestBackend::new(90, STRIP_HEIGHT)).unwrap();
        let h = History {
            fabric_rx_bytes_per_s: [5.0, 900.0, 12.0].into(),
            fabric_tx_bytes_per_s: [7.0, 800.0, 34.0].into(),
            ..History::default()
        };
        terminal
            .draw(|f| {
                strip(
                    f,
                    f.area(),
                    &net(),
                    &disk(),
                    &thermal(),
                    &h,
                    &[],
                    &Theme::off(),
                )
            })
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("cx0 200G"));
        assert!(rendered.contains("cx1 200G"));
        assert!(rendered.contains("peer peer"));
        assert!(rendered.find("peer peer").unwrap() < rendered.find("down:").unwrap());
        assert!(rendered.contains("▼ 12B/s"));
        assert!(rendered.contains("▲ 34B/s"));
        assert!(!rendered.contains("900B/s"));
        assert!(!rendered.contains("800B/s"));
        assert!(
            rendered
                .chars()
                .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
        );
    }

    #[test]
    fn network_without_cx7_uses_other_interface_history() {
        let n = Net {
            links: Vec::new(),
            peer: None,
            other: vec![NetIface {
                iface: "eth0".into(),
                kind: "ethernet".into(),
                up: true,
                rx_bytes_per_s: Val::Ok(1024.0),
                tx_bytes_per_s: Val::Ok(2048.0),
            }],
        };
        let h = History {
            net_bytes_per_s: [5.0, 900.0, 12.0].into(),
            ..History::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(90, STRIP_HEIGHT)).unwrap();
        terminal
            .draw(|f| strip(f, f.area(), &n, &disk(), &thermal(), &h, &[], &Theme::off()))
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("eth0"));
        assert!(rendered.contains("▼ 12B/s"));
        assert!(!rendered.contains("900B/s"));
        assert!(
            rendered
                .chars()
                .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
        );
    }

    #[test]
    fn network_graph_labels_distinguish_missing_history_from_zero() {
        for has_links in [false, true] {
            let mut n = net();
            if !has_links {
                n.links.clear();
            }
            for sampled in [false, true] {
                let mut h = History::default();
                if sampled {
                    h.net_bytes_per_s.push_back(0.0);
                    h.fabric_rx_bytes_per_s.push_back(0.0);
                    h.fabric_tx_bytes_per_s.push_back(0.0);
                }
                let mut terminal = Terminal::new(TestBackend::new(70, STRIP_HEIGHT)).unwrap();
                terminal
                    .draw(|f| network(f, f.area(), &n, &h, &Theme::off()))
                    .unwrap();
                let rendered = text(&terminal);
                let expected = if sampled { "0B/s" } else { "n/a" };
                assert!(rendered.contains(&format!("▼ {expected}")), "{rendered}");
                if has_links {
                    assert!(rendered.contains(&format!("▲ {expected}")), "{rendered}");
                }
                if !sampled {
                    assert!(!rendered.contains("0B/s"), "{rendered}");
                }
            }
        }
    }

    #[test]
    fn filesystems_have_meters_and_thermal_names_keep_only_the_hottest_reading() {
        let mut terminal = Terminal::new(TestBackend::new(200, STRIP_HEIGHT)).unwrap();
        terminal
            .draw(|f| {
                strip(
                    f,
                    f.area(),
                    &net(),
                    &disk(),
                    &thermal(),
                    &History::default(),
                    &[],
                    &Theme::off(),
                )
            })
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains('■'));
        assert!(rendered.contains("40B/100B"));
        assert!(rendered.contains("SMART needs root"));
        assert!(rendered.contains("io PSI 1.2%"));
        assert_eq!(rendered.matches("mlx5 asic").count(), 1);
        assert!(rendered.contains("mlx5 asic 64°C"));
        assert_eq!(rendered.matches("TSOC").count(), 1);
        assert!(rendered.contains("TSOC 55°C"));
        assert!(rendered.contains("fan 1200 rpm"));
    }

    #[test]
    fn mixed_network_sources_are_labelled_in_both_directions() {
        for (rx_missing, expected) in [(true, "▼1K eth ▲8K rdma"), (false, "▼4K rdma ▲2K eth")]
        {
            let mut n = net();
            n.links.retain(|l| l.up);
            if rx_missing {
                n.links[0].rdma_rx_bytes_per_s = Val::na("unavailable");
            } else {
                n.links[0].rdma_tx_bytes_per_s = Val::na("unavailable");
            }
            for (width, height) in [(20, 5), (32, 4)] {
                let rows = network_lines(&n, width, height, &Theme::off());
                assert!(rows.iter().any(|l| l.to_string().contains(expected)));
            }
        }
    }

    #[test]
    fn wide_network_text_shows_rdma_and_eth_separately() {
        let mut terminal = Terminal::new(TestBackend::new(70, STRIP_HEIGHT)).unwrap();
        terminal
            .draw(|f| network(f, f.area(), &net(), &History::default(), &Theme::off()))
            .unwrap();
        let rendered = text(&terminal);
        assert_eq!(rendered.matches("rdma ▼4K ▲8K eth ▼1K ▲2K").count(), 2);
        let rows = network_lines(&net(), 44, 4, &Theme::off());
        assert!(rows[0].to_string().contains("rdma ▼4K ▲8K eth ▼1K ▲2K"));
        let rows = network_lines(&net(), 43, 4, &Theme::off());
        assert!(rows[0].to_string().contains("▼4K ▲8K rdma"));
    }

    #[test]
    fn management_traffic_precedes_inactive_ports_in_four_rows() {
        let mut n = net();
        n.other = ["enP7s7", "wlP9s9"]
            .into_iter()
            .map(|iface| NetIface {
                iface: iface.into(),
                kind: "management".into(),
                up: true,
                rx_bytes_per_s: Val::Ok(1024.0),
                tx_bytes_per_s: Val::Ok(2048.0),
            })
            .collect();
        let mut terminal = Terminal::new(TestBackend::new(200, STRIP_HEIGHT)).unwrap();
        terminal
            .draw(|f| {
                strip(
                    f,
                    f.area(),
                    &n,
                    &disk(),
                    &thermal(),
                    &History::default(),
                    &[],
                    &Theme::off(),
                )
            })
            .unwrap();
        let rendered = text(&terminal);
        for expected in [
            "cx0",
            "cx1",
            "peer peer",
            "enP7s7 ▼1K ▲2K",
            "wlP9s9 ▼1K ▲2K",
        ] {
            assert!(rendered.contains(expected), "{expected}: {rendered}");
        }
        assert!(!rendered.contains("down:"));
        let rows = network_lines(&n, 20, 6, &Theme::off());
        assert!(rows.iter().any(|line| line.to_string() == "enP7s7 ▼1K ▲2K"));
        assert_eq!(rows.last().unwrap().to_string(), "+1 more");
    }

    #[test]
    fn links_fall_back_per_direction_and_keep_inline_peer_when_it_fits() {
        let mut n = net();
        n.links.retain(|l| l.up);
        n.links[0].rdma_rx_bytes_per_s = Val::na("not available");
        let t = Theme::off();
        let expanded = network_lines(&n, 20, 5, &t);
        assert!(expanded[0].to_string().contains("cx0 200G"));
        assert!(expanded[1].to_string().contains("▼1K eth ▲8K rdma"));
        let compact = network_lines(&n, 100, 2, &t);
        assert!(compact[1].to_string().contains(" · peer peer"));
        assert_eq!(compact.len(), 2);
    }

    #[test]
    fn measured_link_rates_and_peer_fit_both_network_box_widths() {
        let mut n = net();
        for (link, name) in n.links.iter_mut().zip([
            "enP2p1s0f1np1",
            "enP2p1s0f0np0",
            "enp1s0f0np0",
            "enp1s0f1np1",
        ]) {
            link.iface = name.into();
            link.rdma_rx_bytes_per_s = Val::Ok(218.0 * 1024.0 * 1024.0);
            link.rdma_tx_bytes_per_s = Val::Ok(231.0 * 1024.0 * 1024.0);
        }
        let h = History {
            fabric_rx_bytes_per_s: [1.0, 8.0, 2.0, 10.0].into(),
            fabric_tx_bytes_per_s: [2.0, 4.0, 8.0, 10.0].into(),
            ..History::default()
        };
        for width in [90, 54] {
            let mut terminal = Terminal::new(TestBackend::new(width, STRIP_HEIGHT)).unwrap();
            terminal
                .draw(|f| network(f, f.area(), &n, &h, &Theme::off()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            for (y, name) in [(1, "enP2p1s0f0np0"), (2, "enp1s0f0np0")] {
                let row: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
                assert!(
                    row.contains(&if width >= 70 {
                        format!("{name} 200G rdma ▼218M ▲231M eth ▼1K ▲2K")
                    } else {
                        format!("{name} 200G ▼218M ▲231M rdma")
                    }),
                    "{row}"
                );
            }
            assert!(text(&terminal).contains("peer peer"));
        }
        // With less width, the redundant transport label goes before the speed.
        let rows = network_lines(&n, 32, 4, &Theme::off());
        assert_eq!(rows[0].to_string(), "enP2p1s0f0np0 200G ▼218M ▲231M");
        let rows = network_lines(&n, 27, 4, &Theme::off());
        assert_eq!(rows[0].to_string(), "enP2p1s0f0np0 ▼218M ▲231M");
        assert!(rows[2].to_string().contains("peer peer"));
    }

    #[test]
    fn loaded_links_keep_speed_and_report_omitted_active_interfaces() {
        for rdma in [true, false] {
            let mut n = net();
            for (link, name) in n
                .links
                .iter_mut()
                .filter(|l| l.up)
                .zip(["enP2p1s0f0np0", "enp1s0f0np0"])
            {
                link.iface = name.into();
                link.rx_bytes_per_s = Val::Ok(228.0 * 1024.0 * 1024.0);
                link.tx_bytes_per_s = Val::Ok(228.0 * 1024.0 * 1024.0);
                link.rdma_rx_bytes_per_s = if rdma {
                    link.rx_bytes_per_s.clone()
                } else {
                    Val::na("unavailable")
                };
                link.rdma_tx_bytes_per_s = link.rdma_rx_bytes_per_s.clone();
            }
            n.other = ["enP7s7", "tailscale0", "wlP9s9f0"]
                .into_iter()
                .map(|iface| NetIface {
                    iface: iface.into(),
                    kind: "management".into(),
                    up: true,
                    rx_bytes_per_s: Val::Ok(14.0 * 1024.0),
                    tx_bytes_per_s: Val::Ok(86.0 * 1024.0),
                })
                .collect();
            let rows = network_lines(&n, 33, 4, &Theme::off());
            assert_eq!(rows[0].to_string(), "enP2p1s0f0np0 200G ▼228M ▲228M");
            assert!(rows[1].to_string().contains("200G"));
            assert_eq!(rows[2].to_string(), "peer peer");
            assert_eq!(rows[3].to_string(), "enP7s7 ▼14K ▲86K +2 more");
            assert!(rows.iter().all(|line| line.width() <= 33));
        }
    }

    #[test]
    fn overflow_replacement_counts_the_interfaces_it_replaces() {
        let mut n = net();
        n.links.retain(|l| l.up);
        n.peer = None;
        let rows = network_lines(&n, 16, 1, &Theme::off());
        assert_eq!(rows[0].to_string(), "+2 more");
        let rows = network_lines(&n, 32, 1, &Theme::off());
        assert_eq!(rows[0].to_string(), "cx0 200G ▼4K ▲8K rdma +1 more");
    }

    #[test]
    fn thermal_unreadable_count_uses_the_fan_line_and_compact_fallback() {
        let t = Theme::default_truecolor();
        for readable in [false, true] {
            let mut th = thermal();
            th.unreadable_sensors = vec!["mt7925_phy0".into()];
            if !readable {
                th.sensors.clear();
            }
            for (width, suffix) in [
                (40, " · 1 unreadable"),
                (29, " · 1 unreadable"),
                (28, " · 1 n/a"),
                (27, " · 1 n/a"),
                (22, " · 1 n/a"),
                (21, ""),
            ] {
                let mut terminal = Terminal::new(TestBackend::new(width, 6)).unwrap();
                terminal
                    .draw(|f| thermals(f, f.area(), &th, &[], &t))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let first: String = (0..width).map(|x| buffer[(x, 1)].symbol()).collect();
                assert!(!first.contains(" · "), "{first}");
                let fan_y = if readable { 3 } else { 2 };
                let fan: String = (1..width - 1)
                    .map(|x| buffer[(x, fan_y)].symbol())
                    .collect();
                assert_eq!(fan.trim_end(), format!("fan 1200 rpm{suffix}"));
                if !suffix.is_empty() {
                    assert_eq!(buffer[(13, fan_y)].fg, t.inactive().fg.unwrap());
                }
            }
        }
    }

    #[test]
    fn thermal_alert_and_critical_tabs_do_not_overlap() {
        let mut terminal = Terminal::new(TestBackend::new(90, 6)).unwrap();
        let alert = Alert {
            source: "thermal".into(),
            level: Level::Warn,
            message: "hot".into(),
        };
        terminal
            .draw(|f| thermals(f, f.area(), &thermal(), &[&alert], &Theme::off()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let bottom: String = (0..90).map(|x| buffer[(x, 5)].symbol()).collect();
        assert!(bottom.contains("warn hot"));
        assert!(bottom.contains("crit 105°C"));
        assert!(bottom.find("warn hot").unwrap() < bottom.find("crit 105°C").unwrap());
    }

    #[test]
    fn strip_clips_to_its_area_at_tiny_sizes() {
        for (width, height) in [(0, 0), (1, 1), (2, 2), (10, 3), (90, 6)] {
            let mut terminal = Terminal::new(TestBackend::new(100, 10)).unwrap();
            let area = Rect::new(2, 2, width, height);
            terminal
                .draw(|f| {
                    strip(
                        f,
                        area,
                        &net(),
                        &disk(),
                        &thermal(),
                        &History::default(),
                        &[],
                        &Theme::off(),
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            for y in 0..10 {
                for x in 0..100 {
                    if x < area.x || x >= area.right() || y < area.y || y >= area.bottom() {
                        assert_eq!(buffer[(x, y)].symbol(), " ");
                    }
                }
            }
        }
    }
}
