use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use clap::Parser;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::Value;

use crate::config::Config;
use crate::model::{History, Platform, Snapshot, Val};
use crate::sampler::Sampler;
use crate::source::GpuRaw;
use crate::source::fixture::{load_meta, step_dir};
use crate::ui::{App, panels, theme::Theme};

const GIB: u64 = 1 << 30;
const WAFFLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/waffle-vllm-tp2"
);
const BOYSEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/boysen-vllm-tp2"
);
const FIXTURES: [&str; 2] = [WAFFLE, BOYSEN];

fn replay(dir: &Path) -> (Snapshot, History) {
    let mut replay = crate::Replay::open(dir).expect("open recorded fixture");
    let steps = replay.meta.steps;
    let (host, gpu) = replay.next_sources().expect("open first fixture step");
    // Use the same per-tick engine probing as --replay --json, without sleeping.
    let cfg = crate::Cli::parse_from(["gracetop", "--json"]).configure(Config::default());
    let mut sampler = Sampler::new(host, gpu, cfg);
    sampler.set_fixed_dt(Some(replay.meta.dt_ms as f64 / 1000.0));
    let mut snapshot = sampler.tick();
    for _ in 1..steps {
        crate::advance_replay(&mut sampler, Some(&mut replay)).expect("advance fixture step");
        snapshot = sampler.tick();
    }
    (snapshot, sampler.history().clone())
}

fn last_gpu(dir: &Path) -> GpuRaw {
    let meta = load_meta(dir).expect("read fixture metadata");
    let bytes = fs::read(step_dir(dir, meta.steps - 1).join("nvml.json"))
        .expect("read recorded NVML sample");
    serde_json::from_slice(&bytes).expect("decode recorded NVML sample")
}

fn assert_conservation(snapshot: &Snapshot) {
    let ledger = &snapshot.memory.ledger;
    let measured = [
        ledger.gpu_bytes.get().unwrap_or(0),
        ledger.apps_bytes,
        ledger.shm_bytes,
        ledger.kernel_bytes,
        ledger.cache_bytes,
        ledger.free_bytes,
    ]
    .into_iter()
    .map(i128::from)
    .sum::<i128>();
    assert_eq!(
        measured + i128::from(ledger.unaccounted_bytes),
        i128::from(snapshot.memory.total_bytes),
        "ledger must conserve physical memory, including a signed residual"
    );
}

#[test]
fn recorded_ledgers_conserve_memory_and_match_nvml() {
    for fixture in FIXTURES {
        let dir = Path::new(fixture);
        let (snapshot, _) = replay(dir);
        assert_conservation(&snapshot);
        let ledger = &snapshot.memory.ledger;
        assert!(ledger.unaccounted_bytes.unsigned_abs() <= 8 * GIB);
        let raw = last_gpu(dir);
        let procs: Vec<_> = raw
            .devices
            .expect("recorded GPU devices")
            .into_iter()
            .flat_map(|device| device.processes.expect("recorded GPU process query"))
            .collect();
        let expected: u64 = procs.iter().filter_map(|process| process.used_bytes).sum();
        let pids: std::collections::BTreeSet<u32> = procs.iter().map(|p| p.pid).collect();
        assert_eq!(ledger.gpu_bytes, Val::Ok(expected), "{fixture}");
        assert!(ledger.gpu_coverage.complete, "{fixture}");
        assert_eq!(
            ledger.gpu_coverage.visible_procs as usize,
            pids.len(),
            "{fixture}"
        );
        assert_eq!(
            ledger.gpu_coverage.total_procs as usize,
            pids.len(),
            "{fixture}"
        );
    }
}

#[test]
fn recorded_headers_identify_redacted_dgx_sparks() {
    for fixture in FIXTURES {
        let (snapshot, _) = replay(Path::new(fixture));
        assert_eq!(snapshot.header.platform, Platform::Gb10, "{fixture}");
        assert_eq!(
            snapshot.header.model.ok().map(String::as_str),
            Some("NVIDIA DGX Spark")
        );
        assert_eq!(snapshot.header.hostname, "gracetop-host", "{fixture}");
        assert!(!snapshot.header.kernel.is_empty(), "{fixture}");
    }
}

#[test]
fn recorded_cpu_clusters_have_twenty_measured_cores_after_two_ticks() {
    for fixture in FIXTURES {
        let meta = load_meta(Path::new(fixture)).expect("fixture metadata");
        assert!(meta.steps >= 2);
        let (snapshot, _) = replay(Path::new(fixture));
        let clusters = &snapshot.cpu.clusters;
        assert_eq!(clusters.len(), 2, "{fixture}");
        for (cluster, kind, perf) in [(&clusters[0], "X925", true), (&clusters[1], "A725", false)] {
            assert_eq!(cluster.kind, kind, "{fixture}");
            assert_eq!(cluster.perf, perf, "{fixture}");
            assert_eq!(cluster.core_ids.len(), 10, "{fixture}");
            assert!(
                matches!(cluster.busy_pct, Val::Ok(_)),
                "{fixture}: {cluster:?}"
            );
        }
        assert_eq!(snapshot.cpu.cores.len(), 20, "{fixture}");
        for core in &snapshot.cpu.cores {
            assert!(matches!(core.busy_pct, Val::Ok(_)), "{fixture}: {core:?}");
        }
        assert!(matches!(snapshot.cpu.total_pct, Val::Ok(_)), "{fixture}");
    }
}

#[test]
fn recorded_cx7_links_measure_rdma_beyond_netdev_traffic() {
    for fixture in FIXTURES {
        let (snapshot, _) = replay(Path::new(fixture));
        let up: Vec<_> = snapshot.net.links.iter().filter(|link| link.up).collect();
        assert!(!up.is_empty(), "{fixture}: no active CX7 link");
        for link in up {
            let rx = link.rx_bytes_per_s.get().expect("netdev RX rate");
            let tx = link.tx_bytes_per_s.get().expect("netdev TX rate");
            let rdma_rx = link.rdma_rx_bytes_per_s.get().expect("RDMA RX rate");
            let rdma_tx = link.rdma_tx_bytes_per_s.get().expect("RDMA TX rate");
            assert!(
                rdma_rx > rx,
                "{fixture}: {} RDMA RX {rdma_rx} <= netdev {rx}",
                link.iface
            );
            assert!(
                rdma_tx > tx,
                "{fixture}: {} RDMA TX {rdma_tx} <= netdev {tx}",
                link.iface
            );
        }
        if fixture == WAFFLE {
            let peer = snapshot.net.peer.as_ref().expect("head has a fabric peer");
            assert!(
                snapshot
                    .net
                    .links
                    .iter()
                    .any(|link| link.up && link.iface == peer.iface)
            );
        }
    }
}

#[test]
fn recorded_engine_endpoint_belongs_only_to_the_vllm_head() {
    let (head, _) = replay(Path::new(WAFFLE));
    assert_eq!(head.engines.len(), 1);
    let engine = &head.engines[0];
    assert_eq!(engine.kind, "vllm");
    assert_eq!(engine.port, 8000);
    let kv = engine.kv_cache_pct.get().expect("vLLM KV cache percentage");
    assert!((0.0..=100.0).contains(&kv), "KV cache {kv}%");
    assert!(matches!(engine.running, Val::Ok(_)));
    assert_eq!(engine.container.as_deref(), Some("example-container"));
    assert!(matches!(engine.gen_tokens_per_s, Val::Ok(_)), "{engine:?}");
    let (worker, _) = replay(Path::new(BOYSEN));
    assert!(
        worker.engines.is_empty(),
        "worker is not an engine endpoint"
    );
}

#[test]
fn recorded_gpu_workers_lead_processes_without_false_loading_copy_hints() {
    let cfg = Config::default();
    for fixture in FIXTURES {
        let (snapshot, _) = replay(Path::new(fixture));
        let first = snapshot.processes.first().expect("GPU worker process");
        assert!(matches!(first.gpu_bytes, Some(Val::Ok(bytes)) if bytes > 60 * GIB));
        assert_eq!(
            first
                .container
                .as_ref()
                .and_then(|container| container.name.as_deref()),
            Some("example-container"),
            "{fixture}"
        );
        assert!(
            snapshot
                .processes
                .windows(2)
                .all(|pair| pair[0].footprint_bytes >= pair[1].footprint_bytes)
        );
        for process in &snapshot.processes {
            let loading_copy = process
                .gpu_bytes
                .as_ref()
                .and_then(Val::get)
                .is_some_and(|gpu| {
                    gpu > 0
                        && process.anon_bytes as f64 > cfg.double_copy_frac * gpu as f64
                        && process.anon_bytes > cfg.double_copy_min_bytes
                });
            // The hint also needs recent anon growth, so it is a subset of the size rule.
            assert!(
                loading_copy || !process.hints.iter().any(|hint| hint == "loading copy?"),
                "{fixture}: pid {} has a double-copy hint without the size rule",
                process.pid
            );
        }
    }
}

#[test]
fn recorded_gpu_alerts_are_quiet_and_acpi_thermal_names_are_distinct() {
    for fixture in FIXTURES {
        let (snapshot, _) = replay(Path::new(fixture));
        let raw = last_gpu(Path::new(fixture));
        for device in raw.devices.expect("recorded devices") {
            assert_eq!(device.throttle_reasons, Some(0), "{fixture}");
        }
        assert!(
            snapshot
                .alerts
                .iter()
                .all(|alert| !alert.source.starts_with("gpu")),
            "{fixture}: {:?}",
            snapshot.alerts
        );
        let sensors = &snapshot.thermal.sensors;
        assert!(
            sensors
                .iter()
                .all(|sensor| !sensor.name.is_empty() && !sensor.name.starts_with("acpitz"))
        );
        // Four physical mlx5 devices legitimately share the label "mlx5 asic".
        let zones: BTreeSet<_> = sensors
            .iter()
            .filter(|sensor| sensor.name.starts_with('T'))
            .map(|sensor| sensor.name.as_str())
            .collect();
        assert_eq!(zones.len(), 7, "{fixture}: {zones:?}");
        for zone in ["TGPU", "TSOC", "TS0E", "TS0P", "TS1E", "TS1P", "TUNC"] {
            assert_eq!(
                sensors.iter().filter(|sensor| sensor.name == zone).count(),
                1,
                "{fixture}: {zone}"
            );
        }
    }
}

fn copy_fixture(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create temporary fixture directory");
    for entry in fs::read_dir(from).expect("read fixture directory") {
        let entry = entry.expect("read fixture entry");
        let destination = to.join(entry.file_name());
        if entry.file_type().expect("fixture entry type").is_dir() {
            copy_fixture(&entry.path(), &destination);
        } else {
            fs::copy(entry.path(), destination).expect("copy fixture file");
        }
    }
}

#[test]
fn replay_without_nvml_preserves_the_ledger_as_unknown_gpu_memory() {
    let temporary = tempfile::tempdir().expect("temporary fixture");
    copy_fixture(Path::new(WAFFLE), temporary.path());
    let meta = load_meta(temporary.path()).expect("copied metadata");
    for step in 0..meta.steps {
        fs::remove_file(step_dir(temporary.path(), step).join("nvml.json"))
            .expect("remove each NVML sample");
    }
    let (without_gpu, _) = replay(temporary.path());
    assert!(matches!(without_gpu.gpu.devices, Val::Unavailable(_)));
    assert!(matches!(
        without_gpu.memory.ledger.gpu_bytes,
        Val::Unavailable(_)
    ));
    assert_eq!(without_gpu.header.platform, Platform::NoNvidia);
    assert_conservation(&without_gpu);
    let (with_gpu, _) = replay(Path::new(WAFFLE));
    assert_eq!(
        i128::from(without_gpu.memory.ledger.unaccounted_bytes),
        i128::from(with_gpu.memory.ledger.unaccounted_bytes)
            + i128::from(
                with_gpu
                    .memory
                    .ledger
                    .gpu_bytes
                    .get()
                    .expect("recorded allocation")
            )
    );
    let json = serde_json::to_value(&without_gpu).expect("serialize degraded snapshot");
    assert!(json["gpu"]["devices"]["unavailable"].is_string());
    assert!(json["memory"]["ledger"]["gpu_bytes"]["unavailable"].is_string());
    assert!(walk_json(&json, "") > 0);
}

fn walk_json(value: &Value, path: &str) -> usize {
    match value {
        Value::Null => {
            // Only these Option fields may serialize as null; Val fields never may.
            assert!(
                matches!(
                    path,
                    "/memory/ledger/gpu_coverage/note"
                        | "/net/peer"
                        | "/net/peer/hostname"
                        | "/net/links/[]/rdma_dev"
                        | "/processes/[]/gpu_bytes"
                        | "/processes/[]/peak_gpu_bytes"
                        | "/processes/[]/container"
                        | "/processes/[]/container/name"
                        | "/processes/[]/engine"
                        | "/engines/[]/model"
                        | "/engines/[]/pid"
                        | "/engines/[]/container"
                ),
                "unexpected JSON null at {path}"
            );
            0
        }
        Value::Object(object) => {
            if let Some(reason) = object.get("unavailable") {
                assert_eq!(object.len(), 1, "invalid Unavailable object at {path}");
                assert!(reason.is_string(), "invalid Unavailable reason at {path}");
                1
            } else {
                object
                    .iter()
                    .map(|(key, value)| walk_json(value, &format!("{path}/{key}")))
                    .sum()
            }
        }
        Value::Array(values) => values
            .iter()
            .map(|value| walk_json(value, &format!("{path}/[]")))
            .sum(),
        _ => 0,
    }
}

#[test]
fn recorded_json_has_versioned_measurements_and_explicit_unavailability() {
    for fixture in FIXTURES {
        let (snapshot, _) = replay(Path::new(fixture));
        let json = serde_json::to_value(&snapshot).expect("serialize recorded snapshot");
        assert_eq!(json["schema_version"], 1);
        assert!(json["gpu"]["devices"][0]["vram_total_bytes"]["unavailable"].is_string());
        assert!(json["gpu"]["devices"][0]["vram_used_bytes"]["unavailable"].is_string());
        assert!(
            walk_json(&json, "") > 0,
            "{fixture}: expected unavailable metrics"
        );
    }
}

#[test]
fn recorded_head_renders_memory_and_engine_at_dashboard_sizes() {
    let (snapshot, history) = replay(Path::new(WAFFLE));
    for (width, height) in [(80, 24), (120, 40), (200, 55)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        let theme = if width == 200 {
            Theme::default_truecolor()
        } else {
            Theme::off()
        };
        let mut app = App::new(theme, false);
        terminal
            .draw(|frame| app.draw(frame, &snapshot, &history, snapshot.interval_ms))
            .expect("draw recorded dashboard");
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = buffer
            .content
            .chunks(usize::from(width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let text = rows.concat();
        assert!(text.contains("gracetop"), "{width}x{height}");
        assert!(text.contains("┐mem┌"), "{width}x{height}");
        if width >= 120 {
            assert!(text.contains("vllm"), "{width}x{height}");
        }
        let memory = rows
            .iter()
            .position(|row| row.contains("┐mem┌"))
            .expect("memory panel title");
        let legend: String = rows
            .iter()
            .skip(memory + 1)
            .take(usize::from(panels::memory_height(false) - 2))
            .map(String::as_str)
            .collect();
        assert!(
            legend.contains("unacc"),
            "{width}x{height}: memory legend {legend}"
        );
    }
}

#[test]
fn recorded_basalt_front_end_is_an_engine_without_a_loading_copy_warning() {
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/boysen-basalt");
    let (snapshot, _) = replay(Path::new(fixture));
    let gpu_pid = snapshot
        .processes
        .iter()
        .find(|process| process.engine.as_deref() == Some("basalt"))
        .expect("tagged Basalt GPU process")
        .pid;
    let [engine] = snapshot.engines.as_slice() else {
        panic!("expected one engine row, got {:?}", snapshot.engines);
    };
    assert_eq!(
        (engine.kind.as_str(), engine.pid),
        ("basalt", Some(gpu_pid))
    );
    assert!(engine.model.is_some());
    assert!(matches!(engine.running, Val::Ok(_)));
    assert!(matches!(engine.gen_tokens_per_s, Val::Ok(_)));
    // Basalt keeps experts in host memory on purpose; that is not a loading copy.
    assert!(
        snapshot
            .alerts
            .iter()
            .all(|alert| alert.source != "process")
    );
}
