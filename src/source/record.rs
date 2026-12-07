use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::fixture::{error_name, forbidden, stored_path, write_bytes, write_json};
use super::{FsStat, GpuRaw, GpuSource, Host};
use crate::model::Smart;

#[derive(Default)]
struct Redactor {
    names: Vec<(String, String)>,
    users: Vec<(String, String)>,
    ips: BTreeMap<String, String>,
    macs: BTreeMap<String, String>,
    notes: Arc<Mutex<BTreeSet<String>>>,
    initialized: bool,
}

thread_local! {
    // Keep private identity mappings in memory only, across per-tick recording wrappers.
    static REDACTORS: RefCell<BTreeMap<PathBuf, Rc<RefCell<Redactor>>>> = const { RefCell::new(BTreeMap::new()) };
}

fn shared_redactor(step: &Path, reset: bool) -> Rc<RefCell<Redactor>> {
    let root = step.parent().unwrap_or(step).to_path_buf();
    REDACTORS.with(|states| {
        let mut states = states.borrow_mut();
        if reset {
            states.remove(&root);
        }
        states.entry(root).or_default().clone()
    })
}

impl Redactor {
    fn note(&self, note: &str) {
        self.notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(note.into());
    }

    fn initialize(&mut self, inner: &impl Host) {
        if self.initialized {
            return;
        }
        self.initialized = true;
        if let Ok(hostname) = inner.read("/proc/sys/kernel/hostname") {
            let hostname = hostname.trim();
            if !hostname.is_empty() {
                self.names.push((hostname.into(), "gracetop-host".into()));
            }
        }
        if let Ok(hosts) = inner.read("/etc/hosts") {
            let mut index = 0;
            for line in hosts.lines() {
                let mut fields = line.split('#').next().unwrap_or("").split_whitespace();
                let Some(_) = fields.next() else {
                    continue;
                };
                let names = fields.collect::<Vec<_>>();
                if names
                    .iter()
                    .any(|n| matches!(*n, "localhost" | "ip6-localhost"))
                {
                    continue;
                }
                for name in names {
                    if !self.names.iter().any(|(old, _)| old == name) {
                        index += 1;
                        self.names.push((name.into(), format!("host-{index}")));
                    }
                }
            }
        }
        self.names
            .sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
        if let Ok(passwd) = inner.read("/etc/passwd") {
            for line in passwd.lines() {
                let mut fields = line.split(':');
                let Some(name) = fields.next().filter(|name| name.len() >= 3) else {
                    continue;
                };
                let Some(uid) = fields.nth(1).and_then(|uid| uid.parse::<u32>().ok()) else {
                    continue;
                };
                if uid >= 1000 && uid != 65534 {
                    self.users.push((name.into(), format!("user{uid}")));
                }
            }
            self.users
                .sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
        }
    }

    fn text(&mut self, text: &str) -> String {
        let mut text = text.to_owned();
        // Replace in one pass: replacement names must not themselves match another alias.
        let mut named = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while !rest.is_empty() {
            if let Some((name, replacement)) =
                self.names.iter().find(|(name, _)| rest.starts_with(name))
            {
                named.push_str(replacement);
                rest = &rest[name.len()..];
                self.note("hostname");
            } else {
                let ch = rest.chars().next().unwrap_or('\0');
                named.push(ch);
                rest = &rest[ch.len_utf8()..];
            }
        }
        text = named;
        let mut output = String::with_capacity(text.len());
        let bytes = text.as_bytes();
        let mut pos = 0;
        while pos < bytes.len() {
            if pos + 17 <= bytes.len()
                && (pos == 0 || !bytes[pos - 1].is_ascii_hexdigit())
                && (pos + 17 == bytes.len() || !bytes[pos + 17].is_ascii_hexdigit())
                && (0..17).all(|n| {
                    if n % 3 == 2 {
                        bytes[pos + n] == b':'
                    } else {
                        bytes[pos + n].is_ascii_hexdigit()
                    }
                })
            {
                let key = text[pos..pos + 17].to_ascii_lowercase();
                let next = self.macs.len() + 1;
                let replacement = self
                    .macs
                    .entry(key)
                    .or_insert_with(|| format!("02:00:00:00:00:{next:02x}"));
                output.push_str(replacement);
                self.note("MAC addresses");
                pos += 17;
                continue;
            }
            if bytes[pos].is_ascii_digit()
                && (pos == 0 || !(bytes[pos - 1].is_ascii_digit() || bytes[pos - 1] == b'.'))
            {
                let end = bytes[pos..]
                    .iter()
                    .position(|b| !b.is_ascii_digit() && *b != b'.')
                    .map_or(bytes.len(), |offset| pos + offset);
                let end = pos + text[pos..end].trim_end_matches('.').len();
                if let Ok(ip) = text[pos..end].parse::<Ipv4Addr>()
                    && !ip.is_loopback()
                    && !ip.is_unspecified()
                {
                    let next = self.ips.len() + 1;
                    let replacement = self
                        .ips
                        .entry(ip.to_string())
                        .or_insert_with(|| format!("192.0.2.{next}"));
                    output.push_str(replacement);
                    self.note("IPv4 addresses");
                    pos = end;
                    continue;
                }
            }
            let ch = text[pos..].chars().next().unwrap_or('\0');
            output.push(ch);
            pos += ch.len_utf8();
        }
        if self.users.is_empty() {
            return output;
        }
        let mut redacted = String::with_capacity(output.len());
        let bytes = output.as_bytes();
        let is_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
        let mut pos = 0;
        while pos < bytes.len() {
            if (pos == 0 || !is_name(bytes[pos - 1]))
                && let Some((name, replacement)) = self.users.iter().find(|(name, _)| {
                    output[pos..].starts_with(name)
                        && (pos + name.len() == bytes.len() || !is_name(bytes[pos + name.len()]))
                })
            {
                redacted.push_str(replacement);
                pos += name.len();
                self.note("user names");
            } else {
                let ch = output[pos..].chars().next().unwrap_or('\0');
                redacted.push(ch);
                pos += ch.len_utf8();
            }
        }
        redacted
    }

    fn path(&self, path: &str) -> String {
        let mut output = String::with_capacity(path.len());
        for (index, component) in path.split('/').enumerate() {
            if index != 0 {
                output.push('/');
            }
            if let Some((_, replacement)) = self.users.iter().find(|(name, _)| name == component) {
                output.push_str(replacement);
                self.note("user names");
            } else {
                output.push_str(component);
            }
        }
        output
    }

    fn file(&mut self, path: &str, text: &str) -> String {
        let parts = path
            .split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect::<Vec<_>>();
        let text = if parts.len() == 3
            && parts[0] == "proc"
            && parts[1].bytes().all(|b| b.is_ascii_digit())
            && parts[2] == "cmdline"
        {
            let argv0 = text.split('\0').next().unwrap_or("");
            let basename = argv0.rsplit('/').next().unwrap_or("");
            if text != basename {
                self.note("process arguments");
            }
            basename.to_owned()
        } else if parts == ["etc", "passwd"] {
            let mut output = String::new();
            for line in text.lines() {
                let mut fields = line.split(':').map(str::to_owned).collect::<Vec<_>>();
                if fields.len() == 7 {
                    if let Some((_, replacement)) =
                        self.users.iter().find(|(name, _)| name == &fields[0])
                    {
                        fields[0] = replacement.clone();
                    }
                    fields[4].clear();
                    fields[5].clear();
                    let redacted = fields.join(":");
                    if redacted != line {
                        self.note("user names");
                    }
                    output.push_str(&redacted);
                    output.push('\n');
                }
            }
            return output;
        } else {
            text.into()
        };
        self.text(&text)
    }

    fn docker(&mut self, text: &str) -> io::Result<String> {
        self.note("docker metadata");
        let mut value: serde_json::Value = serde_json::from_str(text)?;
        let containers = value
            .as_array_mut()
            .ok_or_else(|| io::Error::other("not a container array"))?;
        for container in containers {
            let container = container
                .as_object_mut()
                .ok_or_else(|| io::Error::other("not a container object"))?;
            container.retain(|key, _| {
                matches!(key.as_str(), "Id" | "Names" | "Image" | "State" | "Ports")
            });
            if let Some(ports) = container.get_mut("Ports") {
                let ports = ports
                    .as_array_mut()
                    .ok_or_else(|| io::Error::other("not a port array"))?;
                for port in ports {
                    let port = port
                        .as_object_mut()
                        .ok_or_else(|| io::Error::other("not a port object"))?;
                    port.retain(|key, _| {
                        matches!(key.as_str(), "PrivatePort" | "PublicPort" | "Type")
                    });
                }
            }
        }
        Ok(self.text(&serde_json::to_string(&value)?))
    }

    fn gpu(&mut self, raw: &mut GpuRaw) {
        if let Ok(devices) = &mut raw.devices {
            for device in devices {
                if device.uuid.is_some() {
                    device.uuid = Some(format!("GPU-00000000-0000-0000-0000-{:012}", device.index));
                    self.note("GPU UUIDs");
                }
                device.name = self.text(&device.name);
                if let Err(reason) = &mut device.processes {
                    *reason = self.text(reason);
                }
            }
        } else if let Err(reason) = &mut raw.devices {
            *reason = self.text(reason);
        }
        if let Some(driver) = &mut raw.driver_version {
            *driver = self.text(driver);
        }
        if let Some(cuda) = &mut raw.cuda_version {
            *cuda = self.text(cuda);
        }
    }
}

#[derive(Default)]
struct Maps {
    lists: BTreeMap<String, Vec<String>>,
    links: BTreeMap<String, String>,
    errors: BTreeMap<String, String>,
    statvfs: BTreeMap<String, FsStat>,
    smart: BTreeMap<String, Smart>,
}

pub struct RecordingHost<H: Host> {
    inner: H,
    dir: PathBuf,
    redact: bool,
    state: Rc<RefCell<Redactor>>,
    maps: RefCell<Maps>,
}

impl<H: Host> RecordingHost<H> {
    pub fn new(inner: H, step_dir: &Path, redact: bool) -> io::Result<RecordingHost<H>> {
        std::fs::create_dir_all(step_dir)?;
        let first = step_dir.file_name().is_some_and(|name| name == "t0");
        let state = shared_redactor(step_dir, first);
        if redact {
            state.borrow_mut().initialize(&inner);
        }
        Ok(Self {
            inner,
            dir: step_dir.into(),
            redact,
            state,
            maps: RefCell::new(Maps::default()),
        })
    }

    pub fn notes(&self) -> Arc<Mutex<BTreeSet<String>>> {
        self.state.borrow().notes.clone()
    }

    fn text(&self, text: &str) -> String {
        if self.redact {
            self.state.borrow_mut().text(text)
        } else {
            text.into()
        }
    }

    fn path(&self, path: &str) -> String {
        if self.redact {
            self.state.borrow().path(path)
        } else {
            path.into()
        }
    }

    fn write_map(&self, name: &str, map: &impl serde::Serialize) -> io::Result<()> {
        if self.redact {
            let value = serde_json::to_value(map)?;
            if let serde_json::Value::Object(entries) = value {
                let entries = entries
                    .into_iter()
                    .map(|(key, value)| (self.path(&key), value))
                    .collect::<serde_json::Map<_, _>>();
                return write_json(&self.dir.join(name), &entries);
            }
        }
        write_json(&self.dir.join(name), map)
    }

    fn record_error(&self, key: &str, kind: io::ErrorKind) -> io::Result<()> {
        self.remove_success(key)?;
        let mut maps = self.maps.borrow_mut();
        maps.errors.insert(key.into(), error_name(kind).into());
        self.write_map("errors.json", &maps.errors)
    }

    fn capture<T>(
        &self,
        key: &str,
        result: io::Result<T>,
        persist: impl FnOnce(&T) -> io::Result<()>,
    ) -> io::Result<T> {
        match result {
            Ok(value) => {
                persist(&value)?;
                let mut maps = self.maps.borrow_mut();
                if maps.errors.remove(key).is_some() {
                    self.write_map("errors.json", &maps.errors)?;
                }
                Ok(value)
            }
            Err(error) => {
                self.record_error(key, error.kind())?;
                Err(error)
            }
        }
    }

    fn remove_success(&self, key: &str) -> io::Result<()> {
        let mut maps = self.maps.borrow_mut();
        let file = if let Some(key) = key.strip_prefix("http:") {
            Some(stored_path(&self.dir.join("http"), &self.path(key))?)
        } else if let Some(key) = key.strip_prefix("docker:") {
            Some(stored_path(&self.dir.join("docker"), &self.path(key))?)
        } else if let Some(key) = key.strip_prefix("statvfs:") {
            if maps.statvfs.remove(key).is_some() {
                self.write_map("statvfs.json", &maps.statvfs)?;
            }
            None
        } else if let Some(key) = key.strip_prefix("smart:") {
            if maps.smart.remove(key).is_some() {
                self.write_map("smart.json", &maps.smart)?;
            }
            None
        } else {
            if maps.lists.remove(key).is_some() {
                self.write_map("lists.json", &maps.lists)?;
            }
            if maps.links.remove(key).is_some() {
                self.write_map("links.json", &maps.links)?;
            }
            // Refused paths never had a recorded success and must not be traversed.
            if forbidden(key) {
                None
            } else {
                Some(stored_path(&self.dir.join("root"), &self.path(key))?)
            }
        };
        if let Some(file) = file {
            match std::fs::remove_file(file) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::IsADirectory
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn allowed(&self, path: &str) -> io::Result<()> {
        if forbidden(path) {
            self.capture::<()>(
                path,
                Err(io::ErrorKind::PermissionDenied.into()),
                |_| Ok(()),
            )
        } else {
            Ok(())
        }
    }

    fn body(
        &self,
        base: &Path,
        path: &str,
        key: &str,
        result: io::Result<String>,
    ) -> io::Result<String> {
        self.capture(key, result, |value| {
            write_bytes(
                &stored_path(base, &self.path(path))?,
                self.text(value).as_bytes(),
            )
        })
    }
}

impl<H: Host> Host for RecordingHost<H> {
    fn read(&self, path: &str) -> io::Result<String> {
        self.allowed(path)?;
        self.capture(path, self.inner.read(path), |value| {
            let text = if self.redact {
                self.state.borrow_mut().file(path, value)
            } else {
                value.clone()
            };
            write_bytes(
                &stored_path(&self.dir.join("root"), &self.path(path))?,
                text.as_bytes(),
            )
        })
    }
    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        self.allowed(dir)?;
        self.capture(dir, self.inner.list(dir), |value| {
            let mut maps = self.maps.borrow_mut();
            maps.lists.insert(
                dir.into(),
                value.iter().map(|value| self.text(value)).collect(),
            );
            self.write_map("lists.json", &maps.lists)
        })
    }
    fn read_link(&self, path: &str) -> io::Result<String> {
        self.allowed(path)?;
        self.capture(path, self.inner.read_link(path), |value| {
            let mut maps = self.maps.borrow_mut();
            maps.links.insert(path.into(), self.text(value));
            self.write_map("links.json", &maps.links)
        })
    }
    fn statvfs(&self, mount: &str) -> io::Result<FsStat> {
        self.allowed(mount)?;
        self.capture(
            &format!("statvfs:{mount}"),
            self.inner.statvfs(mount),
            |value| {
                let mut maps = self.maps.borrow_mut();
                maps.statvfs.insert(mount.into(), *value);
                self.write_map("statvfs.json", &maps.statvfs)
            },
        )
    }
    fn http_get(&self, port: u16, path: &str, timeout: Duration) -> io::Result<String> {
        self.body(
            &self.dir.join("http").join(port.to_string()),
            path,
            &format!("http:{port}{path}"),
            self.inner.http_get(port, path, timeout),
        )
    }
    fn docker_get(&self, path: &str) -> io::Result<String> {
        let key = format!("docker:{path}");
        let result = self.inner.docker_get(path);
        if self.redact
            && let Ok(value) = &result
        {
            let recorded = self.state.borrow_mut().docker(value);
            return match recorded {
                Ok(text) => self.capture(&key, result, |_| {
                    write_bytes(
                        &stored_path(&self.dir.join("docker"), &self.path(path))?,
                        text.as_bytes(),
                    )
                }),
                Err(_) => {
                    self.record_error(&key, io::ErrorKind::Other)?;
                    result
                }
            };
        }
        self.body(&self.dir.join("docker"), path, &key, result)
    }
    fn nvme_smart(&self, ctrl: &str) -> io::Result<Smart> {
        self.capture(
            &format!("smart:{ctrl}"),
            self.inner.nvme_smart(ctrl),
            |value| {
                let mut maps = self.maps.borrow_mut();
                maps.smart.insert(ctrl.into(), *value);
                self.write_map("smart.json", &maps.smart)
            },
        )
    }
    fn euid(&self) -> u32 {
        self.inner.euid()
    }
    fn page_size(&self) -> u64 {
        self.inner.page_size()
    }
    fn clock_ticks(&self) -> u64 {
        self.inner.clock_ticks()
    }
}

pub struct RecordingGpu<G: GpuSource> {
    inner: G,
    dir: PathBuf,
    redact: bool,
    state: Rc<RefCell<Redactor>>,
}

impl<G: GpuSource> RecordingGpu<G> {
    pub fn new(inner: G, step_dir: &Path, redact: bool) -> RecordingGpu<G> {
        Self {
            inner,
            dir: step_dir.into(),
            redact,
            state: shared_redactor(step_dir, false),
        }
    }
}

impl<G: GpuSource> GpuSource for RecordingGpu<G> {
    fn sample(&mut self) -> GpuRaw {
        let mut raw = self.inner.sample();
        let mut recorded = raw.clone();
        if self.redact {
            self.state.borrow_mut().gpu(&mut recorded);
        }
        if let Err(error) = write_json(&self.dir.join("nvml.json"), &recorded) {
            raw.devices = Err(format!("recording NVML failed: {error}"));
        }
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{FixtureHost, FixtureMeta};
    use super::super::nvml::FixtureGpu;
    use super::*;

    struct Fake;
    impl Host for Fake {
        fn read(&self, path: &str) -> io::Result<String> {
            match path {
                "/proc/sys/kernel/hostname" => Ok("private-node\n".into()),
                "/etc/hosts" => Ok("127.0.0.1 localhost\n10.1.2.3 private-node peer alias\n127.0.1.1 loop-alias\n".into()),
                "/proc/12/cmdline" => Ok("/opt/bin/python\0secret.py\0--token=secret\0".into()),
                "/etc/passwd" => Ok("root:x:0:0:Administrator:/root:/bin/bash\nbin:x:2:2:bin:/bin:/usr/sbin/nologin\nsys:x:3:3:sys:/dev:/usr/sbin/nologin\nnobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\nab:x:1002:1002:Short:/home/ab:/bin/sh\nalice:x:1001:1001:Alice:/home/alice:/bin/bash\n".into()),
                "/proc/meminfo" => Ok("MemTotal: 42 kB\n".into()),
                "/proc/13/cmdline" => Ok("sshd: alice@notty\0".into()),
                "/users" => Ok("/home/alice/x alicex alice-test alice_test alice2 root".into()),
                "/system-paths" => Ok("/sys/class/net /bin/bash sys /home/alice".into()),
                "/home/alice/sample" => Ok("alice".into()),
                "/sample" => Ok("private-node peer alias 10.1.2.3 10.2.3.4 127.0.0.1 0.0.0.0 ab:cd:ef:12:34:56".into()),
                "/proc/1/smaps" => Err(io::ErrorKind::PermissionDenied.into()),
                path if forbidden(path) => panic!("must never read a serial"),
                _ => Err(io::ErrorKind::NotFound.into()),
            }
        }
        fn list(&self, path: &str) -> io::Result<Vec<String>> {
            if path == "/sys/class/net" {
                return Ok(vec!["eth0".into(), "alice".into()]);
            }
            Ok(vec!["1".into(), "12".into()])
        }
        fn read_link(&self, path: &str) -> io::Result<String> {
            if path == "/sys/class/net/eth0/device/driver" {
                return Ok("/sys/bus/pci/drivers/mlx5_core".into());
            }
            Ok("socket:[55]".into())
        }
        fn statvfs(&self, mount: &str) -> io::Result<FsStat> {
            if mount == "/boot" {
                return Err(io::ErrorKind::NotFound.into());
            }
            Ok(FsStat {
                total_bytes: 100,
                avail_bytes: 20,
            })
        }
        fn http_get(&self, _port: u16, path: &str, _timeout: Duration) -> io::Result<String> {
            if path == "/refused" {
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            if path == "/timeout" {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if path == "/users" {
                return Ok("sshd: alice@notty /home/alice/x alicex".into());
            }
            Ok("metric 1\n".into())
        }
        fn docker_get(&self, path: &str) -> io::Result<String> {
            if path == "/denied" {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if path == "/object" {
                return Ok(r#"{"Mounts":["/home/alice/private"]}"#.into());
            }
            if path == "/invalid" {
                return Ok("not JSON: alice".into());
            }
            if path == "/mixed" {
                return Ok(r#"[{}, "private"]"#.into());
            }
            Ok(r#"[{"Id":"abc","Names":["/alice"],"Image":"private-node","State":"running","Ports":[{"IP":"10.1.2.3","PrivatePort":8000,"PublicPort":8001,"Type":"tcp"}],"Mounts":[{"Source":"/home/alice/private-project"}],"Labels":{"project":"private-project"},"Command":"private command"}]"#.into())
        }
        fn nvme_smart(&self, ctrl: &str) -> io::Result<Smart> {
            if ctrl == "nvme1" {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(Smart {
                critical_warning: 0,
                percentage_used: 1,
                available_spare_pct: 99,
                media_errors: 7,
            })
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
    fn meta() -> FixtureMeta {
        FixtureMeta {
            steps: 2,
            dt_ms: 1000,
            euid: 1000,
            page_size: 4096,
            clock_ticks: 100,
            redacted: false,
        }
    }
    #[test]
    fn recording_round_trips_files_maps_bodies_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let step = dir.path().join("t0");
        let host = RecordingHost::new(Fake, &step, false).unwrap();
        assert_eq!(host.read("/proc/meminfo").unwrap(), "MemTotal: 42 kB\n");
        host.list("/proc").unwrap();
        host.read_link("/proc/12/fd/4").unwrap();
        host.statvfs("/").unwrap();
        host.http_get(8000, "/metrics", Duration::from_millis(5))
            .unwrap();
        host.docker_get("/containers/json").unwrap();
        host.nvme_smart("nvme0").unwrap();
        assert!(host.read("/proc/1/smaps").is_err());
        assert!(host.docker_get("/denied").is_err());
        assert!(host.nvme_smart("nvme1").is_err());
        assert!(host.statvfs("/boot").is_err());
        assert!(host.http_get(8000, "/refused", Duration::ZERO).is_err());
        assert!(host.http_get(8000, "/timeout", Duration::ZERO).is_err());
        let fixture = FixtureHost::open(&step, &meta()).unwrap();
        assert_eq!(fixture.read("/proc/meminfo").unwrap(), "MemTotal: 42 kB\n");
        assert_eq!(fixture.list("/proc").unwrap(), ["1", "12"]);
        assert_eq!(fixture.read_link("/proc/12/fd/4").unwrap(), "socket:[55]");
        assert_eq!(
            fixture.statvfs("/").unwrap(),
            FsStat {
                total_bytes: 100,
                avail_bytes: 20
            }
        );
        assert_eq!(
            fixture.http_get(8000, "/metrics", Duration::ZERO).unwrap(),
            "metric 1\n"
        );
        assert!(
            fixture
                .docker_get("/containers/json")
                .unwrap()
                .contains("private-node")
        );
        assert_eq!(fixture.nvme_smart("nvme0").unwrap().media_errors, 7);
        assert_eq!(
            fixture.read("/proc/1/smaps").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            fixture.docker_get("/denied").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            fixture.nvme_smart("nvme1").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            fixture.statvfs("/boot").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            fixture
                .http_get(8000, "/refused", Duration::ZERO)
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionRefused
        );
        assert_eq!(
            fixture
                .http_get(8000, "/timeout", Duration::ZERO)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            (fixture.euid(), fixture.page_size(), fixture.clock_ticks()),
            (1000, 4096, 100)
        );
    }
    #[test]
    fn redacts_private_values_and_preserves_mapping_across_steps() {
        let dir = tempfile::tempdir().unwrap();
        let step = dir.path().join("t0");
        let host = RecordingHost::new(Fake, &step, true).unwrap();
        for path in ["/sample", "/proc/12/cmdline", "/etc/passwd"] {
            host.read(path).unwrap();
        }
        host.docker_get("/containers/json").unwrap();
        let fixture = FixtureHost::open(&step, &meta()).unwrap();
        let text = fixture.read("/sample").unwrap();
        assert_eq!(
            text,
            "gracetop-host host-1 host-2 192.0.2.1 192.0.2.2 127.0.0.1 0.0.0.0 02:00:00:00:00:01"
        );
        assert_eq!(fixture.read("/proc/12/cmdline").unwrap(), "python");
        assert_eq!(
            fixture.read("/etc/passwd").unwrap(),
            "root:x:0:0:::/bin/bash\nbin:x:2:2:::/usr/sbin/nologin\nsys:x:3:3:::/usr/sbin/nologin\nnobody:x:65534:65534:::/usr/sbin/nologin\nab:x:1002:1002:::/bin/sh\nuser1001:x:1001:1001:::/bin/bash\n"
        );
        assert!(
            fixture
                .docker_get("/containers/json")
                .unwrap()
                .contains("gracetop-host")
        );
        let next = RecordingHost::new(Fake, &dir.path().join("t1"), true).unwrap();
        assert_eq!(next.text("10.2.3.4"), "192.0.2.2");
        assert_eq!(next.text("loop-alias 10.2.3.4."), "host-3 192.0.2.2.");
        let notes = host.notes();
        let notes = notes.lock().unwrap();
        for note in [
            "hostname",
            "IPv4 addresses",
            "MAC addresses",
            "process arguments",
            "user names",
            "docker metadata",
        ] {
            assert!(notes.contains(note));
        }
    }
    #[test]
    fn redacts_whole_user_names_in_files_http_and_docker() {
        let dir = tempfile::tempdir().unwrap();
        let step = dir.path().join("t0");
        let host = RecordingHost::new(Fake, &step, true).unwrap();
        assert_eq!(
            host.read("/proc/13/cmdline").unwrap(),
            "sshd: alice@notty\0"
        );
        host.read("/users").unwrap();
        host.http_get(8000, "/users", Duration::ZERO).unwrap();
        host.docker_get("/containers/json").unwrap();
        let fixture = FixtureHost::open(&step, &meta()).unwrap();
        assert_eq!(
            fixture.read("/proc/13/cmdline").unwrap(),
            "sshd: user1001@notty"
        );
        assert_eq!(
            fixture.read("/users").unwrap(),
            "/home/user1001/x alicex alice-test alice_test alice2 root"
        );
        assert_eq!(
            fixture.http_get(8000, "/users", Duration::ZERO).unwrap(),
            "sshd: user1001@notty /home/user1001/x alicex"
        );
        assert_eq!(host.text("alice alice"), "user1001 user1001");
        assert!(host.notes().lock().unwrap().contains("user names"));
        let next = RecordingHost::new(Fake, &dir.path().join("t1"), true).unwrap();
        assert_eq!(next.text("/home/alice/x"), "/home/user1001/x");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                &fixture.docker_get("/containers/json").unwrap()
            )
            .unwrap(),
            serde_json::json!([{
                "Id": "abc",
                "Names": ["/user1001"],
                "Image": "gracetop-host",
                "State": "running",
                "Ports": [{"PrivatePort": 8000, "PublicPort": 8001, "Type": "tcp"}]
            }])
        );
    }

    #[test]
    fn docker_records_only_container_arrays_on_every_path() {
        let dir = tempfile::tempdir().unwrap();
        let step = dir.path().join("t0");
        let host = RecordingHost::new(Fake, &step, true).unwrap();
        host.docker_get("/other").unwrap();
        for path in ["/object", "/invalid", "/mixed"] {
            let file = stored_path(&step.join("docker"), path).unwrap();
            write_bytes(&file, b"stale private metadata").unwrap();
            assert!(host.docker_get(path).is_ok());
            assert!(!file.exists());
        }
        let fixture = FixtureHost::open(&step, &meta()).unwrap();
        let containers: serde_json::Value =
            serde_json::from_str(&fixture.docker_get("/other").unwrap()).unwrap();
        assert!(containers[0].get("Mounts").is_none());
        for path in ["/object", "/invalid", "/mixed"] {
            assert_eq!(
                fixture.docker_get(path).unwrap_err().kind(),
                io::ErrorKind::Other
            );
        }
        assert!(host.notes().lock().unwrap().contains("docker metadata"));
    }

    #[test]
    fn user_names_are_redacted_in_recorded_map_keys_and_values() {
        let dir = tempfile::tempdir().unwrap();
        let step = dir.path().join("t0");
        let host = RecordingHost::new(Fake, &step, true).unwrap();
        host.list("/home/alice").unwrap();
        host.read_link("/home/alice/link").unwrap();
        host.statvfs("/home/alice").unwrap();
        assert!(host.read("/home/alice/missing").is_err());
        let fixture = FixtureHost::open(&step, &meta()).unwrap();
        assert_eq!(fixture.list("/home/user1001").unwrap(), ["1", "12"]);
        assert_eq!(
            fixture.read_link("/home/user1001/link").unwrap(),
            "socket:[55]"
        );
        assert_eq!(fixture.statvfs("/home/user1001").unwrap().total_bytes, 100);
        assert_eq!(
            fixture.read("/home/user1001/missing").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
    #[test]
    fn human_redaction_preserves_system_paths_and_passwd_shells() {
        let dir = tempfile::tempdir().unwrap();
        let step = dir.path().join("t0");
        let host = RecordingHost::new(Fake, &step, true).unwrap();
        host.read("/system-paths").unwrap();
        host.list("/sys/class/net").unwrap();
        host.read_link("/sys/class/net/eth0/device/driver").unwrap();
        assert!(host.read("/sys/class/net/missing").is_err());
        host.read("/home/alice/sample").unwrap();
        let fixture = FixtureHost::open(&step, &meta()).unwrap();
        assert_eq!(
            fixture.read("/system-paths").unwrap(),
            "/sys/class/net /bin/bash sys /home/user1001"
        );
        assert_eq!(fixture.read("/home/user1001/sample").unwrap(), "user1001");
        assert_eq!(
            fixture.list("/sys/class/net").unwrap(),
            ["eth0", "user1001"]
        );
        assert_eq!(
            fixture
                .read_link("/sys/class/net/eth0/device/driver")
                .unwrap(),
            "/sys/bus/pci/drivers/mlx5_core"
        );
        assert_eq!(
            fixture.read("/sys/class/net/missing").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            host.text("bin sys daemon man nobody ab"),
            "bin sys daemon man nobody ab"
        );
        assert_eq!(
            host.path("/sys/alice-data/alice/file"),
            "/sys/alice-data/user1001/file"
        );
        let mut redactor = host.state.borrow_mut();
        redactor.users.push(("bash".into(), "user1003".into()));
        assert_eq!(
            redactor.file(
                "/etc/passwd",
                "root:x:0:0::/root:/bin/bash\nbash:x:1003:1003::/home/bash:/bin/bash\n"
            ),
            "root:x:0:0:::/bin/bash\nuser1003:x:1003:1003:::/bin/bash\n"
        );
    }
    #[test]
    fn serials_are_refused_without_reading_inner() {
        let dir = tempfile::tempdir().unwrap();
        let host = RecordingHost::new(Fake, &dir.path().join("t0"), false).unwrap();
        for path in [
            "/etc/dgx-release",
            "/sys/class/dmi/id/product_uuid",
            "/sys/class/dmi/id/board_serial",
        ] {
            assert_eq!(
                host.read(path).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(
                !dir.path()
                    .join("t0/root")
                    .join(path.trim_start_matches('/'))
                    .exists()
            );
        }
    }
    struct FakeGpu;
    impl GpuSource for FakeGpu {
        fn sample(&mut self) -> GpuRaw {
            GpuRaw {
                driver_version: None,
                cuda_version: None,
                devices: Ok(vec![super::super::GpuDeviceRaw {
                    index: 3,
                    name: "GB10".into(),
                    uuid: Some("real-private-uuid".into()),
                    memory_total_bytes: None,
                    memory_used_bytes: None,
                    util_gpu_pct: None,
                    sm_clock_mhz: None,
                    sm_clock_max_mhz: None,
                    temp_c: None,
                    power_mw: None,
                    energy_mj: None,
                    throttle_reasons: None,
                    pstate: None,
                    processes: Ok(vec![]),
                }]),
            }
        }
    }
    #[test]
    fn gpu_uuid_is_redacted_only_in_recording() {
        let dir = tempfile::tempdir().unwrap();
        let step = dir.path().join("t0");
        let host = RecordingHost::new(Fake, &step, true).unwrap();
        let mut gpu = RecordingGpu::new(FakeGpu, &step, true);
        assert_eq!(
            gpu.sample().devices.unwrap()[0].uuid.as_deref(),
            Some("real-private-uuid")
        );
        let devices = FixtureGpu::open(&step).sample().devices.unwrap();
        assert_eq!(
            devices[0].uuid.as_deref(),
            Some("GPU-00000000-0000-0000-0000-000000000003")
        );
        assert!(host.notes().lock().unwrap().contains("GPU UUIDs"));
    }
}
