use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::net::{IpAddr, Ipv4Addr};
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
    trtllm_ports: BTreeSet<u16>,
    unprobed: BTreeMap<u16, u8>,
    next_port: Option<u16>,
    tokens: BTreeMap<u16, TokenCounters>,
    served: HashMap<u16, (String, String)>,
    backoff: BTreeMap<u16, u64>,
    docker_ports: BTreeMap<u16, (String, IpAddr)>,
    sticky: BTreeMap<u16, Sticky>,
    docker_after: u64,
}

struct Sticky {
    ip: IpAddr,
    container: Option<String>,
    process: Option<(u32, u64)>,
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
    ip: IpAddr,
    gpu_owned: bool,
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
            .http_get(self.ip, self.port, path, remaining.min(self.timeout));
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
        self.sticky.retain(|_, sticky| {
            if let Some(id) = &sticky.container {
                procs.iter().any(|process| {
                    process.container.as_ref().is_some_and(|container| {
                        id.starts_with(&container.id) || container.id.starts_with(id)
                    })
                })
            } else {
                sticky.process.is_some_and(|(pid, start_ticks)| {
                    procs
                        .iter()
                        .any(|process| process.pid == pid && process.start_ticks == start_ticks)
                })
            }
        });
        if self
            .last_probe
            .is_some_and(|at| ctx.now_unix_ms.saturating_sub(at) < ctx.cfg.engine_period_ms)
        {
            return self.cached.values().cloned().collect();
        }
        self.last_probe = Some(ctx.now_unix_ms);
        let gpu_procs: Vec<_> = procs.iter().filter(|p| p.gpu_bytes.is_some()).collect();
        // A native API front end that spawned its GPU worker (python server → engine binary)
        // owns that worker's GPU; the session check keeps systemd/init parents out.
        let session_of = |pid: u32| {
            host.read(&format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|text| parent_and_session(&text))
        };
        let mut gpu_children = BTreeMap::new();
        for &gpu in &gpu_procs {
            if gpu.container.is_some() {
                continue;
            }
            let Some((parent, session)) = session_of(gpu.pid) else {
                continue;
            };
            if parent > 1
                && session_of(parent).is_some_and(|(_, parent_session)| parent_session == session)
            {
                let child = gpu_children.entry(parent).or_insert(gpu);
                if gpu_size(gpu) > gpu_size(child) {
                    *child = gpu;
                }
            }
        }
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
                    .or_else(|| {
                        process
                            .container
                            .is_none()
                            .then(|| gpu_children.get(&process.pid).copied())
                            .flatten()
                    })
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
        let mut listeners = BTreeSet::new();
        let mut specific_owners = BTreeMap::new();
        for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
            if let Ok(text) = host.read(path) {
                for (inode, ip, port) in listen_sockets(&text) {
                    listeners.insert((ip, port));
                    if let Some(process) = inodes.get(&inode) {
                        let (map, address) = if loopback_reachable(ip) {
                            (&mut owners, IpAddr::V4(Ipv4Addr::LOCALHOST))
                        } else {
                            (&mut specific_owners, ip)
                        };
                        let owner = map.entry(port).or_insert((*process, address));
                        if gpu_size(process) > gpu_size(owner.0) {
                            *owner = (process, address);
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
                            if port.get("Type").and_then(Value::as_str) != Some("tcp") {
                                continue;
                            }
                            let Some(public) = port
                                .get("PublicPort")
                                .and_then(Value::as_u64)
                                .and_then(|n| u16::try_from(n).ok())
                                .filter(|n| *n > 0)
                            else {
                                continue;
                            };
                            let binding = port.get("IP").and_then(Value::as_str).unwrap_or("");
                            let ip = if matches!(
                                binding,
                                "" | "0.0.0.0" | "::" | "127.0.0.1" | "::ffff:127.0.0.1"
                            ) {
                                Ipv4Addr::LOCALHOST.into()
                            } else {
                                // shortcut: needs Docker's userland proxy listener; with userland-proxy=false a specific-IP publish is not found.
                                let Ok(ip) = binding.parse::<IpAddr>() else {
                                    continue;
                                };
                                if !listeners.contains(&(ip, public)) {
                                    continue;
                                }
                                ip
                            };
                            if self.docker_ports.get(&public).is_none_or(|(_, previous)| {
                                *previous != IpAddr::V4(Ipv4Addr::LOCALHOST)
                            }) {
                                self.docker_ports.insert(public, (id.to_owned(), ip));
                            }
                        }
                    }
                    self.docker_after = ctx.now_unix_ms.saturating_add(5_000);
                }
                _ => self.docker_after = ctx.now_unix_ms.saturating_add(60_000),
            }
        }
        self.docker_ports.retain(|port, (_, ip)| {
            *ip == IpAddr::V4(Ipv4Addr::LOCALHOST) || listeners.contains(&(*ip, *port))
        });
        for (&port, (id, ip)) in &self.docker_ports {
            if let Some(process) = gpu_procs
                .iter()
                .copied()
                .filter(|p| p.container.as_ref().is_some_and(|c| id.starts_with(&c.id)))
                .max_by_key(|p| gpu_size(p))
            {
                owners.entry(port).or_insert((process, *ip));
            }
        }
        // A specific-IP socket owner counts only where no loopback or Docker owner exists.
        for (port, owner) in specific_owners {
            owners.entry(port).or_insert(owner);
        }
        let ports: BTreeSet<_> = DEFAULT_ENGINE_PORTS
            .iter()
            .copied()
            .chain(ctx.cfg.engine_ports.iter().copied())
            .chain(owners.keys().copied())
            .chain(self.sticky.keys().copied())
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
                ip: self.probe_ip(port, &owners, &listeners, &ctx.cfg.engine_ports),
                gpu_owned: owners.contains_key(&port),
                port,
                deadline: started + budget,
                timeout: Duration::from_millis(ctx.cfg.engine_probe_timeout_ms.max(1)),
                timed_out: Cell::new(false),
            };
            if !loopback_reachable(probe.ip) && !listeners.contains(&(probe.ip, port)) {
                self.cached.remove(&port);
                self.unprobed.remove(&port);
                continue;
            }
            self.next_port = Some(port.saturating_add(1));
            match self.probe(&probe, ctx.now_unix_ms) {
                Ok(Some(mut engine)) => {
                    if !DEFAULT_ENGINE_PORTS.contains(&port)
                        && !ctx.cfg.engine_ports.contains(&port)
                        && let Some((process, ip)) = owners.get(&port)
                    {
                        self.sticky.insert(
                            port,
                            Sticky {
                                ip: *ip,
                                container: process.container.as_ref().map(|c| c.id.clone()),
                                process: process
                                    .container
                                    .is_none()
                                    .then_some((process.pid, process.start_ticks)),
                            },
                        );
                    }
                    let process = owners.get(&port).map(|(process, _)| *process).or_else(|| {
                        procs
                            .iter()
                            .filter(|p| p.engine.as_deref() == Some(engine.kind.as_str()))
                            .filter(|p| {
                                !owners.iter().any(|(&other_port, (owner, _))| {
                                    other_port != port && owner.pid == p.pid
                                })
                            })
                            .filter(|p| {
                                !p.container.as_ref().is_some_and(|container| {
                                    self.docker_ports
                                        .iter()
                                        .map(|(&port, (id, _))| (port, id.as_str()))
                                        .chain(self.sticky.iter().filter_map(|(&port, sticky)| {
                                            sticky.container.as_deref().map(|id| (port, id))
                                        }))
                                        .any(|(other_port, id)| {
                                            other_port != port
                                                && (id.starts_with(&container.id)
                                                    || container.id.starts_with(id))
                                        })
                                })
                            })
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

    fn probe_ip(
        &self,
        port: u16,
        owners: &BTreeMap<u16, (&Process, IpAddr)>,
        listeners: &BTreeSet<(IpAddr, u16)>,
        cfg_ports: &[u16],
    ) -> IpAddr {
        if let Some((_, ip)) = owners.get(&port) {
            return *ip;
        }
        if let Some(sticky) = self.sticky.get(&port) {
            return sticky.ip;
        }
        if (DEFAULT_ENGINE_PORTS.contains(&port) || cfg_ports.contains(&port))
            && !listeners
                .iter()
                .any(|(ip, listener_port)| *listener_port == port && loopback_reachable(*ip))
            && let Some((ip, _)) = listeners
                .iter()
                .find(|(_, listener_port)| *listener_port == port)
        {
            return *ip;
        }
        Ipv4Addr::LOCALHOST.into()
    }

    fn probe(&mut self, probe: &Probe<'_>, now: u64) -> io::Result<Option<Engine>> {
        let result = self.probe_engine(probe, now);
        match &result {
            Ok(Some(engine)) if engine.kind == "trtllm" => {
                self.trtllm_ports.insert(probe.port);
            }
            Ok(Some(_)) => {
                self.trtllm_ports.remove(&probe.port);
            }
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                self.trtllm_ports.remove(&probe.port);
                self.sticky.remove(&probe.port);
            }
            _ => {}
        }
        result
    }

    fn probe_engine(&mut self, probe: &Probe<'_>, now: u64) -> io::Result<Option<Engine>> {
        let known = self
            .cached
            .get(&probe.port)
            .map(|engine| engine.kind.clone());
        if let Some(kind) = &known
            && kind != "basalt"
            && (kind == "trtllm" || !self.trtllm_ports.contains(&probe.port))
            && self
                .tokens
                .get(&probe.port)
                .is_some_and(|previous| previous.kind == *kind)
        {
            let path = match kind.as_str() {
                "trtllm" => "/prometheus/metrics",
                "nim" => "/v1/metrics",
                _ => "/metrics",
            };
            match probe.get(path).map(|text| parse_metrics(&text)) {
                Ok(metrics) if metrics_match(kind, &metrics) => {
                    let mut engine = self.prometheus_metrics(kind, probe.port, metrics, now);
                    if self
                        .tokens
                        .get(&probe.port)
                        .is_some_and(|tokens| tokens.model.is_none())
                    {
                        engine.model = self
                            .cached
                            .get(&probe.port)
                            .and_then(|cached| cached.model.clone());
                    }
                    self.refresh_model(probe, &mut engine);
                    return Ok(Some(engine));
                }
                Err(error) if terminal_error(&error) => return Err(error),
                _ => {}
            }
        }
        let timed_out = probe.timed_out.get();
        let response = probe.get("/v1/models");
        probe.timed_out.set(timed_out);
        let retry_model = response.as_ref().is_err_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            )
        });
        let models = match response {
            Ok(text) => serde_json::from_str::<Value>(&text).ok(),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::Interrupted
                ) =>
            {
                return Err(error);
            }
            Err(_) => None,
        };
        let data = models
            .as_ref()
            .and_then(|json| json.get("data")?.as_array());
        let card = data.and_then(|data| pick_model_card(data));
        let id = card
            .and_then(|card| card.get("id")?.as_str())
            .map(display_model_id);
        let owned_by = card
            .and_then(|card| card.get("owned_by")?.as_str())
            .or_else(|| data?.first()?.get("owned_by")?.as_str());
        if owned_by == Some("tensorrt_llm") {
            self.trtllm_ports.insert(probe.port);
        }
        let stale_trtllm = owned_by.is_none() && self.trtllm_ports.contains(&probe.port);
        if owned_by == Some("tensorrt_llm") || stale_trtllm {
            let engine = match probe
                .get("/prometheus/metrics")
                .map(|text| parse_metrics(&text))
            {
                Ok(metrics) if metrics_match("trtllm", &metrics) => {
                    if !retry_model {
                        self.seed_model(probe.port, &metrics, id.as_deref());
                    }
                    Some(self.prometheus_metrics("trtllm", probe.port, metrics, now))
                }
                Err(error) if terminal_error(&error) => return Err(error),
                _ if owned_by == Some("tensorrt_llm") => {
                    self.tokens.remove(&probe.port);
                    self.served.remove(&probe.port);
                    Some(metrics_disabled(
                        "trtllm",
                        probe.port,
                        "enable return_perf_metrics",
                    ))
                }
                _ => None,
            };
            if let Some(mut engine) = engine {
                engine.model = id.or_else(|| {
                    self.cached
                        .get(&probe.port)
                        .and_then(|cached| cached.model.clone())
                });
                return Ok(Some(engine));
            }
        }
        // A /v1/models timeout keeps a known Basalt row and its last model.
        if owned_by == Some("basalt")
            || (retry_model
                && known.as_deref() == Some("basalt")
                && !self.trtllm_ports.contains(&probe.port))
        {
            let json = match probe.get("/metrics") {
                Ok(text) => serde_json::from_str::<Value>(&text).ok(),
                Err(error) if terminal_error(&error) => return Err(error),
                Err(_) => None,
            };
            // The model whose counters this snapshot holds, then the API's, then the last one.
            let model = json
                .as_ref()
                .and_then(|json| json.get("engine")?.get("model")?.as_str())
                .map(display_model_id)
                .or(id)
                .or_else(|| {
                    self.cached
                        .get(&probe.port)
                        .and_then(|cached| cached.model.clone())
                });
            let mut engine = match json {
                Some(json) => self.basalt_metrics(probe.port, &json, model.as_deref(), now),
                None => {
                    self.tokens.remove(&probe.port);
                    empty_engine("basalt", probe.port)
                }
            };
            engine.model = model;
            return Ok(Some(engine));
        }
        if !self.trtllm_ports.contains(&probe.port) {
            for (path, expected) in [("/v1/metrics", Some("nim")), ("/metrics", None)] {
                match probe.get(path).map(|text| parse_metrics(&text)) {
                    Ok(metrics) => {
                        let kind = match expected {
                            Some(kind) => metrics_match(kind, &metrics).then_some(kind),
                            None => metric_kind(&metrics),
                        };
                        if let Some(kind) = kind {
                            if !retry_model {
                                self.seed_model(probe.port, &metrics, id.as_deref());
                            }
                            let mut engine =
                                self.prometheus_metrics(kind, probe.port, metrics, now);
                            if id.is_some() {
                                engine.model = id;
                            }
                            return Ok(Some(engine));
                        }
                    }
                    Err(error) if terminal_error(&error) => return Err(error),
                    Err(_) => {}
                }
            }
        }
        self.tokens.remove(&probe.port);
        self.served.remove(&probe.port);
        if let Some((kind, reason)) = match owned_by {
            Some("llamacpp") => Some(("llamacpp", "start with --metrics")),
            Some("sglang") => Some(("sglang", "start with --enable-metrics")),
            _ => None,
        } {
            let mut engine = metrics_disabled(kind, probe.port, reason);
            engine.model = id;
            return Ok(Some(engine));
        }
        let mut lmstudio = false;
        let mut loaded = Vec::new();
        match probe.get("/api/v1/models") {
            Ok(text) => {
                if let Ok(json) = serde_json::from_str::<Value>(&text)
                    && let Some(models) = json.get("models").and_then(Value::as_array)
                {
                    for model in models {
                        if let Some(instances) =
                            model.get("loaded_instances").and_then(Value::as_array)
                        {
                            lmstudio = true;
                            loaded.extend(instances.iter().filter_map(|instance| {
                                instance.get("id")?.as_str().map(display_model_id)
                            }));
                        }
                    }
                }
            }
            Err(error) if terminal_error(&error) => return Err(error),
            Err(_) => {}
        }
        if !lmstudio {
            match probe.get("/api/v0/models") {
                Ok(text) => {
                    if let Ok(json) = serde_json::from_str::<Value>(&text)
                        && let Some(models) = json.get("data").and_then(Value::as_array)
                    {
                        for model in models {
                            if let Some(state) = model.get("state").and_then(Value::as_str) {
                                lmstudio = true;
                                if state == "loaded"
                                    && let Some(id) = model.get("id").and_then(Value::as_str)
                                {
                                    loaded.push(display_model_id(id));
                                }
                            }
                        }
                    }
                }
                Err(error) if terminal_error(&error) => return Err(error),
                Err(_) => {}
            }
        }
        if lmstudio {
            let mut engine = empty_engine("lmstudio", probe.port);
            if !loaded.is_empty() {
                engine.model = Some(loaded.join(", "));
            }
            return Ok(Some(engine));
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
        let text = match probe.get("/system_stats") {
            Ok(text) => text,
            Err(error) if terminal_error(&error) => return Err(error),
            Err(_) => String::new(),
        };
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
        if probe.gpu_owned && id.is_some() {
            let mut engine = empty_engine("openai", probe.port);
            engine.model = id;
            return Ok(Some(engine));
        }
        Ok(None)
    }

    /// Basalt's `/metrics` is a JSON status document, not Prometheus text.
    fn basalt_metrics(&mut self, port: u16, json: &Value, model: Option<&str>, now: u64) -> Engine {
        let mut engine = empty_engine("basalt", port);
        let live = json.get("live");
        let count = |value: Option<&Value>| {
            value
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .map_or_else(|| Val::na("not supported"), Val::Ok)
        };
        engine.running = count(live.and_then(|live| live.get("slots")?.get("active")));
        engine.waiting = count(live.and_then(|live| live.get("queued")));
        let totals = json.get("totals");
        // `since` marks the accounting window; a new one must not be subtracted from the old.
        let since = totals
            .and_then(|totals| totals.get("since"))
            .map(Value::to_string)
            .unwrap_or_default();
        let series = |key: &str| {
            let value = totals?.get(key)?.as_f64().filter(|v| v.is_finite())?;
            Some(Series::from([(vec![key.to_owned(), since.clone()], value)]))
        };
        let prompt = series("prompt");
        let generated = series("written");
        let model = model.map(str::to_owned);
        let previous = self
            .tokens
            .get(&port)
            .filter(|p| p.kind == "basalt" && p.model == model);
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
                kind: "basalt".into(),
                model,
                prompt,
                generated,
            },
        );
        engine
    }

    fn seed_model(&mut self, port: u16, metrics: &Metrics, id: Option<&str>) {
        if let Some(label) = &metrics.model {
            self.served.insert(
                port,
                (
                    label.clone(),
                    id.map_or_else(|| shorten_model(label), str::to_owned),
                ),
            );
        }
    }

    fn refresh_model(&mut self, probe: &Probe<'_>, engine: &mut Engine) {
        let label = self.tokens.get(&probe.port).and_then(|p| p.model.as_ref());
        if label.is_some_and(|label| {
            self.served
                .get(&probe.port)
                .is_some_and(|(cached, _)| cached == label)
        }) {
            return;
        }
        let timed_out = probe.timed_out.get();
        let response = probe.get("/v1/models");
        probe.timed_out.set(timed_out);
        if response.as_ref().is_err_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            )
        }) {
            return;
        }
        let served = response
            .ok()
            .and_then(|body| serde_json::from_str::<Value>(&body).ok())
            .and_then(|json| {
                pick_model_card(json.get("data")?.as_array()?)?
                    .get("id")?
                    .as_str()
                    .map(display_model_id)
            })
            .or_else(|| label.map(|label| shorten_model(label)));
        if let Some(served) = served {
            engine.model = Some(served.clone());
            if let Some(label) = label {
                self.served.insert(probe.port, (label.clone(), served));
            }
        }
    }

    #[cfg(test)]
    fn prometheus_engine(&mut self, kind: &str, port: u16, text: &str, now: u64) -> Engine {
        self.prometheus_metrics(kind, port, parse_metrics(text), now)
    }

    fn prometheus_metrics(
        &mut self,
        kind: &str,
        port: u16,
        mut metrics: Metrics,
        now: u64,
    ) -> Engine {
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
                "dynamo" => (
                    &[
                        "dynamo_frontend_active_requests",
                        "dynamo_frontend_inflight_requests",
                    ],
                    &["dynamo_frontend_queued_requests"],
                    &[],
                    &["dynamo_frontend_input_tokens_total"],
                    &["dynamo_frontend_output_tokens_total"],
                ),
                "mistralrs" => (
                    &["mistralrs_sequences_running"],
                    &["mistralrs_sequences_waiting"],
                    &[],
                    &["mistralrs_prefill_tokens_processed_total"],
                    &["mistralrs_decode_tokens_processed_total"],
                ),
                "lemonade" => (
                    &[],
                    &[],
                    &[],
                    &["lemonade_prompt_tokens_total"],
                    &["lemonade_output_tokens_total"],
                ),
                "nim" => (
                    &[
                        "num_requests_running",
                        "vllm:num_requests_running",
                        "sglang:num_running_reqs",
                    ],
                    &[
                        "num_requests_waiting",
                        "vllm:num_requests_waiting",
                        "sglang:num_queue_reqs",
                    ],
                    &[
                        "gpu_cache_usage_perc",
                        "kv_cache_usage_perc",
                        "vllm:kv_cache_usage_perc",
                        "vllm:gpu_cache_usage_perc",
                        "sglang:token_usage",
                    ],
                    &[
                        "prompt_tokens_total",
                        "vllm:prompt_tokens_total",
                        "sglang:prompt_tokens_total",
                    ],
                    &[
                        "generation_tokens_total",
                        "vllm:generation_tokens_total",
                        "sglang:generation_tokens_total",
                    ],
                ),
                "trtllm" => (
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
                        "trtllm_kv_cache_utilization",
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
                _ => (&[], &[], &[], &[], &[]),
            };
        engine.running = sum(&metrics, running).map(|v| v as u32);
        engine.waiting = sum(&metrics, waiting).map(|v| v as u32);
        engine.kv_cache_pct = gauge(&metrics, kv).map(|v| v * 100.0);
        if kind == "mistralrs"
            && let Some(total) = sum(&metrics, &["mistralrs_kv_cache_blocks_total"])
                .get()
                .filter(|total| *total > 0.0)
        {
            engine.kv_cache_pct =
                sum(&metrics, &["mistralrs_kv_cache_blocks_used"]).map(|used| used / total * 100.0);
        }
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

fn display_model_id(id: &str) -> String {
    if ["/", "./", "../", "~/"]
        .iter()
        .any(|prefix| id.starts_with(prefix))
    {
        let file = id.rsplit('/').next().unwrap_or(id);
        if file
            .get(file.len().saturating_sub(5)..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".gguf"))
        {
            sanitize(&file[..file.len() - 5])
        } else {
            shorten_model(id)
        }
    } else {
        sanitize(id)
    }
}

fn pick_model_card(data: &[Value]) -> Option<&Value> {
    let has_id = |card: &&Value| {
        card.get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
    };
    data.iter()
        .filter(has_id)
        .find(|card| {
            card.get("id").and_then(Value::as_str) != Some("default")
                && card.get("status").is_none_or(|status| {
                    status.get("value").unwrap_or(status).as_str() == Some("loaded")
                })
        })
        .or_else(|| data.iter().find(has_id))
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

fn metrics_disabled(kind: &str, port: u16, reason: &str) -> Engine {
    let mut engine = empty_engine(kind, port);
    engine.running = Val::na(reason);
    engine.waiting = Val::na(reason);
    engine.kv_cache_pct = Val::na(reason);
    engine.prompt_tokens_per_s = Val::na(reason);
    engine.gen_tokens_per_s = Val::na(reason);
    engine
}

fn loopback_reachable(ip: IpAddr) -> bool {
    ip.is_unspecified()
        || ip == IpAddr::V4(Ipv4Addr::LOCALHOST)
        || ip == IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped())
}

fn queue_size(json: &Value, key: &str) -> Val<u32> {
    json.get(key)
        .and_then(Value::as_array)
        .and_then(|q| u32::try_from(q.len()).ok())
        .map(Val::Ok)
        .unwrap_or_else(|| Val::na("not supported"))
}

/// `/proc/<pid>/stat` fields 4 (ppid) and 6 (session).
fn parent_and_session(text: &str) -> Option<(u32, u32)> {
    let mut fields = text.get(text.rfind(')')? + 1..)?.split_whitespace();
    let parent = fields.nth(1)?.parse().ok()?;
    let session = fields.nth(1)?.parse().ok()?;
    Some((parent, session))
}

fn listen_sockets(text: &str) -> Vec<(u64, IpAddr, u16)> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let local = fields.nth(1)?;
            if fields.nth(1)? != "0A" {
                return None;
            }
            let (address, port) = local.rsplit_once(':')?;
            let ip = crate::source::proc_net_ip(address)?;
            let port = u16::from_str_radix(port, 16).ok()?;
            Some((fields.nth(5)?.parse().ok()?, ip, port))
        })
        .collect()
}

fn metric_kind(metrics: &Metrics) -> Option<&'static str> {
    [
        ("dynamo_frontend_", "dynamo"),
        ("lemonade_", "lemonade"),
        ("mistralrs_", "mistralrs"),
        ("trtllm_", "trtllm"),
        ("trtllm:", "trtllm"),
        ("sglang:", "sglang"),
        ("llamacpp:", "llamacpp"),
        ("vllm:", "vllm"),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| {
        metrics
            .values
            .keys()
            .any(|name| name.starts_with(prefix))
            .then_some(kind)
    })
}

fn metrics_match(kind: &str, metrics: &Metrics) -> bool {
    if kind == "nim" {
        [
            "num_requests_running",
            "vllm:num_requests_running",
            "sglang:num_running_reqs",
            "num_requests_waiting",
            "vllm:num_requests_waiting",
            "sglang:num_queue_reqs",
            "gpu_cache_usage_perc",
            "kv_cache_usage_perc",
            "vllm:kv_cache_usage_perc",
            "vllm:gpu_cache_usage_perc",
            "sglang:token_usage",
            "prompt_tokens_total",
            "vllm:prompt_tokens_total",
            "sglang:prompt_tokens_total",
            "generation_tokens_total",
            "vllm:generation_tokens_total",
            "sglang:generation_tokens_total",
        ]
        .iter()
        .any(|name| metrics.values.contains_key(*name))
    } else {
        metric_kind(metrics) == Some(kind)
    }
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

    // The values below were read from a live vLLM endpoint; identifiers are neutral.
    const VLLM: &str = "# HELP vllm:num_requests_running Running requests\nvllm:num_requests_running{engine=\"0\",model_name=\"example-model\"} 8.0\nvllm:num_requests_waiting{engine=\"0\",model_name=\"example-model\"} 0.0\nvllm:kv_cache_usage_perc{engine=\"0\",model_name=\"example-model\"} 0.2442400202548738\nvllm:prompt_tokens_total{engine=\"0\",model_name=\"example-model\"} 29251.0\nvllm:generation_tokens_total{engine=\"0\",model_name=\"example-model\"} 1.07248e+06\n";

    #[derive(Default)]
    struct Fake {
        bodies: BTreeMap<(u16, String), String>,
        calls: RefCell<Vec<(u16, String)>>,
        addrs: RefCell<Vec<(IpAddr, u16)>>,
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
        fn http_get(
            &self,
            ip: IpAddr,
            port: u16,
            path: &str,
            timeout: Duration,
        ) -> io::Result<String> {
            self.addrs.borrow_mut().push((ip, port));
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
        assert_eq!(first.model.as_deref(), Some("example-model"));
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
                VLLM.replace("example-model", LABEL),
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
                    .filter(|(port, path)| *port == 8000 && path == "/v1/models")
                    .count(),
                1
            );
            host.bodies.insert(
                (8000, "/metrics".into()),
                VLLM.replace("example-model", "replacement"),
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
                    .filter(|(port, path)| *port == 8000 && path == "/v1/models")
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
                    .filter(|(port, path)| *port == 8000 && path == "/v1/models")
                    .count(),
                4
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
            let mut collector = EngineCollector::new();
            if kind == io::ErrorKind::Interrupted {
                host.bodies.insert(
                    (8000, "/metrics".into()),
                    VLLM.replace("example-model", "initial-model"),
                );
                let rows = collector.sample(
                    &host,
                    &Ctx {
                        now_unix_ms: 0,
                        dt_secs: None,
                        cfg: &cfg,
                    },
                    &[],
                );
                assert_eq!(rows[0].kind, "vllm");
                host.calls.borrow_mut().clear();
            }
            host.bodies.insert((8000, "/metrics".into()), VLLM.into());
            host.errors.insert((8000, "/v1/models".into()), kind);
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
                        now_unix_ms: (tick + 1) * 5000,
                        dt_secs: None,
                        cfg: &cfg,
                    },
                    &[],
                );
                assert_eq!(rows.len(), 1, "{kind:?}, tick {tick}");
                assert_eq!(rows[0].kind, "vllm");
                assert!(
                    !collector.backoff.contains_key(&8000),
                    "{kind:?}, tick {tick}"
                );
                assert_eq!(
                    rows[0].model.as_deref(),
                    Some(if tick < 4 {
                        "example-model"
                    } else {
                        "served/model"
                    }),
                    "{kind:?}, tick {tick}"
                );
                assert_eq!(
                    host.calls
                        .borrow()
                        .iter()
                        .filter(|(port, path)| *port == 8000 && path == "/v1/models")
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
                    .filter(|(port, path)| *port == 8000 && path == "/v1/models")
                    .count(),
                3,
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
    fn model_ids_shorten_only_paths_and_strip_one_gguf_suffix() {
        for (id, expected) in [
            ("/models/qwen.Q8_0.gguf", "qwen.Q8_0"),
            (
                "/root/.cache/huggingface/hub/models--Qwen--Qwen3-0.6B/snapshots/abc",
                "Qwen/Qwen3-0.6B",
            ),
            (
                "/root/.cache/huggingface/hub/models--Qwen--Qwen2.5-0.5B-Instruct-GGUF/snapshots/abc/qwen2.5-0.5b-instruct-q8_0.gguf",
                "qwen2.5-0.5b-instruct-q8_0",
            ),
            ("Qwen/Qwen3-0.6B", "Qwen/Qwen3-0.6B"),
            ("./m.GGUF", "m"),
            ("../m.gguf.gguf", "m.gguf"),
            ("~/models/m.gguf", "m"),
            ("m.gguf", "m.gguf"),
            ("/models/日本語", "日本語"),
            ("Qwen/a\nmodel", "Qwen/a?model"),
        ] {
            assert_eq!(display_model_id(id), expected);
        }
    }

    #[test]
    fn model_cards_prefer_loaded_non_default_ids_then_first_valid_id() {
        for (data, expected) in [
            (
                serde_json::json!([{"id":"default"},{"id":"Qwen/Qwen3-0.6B"}]),
                Some("Qwen/Qwen3-0.6B"),
            ),
            (
                serde_json::json!([{"id":"a","status":"unloaded"},{"id":"b","status":"loaded"}]),
                Some("b"),
            ),
            (serde_json::json!([{"id":"default"}]), Some("default")),
            (
                serde_json::json!([{"id":""},{"id":7},{"id":"a","status":null},{"id":"b"}]),
                Some("b"),
            ),
            (
                serde_json::json!([{"id":""},{"id":"a","status":"unloaded"}]),
                Some("a"),
            ),
            (serde_json::json!([{},{"id":""},{"id":7}]), None),
            (serde_json::json!([]), None),
        ] {
            assert_eq!(
                pick_model_card(data.as_array().unwrap()).and_then(|card| card.get("id")?.as_str()),
                expected
            );
        }
    }

    #[test]
    fn model_card_selection_and_path_display_reach_probed_rows() {
        for (body, gpu_owned, metrics, kind, expected) in [
            (
                r#"{"data":[{"id":"/models/qwen.Q8_0.gguf","owned_by":"llamacpp"}]}"#,
                false,
                None,
                "llamacpp",
                "qwen.Q8_0",
            ),
            (
                r#"{"data":[{"id":"default","owned_by":"llamacpp"},{"id":"./m.GGUF"}]}"#,
                false,
                None,
                "llamacpp",
                "m",
            ),
            (
                r#"{"data":[{"id":"default","owned_by":"sglang"},{"id":"Qwen/Qwen3-0.6B","owned_by":"llamacpp","status":"loaded"}]}"#,
                false,
                None,
                "llamacpp",
                "Qwen/Qwen3-0.6B",
            ),
            (
                r#"{"data":[{"id":"default"},{"id":"./m.GGUF"}]}"#,
                true,
                None,
                "openai",
                "m",
            ),
            (
                r#"{"data":[{"id":"default"},{"id":"./m.GGUF"}]}"#,
                false,
                Some(VLLM),
                "vllm",
                "m",
            ),
        ] {
            let mut host = Fake::default();
            host.bodies.insert((9000, "/v1/models".into()), body.into());
            if let Some(metrics) = metrics {
                host.bodies
                    .insert((9000, "/metrics".into()), metrics.into());
            }
            let mut collector = EngineCollector::new();
            let row = probe_port(&mut collector, &host, gpu_owned).unwrap();
            assert_eq!(row.kind, kind);
            assert_eq!(row.model.as_deref(), Some(expected));
            if metrics.is_some() {
                collector.cached.insert(9000, row);
                host.bodies.insert(
                    (9000, "/metrics".into()),
                    VLLM.replace("example-model", "replacement"),
                );
                host.bodies.insert(
                    (9000, "/v1/models".into()),
                    r#"{"data":[{"id":"default"},{"id":"../replacement.GGUF","status":"loaded"}]}"#
                        .into(),
                );
                let row = probe_port(&mut collector, &host, gpu_owned).unwrap();
                assert_eq!(row.model.as_deref(), Some("replacement"));
            }
        }
    }

    #[test]
    fn native_specific_ip_listener_is_probed_unless_loopback_is_available() {
        let specific: IpAddr = "192.0.2.10".parse().unwrap();
        for (port, configured) in [(11434, false), (18434, true)] {
            for loopback in [false, true] {
                let mut host = Fake::default();
                let mut sockets =
                    format!("0: 0A0200C0:{port:04X} 00000000:0000 0A 0:0 00:0 0 1000 0 555");
                if loopback {
                    sockets.push_str(&format!(
                        "\n1: 0100007F:{port:04X} 00000000:0000 0A 0:0 00:0 0 1000 0 556"
                    ));
                }
                host.files.insert("/proc/net/tcp".into(), sockets);
                host.bodies
                    .insert((port, "/api/ps".into()), r#"{"models":[]}"#.into());
                let cfg = Config {
                    engine_ports: if configured { vec![port] } else { Vec::new() },
                    ..Config::default()
                };
                let rows = EngineCollector::new().sample(
                    &host,
                    &Ctx {
                        now_unix_ms: 0,
                        dt_secs: None,
                        cfg: &cfg,
                    },
                    &[],
                );
                assert_eq!(rows.len(), 1);
                assert_eq!((rows[0].port, rows[0].kind.as_str()), (port, "ollama"));
                let expected = if loopback {
                    Ipv4Addr::LOCALHOST.into()
                } else {
                    specific
                };
                let addrs = host.addrs.borrow();
                assert!(addrs.contains(&(expected, port)));
                assert!(
                    addrs
                        .iter()
                        .filter(|(_, p)| *p == port)
                        .all(|(ip, _)| *ip == expected)
                );
            }
        }
    }

    #[test]
    fn probe_ip_prefers_owner_then_sticky_then_ordered_local_listeners() {
        let mut collector = EngineCollector::new();
        let mut owners = BTreeMap::new();
        let ip: IpAddr = "192.0.2.10".parse().unwrap();
        let later: IpAddr = "192.0.2.20".parse().unwrap();
        let ipv6: IpAddr = "2001:db8::1".parse().unwrap();
        let mut listeners = BTreeSet::from([(later, 18434), (ipv6, 18434), (ip, 18434)]);
        assert_eq!(collector.probe_ip(18434, &owners, &listeners, &[18434]), ip);
        assert_eq!(
            collector.probe_ip(18434, &owners, &listeners, &[]),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        listeners.insert((Ipv4Addr::LOCALHOST.into(), 18434));
        assert_eq!(
            collector.probe_ip(18434, &owners, &listeners, &[18434]),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        collector.sticky.insert(
            18434,
            Sticky {
                ip: later,
                container: None,
                process: Some((42, 1)),
            },
        );
        assert_eq!(
            collector.probe_ip(18434, &owners, &listeners, &[18434]),
            later
        );
        let owner = process(42, Some(100), None);
        owners.insert(18434, (&owner, ip));
        assert_eq!(collector.probe_ip(18434, &owners, &listeners, &[18434]), ip);
    }

    #[test]
    fn sticky_docker_engine_survives_unload_until_container_exits() {
        let mut host = Fake::default();
        let listener = "0: 0A0200C0:4802 00000000:0000 0A 0:0 00:0 0 1000 0 555";
        host.files.insert("/proc/net/tcp".into(), listener.into());
        host.docker = Some(
            r#"[{"Id":"abcdef1234567890","Ports":[{"Type":"tcp","IP":"192.0.2.10","PublicPort":18434}]}]"#.into(),
        );
        host.bodies.insert(
            (18434, "/api/ps".into()),
            r#"{"models":[{"name":"qwen","size":100}]}"#.into(),
        );
        let cfg = Config::default();
        let mut collector = EngineCollector::new();
        let gpu = process(42, Some(100), Some("abcdef123456"));
        let mut api = process(43, None, Some("abcdef1234567890"));
        api.engine = Some("ollama".into());
        let rows = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &[gpu, api.clone()],
        );
        assert_eq!(rows[0].loaded_models[0].name, "qwen");
        assert_eq!(rows[0].pid, Some(42));
        host.bodies
            .insert((18434, "/api/ps".into()), r#"{"models":[]}"#.into());
        for now in [5000, 10000, 15000] {
            host.calls.borrow_mut().clear();
            host.addrs.borrow_mut().clear();
            if now == 10000 {
                host.files.clear();
            } else {
                host.files.insert("/proc/net/tcp".into(), listener.into());
            }
            let rows = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: now,
                    dt_secs: None,
                    cfg: &cfg,
                },
                std::slice::from_ref(&api),
            );
            if now == 10000 {
                assert!(rows.is_empty());
                assert!(!host.calls.borrow().iter().any(|(port, _)| *port == 18434));
            } else {
                assert_eq!((rows[0].port, rows[0].kind.as_str()), (18434, "ollama"));
                assert!(rows[0].loaded_models.is_empty());
                assert_eq!(rows[0].pid, Some(43));
                assert!(
                    host.addrs
                        .borrow()
                        .contains(&("192.0.2.10".parse().unwrap(), 18434))
                );
            }
        }
        host.calls.borrow_mut().clear();
        let rows = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 20000,
                dt_secs: None,
                cfg: &cfg,
            },
            &[],
        );
        assert!(rows.is_empty());
        assert!(!host.calls.borrow().iter().any(|(port, _)| *port == 18434));
    }

    #[test]
    fn sticky_process_requires_same_start_time_and_refusal_drops_port() {
        for refused in [false, true] {
            let mut host = Fake::default();
            host.links
                .insert("/proc/42/fd/7".into(), "socket:[555]".into());
            host.files.insert(
                "/proc/net/tcp".into(),
                "0: 0100007F:4802 00000000:0000 0A 0:0 00:0 0 1000 0 555".into(),
            );
            host.bodies
                .insert((18434, "/api/ps".into()), r#"{"models":[]}"#.into());
            let cfg = Config::default();
            let mut collector = EngineCollector::new();
            let owner = process(42, Some(100), None);
            collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 0,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[owner],
            );
            host.links.clear();
            let mut survivor = process(42, None, None);
            if !refused {
                survivor.start_ticks = 2;
            }
            let rows = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 5000,
                    dt_secs: None,
                    cfg: &cfg,
                },
                std::slice::from_ref(&survivor),
            );
            if refused {
                assert_eq!(rows[0].kind, "ollama");
                host.errors.insert(
                    (18434, "/v1/models".into()),
                    io::ErrorKind::ConnectionRefused,
                );
                assert!(
                    collector
                        .sample(
                            &host,
                            &Ctx {
                                now_unix_ms: 10000,
                                dt_secs: None,
                                cfg: &cfg
                            },
                            std::slice::from_ref(&survivor),
                        )
                        .is_empty()
                );
            } else {
                assert!(rows.is_empty());
            }
            host.calls.borrow_mut().clear();
            collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 15000,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[survivor],
            );
            assert!(!host.calls.borrow().iter().any(|(port, _)| *port == 18434));
        }
    }

    #[test]
    fn sticky_generic_openai_still_requires_current_gpu_owner() {
        let mut host = Fake::default();
        host.links
            .insert("/proc/42/fd/7".into(), "socket:[555]".into());
        host.files.insert(
            "/proc/net/tcp".into(),
            "0: 0100007F:4802 00000000:0000 0A 0:0 00:0 0 1000 0 555".into(),
        );
        host.bodies.insert(
            (18434, "/v1/models".into()),
            r#"{"data":[{"id":"model"}]}"#.into(),
        );
        let cfg = Config::default();
        let mut collector = EngineCollector::new();
        let mut owner = process(42, Some(100), None);
        let rows = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            std::slice::from_ref(&owner),
        );
        assert_eq!(rows[0].kind, "openai");
        owner.gpu_bytes = None;
        assert!(
            collector
                .sample(
                    &host,
                    &Ctx {
                        now_unix_ms: 5000,
                        dt_secs: None,
                        cfg: &cfg
                    },
                    &[owner],
                )
                .is_empty()
        );
        assert!(
            host.calls
                .borrow()
                .iter()
                .filter(|(port, path)| *port == 18434 && path == "/v1/models")
                .count()
                >= 2
        );
    }

    #[test]
    fn listen_parses_ipv4_ipv6_and_ignores_established() {
        let text = "  sl  local_address rem_address st tx_queue rx_queue tr tm->when retrnsmt uid timeout inode\n 0: 0100007F:1F40 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 555 1\n 1: 00000000000000000000000000000000:72F0 00000000000000000000000000000000:0000 0A 0:0 00:0 0 1000 0 666\n 2: 0100007F:1F90 00000000:0000 01 0:0 00:0 0 1000 0 777\n malformed";
        assert_eq!(
            listen_sockets(text),
            [
                (555, Ipv4Addr::LOCALHOST.into(), 8000),
                (666, "::".parse().unwrap(), 29424)
            ]
        );
    }

    fn probe_port(collector: &mut EngineCollector, host: &Fake, gpu_owned: bool) -> Option<Engine> {
        collector
            .probe(
                &Probe {
                    host,
                    ip: Ipv4Addr::LOCALHOST.into(),
                    gpu_owned,
                    port: 9000,
                    deadline: Instant::now() + Duration::from_secs(1),
                    timeout: Duration::from_millis(200),
                    timed_out: Cell::new(false),
                },
                1000,
            )
            .expect("successful probe")
    }

    #[test]
    fn docker_specific_ip_requires_current_listener_and_prefers_loopback() {
        let cfg = Config::default();
        let ip: IpAddr = "192.0.2.2".parse().unwrap();
        for (bindings, expected) in [
            (r#"{"Type":"tcp","IP":"192.0.2.2","PublicPort":9000}"#, ip),
            (
                r#"{"Type":"tcp","IP":"192.0.2.2","PublicPort":9000},{"Type":"tcp","IP":"127.0.0.1","PublicPort":9000}"#,
                Ipv4Addr::LOCALHOST.into(),
            ),
            (
                r#"{"Type":"tcp","IP":"0.0.0.0","PublicPort":9000},{"Type":"tcp","IP":"192.0.2.2","PublicPort":9000}"#,
                Ipv4Addr::LOCALHOST.into(),
            ),
        ] {
            let mut host = Fake::default();
            host.files.insert(
                "/proc/net/tcp".into(),
                "0: 020200C0:2328 00000000:0000 0A 0:0 00:0 0 1000 0 555".into(),
            );
            host.docker = Some(format!(
                r#"[{{"Id":"abcdef123456","Ports":[{bindings},{{"Type":"tcp","IP":"192.0.2.3","PublicPort":9001}}]}}]"#
            ));
            host.bodies.insert((9000, "/metrics".into()), VLLM.into());
            let mut collector = EngineCollector::new();
            let owner = process(42, Some(100), Some("abcdef123456"));
            let rows = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 0,
                    dt_secs: None,
                    cfg: &cfg,
                },
                std::slice::from_ref(&owner),
            );
            assert_eq!(rows[0].pid, Some(42));
            assert_eq!(rows[0].port, 9000);
            assert!(host.addrs.borrow().contains(&(expected, 9000)));
            assert!(!host.addrs.borrow().iter().any(|(_, port)| *port == 9001));
            if expected == ip {
                host.files.clear();
                host.addrs.borrow_mut().clear();
                let cfg = Config {
                    engine_period_ms: 1,
                    ..Config::default()
                };
                let rows = collector.sample(
                    &host,
                    &Ctx {
                        now_unix_ms: 1000,
                        dt_secs: None,
                        cfg: &cfg,
                    },
                    &[owner],
                );
                assert!(rows.is_empty());
                assert!(!host.addrs.borrow().iter().any(|(_, port)| *port == 9000));
            }
        }
    }

    #[test]
    fn trtllm_uses_only_passive_prometheus_endpoint() {
        for metrics in [
            None,
            Some("trtllm_num_requests_running 2\ntrtllm_kv_cache_utilization 0.5\n"),
        ] {
            let mut host = Fake::default();
            host.bodies.insert(
                (9000, "/v1/models".into()),
                r#"{"data":[{"id":"trt/model","owned_by":"tensorrt_llm"}]}"#.into(),
            );
            if let Some(text) = metrics {
                host.bodies
                    .insert((9000, "/prometheus/metrics".into()), text.into());
            }
            let mut collector = EngineCollector::new();
            let row = probe_port(&mut collector, &host, false).unwrap();
            assert_eq!(row.kind, "trtllm");
            assert_eq!(row.model.as_deref(), Some("trt/model"));
            if metrics.is_some() {
                assert_eq!(row.running, Val::Ok(2));
                assert_eq!(row.kv_cache_pct, Val::Ok(50.0));
            } else {
                assert_eq!(row.running, Val::na("enable return_perf_metrics"));
                assert_eq!(row.gen_tokens_per_s, Val::na("enable return_perf_metrics"));
            }
            collector.cached.insert(9000, row);
            probe_port(&mut collector, &host, false);
            host.bodies.remove(&(9000, "/prometheus/metrics".into()));
            host.bodies.remove(&(9000, "/v1/models".into()));
            assert!(probe_port(&mut collector, &host, false).is_none());
            assert!(
                !host
                    .calls
                    .borrow()
                    .iter()
                    .any(|(_, path)| path == "/metrics")
            );
        }
    }

    #[test]
    fn trtllm_metrics_protection_survives_row_eviction_until_connection_refusal() {
        let cfg = Config::default();
        let mut host = Fake::default();
        host.bodies.insert(
            (8000, "/v1/models".into()),
            r#"{"data":[{"id":"trt/model","owned_by":"tensorrt_llm"}]}"#.into(),
        );
        let mut collector = EngineCollector::new();
        let rows = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &[],
        );
        assert_eq!(rows[0].kind, "trtllm");
        host.bodies.clear();
        host.errors
            .insert((8000, "/v1/models".into()), io::ErrorKind::TimedOut);
        for tick in 1..=3 {
            let rows = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: tick * 5000,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[],
            );
            assert!(rows.is_empty());
            assert!(collector.trtllm_ports.contains(&8000));
            assert!(!collector.backoff.contains_key(&8000));
        }
        assert!(!host.calls.borrow().iter().any(|(port, path)| {
            *port == 8000 && (path == "/metrics" || path == "/v1/metrics")
        }));
        host.errors.insert(
            (8000, "/v1/models".into()),
            io::ErrorKind::ConnectionRefused,
        );
        let rows = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 20_000,
                dt_secs: None,
                cfg: &cfg,
            },
            &[],
        );
        assert!(rows.is_empty());
        assert!(!collector.trtllm_ports.contains(&8000));
        host.errors.clear();
        host.bodies.insert(
            (8000, "/v1/models".into()),
            r#"{"data":[{"id":"replacement/model","owned_by":"vllm"}]}"#.into(),
        );
        host.bodies.insert((8000, "/metrics".into()), VLLM.into());
        let rows = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 25_000,
                dt_secs: None,
                cfg: &cfg,
            },
            &[],
        );
        assert_eq!(rows[0].kind, "vllm");
        assert_eq!(rows[0].model.as_deref(), Some("replacement/model"));
        assert!(!collector.trtllm_ports.contains(&8000));
        assert!(
            host.calls
                .borrow()
                .iter()
                .any(|(port, path)| *port == 8000 && path == "/metrics")
        );
    }

    #[test]
    fn stale_trtllm_identity_discovers_comfyui_without_unsafe_metrics() {
        let mut host = Fake::default();
        let mut collector = EngineCollector::new();
        host.bodies.insert(
            (9000, "/v1/models".into()),
            r#"{"data":[{"id":"old/model","owned_by":"tensorrt_llm"}]}"#.into(),
        );
        host.bodies.insert(
            (9000, "/prometheus/metrics".into()),
            "trtllm_num_requests_running 2\n".into(),
        );
        let row = probe_port(&mut collector, &host, false).unwrap();
        collector.cached.insert(9000, row);
        host.bodies.clear();
        host.calls.borrow_mut().clear();
        host.bodies
            .insert((9000, "/system_stats".into()), r#"{"system":{}}"#.into());
        let row = probe_port(&mut collector, &host, false).unwrap();
        assert_eq!(row.kind, "comfyui");
        let calls = host.calls.borrow();
        assert!(calls.iter().any(|(_, path)| path == "/v1/models"));
        assert!(calls.iter().any(|(_, path)| path == "/prometheus/metrics"));
        assert!(
            !calls
                .iter()
                .any(|(_, path)| path == "/metrics" || path == "/v1/metrics")
        );
    }

    #[test]
    fn disabled_metrics_keep_kind_model_and_enablement_reason() {
        for (kind, reason) in [
            ("llamacpp", "start with --metrics"),
            ("sglang", "start with --enable-metrics"),
        ] {
            let mut host = Fake::default();
            host.bodies.insert(
                (9000, "/v1/models".into()),
                format!(r#"{{"data":[{{"id":"served/model","owned_by":"{kind}"}}]}}"#),
            );
            let row = probe_port(&mut EngineCollector::new(), &host, false).unwrap();
            assert_eq!(row.kind, kind);
            assert_eq!(row.model.as_deref(), Some("served/model"));
            assert_eq!(row.running, Val::na(reason));
            assert_eq!(row.waiting, Val::na(reason));
            assert_eq!(row.kv_cache_pct, Val::na(reason));
            assert_eq!(row.prompt_tokens_per_s, Val::na(reason));
            assert_eq!(row.gen_tokens_per_s, Val::na(reason));
        }
    }

    #[test]
    fn lmstudio_lists_loaded_instances_and_legacy_loaded_models_only() {
        for (path, body, expected) in [
            (
                "/api/v1/models",
                r#"{"models":[{"loaded_instances":[{"id":"first"},{"id":"second\nmodel"}]},{"loaded_instances":[]}]}"#,
                Some("first, second?model"),
            ),
            (
                "/api/v1/models",
                r#"{"models":[{"loaded_instances":[]}]}"#,
                None,
            ),
            (
                "/api/v0/models",
                r#"{"data":[{"id":"unloaded","state":"not-loaded"},{"id":"loaded","state":"loaded"}]}"#,
                Some("loaded"),
            ),
            (
                "/api/v1/models",
                r#"{"models":[{"loaded_instances":[{"id":"/models/first.gguf"},{"id":"Qwen/Qwen3-0.6B"}]}]}"#,
                Some("first, Qwen/Qwen3-0.6B"),
            ),
            (
                "/api/v0/models",
                r#"{"data":[{"id":"./legacy.GGUF","state":"loaded"}]}"#,
                Some("legacy"),
            ),
        ] {
            let mut host = Fake::default();
            host.bodies.insert((9000, path.into()), body.into());
            let row = probe_port(&mut EngineCollector::new(), &host, false).unwrap();
            assert_eq!(row.kind, "lmstudio");
            assert_eq!(row.model.as_deref(), expected);
            assert_eq!(row.running, Val::na("not supported"));
            assert_eq!(row.gen_tokens_per_s, Val::na("not supported"));
            if path == "/api/v1/models" {
                assert!(
                    !host
                        .calls
                        .borrow()
                        .iter()
                        .any(|(_, path)| path == "/api/v0/models")
                );
            }
        }
        let mut host = Fake::default();
        host.bodies.insert(
            (9000, "/v1/models".into()),
            r#"{"data":[{"id":"not-lmstudio","owned_by":"organization_owner"}]}"#.into(),
        );
        assert!(probe_port(&mut EngineCollector::new(), &host, false).is_none());
    }

    #[test]
    fn lmstudio_legacy_fallback_accepts_unrecognized_v1_body_and_non_http_error() {
        for unrelated_body in [true, false] {
            let mut host = Fake::default();
            if unrelated_body {
                host.bodies.insert(
                    (9000, "/api/v1/models".into()),
                    r#"{"models":[{"id":"unrelated"}]}"#.into(),
                );
            } else {
                host.errors
                    .insert((9000, "/api/v1/models".into()), io::ErrorKind::Other);
            }
            host.bodies.insert(
                (9000, "/api/v0/models".into()),
                r#"{"data":[{"id":"idle","state":"not-loaded"},{"id":"legacy-loaded","state":"loaded"}]}"#.into(),
            );
            let row = probe_port(&mut EngineCollector::new(), &host, false).unwrap();
            assert_eq!(row.kind, "lmstudio");
            assert_eq!(row.model.as_deref(), Some("legacy-loaded"));
        }
    }

    #[test]
    fn nim_metrics_endpoint_accepts_native_and_backend_names() {
        for text in [
            "num_requests_running 3\nnum_requests_waiting 2\ngpu_cache_usage_perc 0.25\nprompt_tokens_total 10\ngeneration_tokens_total 20\n",
            "vllm:num_requests_running 3\nvllm:num_requests_waiting 2\nvllm:kv_cache_usage_perc 0.25\nvllm:prompt_tokens_total 10\nvllm:generation_tokens_total 20\n",
        ] {
            let mut host = Fake::default();
            host.bodies
                .insert((9000, "/v1/metrics".into()), text.into());
            let mut collector = EngineCollector::new();
            let row = probe_port(&mut collector, &host, false).unwrap();
            assert_eq!(row.kind, "nim");
            assert_eq!(row.running, Val::Ok(3));
            assert_eq!(row.waiting, Val::Ok(2));
            assert_eq!(row.kv_cache_pct, Val::Ok(25.0));
            assert_eq!(row.prompt_tokens_per_s, Val::na("warming up"));
            assert_eq!(row.gen_tokens_per_s, Val::na("warming up"));
            collector.cached.insert(9000, row);
            host.calls.borrow_mut().clear();
            assert_eq!(
                probe_port(&mut collector, &host, false).unwrap().kind,
                "nim"
            );
            assert_eq!(
                &*host.calls.borrow(),
                &[(9000, "/v1/metrics".into()), (9000, "/v1/models".into())]
            );
        }
    }

    #[test]
    fn additional_prometheus_kinds_and_derived_kv() {
        for (kind, text, running, kv) in [
            (
                "dynamo",
                "dynamo_frontend_active_requests 4\ndynamo_frontend_inflight_requests 9\ndynamo_frontend_queued_requests 2\ndynamo_frontend_input_tokens_total 10\ndynamo_frontend_output_tokens_total 20\nvllm:num_requests_running 99\n",
                Val::Ok(4),
                Val::na("not supported"),
            ),
            (
                "mistralrs",
                "mistralrs_sequences_running 4\nmistralrs_sequences_waiting 2\nmistralrs_kv_cache_blocks_used{device=\"0\"} 2\nmistralrs_kv_cache_blocks_used{device=\"1\"} 4\nmistralrs_kv_cache_blocks_total{device=\"0\"} 4\nmistralrs_kv_cache_blocks_total{device=\"1\"} 8\nmistralrs_prefill_tokens_processed_total 10\nmistralrs_decode_tokens_processed_total 20\n",
                Val::Ok(4),
                Val::Ok(50.0),
            ),
            (
                "lemonade",
                "lemonade_prompt_tokens_total 10\nlemonade_output_tokens_total 20\n",
                Val::na("not supported"),
                Val::na("not supported"),
            ),
        ] {
            let mut host = Fake::default();
            host.bodies.insert((9000, "/metrics".into()), text.into());
            host.bodies.insert(
                (9000, "/v1/models".into()),
                r#"{"data":[{"id":"served/model"}]}"#.into(),
            );
            let mut collector = EngineCollector::new();
            let row = probe_port(&mut collector, &host, false).unwrap();
            assert_eq!(row.kind, kind);
            assert_eq!(row.model.as_deref(), Some("served/model"));
            assert_eq!(row.running, running);
            assert_eq!(row.kv_cache_pct, kv);
            assert_eq!(row.prompt_tokens_per_s, Val::na("warming up"));
            assert_eq!(row.gen_tokens_per_s, Val::na("warming up"));
            let second = collector.prometheus_engine(
                kind,
                9000,
                &text
                    .replace("total 20", "total 30")
                    .replace("total 10", "total 15"),
                2000,
            );
            assert_eq!(second.prompt_tokens_per_s, Val::Ok(5.0));
            assert_eq!(second.gen_tokens_per_s, Val::Ok(10.0));
        }
        let row = EngineCollector::new().prometheus_engine(
            "mistralrs",
            9000,
            "mistralrs_kv_cache_blocks_used 2\nmistralrs_kv_cache_blocks_total 0\n",
            0,
        );
        assert_eq!(row.kv_cache_pct, Val::na("not supported"));
        for (text, expected) in [
            (
                "# HELP dynamo_frontend_active_requests not a sample\nunrelated{model_name=\"vllm:fake\"} 1\n",
                None,
            ),
            (
                "vllm:num_requests_running 1\nllamacpp:requests_processing 2\nsglang:num_running_reqs 3\n",
                Some("sglang"),
            ),
            (
                "mistralrs_sequences_running 1\nlemonade_prompt_tokens_total 2\n",
                Some("lemonade"),
            ),
            (
                "vllm:num_requests_running 1\ntrtllm_num_requests_running 2\n",
                Some("trtllm"),
            ),
        ] {
            assert_eq!(metric_kind(&parse_metrics(text)), expected);
        }
    }

    #[test]
    fn label_less_prometheus_models_refresh_and_keep_previous_on_failure() {
        for (kind, metrics) in [
            ("mistralrs", "mistralrs_sequences_running 1\n"),
            ("dynamo", "dynamo_frontend_active_requests 1\n"),
            ("lemonade", "lemonade_prompt_tokens_total 1\n"),
        ] {
            let mut host = Fake::default();
            host.bodies
                .insert((8000, "/metrics".into()), metrics.into());
            let mut collector = EngineCollector::new();
            let cfg = Config::default();
            for (tick, model) in [
                "first-model",
                "second-model",
                "second-model",
                "second-model",
            ]
            .into_iter()
            .enumerate()
            {
                host.bodies.insert(
                    (8000, "/v1/models".into()),
                    format!(r#"{{"data":[{{"id":"{model}"}}]}}"#),
                );
                if tick >= 2 {
                    host.errors.insert(
                        (8000, "/v1/models".into()),
                        if tick == 2 {
                            io::ErrorKind::TimedOut
                        } else {
                            io::ErrorKind::Other
                        },
                    );
                }
                let rows = collector.sample(
                    &host,
                    &Ctx {
                        now_unix_ms: tick as u64 * 5000,
                        dt_secs: None,
                        cfg: &cfg,
                    },
                    &[],
                );
                assert_eq!(rows[0].kind, kind);
                assert_eq!(rows[0].model.as_deref(), Some(model));
                assert!(!collector.backoff.contains_key(&8000));
                assert_eq!(
                    host.calls
                        .borrow()
                        .iter()
                        .filter(|(port, path)| *port == 8000 && path == "/v1/models")
                        .count(),
                    tick + 1
                );
            }
        }
    }

    #[test]
    fn generic_openai_requires_gpu_socket_owner_not_merely_configured_port() {
        let cfg = Config {
            engine_ports: vec![9000],
            ..Config::default()
        };
        let mut host = Fake::default();
        host.bodies.insert(
            (9000, "/v1/models".into()),
            r#"{"data":[{"id":"served\nmodel","owned_by":"unknown"}]}"#.into(),
        );
        let ctx = Ctx {
            now_unix_ms: 0,
            dt_secs: None,
            cfg: &cfg,
        };
        assert!(EngineCollector::new().sample(&host, &ctx, &[]).is_empty());
        host.links
            .insert("/proc/42/fd/7".into(), "socket:[555]".into());
        host.files.insert(
            "/proc/net/tcp".into(),
            "0: 0100007F:2328 00000000:0000 0A 0:0 00:0 0 1000 0 555".into(),
        );
        let rows = EngineCollector::new().sample(&host, &ctx, &[process(42, Some(100), None)]);
        assert_eq!(rows[0].kind, "openai");
        assert_eq!(rows[0].model.as_deref(), Some("served?model"));
        assert_eq!(rows[0].pid, Some(42));
        assert_eq!(rows[0].running, Val::na("not supported"));
    }

    #[test]
    fn refused_model_listing_uses_label_and_known_kind_avoids_relisting() {
        for response in [None, Some(r#"{"data":[{"id":"served/model"}]}"#)] {
            let mut host = Fake::default();
            host.bodies.insert(
                (9000, "/metrics".into()),
                VLLM.replace("example-model", "/models/label-model"),
            );
            if let Some(response) = response {
                host.bodies
                    .insert((9000, "/v1/models".into()), response.into());
            } else {
                host.errors
                    .insert((9000, "/v1/models".into()), io::ErrorKind::PermissionDenied);
            }
            let mut collector = EngineCollector::new();
            let row = probe_port(&mut collector, &host, false).unwrap();
            let expected = if response.is_some() {
                "served/model"
            } else {
                "label-model"
            };
            assert_eq!(row.model.as_deref(), Some(expected));
            collector.cached.insert(9000, row);
            host.calls.borrow_mut().clear();
            let row = probe_port(&mut collector, &host, false).unwrap();
            assert_eq!(row.model.as_deref(), Some(expected));
            assert_eq!(&*host.calls.borrow(), &[(9000, "/metrics".into())]);
        }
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
            [
                "/v1/models",
                "/v1/metrics",
                "/metrics",
                "/api/v1/models",
                "/api/v0/models",
                "/api/ps"
            ]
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
                    ip: Ipv4Addr::LOCALHOST.into(),
                    gpu_owned: false,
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
                name: Some("example-container".into()),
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
        assert_eq!(engines[0].container.as_deref(), Some("example-container"));

        procs[2].container.as_mut().unwrap().name = None;
        let engines = EngineCollector::new().sample(&host, &ctx, &procs);
        assert_eq!(engines[0].container.as_deref(), Some("abcdef123456"));

        let engines = EngineCollector::new().sample(&host, &ctx, &procs[1..2]);
        assert_eq!(engines[0].pid, None);
        assert_eq!(engines[0].container, None);
    }

    #[test]
    fn native_ollama_does_not_borrow_another_ports_owner_or_container() {
        let cfg = Config::default();
        for docker in [false, true] {
            let mut host = Fake::default();
            let native = "0: 0A0200C0:2CAA 00000000:0000 0A 0:0 00:0 0 1000 0 555";
            let published = "1: 0A0200C0:4802 00000000:0000 0A 0:0 00:0 0 1000 0 556";
            host.files
                .insert("/proc/net/tcp".into(), format!("{native}\n{published}"));
            let mut gpu = process(42, Some(100), docker.then_some("abcdef123456"));
            gpu.engine = Some("ollama".into());
            if docker {
                gpu.container.as_mut().unwrap().name = Some("container-ollama".into());
                host.docker = Some(
                    r#"[{"Id":"abcdef1234567890","Ports":[{"Type":"tcp","IP":"192.0.2.10","PublicPort":18434}]}]"#.into(),
                );
            } else {
                host.links
                    .insert("/proc/42/fd/7".into(), "socket:[556]".into());
                host.files.insert(
                    "/proc/net/tcp".into(),
                    format!("{native}\n1: 0100007F:4802 00000000:0000 0A 0:0 00:0 0 1000 0 556"),
                );
            }
            let mut api = process(43, None, Some("abcdef1234567890"));
            api.engine = Some("ollama".into());
            for port in [11434, 18434] {
                host.bodies
                    .insert((port, "/api/ps".into()), r#"{"models":[]}"#.into());
            }
            let mut collector = EngineCollector::new();
            let procs = if docker {
                vec![gpu, api.clone()]
            } else {
                vec![gpu]
            };
            let rows = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 0,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &procs,
            );
            let native_row = rows.iter().find(|row| row.port == 11434).unwrap();
            assert_eq!(native_row.pid, None);
            assert_eq!(native_row.container, None);
            let container_row = rows.iter().find(|row| row.port == 18434).unwrap();
            assert_eq!(container_row.pid, Some(42));
            assert_eq!(
                container_row.container.as_deref(),
                docker.then_some("container-ollama")
            );
            if docker {
                // Only sticky attribution remains after the specific listener disappears.
                host.files.insert("/proc/net/tcp".into(), native.into());
                let rows = collector.sample(
                    &host,
                    &Ctx {
                        now_unix_ms: 5000,
                        dt_secs: None,
                        cfg: &cfg,
                    },
                    &[api],
                );
                let native_row = rows.iter().find(|row| row.port == 11434).unwrap();
                assert_eq!(native_row.pid, None);
                assert_eq!(native_row.container, None);
            }
        }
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

    /// python front end (pid 41) listens on 192.0.2.10:18000; its child 42 owns the GPU.
    fn native_front_end(owned_by: &str, parent_session: u32) -> (Fake, [Process; 2]) {
        let mut host = Fake::default();
        host.files.insert(
            "/proc/41/stat".into(),
            format!("41 (python) S 7 41 {parent_session} 0 -1"),
        );
        host.files
            .insert("/proc/42/stat".into(), "42 (basalt) S 41 42 41 0 -1".into());
        host.links
            .insert("/proc/41/fd/3".into(), "socket:[555]".into());
        host.files.insert(
            "/proc/net/tcp".into(),
            "0: 0A0200C0:4650 00000000:0000 0A 0:0 00:0 0 1000 0 555".into(),
        );
        host.bodies.insert(
            (18000, "/v1/models".into()),
            format!(r#"{{"data":[{{"id":"example-model","owned_by":"{owned_by}"}}]}}"#),
        );
        (
            host,
            [process(41, None, None), process(42, Some(100), None)],
        )
    }

    fn basalt_status(active: u32, queued: u32, prompt: u64, written: u64) -> String {
        format!(
            r#"{{"live":{{"queued":{queued},"slots":{{"active":{active},"total":2}}}},"totals":{{"prompt":{prompt},"written":{written}}}}}"#
        )
    }

    #[test]
    fn basalt_front_end_owns_its_gpu_child_on_a_specific_ip() {
        let cfg = Config::default();
        let (mut host, procs) = native_front_end("basalt", 41);
        host.bodies
            .insert((18000, "/metrics".into()), basalt_status(1, 2, 1000, 100));
        let mut collector = EngineCollector::new();
        let mut sample = |host: &Fake, now| {
            collector.sample(
                host,
                &Ctx {
                    now_unix_ms: now,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &procs,
            )
        };
        let first = sample(&host, 0);
        assert_eq!(first.len(), 1);
        let row = &first[0];
        assert_eq!(
            (row.kind.as_str(), row.port, row.model.as_deref(), row.pid),
            ("basalt", 18000, Some("example-model"), Some(42))
        );
        assert_eq!(
            (row.running.clone(), row.waiting.clone()),
            (Val::Ok(1), Val::Ok(2))
        );
        assert_eq!(row.kv_cache_pct, Val::na("not supported"));
        assert_eq!(row.gen_tokens_per_s, Val::na("warming up"));
        host.bodies
            .insert((18000, "/metrics".into()), basalt_status(0, 0, 3000, 600));
        let second = sample(&host, 5000);
        assert_eq!(second[0].prompt_tokens_per_s, Val::Ok(400.0));
        assert_eq!(second[0].gen_tokens_per_s, Val::Ok(100.0));
        let specific: IpAddr = "192.0.2.10".parse().unwrap();
        let addrs = host.addrs.borrow();
        assert!(addrs.contains(&(specific, 18000)));
        assert!(
            addrs
                .iter()
                .filter(|(_, port)| *port == 18000)
                .all(|(ip, _)| *ip == specific)
        );
    }

    #[test]
    fn native_front_end_shows_as_generic_openai_only_in_its_childs_session() {
        let cfg = Config::default();
        for (parent_session, expected) in [(41, Some("openai")), (7, None)] {
            let (host, procs) = native_front_end("example-org", parent_session);
            let rows = EngineCollector::new().sample(
                &host,
                &Ctx {
                    now_unix_ms: 0,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &procs,
            );
            assert_eq!(rows.first().map(|row| row.kind.as_str()), expected);
            if expected.is_none() {
                assert!(host.calls.borrow().iter().all(|(port, _)| *port != 18000));
            }
        }
    }

    #[test]
    fn basalt_row_follows_the_metrics_model_and_counter_epoch() {
        let cfg = Config::default();
        let mut host = Fake::default();
        host.bodies.insert(
            (8000, "/v1/models".into()),
            r#"{"data":[{"id":"model-a","owned_by":"basalt","status":{"value":"unloaded"}},{"id":"model-b","owned_by":"basalt","status":{"value":"loaded"}}]}"#.into(),
        );
        let mut collector = EngineCollector::new();
        let mut step = |engine: &str, since: u64, prompt: u64, written: u64, now: u64| {
            host.bodies.insert(
                (8000, "/metrics".into()),
                format!(
                    r#"{{{engine}"live":{{"queued":0,"slots":{{"active":0}}}},"totals":{{"since":{since},"prompt":{prompt},"written":{written}}}}}"#
                ),
            );
            let rows = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: now,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[],
            );
            (rows[0].model.clone(), rows[0].gen_tokens_per_s.clone())
        };
        let current = r#""engine":{"model":"model-c"},"#;
        assert_eq!(step(current, 1, 100, 100, 0).0.as_deref(), Some("model-c"));
        // Counters restarted under a new epoch and already passed the old values.
        assert_eq!(step(current, 2, 200, 200, 5000).1, Val::na("warming up"));
        assert_eq!(step(current, 2, 300, 250, 10_000).1, Val::Ok(10.0));
        // Without a metrics model, the API's loaded card wins over the first card.
        assert_eq!(step("", 2, 300, 250, 15_000).0.as_deref(), Some("model-b"));
    }

    #[test]
    fn cached_basalt_timeout_never_reads_metrics_on_a_trtllm_port() {
        let cfg = Config::default();
        for trtllm in [false, true] {
            let mut host = Fake::default();
            host.errors
                .insert((8000, "/v1/models".into()), io::ErrorKind::TimedOut);
            host.bodies
                .insert((8000, "/metrics".into()), basalt_status(1, 0, 10, 10));
            let mut collector = EngineCollector::new();
            let mut cached = empty_engine("basalt", 8000);
            cached.model = Some("example-model".into());
            collector.cached.insert(8000, cached);
            if trtllm {
                collector.trtllm_ports.insert(8000);
            }
            let rows = collector.sample(
                &host,
                &Ctx {
                    now_unix_ms: 0,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &[],
            );
            let metrics_read = host.calls.borrow().contains(&(8000, "/metrics".to_owned()));
            assert_eq!(metrics_read, !trtllm);
            if !trtllm {
                assert_eq!(
                    (rows[0].kind.as_str(), rows[0].model.as_deref()),
                    ("basalt", Some("example-model"))
                );
                assert_eq!(rows[0].running, Val::Ok(1));
            }
        }
    }

    #[test]
    fn larger_specific_ip_owner_keeps_its_own_address() {
        let cfg = Config::default();
        let mut host = Fake::default();
        for (pid, inode) in [(42, 555), (43, 666)] {
            host.links
                .insert(format!("/proc/{pid}/fd/7"), format!("socket:[{inode}]"));
        }
        host.files.insert(
            "/proc/net/tcp".into(),
            "0: 0A0200C0:4650 00000000:0000 0A 0:0 00:0 0 1000 0 555\n1: 140200C0:4650 00000000:0000 0A 0:0 00:0 0 1000 0 666".into(),
        );
        host.bodies.insert(
            (18000, "/v1/models".into()),
            r#"{"data":[{"id":"example-model","owned_by":"basalt"}]}"#.into(),
        );
        let rows = EngineCollector::new().sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &[process(42, Some(100), None), process(43, Some(200), None)],
        );
        assert_eq!((rows[0].port, rows[0].pid), (18000, Some(43)));
        let larger: IpAddr = "192.0.2.20".parse().unwrap();
        assert!(
            host.addrs
                .borrow()
                .iter()
                .filter(|(_, port)| *port == 18000)
                .all(|(ip, _)| *ip == larger)
        );
    }

    #[test]
    fn loopback_docker_mapping_overrides_native_specific_ip_owner() {
        let cfg = Config::default();
        let mut host = Fake::default();
        host.links
            .insert("/proc/42/fd/7".into(), "socket:[555]".into());
        host.files.insert(
            "/proc/net/tcp".into(),
            "0: 0A0200C0:2328 00000000:0000 0A 0:0 00:0 0 1000 0 555\n1: 0100007F:2328 00000000:0000 0A 0:0 00:0 0 1000 0 777".into(),
        );
        host.docker = Some(
            r#"[{"Id":"abcdef123456","Ports":[{"Type":"tcp","IP":"127.0.0.1","PublicPort":9000}]}]"#
                .into(),
        );
        host.bodies.insert((9000, "/metrics".into()), VLLM.into());
        let rows = EngineCollector::new().sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &[
                process(42, Some(1000), None),
                process(43, Some(100), Some("abcdef123456")),
            ],
        );
        assert_eq!((rows[0].port, rows[0].pid), (9000, Some(43)));
        assert!(
            host.addrs
                .borrow()
                .iter()
                .filter(|(_, port)| *port == 9000)
                .all(|(ip, _)| *ip == IpAddr::V4(Ipv4Addr::LOCALHOST))
        );
    }

    #[test]
    fn loopback_socket_owner_overrides_docker_specific_ip_binding() {
        let mut host = Fake::default();
        host.links
            .insert("/proc/42/fd/7".into(), "socket:[555]".into());
        host.files.insert(
            "/proc/net/tcp".into(),
            "0: 0100007F:2328 00000000:0000 0A 0:0 00:0 0 1000 0 555\n1: 020200C0:2328 00000000:0000 0A 0:0 00:0 0 1000 0 556".into(),
        );
        host.docker = Some(
            r#"[{"Id":"abcdef123456","Ports":[{"Type":"tcp","IP":"192.0.2.2","PublicPort":9000}]}]"#.into(),
        );
        host.bodies.insert((9000, "/metrics".into()), VLLM.into());
        let cfg = Config::default();
        let rows = EngineCollector::new().sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &[
                process(42, Some(100), None),
                process(43, Some(200), Some("abcdef123456")),
            ],
        );
        assert_eq!(rows[0].pid, Some(42));
        assert_eq!(rows[0].container, None);
        let addrs = host.addrs.borrow();
        assert!(addrs.contains(&(Ipv4Addr::LOCALHOST.into(), 9000)));
        assert!(
            addrs
                .iter()
                .filter(|(_, port)| *port == 9000)
                .all(|(ip, _)| *ip == IpAddr::V4(Ipv4Addr::LOCALHOST))
        );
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
            "0: 0100007F:2328 00000000:0000 0A 0:0 00:0 0 1000 0 555\n1: 020200C0:2328 00000000:0000 0A 0:0 00:0 0 1000 0 666".into());
        host.docker = Some(r#"[{"Id":"abcdef123456","Ports":[{"Type":"tcp","IP":"192.0.2.2","PublicPort":9001}]}]"#.into());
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
