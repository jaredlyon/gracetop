pub mod draw;
pub mod format;
pub mod panels;
pub mod theme;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Alignment, Rect};
use ratatui::widgets::Paragraph;

use crate::model::{History, Snapshot};
use format::ProcView;
use theme::{BoxKind, Theme};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    Faster,
    Slower,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overlay {
    Help,
    Thermal,
}

pub struct App {
    theme: Theme,
    view: ProcView,
    overlay: Option<Overlay>,
    overlay_offset: usize,
    overlay_max_offset: usize,
    overlay_page: usize,
}

impl App {
    pub fn new(theme: Theme, proc_per_core: bool) -> App {
        App {
            theme,
            view: ProcView {
                per_core: proc_per_core,
                ..ProcView::default()
            },
            overlay: None,
            overlay_offset: 0,
            overlay_max_offset: 0,
            overlay_page: 1,
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        if self.view.editing_filter {
            match key.code {
                KeyCode::Enter => self.view.editing_filter = false,
                KeyCode::Esc => {
                    self.view.filter.clear();
                    self.view.editing_filter = false;
                }
                KeyCode::Backspace => {
                    self.view.filter.pop();
                }
                KeyCode::Char(c)
                    if !c.is_control()
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.view.filter.push(c);
                }
                _ => {}
            }
            return Action::None;
        }
        if matches!(key.code, KeyCode::Char('c' | 'C'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            return Action::Quit;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Action::None;
        }
        if self.overlay.is_some() {
            self.overlay_offset = match key.code {
                KeyCode::Up => self.overlay_offset.saturating_sub(1),
                KeyCode::Down => self
                    .overlay_offset
                    .saturating_add(1)
                    .min(self.overlay_max_offset),
                KeyCode::PageUp => self.overlay_offset.saturating_sub(self.overlay_page),
                KeyCode::PageDown => self
                    .overlay_offset
                    .saturating_add(self.overlay_page)
                    .min(self.overlay_max_offset),
                KeyCode::Home => 0,
                KeyCode::End => self.overlay_max_offset,
                _ => self.overlay_offset,
            };
        }
        match key.code {
            KeyCode::Char('q') => Action::Quit,
            KeyCode::Char('+') | KeyCode::Char('=') => Action::Slower,
            KeyCode::Char('-') => Action::Faster,
            KeyCode::Esc => {
                if self.overlay.take().is_none() {
                    self.view.filter.clear();
                }
                Action::None
            }
            KeyCode::Char('s') => {
                self.view.sort = self.view.sort.next();
                Action::None
            }
            KeyCode::Char('/') => {
                self.view.editing_filter = true;
                self.overlay = None;
                Action::None
            }
            KeyCode::Char('t') => {
                self.overlay = (self.overlay != Some(Overlay::Thermal)).then_some(Overlay::Thermal);
                self.overlay_offset = 0;
                Action::None
            }
            KeyCode::Char('h' | '?') => {
                self.overlay = (self.overlay != Some(Overlay::Help)).then_some(Overlay::Help);
                self.overlay_offset = 0;
                Action::None
            }
            _ => Action::None,
        }
    }

    pub fn draw(&mut self, f: &mut Frame, s: &Snapshot, h: &History, interval_ms: u64) {
        let area = f.area();
        if area.width < 40 || area.height < 12 {
            let message = format!(
                "terminal too small ({}×{}), need 40×12",
                area.width, area.height
            );
            let line = Rect::new(area.x, area.y + area.height / 2, area.width, 1);
            if area.height > 0 {
                f.render_widget(
                    Paragraph::new(message)
                        .alignment(Alignment::Center)
                        .style(self.theme.main()),
                    line,
                );
            }
            return;
        }

        let stacked = area.width < 100;
        let cpu_outer_width = if stacked {
            area.width
        } else {
            area.width - area.width / 2
        };
        let gpu_height = panels::gpu_height(&s.gpu);
        let mut compact = false;
        let mut strip_height = panels::STRIP_HEIGHT;
        let mut engine_height = panels::engines_height(&s.engines).min(5);
        let process_height = 6; // Borders, header, and at least three data rows.
        let row_height = |compact| {
            let cpu_height = panels::cpu_height(&s.cpu, compact, cpu_outer_width);
            if stacked {
                gpu_height.saturating_add(cpu_height)
            } else {
                gpu_height.max(cpu_height)
            }
        };
        let needed = |strip: u16, engines: u16, compact| {
            1u16.saturating_add(panels::memory_height(compact))
                .saturating_add(row_height(compact))
                .saturating_add(strip)
                .saturating_add(engines)
                .saturating_add(process_height)
        };
        if needed(strip_height, engine_height, compact) > area.height {
            engine_height = 0;
        }
        if needed(strip_height, engine_height, compact) > area.height {
            strip_height = 0;
        }
        if needed(strip_height, engine_height, compact) > area.height {
            compact = true;
        }
        let memory_height =
            panels::memory_height(compact).min(area.height.saturating_sub(1 + process_height));
        let row_budget = area
            .height
            .saturating_sub(1 + memory_height + strip_height + engine_height + process_height);
        // The smallest supported terminals cannot hold even both compact panels.
        let row_height = row_height(compact).min(row_budget);
        let mut remaining = area;
        panels::header(f, take_rows(&mut remaining, 1), s, interval_ms, &self.theme);
        panels::memory(
            f,
            take_rows(&mut remaining, memory_height),
            &s.memory,
            h,
            &panels::alerts_for(&s.alerts, BoxKind::Mem),
            &self.theme,
        );
        let row = take_rows(&mut remaining, row_height);
        let (gpu_area, cpu_area) = if stacked {
            let compact_cpu_height = panels::cpu_height(&s.cpu, true, cpu_outer_width);
            let gpu_height = if row.height >= compact_cpu_height.saturating_add(4) {
                gpu_height.min(row.height - compact_cpu_height)
            } else {
                gpu_height
            };
            let mut rest = row;
            (take_rows(&mut rest, gpu_height), rest)
        } else {
            let left_width = row.width / 2;
            (
                Rect::new(row.x, row.y, left_width, row.height),
                Rect::new(
                    row.x + left_width,
                    row.y,
                    row.width - left_width,
                    row.height,
                ),
            )
        };
        panels::gpu(
            f,
            gpu_area,
            &s.gpu,
            &s.thermal.power_rails,
            h,
            &panels::alerts_for(&s.alerts, BoxKind::Gpu),
            &self.theme,
        );
        panels::cpu(f, cpu_area, &s.cpu, h, &self.theme);
        if strip_height > 0 {
            panels::strip(
                f,
                take_rows(&mut remaining, strip_height),
                &s.net,
                &s.disk,
                &s.thermal,
                h,
                &panels::alerts_for(&s.alerts, BoxKind::Thermal),
                &self.theme,
            );
        }
        if engine_height > 0 {
            panels::engines(
                f,
                take_rows(&mut remaining, engine_height),
                &s.engines,
                h,
                &self.theme,
            );
        }
        panels::processes(
            f,
            remaining,
            &s.processes,
            &self.view,
            h,
            &panels::alerts_for(&s.alerts, BoxKind::Proc),
            s.cpu.cores.len().max(1),
            &self.theme,
        );
        let scroll = match self.overlay {
            Some(Overlay::Help) => {
                panels::help_overlay(f, area, Some(s), &mut self.overlay_offset, &self.theme)
            }
            Some(Overlay::Thermal) => panels::thermal_overlay(
                f,
                area,
                &s.thermal,
                &s.disk,
                &mut self.overlay_offset,
                &self.theme,
            ),
            None => (1, 0),
        };
        (self.overlay_page, self.overlay_max_offset) = scroll;
    }
}

fn take_rows(remaining: &mut Rect, height: u16) -> Rect {
    let height = height.min(remaining.height);
    let area = Rect::new(remaining.x, remaining.y, remaining.width, height);
    remaining.y += height;
    remaining.height -= height;
    area
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    use format::SortKey;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    pub(super) fn snapshot() -> Snapshot {
        let gib = 1 << 30;
        Snapshot {
            schema_version: SCHEMA_VERSION,
            taken_unix_ms: 0,
            interval_ms: 1000,
            header: Header {
                hostname: "test-spark".into(),
                model: Val::Ok("NVIDIA DGX Spark".into()),
                platform: Platform::Gb10,
                driver_version: Val::Ok("580.0".into()),
                cuda_version: Val::Ok("13.0".into()),
                kernel: "7.0.0".into(),
                uptime_secs: 7200,
                self_cpu_pct: Val::Ok(0.1),
                self_rss_bytes: Val::Ok(8 << 20),
                is_root: false,
            },
            memory: Memory {
                total_bytes: 120 * gib,
                ledger: Ledger {
                    gpu_bytes: Val::Ok(70 * gib),
                    gpu_coverage: GpuCoverage {
                        visible_procs: 1,
                        total_procs: 1,
                        complete: true,
                        note: None,
                    },
                    apps_bytes: 10 * gib,
                    shm_bytes: gib,
                    kernel_bytes: gib,
                    cache_bytes: 10 * gib,
                    free_bytes: 20 * gib,
                    unaccounted_bytes: (8 * gib) as i64,
                },
                available_bytes: Val::Ok(30 * gib),
                large_free_bytes: Val::Ok(16 * gib),
                large_block_bytes: 4 << 20,
                lowest_available: Val::Ok(LowWater {
                    bytes: 28 * gib,
                    at_unix_ms: 0,
                }),
                swap_total_bytes: gib,
                swap_used_bytes: 0,
                pressure: MemPressure {
                    some_avg10: Val::Ok(0.0),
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
                    name: "NVIDIA GB10".into(),
                    unified: true,
                    vram_total_bytes: Val::na("unified memory"),
                    vram_used_bytes: Val::na("unified memory"),
                    util_pct: Val::Ok(96),
                    sm_clock_mhz: Val::Ok(2476),
                    sm_clock_max_mhz: Val::Ok(3003),
                    pstate: Val::Ok(0),
                    temp_c: Val::Ok(70),
                    power_w: Val::Ok(43.7),
                    energy_j: Val::Ok(1500.0),
                    throttle_reasons: Val::Ok(vec![]),
                    alloc_bytes: Val::Ok(70 * gib),
                }]),
            },
            cpu: Cpu {
                total_pct: Val::Ok(25.0),
                cores: (0..20)
                    .map(|id| Core {
                        id,
                        kind: if id < 10 { "X925" } else { "A725" }.into(),
                        busy_pct: Val::Ok(25.0),
                        freq_mhz: Val::Ok(2400),
                    })
                    .collect(),
                clusters: vec![
                    CoreCluster {
                        kind: "X925".into(),
                        perf: true,
                        core_ids: (0..10).collect(),
                        busy_pct: Val::Ok(25.0),
                        avg_freq_mhz: Val::Ok(2400),
                        freq_cores: 10,
                        max_freq_mhz: Val::Ok(3000),
                    },
                    CoreCluster {
                        kind: "A725".into(),
                        perf: false,
                        core_ids: (10..20).collect(),
                        busy_pct: Val::Ok(25.0),
                        avg_freq_mhz: Val::Ok(2400),
                        freq_cores: 10,
                        max_freq_mhz: Val::Ok(2800),
                    },
                ],
                load_avg: [1.0, 1.5, 2.0],
                pinned_cores: 0,
            },
            net: Net {
                links: vec![],
                other: vec![],
                peer: None,
            },
            thermal: Thermal {
                sensors: vec![Sensor {
                    name: "TGPU".into(),
                    temp_c: 70.0,
                }],
                fans_rpm: vec![1200],
                power_rails: vec![],
                unreadable_sensors: vec![],
                critical_c: Val::Ok(104.8),
                level: Level::Ok,
            },
            disk: Disk {
                devices: vec![],
                filesystems: vec![],
                io_pressure_some_avg10: Val::Ok(0.0),
            },
            processes: vec![Process {
                pid: 123,
                start_ticks: 1,
                user: "user".into(),
                name: "vllm".into(),
                cmd: "vllm serve model".into(),
                cpu_pct: Val::Ok(100.0),
                rss_bytes: gib,
                anon_bytes: gib,
                gpu_bytes: Some(Val::Ok(70 * gib)),
                footprint_bytes: 71 * gib,
                peak_rss_bytes: gib,
                peak_gpu_bytes: Some(70 * gib),
                container: None,
                engine: Some("vllm".into()),
                hints: vec![],
            }],
            engines: vec![Engine {
                kind: "vllm".into(),
                port: 8000,
                model: Some("model".into()),
                running: Val::Ok(1),
                waiting: Val::Ok(0),
                kv_cache_pct: Val::Ok(50.0),
                prompt_tokens_per_s: Val::Ok(1000.0),
                gen_tokens_per_s: Val::Ok(50.0),
                loaded_models: vec![],
                pid: Some(123),
                container: None,
            }],
            alerts: (0..3)
                .map(|i| Alert {
                    level: Level::Warn,
                    source: "test".into(),
                    message: format!("sample alert {i}"),
                })
                .collect(),
        }
    }

    fn rendered_lines(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn action_key_mapping_and_releases() {
        for (code, modifiers, expected) in [
            (KeyCode::Char('q'), KeyModifiers::NONE, Action::Quit),
            (KeyCode::Char('c'), KeyModifiers::CONTROL, Action::Quit),
            (KeyCode::Char('+'), KeyModifiers::SHIFT, Action::Slower),
            (KeyCode::Char('='), KeyModifiers::NONE, Action::Slower),
            (KeyCode::Char('-'), KeyModifiers::NONE, Action::Faster),
            (KeyCode::Char('x'), KeyModifiers::NONE, Action::None),
        ] {
            let mut app = App::new(Theme::off(), false);
            let event = KeyEvent::new(code, modifiers);
            assert_eq!(app.on_key(event), expected);
            assert_eq!(
                app.on_key(KeyEvent {
                    kind: KeyEventKind::Release,
                    ..event
                }),
                Action::None
            );
        }
    }

    #[test]
    fn sort_filter_and_overlay_keys() {
        let mut app = App::new(Theme::off(), false);
        for expected in [
            SortKey::Gpu,
            SortKey::Cpu,
            SortKey::Rss,
            SortKey::Pid,
            SortKey::Footprint,
        ] {
            app.on_key(key(KeyCode::Char('s')));
            assert_eq!(app.view.sort, expected);
        }
        app.on_key(key(KeyCode::Char('/')));
        for c in ['q', '+', '-', 's', 'λ'] {
            assert_eq!(app.on_key(key(KeyCode::Char(c))), Action::None);
        }
        app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(app.view.filter, "q+-sλ");
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(app.view.filter, "q+-s");
        app.on_key(key(KeyCode::Enter));
        assert!(!app.view.editing_filter);
        assert_eq!(app.view.filter, "q+-s");
        app.on_key(key(KeyCode::Char('h')));
        assert_eq!(app.overlay, Some(Overlay::Help));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.overlay, None);
        assert_eq!(app.view.filter, "q+-s");
        app.on_key(key(KeyCode::Esc));
        assert!(app.view.filter.is_empty());
        app.on_key(key(KeyCode::Char('?')));
        assert_eq!(app.overlay, Some(Overlay::Help));
        app.on_key(key(KeyCode::Char('h')));
        assert_eq!(app.overlay, None);
        app.on_key(key(KeyCode::Char('t')));
        assert_eq!(app.overlay, Some(Overlay::Thermal));
        app.on_key(key(KeyCode::Char('t')));
        assert_eq!(app.overlay, None);
        app.on_key(key(KeyCode::Char('/')));
        app.on_key(key(KeyCode::Char('v')));
        app.on_key(key(KeyCode::Esc));
        assert!(!app.view.editing_filter);
        assert!(app.view.filter.is_empty());
    }

    #[test]
    fn dashboard_sizes_preserve_header_memory_and_processes() {
        let snapshot = snapshot();
        let history = History::new(HISTORY_CAP);
        for (width, height) in [(40, 12), (80, 24), (120, 40), (200, 60)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new(Theme::off(), false);
            terminal
                .draw(|f| app.draw(f, &snapshot, &history, 1000))
                .unwrap();
            let lines = rendered_lines(&terminal);
            assert!(lines[0].contains("gracetop"), "{width}×{height}");
            assert!(
                lines[1].contains("┐mem┌"),
                "memory follows the header directly"
            );
            let process_row = lines
                .iter()
                .position(|line| line.contains("┐proc┌"))
                .expect("process panel remains visible");
            assert!(usize::from(height) - process_row >= 6);
            if (width, height) == (80, 24) {
                let gpu_row = lines
                    .iter()
                    .position(|line| line.contains("┐gpu┌"))
                    .expect("GPU details");
                let cpu_row = lines
                    .iter()
                    .position(|line| line.contains("┐cpu┌"))
                    .expect("CPU panel");
                assert!(gpu_row < cpu_row, "narrow terminals stack GPU above CPU");
                assert!(!lines.iter().any(|line| line.contains("vllm:8000")));
            }
        }
    }

    #[test]
    fn dashboard_drops_engines_then_strip_before_compacting() {
        let snapshot = snapshot();
        let engines = panels::engines_height(&snapshot.engines).min(5);
        let full = 1
            + panels::memory_height(false)
            + panels::gpu_height(&snapshot.gpu).max(panels::cpu_height(&snapshot.cpu, false, 60))
            + panels::STRIP_HEIGHT
            + engines
            + 6;
        for (height, has_engines, has_strip, compact) in [
            (full, true, true, false),
            (full - engines, false, true, false),
            (full - engines - panels::STRIP_HEIGHT, false, false, false),
            (
                full - engines - panels::STRIP_HEIGHT - 1,
                false,
                false,
                true,
            ),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(120, height)).unwrap();
            let mut app = App::new(Theme::off(), false);
            terminal
                .draw(|f| app.draw(f, &snapshot, &History::default(), 1000))
                .unwrap();
            let lines = rendered_lines(&terminal);
            assert_eq!(
                lines.iter().any(|line| line.contains("┐engines┌")),
                has_engines,
                "engines at height {height}"
            );
            assert_eq!(
                lines.iter().any(|line| line.contains("┐net┌")),
                has_strip,
                "strip at height {height}"
            );
            let gpu = lines
                .iter()
                .position(|line| line.contains("┐gpu┌"))
                .unwrap();
            assert_eq!(gpu - 1, usize::from(panels::memory_height(compact)));
        }
    }

    #[test]
    fn width_aware_cpu_layout_keeps_panels_that_fit() {
        let snapshot = snapshot();
        for (width, height) in [(300, 33), (80, 44)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new(Theme::off(), false);
            terminal
                .draw(|f| app.draw(f, &snapshot, &History::default(), 1000))
                .unwrap();
            let lines = rendered_lines(&terminal);
            for title in ["┐net┌", "┐engines┌"] {
                assert!(
                    lines.iter().any(|line| line.contains(title)),
                    "{title} missing at {width}×{height}"
                );
            }
        }
    }

    #[test]
    fn overlay_navigation_reaches_final_smart_row_and_help_footer() {
        let mut snapshot = snapshot();
        snapshot.thermal.sensors = (0..35)
            .map(|i| Sensor {
                name: format!("sensor{i:02}"),
                temp_c: 40.0,
            })
            .collect();
        snapshot.disk.devices.push(BlockDev {
            name: "FINAL-SMART".into(),
            read_bytes_per_s: Val::Ok(0.0),
            write_bytes_per_s: Val::Ok(0.0),
            temp_c: Val::Ok(42.0),
            smart: Val::Ok(Smart {
                critical_warning: 0,
                percentage_used: 2,
                available_spare_pct: 100,
                media_errors: 0,
            }),
        });
        for (width, height) in [(40, 12), (60, 20)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new(Theme::off(), false);
            let history = History::default();
            app.on_key(key(KeyCode::Char('t')));
            terminal
                .draw(|f| app.draw(f, &snapshot, &history, 1000))
                .unwrap();
            assert!(
                !rendered_lines(&terminal)
                    .iter()
                    .any(|l| l.contains("FINAL-SMART"))
            );
            app.on_key(key(KeyCode::Down));
            assert_eq!(app.overlay_offset, 1);
            app.on_key(key(KeyCode::PageDown));
            assert_eq!(app.overlay_offset, 1 + app.overlay_page);
            app.on_key(key(KeyCode::PageUp));
            assert_eq!(app.overlay_offset, 1);
            app.on_key(key(KeyCode::Up));
            app.on_key(key(KeyCode::Up));
            assert_eq!(app.overlay_offset, 0);
            app.on_key(key(KeyCode::End));
            app.on_key(key(KeyCode::Down));
            assert_eq!(app.overlay_offset, app.overlay_max_offset);
            terminal
                .draw(|f| app.draw(f, &snapshot, &history, 1000))
                .unwrap();
            assert!(
                rendered_lines(&terminal)
                    .iter()
                    .any(|l| l.contains("FINAL-SMART"))
            );
            app.on_key(key(KeyCode::Home));
            terminal
                .draw(|f| app.draw(f, &snapshot, &history, 1000))
                .unwrap();
            assert!(
                rendered_lines(&terminal)
                    .iter()
                    .any(|l| l.contains("sensor00"))
            );
            app.on_key(key(KeyCode::End));
            app.on_key(key(KeyCode::Char('h')));
            assert_eq!(app.overlay_offset, 0);
            terminal
                .draw(|f| app.draw(f, &snapshot, &history, 1000))
                .unwrap();
            app.on_key(key(KeyCode::End));
            terminal
                .draw(|f| app.draw(f, &snapshot, &history, 1000))
                .unwrap();
            assert!(
                rendered_lines(&terminal)
                    .iter()
                    .any(|l| l.contains("METRICS.md"))
            );
        }
    }

    #[test]
    fn small_stacked_dashboard_preserves_cpu_clusters_and_three_process_rows() {
        let mut snapshot = snapshot();
        let process = snapshot.processes[0].clone();
        snapshot.processes = (10001..10021)
            .map(|pid| Process {
                pid,
                ..process.clone()
            })
            .collect();
        snapshot.net.links = (0..4)
            .map(|i| NetLink {
                iface: format!("cx7-{i}"),
                rdma_dev: Some(format!("mlx5_{i}")),
                up: true,
                speed_mbps: Val::Ok(200_000),
                rx_bytes_per_s: Val::Ok(1000.0),
                tx_bytes_per_s: Val::Ok(1000.0),
                rdma_rx_bytes_per_s: Val::Ok(1000.0),
                rdma_tx_bytes_per_s: Val::Ok(1000.0),
                errors: 0,
            })
            .collect();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut app = App::new(Theme::off(), false);
        terminal
            .draw(|f| app.draw(f, &snapshot, &History::default(), 1000))
            .unwrap();
        let lines = rendered_lines(&terminal);
        let process_row = lines
            .iter()
            .position(|line| line.contains("┐proc┌"))
            .unwrap();
        assert!(lines.len() - process_row >= 6);
        let cpu_row = lines
            .iter()
            .position(|line| line.contains("┐cpu┌"))
            .expect("CPU panel remains visible");
        let cpu_rows = &lines[cpu_row..process_row];
        assert!(cpu_rows.iter().any(|line| line.contains("X925")));
        assert!(cpu_rows.iter().any(|line| line.contains("A725")));
        for pid in [10001, 10002, 10003] {
            assert!(
                lines[process_row + 2..]
                    .iter()
                    .any(|line| line.contains(&pid.to_string())),
                "missing process {pid}"
            );
        }
    }

    #[test]
    fn capped_stacked_panels_keep_gpu_content_height() {
        let mut snapshot = snapshot();
        let cluster = snapshot.cpu.clusters[0].clone();
        snapshot.cpu.clusters = (0..20)
            .map(|id| CoreCluster {
                core_ids: vec![id],
                freq_cores: 1,
                ..cluster.clone()
            })
            .collect();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut app = App::new(Theme::off(), false);
        terminal
            .draw(|f| app.draw(f, &snapshot, &History::default(), 1000))
            .unwrap();
        let lines = rendered_lines(&terminal);
        assert!(lines.iter().any(|line| line.contains("GPU0")));
        assert!(lines.iter().any(|line| line.contains("alloc ")));
        assert!(lines.iter().any(|line| line.contains("┐cpu┌")));
    }

    #[test]
    fn too_small_terminal_explains_required_size() {
        let snapshot = snapshot();
        for (width, height) in [(60, 11), (39, 20)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new(Theme::off(), false);
            terminal
                .draw(|f| app.draw(f, &snapshot, &History::default(), 1000))
                .unwrap();
            let lines = rendered_lines(&terminal);
            assert!(lines[usize::from(height / 2)].contains("terminal too small"));
            if width == 60 {
                assert!(lines[usize::from(height / 2)].contains("need 40×12"));
            }
            assert_eq!(
                lines.iter().filter(|line| !line.trim().is_empty()).count(),
                1
            );
        }
    }

    #[test]
    fn dashboard_process_cpu_percentage_respects_display_mode() {
        let snapshot = snapshot();
        for (per_core, expected) in [(false, "5.0"), (true, "100.0")] {
            let mut terminal = Terminal::new(TestBackend::new(200, 60)).unwrap();
            let mut app = App::new(Theme::off(), per_core);
            terminal
                .draw(|f| app.draw(f, &snapshot, &History::default(), 1000))
                .unwrap();
            let lines = rendered_lines(&terminal);
            let header_row = lines.iter().position(|line| line.contains("CPU%")).unwrap();
            let column = lines[header_row]
                .chars()
                .collect::<Vec<_>>()
                .windows(4)
                .position(|s| s == ['C', 'P', 'U', '%'])
                .unwrap();
            let cpu: String = lines[header_row + 1].chars().skip(column).take(6).collect();
            assert_eq!(cpu.trim(), expected);
        }
    }
}
