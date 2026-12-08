use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::collect::Ctx;
use crate::collect::procs::sanitize;
use crate::config::DEFAULT_ENGINE_PORTS;
use crate::model::{Engine, LoadedModel, Process, Val};
use crate::source::Host;

#[derive(Default)]
pub struct EngineCollector {
    last_probe: Option<u64>,
    cached: BTreeMap<u16, Engine>,
    unprobed: BTreeMap<u16, u8>,
    next_port: Option<u16>,
    tokens: BTreeMap<u16, TokenCounters>,
    served: HashMap<u16, (String, String)>,
    backoff: BTreeMap<u16, u64>,
    docker_ports: BTreeMap<u16, String>,
    docker_after: u64,
}

type Series = BTreeMap<Vec<String>, f64>;

struct TokenCounters {
    at: u64,
    kind: String,
    model: Option<String>,
    prompt: Option<Series>,
    generated: Option<Series>,
}

#[derive(Default)]
struct Metric {
    sum: f64,
    max: f64,
    series: Series,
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
            if remaining < self.timeout {
                return Err(io::ErrorKind::Interrupted.into());
            }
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
        for process in procs {
            let owner = if process.gpu_bytes.is_some() {
                process
            } else {
                let Some(owner) = gpu_procs
                    .iter()
                    .copied()
                    .filter(|gpu| {
                        gpu.container
                            .as_ref()
                            .zip(process.container.as_ref())
                            .is_some_and(|(gpu, api)| gpu.id == api.id)
                    })
                    .max_by_key(|gpu| gpu_size(gpu))
                else {
                    continue;
                };
                owner
            };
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
                let current = inodes.entry(inode).or_insert(owner);
                if gpu_size(owner) > gpu_size(current) {
                    *current = owner;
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
                                && port.get("IP").and_then(Value::as_str).is_none_or(|ip| {
                                    matches!(
                                        ip,
                                        "" | "0.0.0.0" | "::" | "127.0.0.1" | "::ffff:127.0.0.1"
                                    )
                                })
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
        self.unprobed
            .retain(|port, _| self.cached.contains_key(port));
        for &port in self.cached.keys() {
            *self.unprobed.entry(port).or_default() += 1;
        }
        let started = Instant::now();
        let budget = Duration::from_millis(400);
        let mut ports: Vec<_> = ports.into_iter().collect();
        if let Some(next) = self.next_port {
            let start = ports.partition_point(|port| *port < next);
            let len = ports.len().max(1);
            ports.rotate_left(start % len);
        }
        for &port in &ports {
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
            self.next_port = Some(port.saturating_add(1));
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
                            .map(|c| sanitize(c.name.as_ref().unwrap_or(&c.id)));
                    }
                    self.unprobed.remove(&port);
                    self.cached.insert(port, engine);
                    if probe.timed_out.get() {
                        self.backoff
                            .insert(port, ctx.now_unix_ms.saturating_add(60_000));
                    } else {
                        self.backoff.remove(&port);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    self.next_port = Some(port);
                    break;
                }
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
                    self.unprobed.remove(&port);
                }
            }
        }
        self.cached
            .retain(|port, _| self.unprobed.get(port).is_none_or(|misses| *misses < 3));
        self.tokens.retain(|port, _| self.cached.contains_key(port));
        self.served.retain(|port, _| self.cached.contains_key(port));
        self.cached.values().cloned().collect()
    }

    fn probe(&mut self, probe: &Probe<'_>, now: u64) -> io::Result<Option<Engine>> {
        match probe.get("/metrics") {
            Ok(text) => {
                if let Some(kind) = metric_kind(&text) {
                    let mut engine = self.prometheus_engine(kind, probe.port, &text, now);
                    if let Some(label) = self.tokens.get(&probe.port).and_then(|p| p.model.as_ref())
                        && self
                            .served
                            .get(&probe.port)
                            .is_none_or(|(cached, _)| cached != label)
                    {
                        let timed_out = probe.timed_out.get();
                        let response = probe.get("/v1/models");
                        probe.timed_out.set(timed_out);
                        if response.as_ref().is_err_and(|error| {
                            matches!(
                                error.kind(),
                                io::ErrorKind::Interrupted
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::WouldBlock
                            )
                        }) {
                            return Ok(Some(engine));
                        }
                        let served = response
                            .ok()
                            .and_then(|body| serde_json::from_str::<Value>(&body).ok())
                            .and_then(|json| {
                                json.get("data")?
                                    .get(0)?
                                    .get("id")?
                                    .as_str()
                                    .filter(|id| !id.is_empty())
                                    .map(sanitize)
                            })
                            .unwrap_or_else(|| shorten_model(label));
                        engine.model = Some(served.clone());
                        self.served.insert(probe.port, (label.clone(), served));
                    }
                    return Ok(Some(engine));
                }
            }
            Err(error) if terminal_error(&error) => return Err(error),
            Err(_) => {}
        }
        match probe.get("/api/ps") {
            Ok(text) => {
                if let Ok(json) = serde_json::from_str::<Value>(&text)
                    && let Some(models) = json.get("models").and_then(Value::as_array)
                {
                    self.tokens.remove(&probe.port);
                    self.served.remove(&probe.port);
                    let mut engine = empty_engine("ollama", probe.port);
                    engine.loaded_models = models
                        .iter()
                        .filter_map(|model| {
                            Some(LoadedModel {
                                name: sanitize(model.get("name")?.as_str()?),
                                size_bytes: model.get("size")?.as_u64()?,
                            })
                        })
                        .collect();
                    return Ok(Some(engine));
                }
            }
            Err(error) if terminal_error(&error) => return Err(error),
            Err(_) => {}
        }
        let text = probe.get("/system_stats")?;
        if let Ok(json) = serde_json::from_str::<Value>(&text)
            && json
                .as_object()
                .is_some_and(|object| object.contains_key("system"))
        {
            self.tokens.remove(&probe.port);
            self.served.remove(&probe.port);
            let mut engine = empty_engine("comfyui", probe.port);
            if let Ok(queue) = probe.get("/queue")
                && let Ok(json) = serde_json::from_str::<Value>(&queue)
            {
                engine.running = queue_size(&json, "queue_running");
                engine.waiting = queue_size(&json, "queue_pending");
            }
            return Ok(Some(engine));
        }
        Ok(None)
    }

    fn prometheus_engine(&mut self, kind: &str, port: u16, text: &str, now: u64) -> Engine {
        let mut metrics = parse_metrics(text);
        let mut engine = empty_engine(kind, port);
        let model = metrics.model.take();
        engine.model = model.as_deref().map(|label| {
            self.served
                .get(&port)
                .filter(|(cached, _)| cached == label)
                .map_or_else(|| shorten_model(label), |(_, id)| id.clone())
        });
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
        engine.running = sum(&metrics, running).map(|v| v as u32);
        engine.waiting = sum(&metrics, waiting).map(|v| v as u32);
        engine.kv_cache_pct = gauge(&metrics, kv).map(|v| v * 100.0);
        let prompt = counter(&mut metrics, prompt);
        let generated = counter(&mut metrics, generated);
        let previous = self
            .tokens
            .get(&port)
            .filter(|p| p.kind == kind && p.model == model);
        engine.prompt_tokens_per_s = token_rate(
            previous.and_then(|p| p.prompt.as_ref().map(|series| (p.at, series))),
            prompt.as_ref(),
            now,
        );
        engine.gen_tokens_per_s = token_rate(
            previous.and_then(|p| p.generated.as_ref().map(|series| (p.at, series))),
            generated.as_ref(),
            now,
        );
        self.tokens.insert(
            port,
            TokenCounters {
                at: now,
                kind: kind.into(),
                model,
                prompt,
                generated,
            },
        );
        engine
    }
}

fn shorten_model(label: &str) -> String {
    for part in label.split('/') {
        if let Some(model) = part.strip_prefix("models--")
            && let Some((org, name)) = model.split_once("--")
        {
            return sanitize(&format!("{org}/{name}"));
        }
    }
    sanitize(
        label
            .rsplit('/')
            .find(|part| !part.is_empty())
            .unwrap_or(label),
    )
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
            let (address, port) = local.rsplit_once(':')?;
            if !matches!(
                address,
                "00000000"
                    | "0100007F"
                    | "00000000000000000000000000000000"
                    | "0000000000000000FFFF00000100007F"
            ) {
                return None;
            }
            let port = u16::from_str_radix(port, 16).ok()?;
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
        let mut labels = Vec::new();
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
            labels = label_fields(&rest[1..close])
                .into_iter()
                .map(str::to_owned)
                .collect();
            labels.sort_unstable();
            rest = &rest[close + 1..];
        }
        labels.insert(0, name.to_owned());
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
            series: BTreeMap::new(),
        });
        metric.sum += value;
        metric.max = metric.max.max(value);
        metric.series.insert(labels, value);
    }
    result
}

fn label_fields(labels: &str) -> Vec<&str> {
    // Split only outside quoted strings; model names may contain spaces or commas.
    let mut fields = Vec::new();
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
            fields.push(labels[begin..index].trim());
            begin = index + 1;
        }
    }
    fields
}

fn model_label(labels: &str) -> Option<String> {
    label_fields(labels).into_iter().find_map(|label| {
        serde_json::from_str::<String>(label.strip_prefix("model_name=")?)
            .ok()
            .filter(|value| !value.is_empty())
    })
}

fn gauge(metrics: &Metrics, names: &[&str]) -> Val<f64> {
    names
        .iter()
        .find_map(|name| metrics.values.get(*name))
        .map(|m| Val::Ok(m.max))
        .unwrap_or_else(|| Val::na("not supported"))
}

fn sum(metrics: &Metrics, names: &[&str]) -> Val<f64> {
    names
        .iter()
        .find_map(|name| metrics.values.get(*name))
        .map(|metric| Val::Ok(metric.sum))
        .unwrap_or_else(|| Val::na("not supported"))
}

fn counter(metrics: &mut Metrics, names: &[&str]) -> Option<Series> {
    names
        .iter()
        .find_map(|name| metrics.values.remove(*name))
        .map(|metric| metric.series)
}

fn token_rate(previous: Option<(u64, &Series)>, current: Option<&Series>, now: u64) -> Val<f64> {
    let Some(current) = current else {
        return Val::na("not supported");
    };
    if let Some((at, before)) = previous
        && now > at
        && before.len() == current.len()
    {
        let mut delta = 0.0;
        for (labels, value) in current {
            let Some(previous) = before.get(labels).filter(|previous| value >= *previous) else {
                return Val::na("warming up");
            };
            delta += value - previous;
        }
        return Val::Ok(delta * 1000.0 / (now - at) as f64);
    }
    Val::na("warming up")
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
        errors: BTreeMap<(u16, String), io::ErrorKind>,
        files: BTreeMap<String, String>,
        links: BTreeMap<String, String>,
        docker: Option<String>,
        delay: Duration,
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
        fn http_get(&self, port: u16, path: &str, timeout: Duration) -> io::Result<String> {
            self.calls.borrow_mut().push((port, path.into()));
            if self.timeout == Some(port) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if let Some(&kind) = self.errors.get(&(port, path.into())) {
                return Err(kind.into());
            }
            if self.bodies.contains_key(&(port, path.into())) {
                std::thread::sleep(self.delay.min(timeout));
                if self.delay > timeout {
                    return Err(io::ErrorKind::TimedOut.into());
                }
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
        assert_eq!(sum(&metrics, &["vllm:num_requests_running"]), Val::Ok(10.0));
        assert_eq!(sum(&metrics, &["vllm:prompt_tokens_total"]), Val::Ok(30.0));
        assert_eq!(
            model_label("other=\"comma, space }\",model_name=\"a model\""),
            Some("a model".into())
        );
    }

    #[test]
    fn served_model_ids_and_fallbacks_are_cached_until_label_changes() {
        const LABEL: &str = "/root/.cache/huggingface/hub/models--local-inference-lab--Qwen3.8-Flash-Next-NVFP4/snapshots/7c4f1bc1a2d6847e0cbc01ac6b823f00251de8dd";
        const ID: &str = "local-inference-lab/Qwen3.8-Flash-Next-NVFP4";
        for (response, expected) in [
            (Some(format!(r#"{{"data":[{{"id":"{ID}"}}]}}"#)), ID),
            (
                Some(r#"{"data":[{"id":"served/model"}]}"#.into()),
                "served/model",
            ),
            (None, ID),
            (Some("not JSON".into()), ID),
            (Some(r#"{"data":[]}"#.into()), ID),
            (Some(r#"{"data":[{"id":""}]}"#.into()), ID),
            (Some(r#"{"data":[{"id":7}]}"#.into()), ID),
            (
                Some(r#"{"data":[{"id":"served\nid"}]}"#.into()),
                "served?id",
            ),
        ] {
            let mut host = Fake::default();
            host.bodies.insert(
                (8000, "/metrics".into()),
                VLLM.replace("qbench-g-flash-tp2", LABEL),
            );
            if let Some(body) = response {
                host.bodies.insert((8000, "/v1/models".into()), body);
            }
            let cfg = Config::default();
            let mut collector = EngineCollector::new();
            for now in [0, 5000] {
                let rows = collector.sample(
                    &host,
                    &Ctx {
                        now_unix_ms: now,
                        dt_secs: None,
                        cfg: &cfg,
                    },
                    &[],
                );
                assert_eq!(rows[0].model.as_deref(), Some(expected));
            }
            assert_eq!(
                host.calls
                    .borrow()
                    .iter()
                    .filter(|(_, path)| path == "/v1/models")
                    .count(),
                1
            );
            host.bodies.insert(
                (8000, "/metrics".into()),
                VLLM.replace("qbench-g-flash-tp2", "replacement"),
            );
            collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 10000,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[],
            );
            assert_eq!(
                host.calls
                    .borrow()
                    .iter()
                    .filter(|(_, path)| path == "/v1/models")
                    .count(),
                2
            );
            host.bodies.clear();
            collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 15000,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[],
            );
            assert!(collector.served.is_empty());
            host.bodies.insert(
                (8000, "/metrics".into()),
                "vllm:num_requests_running 0\n".into(),
            );
            let rows = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 20000,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[],
            );
            assert_eq!(rows[0].model, None);
            assert_eq!(
                host.calls
                    .borrow()
                    .iter()
                    .filter(|(_, path)| path == "/v1/models")
                    .count(),
                2
            );
        }
    }

    #[test]
    fn transient_served_model_errors_retry_without_engine_backoff() {
        let cfg = Config::default();
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::WouldBlock,
            io::ErrorKind::Interrupted,
        ] {
            let mut host = Fake::default();
            host.bodies.insert((8000, "/metrics".into()), VLLM.into());
            host.errors.insert((8000, "/v1/models".into()), kind);
            let mut collector = EngineCollector::new();
            for tick in 0..6 {
                if tick == 4 {
                    host.errors.clear();
                    host.bodies.insert(
                        (8000, "/v1/models".into()),
                        r#"{"data":[{"id":"served/model"}]}"#.into(),
                    );
                }
                let rows = collector.sample(
                    &host,
                    &Ctx {
                        now_unix_ms: tick * 5000,
                        dt_secs: None,
                        cfg: &cfg,
                    },
                    &[],
                );
                assert_eq!(rows.len(), 1, "{kind:?}, tick {tick}");
                assert_eq!(rows[0].kind, "vllm");
                assert_eq!(
                    rows[0].model.as_deref(),
                    Some(if tick < 4 {
                        "qbench-g-flash-tp2"
                    } else {
                        "served/model"
                    }),
                    "{kind:?}, tick {tick}"
                );
                assert_eq!(
                    host.calls
                        .borrow()
                        .iter()
                        .filter(|(_, path)| path == "/v1/models")
                        .count(),
                    (tick as usize + 1).min(5),
                    "{kind:?}, tick {tick}"
                );
            }
        }
    }

    #[test]
    fn served_model_is_refetched_after_non_prometheus_service_replacement() {
        let cfg = Config::default();
        for (kind, path, body) in [
            ("ollama", "/api/ps", r#"{"models":[]}"#),
            ("comfyui", "/system_stats", r#"{"system":{}}"#),
        ] {
            let mut host = Fake::default();
            let mut collector = EngineCollector::new();
            for (now, expected_kind, id) in [
                (0, "vllm", "served/old"),
                (5000, kind, ""),
                (10000, "vllm", "served/new"),
            ] {
                host.bodies.clear();
                if expected_kind == "vllm" {
                    host.bodies.insert((8000, "/metrics".into()), VLLM.into());
                    host.bodies.insert(
                        (8000, "/v1/models".into()),
                        format!(r#"{{"data":[{{"id":"{id}"}}]}}"#),
                    );
                } else {
                    host.bodies.insert((8000, path.into()), body.into());
                }
                let rows = collector.sample(
                    &host,
                    &Ctx {
                        now_unix_ms: now,
                        dt_secs: None,
                        cfg: &cfg,
                    },
                    &[],
                );
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].kind, expected_kind);
                if expected_kind == "vllm" {
                    assert_eq!(rows[0].model.as_deref(), Some(id));
                }
            }
            assert_eq!(
                host.calls
                    .borrow()
                    .iter()
                    .filter(|(_, path)| path == "/v1/models")
                    .count(),
                2,
                "{kind}"
            );
        }
    }

    #[test]
    fn model_fallback_shortens_paths_without_losing_name_segments() {
        for (label, expected) in [
            (
                "/cache/models--org--model--variant/snapshots/hash",
                "org/model--variant",
            ),
            ("/models/local-model/", "local-model"),
            ("org/model", "model"),
            ("plain-model", "plain-model"),
            ("/", "/"),
            ("", ""),
            ("/models/a\nmodel", "a?model"),
        ] {
            assert_eq!(shorten_model(label), expected);
        }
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
            ["/metrics", "/api/ps"]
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

    fn process(pid: u32, gpu: Option<u64>, container: Option<&str>) -> Process {
        Process {
            pid,
            start_ticks: 1,
            user: "tester".into(),
            name: "python".into(),
            cmd: String::new(),
            cpu_pct: Val::na("warming up"),
            rss_bytes: 0,
            anon_bytes: 0,
            gpu_bytes: gpu.map(Val::Ok),
            footprint_bytes: 0,
            peak_rss_bytes: 0,
            peak_gpu_bytes: None,
            container: container.map(|id| crate::model::Container {
                id: id.into(),
                name: None,
            }),
            engine: None,
            hints: Vec::new(),
        }
    }

    #[test]
    fn request_counts_sum_engines_but_kv_uses_maximum() {
        let engine = EngineCollector::new().prometheus_engine(
            "vllm",
            8000,
            "vllm:num_requests_running{engine=\"0\"} 3\nvllm:num_requests_running{engine=\"1\"} 7\nvllm:num_requests_waiting{engine=\"0\"} 2\nvllm:num_requests_waiting{engine=\"1\"} 4\nvllm:kv_cache_usage_perc{engine=\"0\"} 0.2\nvllm:kv_cache_usage_perc{engine=\"1\"} 0.4\n",
            0,
        );
        assert_eq!(engine.running, Val::Ok(10));
        assert_eq!(engine.waiting, Val::Ok(6));
        assert_eq!(engine.kv_cache_pct, Val::Ok(40.0));
    }

    #[test]
    fn token_rates_reject_replacement_and_masked_series_resets() {
        let mut collector = EngineCollector::new();
        let counters = |model: &str, a, b| {
            format!(
                "vllm:generation_tokens_total{{engine=\"0\",model_name=\"{model}\"}} {a}\nvllm:generation_tokens_total{{engine=\"1\",model_name=\"{model}\"}} {b}\n"
            )
        };
        collector.prometheus_engine("vllm", 8000, &counters("old", 1000, 1000), 0);
        let reset = collector.prometheus_engine("vllm", 8000, &counters("old", 10, 2100), 1000);
        assert_eq!(reset.gen_tokens_per_s, Val::na("warming up"));
        let increment = collector.prometheus_engine("vllm", 8000, &counters("old", 20, 2200), 2000);
        assert_eq!(increment.gen_tokens_per_s, Val::Ok(110.0));
        let replacement =
            collector.prometheus_engine("vllm", 8000, &counters("new", 1000, 3300), 3000);
        assert_eq!(replacement.gen_tokens_per_s, Val::na("warming up"));
        let removed = collector.prometheus_engine(
            "vllm",
            8000,
            "vllm:generation_tokens_total{engine=\"0\",model_name=\"new\"} 1010\n",
            4000,
        );
        assert_eq!(removed.gen_tokens_per_s, Val::na("warming up"));
        let reordered = collector.prometheus_engine(
            "vllm",
            8000,
            "vllm:generation_tokens_total{model_name=\"new\",engine=\"0\"} 1020\n",
            5000,
        );
        assert_eq!(reordered.gen_tokens_per_s, Val::Ok(10.0));
    }

    #[test]
    fn discovers_replacement_services_on_same_port() {
        let cfg = Config::default();
        let mut collector = EngineCollector::new();
        let mut host = Fake::default();
        for (now, metrics, api, kind) in [
            (0, Some(VLLM), None, "vllm"),
            (5000, Some("sglang:num_running_reqs 2\n"), None, "sglang"),
            (10000, None, Some("{\"models\":[]}"), "ollama"),
            (15000, Some(VLLM), None, "vllm"),
            (20000, None, Some("{\"models\":[]}"), "ollama"),
        ] {
            host.bodies.clear();
            if let Some(body) = metrics {
                host.bodies.insert((8000, "/metrics".into()), body.into());
            }
            if let Some(body) = api {
                host.bodies.insert((8000, "/api/ps".into()), body.into());
            }
            let engines = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: now,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[],
            );
            assert_eq!(engines.len(), 1);
            assert_eq!(engines[0].kind, kind);
        }
    }

    #[test]
    fn discovers_cpu_api_listener_in_gpu_container() {
        let mut host = Fake::default();
        host.links
            .insert("/proc/43/fd/7".into(), "socket:[555]".into());
        host.files.insert(
            "/proc/net/tcp".into(),
            "0: 0100007F:2328 00000000:0000 0A 0:0 00:0 0 1000 0 555".into(),
        );
        host.docker = Some(r#"[{"Id":"abcdef123456","Ports":[]}]"#.into());
        host.bodies.insert((9000, "/metrics".into()), VLLM.into());
        let cfg = Config::default();
        let engines = EngineCollector::new().sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &[
                process(42, Some(100), Some("abcdef123456")),
                process(43, None, Some("abcdef123456")),
            ],
        );
        assert_eq!(engines.len(), 1);
        assert_eq!((engines[0].port, engines[0].pid), (9000, Some(42)));
    }

    #[test]
    fn loopback_owner_ignores_larger_lan_listener_and_docker_mapping() {
        let mut host = Fake::default();
        for (pid, inode) in [(42, 555), (43, 666)] {
            host.links
                .insert(format!("/proc/{pid}/fd/7"), format!("socket:[{inode}]"));
        }
        host.files.insert("/proc/net/tcp".into(),
            "0: 0100007F:2328 00000000:0000 0A 0:0 00:0 0 1000 0 555\n1: 0264A8C0:2328 00000000:0000 0A 0:0 00:0 0 1000 0 666".into());
        host.docker = Some(r#"[{"Id":"abcdef123456","Ports":[{"Type":"tcp","IP":"192.168.100.2","PublicPort":9001}]}]"#.into());
        for port in [9000, 9001] {
            host.bodies.insert((port, "/metrics".into()), VLLM.into());
        }
        let cfg = Config::default();
        let engines = EngineCollector::new().sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &[
                process(42, Some(100), None),
                process(43, Some(1000), Some("abcdef123456")),
            ],
        );
        assert_eq!(engines.len(), 1);
        assert_eq!((engines[0].port, engines[0].pid), (9000, Some(42)));
        assert!(!host.calls.borrow().iter().any(|(port, _)| *port == 9001));
    }

    #[test]
    fn budget_exhaustion_rotates_without_backoff() {
        let cfg = Config {
            engine_ports: vec![7001, 7002, 7003],
            ..Config::default()
        };
        let mut host = Fake {
            delay: Duration::from_millis(150),
            ..Fake::default()
        };
        for port in &cfg.engine_ports {
            host.bodies.insert((*port, "/metrics".into()), VLLM.into());
        }
        let mut collector = EngineCollector::new();
        for now in [0, 5000, 10000] {
            collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: now,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[],
            );
        }
        for port in &cfg.engine_ports {
            assert!(
                collector.cached.contains_key(port),
                "undetected port {port}"
            );
            assert!(
                !collector.backoff.contains_key(port),
                "budget penalized port {port}"
            );
        }
    }

    #[test]
    fn cached_engines_expire_after_three_unprobed_periods() {
        let cfg = Config {
            engine_ports: (7001..=7010).collect(),
            ..Config::default()
        };
        let mut collector = EngineCollector::new();
        collector.cached.insert(7010, empty_engine("vllm", 7010));
        let mut host = Fake {
            delay: Duration::from_millis(150),
            ..Fake::default()
        };
        for port in &cfg.engine_ports {
            host.bodies.insert((*port, "/metrics".into()), VLLM.into());
        }
        for now in [0, 5000] {
            let rows = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: now,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[],
            );
            assert!(rows.iter().any(|row| row.port == 7010));
        }
        let rows = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 10000,
                dt_secs: None,
                cfg: &cfg,
            },
            &[],
        );
        assert!(!rows.iter().any(|row| row.port == 7010));
    }

    #[test]
    fn engine_model_strings_replace_control_characters() {
        let mut collector = EngineCollector::new();
        let engine = collector.prometheus_engine(
            "vllm",
            8000,
            "vllm:num_requests_running{model_name=\"a\\n\\u001b\\t\"} 1\n",
            0,
        );
        assert_eq!(engine.model.as_deref(), Some("a???"));
        let mut host = Fake::default();
        host.bodies.insert(
            (11434, "/api/ps".into()),
            r#"{"models":[{"name":"a\n\u001b\t","size":123}]}"#.into(),
        );
        let cfg = Config::default();
        let mut owner = process(42, Some(100), Some("abcdef123456"));
        owner.engine = Some("ollama".into());
        owner.container.as_mut().unwrap().name = Some("a\n\u{1b}\t".into());
        let rows = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &[owner],
        );
        assert_eq!(rows[0].loaded_models[0].name, "a???");
        assert_eq!(rows[0].container.as_deref(), Some("a???"));
    }
}
