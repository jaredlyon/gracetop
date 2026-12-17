use std::collections::{BTreeMap, BTreeSet};

use crate::collect::{Ctx, GpuAlloc, parse_kv_numbers, rate};
use crate::model::{Alert, Container, Level, Process, Val};
use crate::source::Host;
use crate::ui::format::bytes;

#[derive(Default)]
pub struct ProcCollector {
    previous: BTreeMap<(u32, u64), ProcState>,
    users: BTreeMap<u64, String>,
    users_at: Option<u64>,
    docker_names: BTreeMap<String, String>,
    docker_after: u64,
    /// Sum of tick intervals; unlike `now_unix_ms` it never jumps with the wall clock.
    elapsed_ms: u64,
}

/// Host anon memory must rise this much above its last mark to count as growing...
const ANON_GROWTH_BYTES: u64 = 64 << 20;
/// ...and the "loading copy?" hint lasts this long after the last growth.
const ANON_GROWTH_WINDOW_MS: u64 = 60_000;

struct ProcState {
    ticks: Option<u64>,
    rss: u64,
    gpu: Option<u64>,
    /// Anon bytes at the last growth mark (lowered when anon shrinks).
    anon_mark: u64,
    anon_grew_ms: Option<u64>,
}

struct Stat {
    name: String,
    ticks: u64,
    start: u64,
}

impl ProcCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sample(
        &mut self,
        host: &dyn Host,
        ctx: &Ctx,
        gpu: &GpuAlloc,
    ) -> (Vec<Process>, Vec<Alert>) {
        self.elapsed_ms = self
            .elapsed_ms
            .saturating_add(ctx.dt_secs.map_or(0, |dt| (dt * 1000.0).round() as u64));
        if self
            .users_at
            .is_none_or(|at| ctx.now_unix_ms.saturating_sub(at) >= 60_000)
        {
            if let Ok(text) = host.read("/etc/passwd") {
                self.users = text
                    .lines()
                    .filter_map(|line| {
                        let mut fields = line.split(':');
                        let name = fields.next()?;
                        fields.next()?;
                        Some((fields.next()?.parse().ok()?, sanitize(name)))
                    })
                    .collect();
            }
            self.users_at = Some(ctx.now_unix_ms);
        }
        let pids: BTreeSet<u32> = host
            .list("/proc")
            .unwrap_or_default()
            .iter()
            .filter_map(|name| name.parse().ok())
            .chain(gpu.per_pid.keys().copied())
            .collect();
        let mut rows = Vec::with_capacity(pids.len());
        let mut next = BTreeMap::new();
        let mut alerts = Vec::new();
        for pid in pids {
            let gpu_bytes = gpu.per_pid.get(&pid).map(|size| match size {
                Some(size) => Val::Ok(*size),
                None => Val::na("size unavailable"),
            });
            let stat = host
                .read(&format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|text| parse_stat(&text));
            let status = host.read(&format!("/proc/{pid}/status")).ok();
            if (stat.is_none() || status.is_none()) && gpu_bytes.is_none() {
                continue;
            }
            let visible = stat.is_some() && status.is_some();
            let numbers = status.as_deref().map(parse_kv_numbers).unwrap_or_default();
            let start_ticks = stat.as_ref().map_or(0, |s| s.start);
            let key = (pid, start_ticks);
            let prev = self.previous.get(&key);
            let ticks = stat.as_ref().map(|s| s.ticks);
            let cpu_pct = ticks
                .and_then(|ticks| rate(prev.and_then(|p| p.ticks), ticks, ctx.dt_secs))
                .filter(|_| host.clock_ticks() > 0)
                .map(|r| Val::Ok(r / host.clock_ticks() as f64 * 100.0))
                .unwrap_or_else(|| Val::na(if visible { "warming up" } else { "not visible" }));
            let rss_bytes = if visible {
                numbers
                    .get("VmRSS")
                    .copied()
                    .unwrap_or(0)
                    .saturating_mul(1024)
            } else {
                0
            };
            let anon_bytes = if visible {
                numbers
                    .get("RssAnon")
                    .copied()
                    .unwrap_or(0)
                    .saturating_mul(1024)
            } else {
                0
            };
            let user = if visible {
                numbers
                    .get("Uid")
                    .map(|uid| {
                        self.users
                            .get(uid)
                            .cloned()
                            .unwrap_or_else(|| uid.to_string())
                    })
                    .unwrap_or_else(|| "?".into())
            } else {
                "?".into()
            };
            let name = if visible {
                stat.as_ref().map(|s| s.name.clone()).unwrap_or_default()
            } else {
                "(not visible)".into()
            };
            let raw_cmd = host
                .read(&format!("/proc/{pid}/cmdline"))
                .unwrap_or_default();
            let cmd = sanitize(&raw_cmd.replace('\0', " ")).trim().to_owned();
            let container = host
                .read(&format!("/proc/{pid}/cgroup"))
                .ok()
                .and_then(|text| container_id(&text))
                .map(|id| Container {
                    id: id[..12].to_owned(),
                    name: None,
                });
            let known_gpu = gpu_bytes.as_ref().and_then(Val::get);
            let peak_rss_bytes = rss_bytes.max(prev.map_or(0, |p| p.rss));
            let peak_gpu_bytes = match (known_gpu, prev.and_then(|p| p.gpu)) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            // First sight has no history, so it never counts as growth.
            let (anon_mark, anon_grew_ms) = match prev {
                Some(p) if anon_bytes >= p.anon_mark.saturating_add(ANON_GROWTH_BYTES) => {
                    (anon_bytes, Some(self.elapsed_ms))
                }
                Some(p) => (p.anon_mark.min(anon_bytes), p.anon_grew_ms),
                None => (anon_bytes, None),
            };
            next.insert(
                key,
                ProcState {
                    ticks,
                    rss: peak_rss_bytes,
                    gpu: peak_gpu_bytes,
                    anon_mark,
                    anon_grew_ms,
                },
            );
            let growing = anon_grew_ms
                .is_some_and(|at| self.elapsed_ms.saturating_sub(at) < ANON_GROWTH_WINDOW_MS);
            let mut hints = Vec::new();
            if growing
                && known_gpu.is_some_and(|size| {
                    size > 0
                        && anon_bytes as f64 > ctx.cfg.double_copy_frac * size as f64
                        && anon_bytes > ctx.cfg.double_copy_min_bytes
                })
            {
                hints.push("loading copy?".into());
                alerts.push(Alert {
                    level: Level::Warn,
                    source: "process".into(),
                    message: format!(
                        "{name} (pid {pid}) holds {} host memory beside {} GPU — loading copy?",
                        bytes(anon_bytes),
                        bytes(known_gpu.unwrap_or(0))
                    ),
                });
            }
            let engine = if gpu_bytes.is_some() {
                engine_tag(&name)
                    .or_else(|| {
                        raw_cmd
                            .split('\0')
                            .take(3)
                            .find_map(|arg| arg.rsplit('/').next().and_then(engine_tag))
                    })
                    .map(str::to_owned)
            } else {
                None
            };
            rows.push(Process {
                pid,
                start_ticks,
                user,
                name,
                cmd,
                cpu_pct,
                rss_bytes,
                anon_bytes,
                footprint_bytes: rss_bytes.saturating_add(known_gpu.unwrap_or(0)),
                gpu_bytes,
                peak_rss_bytes,
                peak_gpu_bytes,
                container,
                engine,
                hints,
            });
        }
        self.previous = next;
        if rows.iter().any(|p| p.container.is_some()) && ctx.now_unix_ms >= self.docker_after {
            match host.docker_get("/containers/json").and_then(|text| {
                serde_json::from_str::<serde_json::Value>(&text).map_err(std::io::Error::other)
            }) {
                Ok(json) if json.is_array() => {
                    self.docker_names = json
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|item| {
                            Some((
                                item.get("Id")?.as_str()?.to_owned(),
                                sanitize(
                                    item.get("Names")?.get(0)?.as_str()?.trim_start_matches('/'),
                                ),
                            ))
                        })
                        .collect();
                    self.docker_after = ctx.now_unix_ms.saturating_add(5_000);
                }
                _ => {
                    self.docker_names.clear();
                    self.docker_after = ctx.now_unix_ms.saturating_add(60_000);
                }
            }
        }
        for row in &mut rows {
            if let Some(container) = &mut row.container {
                container.name = self
                    .docker_names
                    .iter()
                    .find(|(id, _)| id.starts_with(&container.id))
                    .map(|(_, name)| name.clone());
            }
            let container_name = row.container.as_ref().and_then(|c| c.name.as_deref());
            let container_tag = container_name.and_then(engine_tag);
            row.engine = row
                .engine
                .take()
                .or_else(|| container_tag.map(str::to_owned));
        }
        rows.sort_by(|a, b| {
            b.footprint_bytes
                .cmp(&a.footprint_bytes)
                .then(a.pid.cmp(&b.pid))
        });
        (rows, alerts)
    }
}

fn parse_stat(text: &str) -> Option<Stat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close <= open {
        return None;
    }
    let mut fields = text.get(close + 1..)?.split_whitespace();
    let user: u64 = fields.nth(11)?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    let start = fields.nth(6)?.parse().ok()?;
    Some(Stat {
        name: sanitize(text.get(open + 1..close)?),
        ticks: user.saturating_add(system),
        start,
    })
}

fn container_id(text: &str) -> Option<String> {
    for marker in ["docker-", "/docker/", "cri-containerd-", "/libpod-"] {
        for (at, _) in text.match_indices(marker) {
            let tail = &text[at + marker.len()..];
            let Some(id) = tail.get(..64) else {
                continue;
            };
            if id.bytes().all(|c| c.is_ascii_hexdigit())
                && tail
                    .as_bytes()
                    .get(64)
                    .is_none_or(|c| !c.is_ascii_hexdigit())
            {
                return Some(id.to_ascii_lowercase());
            }
        }
    }
    None
}

fn engine_tag(text: &str) -> Option<&'static str> {
    let text = text.to_ascii_lowercase();
    [
        (&["lmstudio", "llmster", "lm-studio"][..], "lmstudio"),
        (&["mistralrs", "mistral.rs"][..], "mistralrs"),
        (&["lemonade"][..], "lemonade"),
        (&["dynamo"][..], "dynamo"),
        (&["vllm"][..], "vllm"),
        (&["ollama"][..], "ollama"),
        (&["llama-server", "llama.cpp", "llama_cpp"][..], "llamacpp"),
        (&["sglang"][..], "sglang"),
        (&["trtllm", "tensorrt_llm", "tensorrt-llm"][..], "trtllm"),
        (&["comfyui"][..], "comfyui"),
        (&["basalt"][..], "basalt"),
    ]
    .into_iter()
    .find_map(|(names, kind)| names.iter().any(|name| text.contains(name)).then_some(kind))
}

pub(super) fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::model::Smart;
    use crate::source::FsStat;
    use std::{cell::Cell, io, time::Duration};

    #[derive(Default)]
    struct Fake {
        files: BTreeMap<String, String>,
        docker: Option<String>,
        docker_calls: Cell<u32>,
    }
    impl Host for Fake {
        fn read(&self, p: &str) -> io::Result<String> {
            self.files
                .get(p)
                .cloned()
                .ok_or(io::ErrorKind::NotFound.into())
        }
        fn list(&self, _: &str) -> io::Result<Vec<String>> {
            Ok(vec!["42".into()])
        }
        fn read_link(&self, _: &str) -> io::Result<String> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn statvfs(&self, _: &str) -> io::Result<FsStat> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn http_get(
            &self,
            _: std::net::IpAddr,
            _: u16,
            _: &str,
            _: Duration,
        ) -> io::Result<String> {
            Err(io::ErrorKind::NotFound.into())
        }
        fn docker_get(&self, _: &str) -> io::Result<String> {
            self.docker_calls.set(self.docker_calls.get() + 1);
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

    fn stat(start: u64, ticks: u64) -> String {
        format!("42 (a (nested) name)) S 1 2 3 4 5 6 7 8 9 10 {ticks} 5 0 0 0 0 0 0 {start}")
    }

    #[test]
    fn stat_and_container_formats() {
        let s = parse_stat(&stat(777, 50)).expect("valid stat");
        assert_eq!(
            (s.name.as_str(), s.ticks, s.start),
            ("a (nested) name)", 55, 777)
        );
        let id = "ab".repeat(32);
        for path in [
            format!("0::/system.slice/docker-{id}.scope"),
            format!("0::/docker/{id}"),
            format!("0::/kubepods/cri-containerd-{id}.scope"),
            format!("0::/libpod-{id}"),
        ] {
            assert_eq!(container_id(&path), Some(id.clone()));
        }
        assert_eq!(container_id("0::/docker/not-an-id"), None);
        assert!(parse_stat("bad stat").is_none());
    }

    #[test]
    fn wrapper_engine_tags_take_precedence_over_backends() {
        for (command, kind) in [
            ("LMStudio llama-server", "lmstudio"),
            ("llmster llama.cpp", "lmstudio"),
            ("lm-studio llama_cpp", "lmstudio"),
            ("mistralrs", "mistralrs"),
            ("mistral.rs", "mistralrs"),
            ("lemonade llama-server", "lemonade"),
            ("dynamo vllm", "dynamo"),
        ] {
            assert_eq!(engine_tag(command), Some(kind), "{command}");
        }
    }

    #[test]
    fn process_engine_tags_ignore_argv_parent_directories() {
        let cfg = Config::default();
        let mut host = Fake::default();
        host.files.insert(
            "/proc/42/stat".into(),
            stat(777, 50).replace("a (nested) name)", "python"),
        );
        host.files
            .insert("/proc/42/status".into(), "Uid: 1000\n".into());
        let mut gpu = GpuAlloc::default();
        gpu.per_pid.insert(42, Some(8192));
        for (argv, kind) in [
            (
                "/opt/dynamo/venv/bin/python\0-m\0vllm.entrypoints.openai.api_server\0",
                "vllm",
            ),
            ("/srv/lemonade/llama-server\0--port=8080\0", "llamacpp"),
            ("lemonade-server\0--port=13305\0", "lemonade"),
            ("/usr/bin/dynamo-run\0--port=8000\0", "dynamo"),
        ] {
            host.files.insert("/proc/42/cmdline".into(), argv.into());
            let (rows, _) = ProcCollector::new().sample(
                &host,
                &Ctx {
                    now_unix_ms: 0,
                    dt_secs: None,
                    cfg: &cfg,
                },
                &gpu,
            );
            assert_eq!(rows[0].engine.as_deref(), Some(kind), "{argv:?}");
        }
    }

    #[test]
    fn double_copy_identity_peaks_and_hidden_gpu() {
        let cfg = Config {
            double_copy_frac: 0.25,
            double_copy_min_bytes: 1024,
            ..Config::default()
        };
        let mut host = Fake::default();
        host.files.insert("/proc/42/stat".into(), stat(777, 50));
        host.files.insert(
            "/proc/42/status".into(),
            "Uid: 1000 1000\nVmRSS: 196608 kB\nRssAnon: 153600 kB\n".into(),
        );
        host.files.insert(
            "/etc/passwd".into(),
            "tester:x:1000:1000::/:/bin/sh\n".into(),
        );
        let mut gpu = GpuAlloc::default();
        gpu.per_pid.insert(42, Some(512 << 20));
        gpu.per_pid.insert(99, None);
        let mut collector = ProcCollector::new();
        let (first, alerts) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &gpu,
        );
        // 150 MiB is over 25% of 512 MiB, but a first sighting is not growth.
        assert!(alerts.is_empty());
        assert!(first[0].hints.is_empty());
        assert_eq!(first[0].footprint_bytes, 704 << 20);
        assert_eq!(first[0].user, "tester");
        assert_eq!(first[1].name, "(not visible)");
        host.files.insert(
            "/proc/42/status".into(),
            "Uid: 1000\nVmRSS: 262144 kB\nRssAnon: 219136 kB\n".into(),
        );
        host.files.insert("/proc/42/stat".into(), stat(777, 150));
        let (second, alerts) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 1000,
                dt_secs: Some(1.0),
                cfg: &cfg,
            },
            &gpu,
        );
        assert_eq!(second[0].cpu_pct, Val::Ok(100.0));
        assert_eq!(second[0].hints, ["loading copy?"]); // Grew 64 MiB: 150 → 214 MiB.
        assert_eq!(alerts.len(), 1);
        assert_eq!(second[0].peak_rss_bytes, 256 << 20);
        // The window follows tick intervals, not wall-clock steps (here the wall clock goes back).
        let (steady, alerts) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: Some(59.999),
                cfg: &cfg,
            },
            &gpu,
        );
        assert_eq!(steady[0].hints, ["loading copy?"]);
        assert_eq!(alerts.len(), 1);
        let (steady, alerts) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: Some(0.001),
                cfg: &cfg,
            },
            &gpu,
        );
        assert!(steady[0].hints.is_empty()); // 60 s without growth.
        assert!(alerts.is_empty());
        host.files.insert("/proc/42/stat".into(), stat(888, 1));
        host.files.insert(
            "/proc/42/status".into(),
            "Uid: 1000\nVmRSS: 1 kB\nRssAnon: 1 kB\n".into(),
        );
        let (third, _) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 62_000,
                dt_secs: Some(1.0),
                cfg: &cfg,
            },
            &gpu,
        );
        assert_eq!(third[0].cpu_pct, Val::na("warming up"));
        assert_eq!(third[0].peak_rss_bytes, 1024);
    }

    #[test]
    fn docker_names_engine_tags_and_failure_backoff() {
        let cfg = Config::default();
        let id = "ab".repeat(32);
        let mut host = Fake::default();
        host.files.insert("/proc/42/stat".into(), stat(777, 50));
        host.files.insert(
            "/proc/42/status".into(),
            "Uid: 1000\nVmRSS: 1 kB\nRssAnon: 1 kB\n".into(),
        );
        host.files
            .insert("/proc/42/cgroup".into(), format!("0::/docker/{id}"));
        host.files.insert(
            "/proc/42/cmdline".into(),
            "python\0-m\0vllm.entrypoints.openai.api_server\0".into(),
        );
        let mut collector = ProcCollector::new();
        let (first, _) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &GpuAlloc::default(),
        );
        assert!(first[0].engine.is_none()); // No GPU and no matching container name.
        host.docker = Some(format!(r#"[{{"Id":"{id}","Names":["/vllm-server"]}}]"#));
        let (second, _) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 5000,
                dt_secs: Some(5.0),
                cfg: &cfg,
            },
            &GpuAlloc::default(),
        );
        assert!(
            second[0]
                .container
                .as_ref()
                .expect("container")
                .name
                .is_none()
        );
        assert_eq!(host.docker_calls.get(), 1);
        let (third, _) = collector.sample(
            &host,
            &Ctx {
                now_unix_ms: 60000,
                dt_secs: Some(55.0),
                cfg: &cfg,
            },
            &GpuAlloc::default(),
        );
        assert_eq!(
            third[0]
                .container
                .as_ref()
                .expect("container")
                .name
                .as_deref(),
            Some("vllm-server")
        );
        assert_eq!(third[0].engine.as_deref(), Some("vllm"));
        assert_eq!(host.docker_calls.get(), 2);
    }

    #[test]
    fn process_display_strings_replace_control_characters() {
        let cfg = Config::default();
        let id = "ab".repeat(32);
        let mut host = Fake::default();
        host.files.insert(
            "/proc/42/stat".into(),
            stat(777, 50).replace("a (nested) name)", "a\t\n\u{1b}"),
        );
        host.files
            .insert("/proc/42/status".into(), "Uid: 1000\nVmRSS: 1 kB\n".into());
        host.files
            .insert("/proc/42/cmdline".into(), "python\0a\t\n\u{1b}\0".into());
        host.files
            .insert("/proc/42/cgroup".into(), format!("0::/docker/{id}"));
        host.docker = Some(format!(r#"[{{"Id":"{id}","Names":["/vllm\n\u001b\t"]}}]"#));
        let (rows, _) = ProcCollector::new().sample(
            &host,
            &Ctx {
                now_unix_ms: 0,
                dt_secs: None,
                cfg: &cfg,
            },
            &GpuAlloc::default(),
        );
        assert_eq!(rows[0].name, "a???");
        assert_eq!(rows[0].cmd, "python a???");
        assert_eq!(
            rows[0].container.as_ref().unwrap().name.as_deref(),
            Some("vllm???")
        );
    }
}
