use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::collect::Ctx;
use crate::config::DEFAULT_ENGINE_PORTS;
use crate::model::{Engine, LoadedModel, Process, Val};
use crate::source::Host;

#[derive(Default)]
pub struct EngineCollector {
    last_probe: Option<u64>,
    cached: BTreeMap<u16, Engine>,
    kinds: BTreeMap<u16, String>,
    tokens: BTreeMap<u16, TokenCounters>,
    backoff: BTreeMap<u16, u64>,
    docker_ports: BTreeMap<u16, String>,
    docker_after: u64,
}

struct TokenCounters {
    at: u64,
    prompt: Option<f64>,
    generated: Option<f64>,
}

#[derive(Default)]
struct Metric {
    sum: f64,
    max: f64,
}

#[derive(Default)]
struct Metrics {
    values: BTreeMap<String, Metric>,
    model: Option<String>,
}

struct Probe<'a> {
    host: &'a dyn Host,
    port: u16,
    deadline: Instant,
    timeout: Duration,
    timed_out: Cell<bool>,
}

impl Probe<'_> {
    fn get(&self, path: &str) -> io::Result<String> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let result = self
            .host
            .http_get(self.port, path, remaining.min(self.timeout));
        if result.as_ref().is_err_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            )
        }) {
            self.timed_out.set(true);
        }
        result
    }
}

impl EngineCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sample(&mut self, host: &dyn Host, ctx: &Ctx, procs: &[Process]) -> Vec<Engine> {
        if self
            .last_probe
            .is_some_and(|at| ctx.now_unix_ms.saturating_sub(at) < ctx.cfg.engine_period_ms)
        {
            return self.cached.values().cloned().collect();
        }
        self.last_probe = Some(ctx.now_unix_ms);
        let gpu_procs: Vec<_> = procs.iter().filter(|p| p.gpu_bytes.is_some()).collect();
        let mut owners = BTreeMap::new();
        let mut inodes = BTreeMap::new();
        for process in &gpu_procs {
            let dir = format!("/proc/{}/fd", process.pid);
            for fd in host.list(&dir).unwrap_or_default() {
                let Some(inode) = host
                    .read_link(&format!("{dir}/{fd}"))
                    .ok()
                    .and_then(|link| {
                        link.strip_prefix("socket:[")?
                            .strip_suffix(']')?
                            .parse::<u64>()
                            .ok()
                    })
                else {
                    continue;
                };
                let owner = inodes.entry(inode).or_insert(*process);
                if gpu_size(process) > gpu_size(owner) {
                    *owner = process;
                }
            }
        }
        for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
            if let Ok(text) = host.read(path) {
                for (inode, port) in listen_sockets(&text) {
                    if let Some(process) = inodes.get(&inode) {
                        let owner = owners.entry(port).or_insert(*process);
                        if gpu_size(process) > gpu_size(owner) {
                            *owner = process;
                        }
                    }
                }
            }
        }
        if gpu_procs.iter().any(|p| p.container.is_some()) && ctx.now_unix_ms >= self.docker_after {
            self.docker_ports.clear();
            match host
                .docker_get("/containers/json")
                .and_then(|text| serde_json::from_str::<Value>(&text).map_err(io::Error::other))
            {
                Ok(json) if json.is_array() => {
                    for item in json.as_array().into_iter().flatten() {
                        let Some(id) = item.get("Id").and_then(Value::as_str) else {
                            continue;
                        };
                        if !gpu_procs
                            .iter()
                            .any(|p| p.container.as_ref().is_some_and(|c| id.starts_with(&c.id)))
                        {
                            continue;
                        }
                        for port in item
                            .get("Ports")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                        {
                            if port.get("Type").and_then(Value::as_str) == Some("tcp")
                                && let Some(public) = port
                                    .get("PublicPort")
                                    .and_then(Value::as_u64)
                                    .and_then(|n| u16::try_from(n).ok())
                                    .filter(|n| *n > 0)
                            {
                                self.docker_ports.insert(public, id.to_owned());
                            }
                        }
                    }
                    self.docker_after = ctx.now_unix_ms.saturating_add(5_000);
                }
                _ => self.docker_after = ctx.now_unix_ms.saturating_add(60_000),
            }
        }
        for (&port, id) in &self.docker_ports {
            if let Some(process) = gpu_procs
                .iter()
                .copied()
                .filter(|p| p.container.as_ref().is_some_and(|c| id.starts_with(&c.id)))
                .max_by_key(|p| gpu_size(p))
            {
                owners.entry(port).or_insert(process);
            }
        }
        let ports: BTreeSet<_> = DEFAULT_ENGINE_PORTS
            .iter()
            .copied()
            .chain(ctx.cfg.engine_ports.iter().copied())
            .chain(owners.keys().copied())
            .collect();
        self.cached.retain(|port, _| ports.contains(port));
        let started = Instant::now();
        let budget = Duration::from_millis(400);
        for port in ports {
            if self
                .backoff
                .get(&port)
                .is_some_and(|until| ctx.now_unix_ms < *until)
            {
                continue;
            }
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            let probe = Probe {
                host,
                port,
                deadline: started + budget,
                timeout: Duration::from_millis(ctx.cfg.engine_probe_timeout_ms.max(1)),
                timed_out: Cell::new(false),
            };
            match self.probe(&probe, ctx.now_unix_ms) {
                Ok(Some(mut engine)) => {
                    let process = owners.get(&port).copied().or_else(|| {
                        procs
                            .iter()
                            .filter(|p| p.engine.as_deref() == Some(engine.kind.as_str()))
                            .max_by_key(|p| {
                                (
                                    p.gpu_bytes.as_ref().and_then(Val::get),
                                    std::cmp::Reverse(p.pid),
                                )
                            })
                    });
                    if let Some(process) = process {
                        engine.pid = Some(process.pid);
                        engine.container = process
                            .container
                            .as_ref()
                            .map(|c| c.name.as_ref().unwrap_or(&c.id).clone());
                    }
                    self.kinds.insert(port, engine.kind.clone());
                    self.cached.insert(port, engine);
                    if probe.timed_out.get() {
                        self.backoff
                            .insert(port, ctx.now_unix_ms.saturating_add(60_000));
                    } else {
                        self.backoff.remove(&port);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => break,
                result => {
                    if let Err(error) = result
                        && matches!(
                            error.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        )
                    {
                        self.backoff
                            .insert(port, ctx.now_unix_ms.saturating_add(60_000));
                    }
                    self.cached.remove(&port);
                    self.tokens.remove(&port);
                }
            }
        }
        self.cached.values().cloned().collect()
    }

    fn probe(&mut self, probe: &Probe<'_>, now: u64) -> io::Result<Option<Engine>> {
        let known = self.kinds.get(&probe.port).cloned();
        if known
            .as_deref()
            .is_none_or(|k| !matches!(k, "ollama" | "comfyui"))
        {
            match probe.get("/metrics") {
                Ok(text) => {
                    let kind = known.as_deref().or_else(|| metric_kind(&text));
                    if let Some(kind) = kind {
                        return Ok(Some(self.prometheus_engine(kind, probe.port, &text, now)));
                    }
                }
                Err(error) if known.is_some() || terminal_error(&error) => return Err(error),
                Err(_) => {}
            }
        }
        if known.as_deref().is_none_or(|k| k == "ollama") {
            match probe.get("/api/ps") {
                Ok(text) => {
                    if let Ok(json) = serde_json::from_str::<Value>(&text)
                        && let Some(models) = json.get("models").and_then(Value::as_array)
                    {
                        let mut engine = empty_engine("ollama", probe.port);
                        engine.loaded_models = models
                            .iter()
                            .filter_map(|model| {
                                Some(LoadedModel {
                                    name: model.get("name")?.as_str()?.to_owned(),
                                    size_bytes: model.get("size")?.as_u64()?,
                                })
                            })
                            .collect();
                        return Ok(Some(engine));
                    }
                }
                Err(error) if known.is_some() || terminal_error(&error) => return Err(error),
                Err(_) => {}
            }
        }
        if known.as_deref().is_none_or(|k| k == "comfyui") {
            let text = probe.get("/system_stats")?;
            if let Ok(json) = serde_json::from_str::<Value>(&text)
                && json
                    .as_object()
                    .is_some_and(|object| object.contains_key("system"))
            {
                let mut engine = empty_engine("comfyui", probe.port);
                if let Ok(queue) = probe.get("/queue")
                    && let Ok(json) = serde_json::from_str::<Value>(&queue)
                {
                    engine.running = queue_size(&json, "queue_running");
                    engine.waiting = queue_size(&json, "queue_pending");
                }
                return Ok(Some(engine));
            }
        }
        Ok(None)
    }

    fn prometheus_engine(&mut self, kind: &str, port: u16, text: &str, now: u64) -> Engine {
        let metrics = parse_metrics(text);
        let mut engine = empty_engine(kind, port);
        engine.model = metrics.model.clone();
        type Names = &'static [&'static str];
        let (running, waiting, kv, prompt, generated): (Names, Names, Names, Names, Names) =
            match kind {
                "vllm" => (
                    &["vllm:num_requests_running"],
                    &["vllm:num_requests_waiting"],
                    &["vllm:kv_cache_usage_perc", "vllm:gpu_cache_usage_perc"],
                    &["vllm:prompt_tokens_total"],
                    &["vllm:generation_tokens_total"],
                ),
                "sglang" => (
                    &["sglang:num_running_reqs"],
                    &["sglang:num_queue_reqs"],
                    &["sglang:token_usage"],
                    &["sglang:prompt_tokens_total"],
                    &["sglang:generation_tokens_total"],
                ),
                "llamacpp" => (
                    &["llamacpp:requests_processing"],
                    &["llamacpp:requests_deferred"],
                    &["llamacpp:kv_cache_usage_ratio"],
                    &["llamacpp:prompt_tokens_total"],
                    &["llamacpp:tokens_predicted_total"],
                ),
                _ => (
                    &[
                        "trtllm:num_requests_running",
                        "trtllm_num_requests_running",
                        "vllm:num_requests_running",
                    ],
                    &[
                        "trtllm:num_requests_waiting",
                        "trtllm_num_requests_waiting",
                        "vllm:num_requests_waiting",
                    ],
                    &[
                        "trtllm:kv_cache_usage_perc",
                        "trtllm_kv_cache_usage_perc",
                        "vllm:kv_cache_usage_perc",
                        "vllm:gpu_cache_usage_perc",
                    ],
                    &[
                        "trtllm:prompt_tokens_total",
                        "trtllm_prompt_tokens_total",
                        "vllm:prompt_tokens_total",
                    ],
                    &[
                        "trtllm:generation_tokens_total",
                        "trtllm_generation_tokens_total",
                        "vllm:generation_tokens_total",
                    ],
                ),
            };
        engine.running = gauge(&metrics, running).map(|v| v as u32);
        engine.waiting = gauge(&metrics, waiting).map(|v| v as u32);
        engine.kv_cache_pct = gauge(&metrics, kv).map(|v| v * 100.0);
        let prompt = counter(&metrics, prompt);
        let generated = counter(&metrics, generated);
        let previous = self.tokens.get(&port);
        engine.prompt_tokens_per_s = token_rate(previous.map(|p| (p.at, p.prompt)), prompt, now);
        engine.gen_tokens_per_s = token_rate(previous.map(|p| (p.at, p.generated)), generated, now);
        self.tokens.insert(
            port,
            TokenCounters {
                at: now,
                prompt,
                generated,
            },
        );
        engine
    }
}

fn gpu_size(process: &Process) -> u64 {
    process.gpu_bytes.as_ref().and_then(Val::get).unwrap_or(0)
}

fn terminal_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
    )
}

fn empty_engine(kind: &str, port: u16) -> Engine {
    Engine {
        kind: kind.into(),
        port,
        model: None,
        running: Val::na("not supported"),
        waiting: Val::na("not supported"),
        kv_cache_pct: Val::na("not supported"),
        prompt_tokens_per_s: Val::na("not supported"),
        gen_tokens_per_s: Val::na("not supported"),
        loaded_models: Vec::new(),
        pid: None,
        container: None,
    }
}

fn queue_size(json: &Value, key: &str) -> Val<u32> {
    json.get(key)
        .and_then(Value::as_array)
        .and_then(|q| u32::try_from(q.len()).ok())
        .map(Val::Ok)
        .unwrap_or_else(|| Val::na("not supported"))
}

fn listen_sockets(text: &str) -> Vec<(u64, u16)> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let local = fields.nth(1)?;
            if fields.nth(1)? != "0A" {
                return None;
            }
            let port = u16::from_str_radix(local.rsplit(':').next()?, 16).ok()?;
            Some((fields.nth(5)?.parse().ok()?, port))
        })
        .collect()
}

fn metric_kind(text: &str) -> Option<&'static str> {
    [
        ("vllm:", "vllm"),
        ("sglang:", "sglang"),
        ("llamacpp:", "llamacpp"),
        ("trtllm", "trtllm"),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| text.contains(prefix).then_some(kind))
}

fn parse_metrics(text: &str) -> Metrics {
    let mut result = Metrics::default();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let Some(end) = line.find(|c: char| c == '{' || c.is_whitespace()) else {
            continue;
        };
        let name = &line[..end];
        let mut rest = &line[end..];
        if rest.starts_with('{') {
            let mut quoted = false;
            let mut escaped = false;
            let mut close = None;
            for (index, character) in rest.char_indices().skip(1) {
                if escaped {
                    escaped = false;
                    continue;
                }
                if quoted && character == '\\' {
                    escaped = true;
                    continue;
                }
                if character == '"' {
                    quoted = !quoted;
                }
                if character == '}' && !quoted {
                    close = Some(index);
                    break;
                }
            }
            let Some(close) = close else {
                continue;
            };
            if result.model.is_none() {
                result.model = model_label(&rest[1..close]);
            }
            rest = &rest[close + 1..];
        }
        let Some(value) = rest
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
        else {
            continue;
        };
        let metric = result.values.entry(name.to_owned()).or_insert(Metric {
            sum: 0.0,
            max: value,
        });
        metric.sum += value;
        metric.max = metric.max.max(value);
    }
    result
}

fn model_label(labels: &str) -> Option<String> {
    // Split only outside quoted strings; model names may contain spaces or commas.
    let mut quoted = false;
    let mut escaped = false;
    let mut begin = 0;
    for (index, character) in labels
        .char_indices()
        .chain(std::iter::once((labels.len(), ',')))
    {
        if escaped {
            escaped = false;
            continue;
        }
        if quoted && character == '\\' {
            escaped = true;
            continue;
        }
        if character == '"' {
            quoted = !quoted;
        }
        if character == ',' && !quoted {
            let label = labels[begin..index].trim();
            if let Some(value) = label.strip_prefix("model_name=") {
                return serde_json::from_str::<String>(value)
                    .ok()
                    .filter(|v| !v.is_empty());
            }
            begin = index + 1;
        }
    }
    None
}

fn gauge(metrics: &Metrics, names: &[&str]) -> Val<f64> {
    names
        .iter()
        .find_map(|name| metrics.values.get(*name))
        .map(|m| Val::Ok(m.max))
        .unwrap_or_else(|| Val::na("not supported"))
}

fn counter(metrics: &Metrics, names: &[&str]) -> Option<f64> {
    names
        .iter()
        .find_map(|name| metrics.values.get(*name))
        .map(|m| m.sum)
}

fn token_rate(previous: Option<(u64, Option<f64>)>, current: Option<f64>, now: u64) -> Val<f64> {
    let Some(current) = current else {
        return Val::na("not supported");
    };
    match previous {
        Some((at, Some(before))) if now > at && current >= before => {
            Val::Ok((current - before) * 1000.0 / (now - at) as f64)
        }
        _ => Val::na("warming up"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::model::Smart;
    use crate::source::FsStat;
    use std::cell::RefCell;

    // The values/labels below were read from the live waffle-spark vLLM endpoint.
    const VLLM: &str = "# HELP vllm:num_requests_running Running requests\nvllm:num_requests_running{engine=\"0\",model_name=\"qbench-g-flash-tp2\"} 8.0\nvllm:num_requests_waiting{engine=\"0\",model_name=\"qbench-g-flash-tp2\"} 0.0\nvllm:kv_cache_usage_perc{engine=\"0\",model_name=\"qbench-g-flash-tp2\"} 0.2442400202548738\nvllm:prompt_tokens_total{engine=\"0\",model_name=\"qbench-g-flash-tp2\"} 29251.0\nvllm:generation_tokens_total{engine=\"0\",model_name=\"qbench-g-flash-tp2\"} 1.07248e+06\n";

    #[derive(Default)]
    struct Fake {
        bodies: BTreeMap<(u16, String), String>,
        calls: RefCell<Vec<(u16, String)>>,
        timeout: Option<u16>,
        files: BTreeMap<String, String>,
        links: BTreeMap<String, String>,
        docker: Option<String>,
    }
    impl Host for Fake {
        fn read(&self, p: &str) -> io::Result<String> {
            self.files
                .get(p)
                .cloned()
                .ok_or(io::ErrorKind::NotFound.into())
        }
        fn list(&self, dir: &str) -> io::Result<Vec<String>> {
            Ok(self
                .links
                .keys()
                .filter_map(|path| path.strip_prefix(&format!("{dir}/")).map(str::to_owned))
                .collect())
        }
        fn read_link(&self, p: &str) -> io::Result<String> {
            self.links
                .get(p)
                .cloned()
                .ok_or(io::ErrorKind::NotFound.into())
        }
        fn statvfs(&self, _: &str) -> io::Result<FsStat> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn http_get(&self, port: u16, path: &str, _: Duration) -> io::Result<String> {
            self.calls.borrow_mut().push((port, path.into()));
            if self.timeout == Some(port) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.bodies
                .get(&(port, path.into()))
                .cloned()
                .ok_or_else(|| io::Error::other("HTTP 404"))
        }
        fn docker_get(&self, _: &str) -> io::Result<String> {
            self.docker
                .clone()
                .ok_or(io::ErrorKind::PermissionDenied.into())
        }
        fn nvme_smart(&self, _: &str) -> io::Result<Smart> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
        fn euid(&self) -> u32 {
            1000
        }
        fn page_size(&self) -> u64 {
            4096
        }
        fn clock_ticks(&self) -> u64 {
            100
        }
    }

    #[test]
    fn live_vllm_units_counters_and_gauges() {
        let mut collector = EngineCollector::new();
        let first = collector.prometheus_engine("vllm", 8000, VLLM, 1000);
        assert_eq!(first.running, Val::Ok(8));
        assert_eq!(first.waiting, Val::Ok(0));
        assert_eq!(first.model.as_deref(), Some("qbench-g-flash-tp2"));
        assert!((first.kv_cache_pct.get().expect("KV gauge") - 24.42400202548738).abs() < 1e-9);
        assert_eq!(first.gen_tokens_per_s, Val::na("warming up"));
        let second = collector.prometheus_engine(
            "vllm",
            8000,
            &VLLM.replace("1.07248e+06", "1072490"),
            3000,
        );
        assert_eq!(second.gen_tokens_per_s, Val::Ok(5.0));
        let metrics = parse_metrics(
            "vllm:num_requests_running{engine=\"0\"} 3\nvllm:num_requests_running{engine=\"1\"} 7\nvllm:prompt_tokens_total{engine=\"0\"} 10\nvllm:prompt_tokens_total{engine=\"1\"} 20\n",
        );
        assert_eq!(
            gauge(&metrics, &["vllm:num_requests_running"]),
            Val::Ok(7.0)
        );
        assert_eq!(counter(&metrics, &["vllm:prompt_tokens_total"]), Some(30.0));
        assert_eq!(
            model_label("other=\"comma, space }\",model_name=\"a model\""),
            Some("a model".into())
        );
    }

    #[test]
    fn listen_parses_ipv4_ipv6_and_ignores_established() {
        let text = "  sl  local_address rem_address st tx_queue rx_queue tr tm->when retrnsmt uid timeout inode\n 0: 0100007F:1F40 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 555 1\n 1: 00000000000000000000000000000000:72F0 00000000000000000000000000000000:0000 0A 0:0 00:0 0 1000 0 666\n 2: 0100007F:1F90 00000000:0000 01 0:0 00:0 0 1000 0 777\n malformed";
        assert_eq!(listen_sockets(text), [(555, 8000), (666, 29424)]);
    }

    #[test]
    fn idle_ollama_cached_identification_and_timeout_backoff() {
        let cfg = Config::default();
        let mut host = Fake {
            timeout: Some(8000),
            ..Fake::default()
        };
        host.bodies
            .insert((11434, "/api/ps".into()), "{\"models\":[]}".into());
        let mut collector = EngineCollector::new();
        let first = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &[],
        );
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].kind, "ollama");
        assert!(first[0].loaded_models.is_empty());
        assert_eq!(first[0].running, Val::na("not supported"));
        host.calls.borrow_mut().clear();
        collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 1000,
                dt_secs: Some(1.0),
                cfg: &cfg,
            },
            &[],
        );
        assert!(host.calls.borrow().is_empty());
        collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 5000,
                dt_secs: Some(4.0),
                cfg: &cfg,
            },
            &[],
        );
        assert!(!host.calls.borrow().iter().any(|(p, _)| *p == 8000));
        assert_eq!(
            host.calls
                .borrow()
                .iter()
                .filter(|(p, _)| *p == 11434)
                .map(|(_, p)| p.as_str())
                .collect::<Vec<_>>(),
            ["/api/ps"]
        );
        host.calls.borrow_mut().clear();
        collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 60_000,
                dt_secs: Some(55.0),
                cfg: &cfg,
            },
            &[],
        );
        assert!(host.calls.borrow().iter().any(|(p, _)| *p == 8000));
    }

    #[test]
    fn other_engines_and_comfy_queue() {
        let mut collector = EngineCollector::new();
        for (kind, body) in [
            (
                "sglang",
                "sglang:num_running_reqs 2\nsglang:token_usage 0.5\n",
            ),
            (
                "llamacpp",
                "llamacpp:requests_processing 2\nllamacpp:kv_cache_usage_ratio 0.5\n",
            ),
            (
                "trtllm",
                "trtllm_num_requests_running 2\ntrtllm_kv_cache_usage_perc 0.5\n",
            ),
        ] {
            let e = collector.prometheus_engine(kind, 9000, body, 1000);
            assert_eq!(e.running, Val::Ok(2));
            assert_eq!(e.kv_cache_pct, Val::Ok(50.0));
            assert_eq!(e.waiting, Val::na("not supported"));
        }
        let mut host = Fake::default();
        host.bodies
            .insert((8188, "/system_stats".into()), "{\"system\":{}}".into());
        host.bodies.insert(
            (8188, "/queue".into()),
            "{\"queue_running\":[[1]],\"queue_pending\":[[2],[3]]}".into(),
        );
        let e = collector
            .probe(
                &Probe {
                    host: &host,
                    port: 8188,
                    deadline: Instant::now() + Duration::from_secs(1),
                    timeout: Duration::from_millis(200),
                    timed_out: Cell::new(false),
                },
                1000,
            )
            .expect("successful HTTP")
            .expect("ComfyUI");
        assert_eq!(e.kind, "comfyui");
        assert_eq!(e.running, Val::Ok(1));
        assert_eq!(e.waiting, Val::Ok(2));
    }

    #[test]
    fn host_network_engine_uses_tagged_gpu_owner() {
        use crate::model::Container;
        let cfg = Config::default();
        let mut host = Fake::default();
        host.bodies.insert((8000, "/metrics".into()), VLLM.into());
        host.docker = Some(r#"[{"Id":"abcdef123456","Ports":[]}]"#.into());
        let process = |pid, gpu_bytes, kind: &str| Process {
            pid,
            start_ticks: 1,
            user: "root".into(),
            name: "python".into(),
            cmd: String::new(),
            cpu_pct: Val::na("warming up"),
            rss_bytes: 0,
            anon_bytes: 0,
            gpu_bytes,
            footprint_bytes: 0,
            peak_rss_bytes: 0,
            peak_gpu_bytes: None,
            container: Some(Container {
                id: "abcdef123456".into(),
                name: Some("qbench-flash".into()),
            }),
            engine: Some(kind.into()),
            hints: Vec::new(),
        };
        let mut procs = [
            process(40, Some(Val::na("size unavailable")), "vllm"),
            process(41, Some(Val::Ok(9999)), "ollama"),
            process(43, Some(Val::Ok(2000)), "vllm"),
            process(42, Some(Val::Ok(2000)), "vllm"),
            process(44, Some(Val::Ok(1000)), "vllm"),
        ];
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        procs.swap(2, 3);
        let engines = EngineCollector::new().sample(&host, &ctx, &procs);
        assert_eq!(engines[0].port, 8000);
        assert_eq!(engines[0].pid, Some(42));
        assert_eq!(engines[0].container.as_deref(), Some("qbench-flash"));

        procs[2].container.as_mut().unwrap().name = None;
        let engines = EngineCollector::new().sample(&host, &ctx, &procs);
        assert_eq!(engines[0].container.as_deref(), Some("abcdef123456"));

        let engines = EngineCollector::new().sample(&host, &ctx, &procs[1..2]);
        assert_eq!(engines[0].pid, None);
        assert_eq!(engines[0].container, None);
    }

    #[test]
    fn discovers_socket_and_docker_ports_with_gpu_owners() {
        use crate::model::Container;
        let cfg = Config::default();
        let id = "ab".repeat(32);
        let process = |pid, size| Process {
            pid,
            start_ticks: 1,
            user: "tester".into(),
            name: "python".into(),
            cmd: String::new(),
            cpu_pct: Val::na("warming up"),
            rss_bytes: 0,
            anon_bytes: 0,
            gpu_bytes: Some(Val::Ok(size)),
            footprint_bytes: size,
            peak_rss_bytes: 0,
            peak_gpu_bytes: Some(size),
            container: Some(Container {
                id: id[..12].into(),
                name: Some("inference".into()),
            }),
            engine: None,
            hints: Vec::new(),
        };
        let procs = [process(42, 100), process(43, 200)];
        let mut host = Fake::default();
        host.links
            .insert("/proc/42/fd/7".into(), "socket:[555]".into());
        host.files.insert(
            "/proc/net/tcp".into(),
            "0: 0100007F:2328 00000000:0000 0A 0:0 00:0 0 1000 0 555".into(),
        );
        host.docker = Some(format!(
            r#"[{{"Id":"{id}","Ports":[{{"Type":"tcp","PublicPort":9001}},{{"Type":"udp","PublicPort":9002}}]}}]"#
        ));
        for port in [9000, 9001] {
            host.bodies.insert((port, "/metrics".into()), VLLM.into());
        }
        let mut collector = EngineCollector::new();
        let engines = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &procs,
        );
        assert_eq!(
            engines.iter().map(|e| (e.port, e.pid)).collect::<Vec<_>>(),
            [(9000, Some(42)), (9001, Some(43))]
        );
        assert!(
            engines
                .iter()
                .all(|e| e.container.as_deref() == Some("inference"))
        );
        assert!(!host.calls.borrow().iter().any(|(port, _)| *port == 9002));
    }
}
