use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{FsStat, Host};
use crate::model::Smart;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FixtureMeta {
    pub steps: u32,
    pub dt_ms: u64,
    pub euid: u32,
    pub page_size: u64,
    pub clock_ticks: u64,
    pub redacted: bool,
    #[serde(default)]
    pub step_dt_ms: Vec<u64>,
}

pub fn load_meta(fixture_dir: &Path) -> io::Result<FixtureMeta> {
    read_json(&fixture_dir.join("meta.json"))
}

pub fn write_meta(fixture_dir: &Path, meta: &FixtureMeta) -> io::Result<()> {
    write_json(&fixture_dir.join("meta.json"), meta)
}

pub fn step_dir(fixture_dir: &Path, step: u32) -> PathBuf {
    fixture_dir.join(format!("t{step}"))
}

pub(super) fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    serde_json::from_slice(&read_bytes(path)?).map_err(io::Error::other)
}

pub(super) fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    write_bytes(
        path,
        &serde_json::to_vec_pretty(value).map_err(io::Error::other)?,
    )
}

pub(super) fn write_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = open_path(path, true, false)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    file.set_len(0)?;
    file.write_all(bytes)
}

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let file = open_path(path, false, false)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

// Keep every traversal relative to an open directory; renamed parents cannot redirect an open.
fn open_path(path: &Path, create: bool, directory: bool) -> io::Result<File> {
    let mut dir = File::open(if path.is_absolute() { "/" } else { "." })?;
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let name = match part {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => CString::new(name.as_bytes())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?,
            _ => return Err(io::ErrorKind::PermissionDenied.into()),
        };
        let is_dir = parts.peek().is_some() || directory;
        if create && is_dir {
            let result = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) };
            if result < 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err);
                }
            }
        }
        let flags = libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if is_dir {
                libc::O_RDONLY | libc::O_DIRECTORY
            } else if create {
                libc::O_WRONLY | libc::O_CREAT
            } else {
                libc::O_RDONLY
            };
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        dir = unsafe { File::from_raw_fd(fd) };
    }
    Ok(dir)
}

pub(super) fn stored_path(base: &Path, path: &str) -> io::Result<PathBuf> {
    let mut target = base.to_path_buf();
    for part in Path::new(path).components() {
        match part {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => target.push(name),
            _ => return Err(io::ErrorKind::PermissionDenied.into()),
        }
    }
    Ok(target)
}

pub(super) fn forbidden(path: &str) -> bool {
    // Normalize "." and repeated separators so alternate spellings cannot bypass the guard.
    let Ok(path) = stored_path(Path::new("/"), path) else {
        return true;
    };
    path == Path::new("/etc/dgx-release")
        || (path.starts_with("/sys/class/dmi/id")
            && path.components().skip(5).any(|part| {
                let name = part.as_os_str().to_string_lossy().to_ascii_lowercase();
                name.contains("serial") || name.contains("uuid")
            }))
}

pub(super) fn error_name(kind: io::ErrorKind) -> &'static str {
    match kind {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "permission_denied",
        io::ErrorKind::ConnectionRefused => "connection_refused",
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "timed_out",
        io::ErrorKind::Interrupted => "interrupted",
        _ => "other",
    }
}

fn error_kind(name: &str) -> io::ErrorKind {
    match name {
        "not_found" => io::ErrorKind::NotFound,
        "permission_denied" => io::ErrorKind::PermissionDenied,
        "connection_refused" => io::ErrorKind::ConnectionRefused,
        "timed_out" => io::ErrorKind::TimedOut,
        "interrupted" => io::ErrorKind::Interrupted,
        _ => io::ErrorKind::Other,
    }
}

fn optional_map<T: DeserializeOwned>(dir: &Path, name: &str) -> io::Result<BTreeMap<String, T>> {
    match read_json(&dir.join(name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        result => result,
    }
}

#[derive(Deserialize)]
struct StoredSmart {
    critical_warning: u8,
    percentage_used: u8,
    available_spare_pct: u8,
    media_errors: u64,
}

pub struct FixtureHost {
    dir: PathBuf,
    meta: FixtureMeta,
    lists: BTreeMap<String, Vec<String>>,
    links: BTreeMap<String, String>,
    errors: BTreeMap<String, String>,
    statvfs: BTreeMap<String, FsStat>,
    smart: BTreeMap<String, StoredSmart>,
}

impl FixtureHost {
    pub fn open(step_dir: &Path, meta: &FixtureMeta) -> io::Result<FixtureHost> {
        open_path(step_dir, false, true)?;
        Ok(Self {
            dir: step_dir.into(),
            meta: meta.clone(),
            lists: optional_map(step_dir, "lists.json")?,
            links: optional_map(step_dir, "links.json")?,
            errors: optional_map(step_dir, "errors.json")?,
            statvfs: optional_map(step_dir, "statvfs.json")?,
            smart: optional_map(step_dir, "smart.json")?,
        })
    }

    fn error(&self, key: &str) -> io::Error {
        self.errors
            .get(key)
            .map(|name| error_kind(name))
            .unwrap_or(io::ErrorKind::NotFound)
            .into()
    }

    fn body(&self, base: &Path, path: &str, key: &str) -> io::Result<String> {
        match read_bytes(&stored_path(base, path)?) {
            Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
            Err(_) => Err(self.error(key)),
        }
    }
}

impl Host for FixtureHost {
    fn read(&self, path: &str) -> io::Result<String> {
        if forbidden(path) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.body(&self.dir.join("root"), path, path)
    }
    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        if let Some(names) = self.lists.get(dir) {
            return Ok(names.clone());
        }
        if self.errors.contains_key(dir) {
            return Err(self.error(dir));
        }
        let result = open_path(&stored_path(&self.dir.join("root"), dir)?, false, true).and_then(
            |directory| {
                let mut names = Vec::new();
                for entry in fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))? {
                    let entry = entry?;
                    let kind = entry.file_type()?;
                    if kind.is_file() || kind.is_dir() {
                        names.push(entry.file_name().to_string_lossy().into_owned());
                    }
                }
                Ok(names)
            },
        );
        match result {
            Ok(mut names) => {
                names.sort();
                Ok(names)
            }
            Err(_) => Err(self.error(dir)),
        }
    }
    fn read_link(&self, path: &str) -> io::Result<String> {
        self.links
            .get(path)
            .cloned()
            .ok_or_else(|| self.error(path))
    }
    fn statvfs(&self, mount: &str) -> io::Result<FsStat> {
        self.statvfs
            .get(mount)
            .copied()
            .ok_or_else(|| self.error(&format!("statvfs:{mount}")))
    }
    fn http_get(
        &self,
        _ip: IpAddr,
        port: u16,
        path: &str,
        _timeout: Duration,
    ) -> io::Result<String> {
        self.body(
            &self.dir.join("http").join(port.to_string()),
            path,
            &format!("http:{port}{path}"),
        )
    }
    fn docker_get(&self, path: &str) -> io::Result<String> {
        self.body(&self.dir.join("docker"), path, &format!("docker:{path}"))
    }
    fn nvme_smart(&self, ctrl: &str) -> io::Result<Smart> {
        let value = self
            .smart
            .get(ctrl)
            .ok_or_else(|| self.error(&format!("smart:{ctrl}")))?;
        Ok(Smart {
            critical_warning: value.critical_warning,
            percentage_used: value.percentage_used,
            available_spare_pct: value.available_spare_pct,
            media_errors: value.media_errors,
        })
    }
    fn euid(&self) -> u32 {
        self.meta.euid
    }
    fn page_size(&self) -> u64 {
        self.meta.page_size
    }
    fn clock_ticks(&self) -> u64 {
        self.meta.clock_ticks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_kinds_round_trip_through_recording_names() {
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::TimedOut,
            io::ErrorKind::Interrupted,
        ] {
            assert_eq!(error_kind(error_name(kind)), kind);
        }
        assert_eq!(
            error_kind(error_name(io::ErrorKind::WouldBlock)),
            io::ErrorKind::TimedOut
        );
    }
    #[test]
    fn metadata_and_directory_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let meta = FixtureMeta {
            steps: 1,
            dt_ms: 1000,
            euid: 123,
            page_size: 4096,
            clock_ticks: 100,
            redacted: true,
            step_dt_ms: Vec::new(),
        };
        write_meta(dir.path(), &meta).unwrap();
        assert_eq!(load_meta(dir.path()).unwrap(), meta);
        let step = step_dir(dir.path(), 0);
        write_bytes(&step.join("root/proc/2/status"), b"test").unwrap();
        write_bytes(&step.join("root/proc/1/status"), b"test").unwrap();
        let host = FixtureHost::open(&step, &meta).unwrap();
        assert_eq!(host.list("/proc").unwrap(), ["1", "2"]);
        assert_eq!(host.read("/proc/2/status").unwrap(), "test");
        assert_eq!(
            host.read("/absent").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
    #[test]
    fn rejects_serial_paths_and_traversal() {
        for path in [
            "/etc/dgx-release",
            "/etc/./dgx-release",
            "/sys/class/dmi/id/product_uuid",
            "/sys/class/dmi/id/board_serial",
            "/../etc/passwd",
        ] {
            assert!(forbidden(path), "{path}");
        }
        assert!(!forbidden("/sys/class/dmi/id/product_name"));
    }

    #[test]
    fn old_metadata_defaults_to_uniform_intervals() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("meta.json"),
            r#"{"steps":2,"dt_ms":1000,"euid":1,"page_size":4096,"clock_ticks":100,"redacted":true}"#
        ).unwrap();
        assert!(load_meta(dir.path()).unwrap().step_dt_ms.is_empty());
    }

    #[test]
    fn writes_refuse_symlinked_files_and_parent_directories() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim");
        fs::write(&victim, b"untouched").unwrap();
        symlink(&victim, dir.path().join("meta.json")).unwrap();
        assert!(write_bytes(&dir.path().join("meta.json"), b"bad").is_err());
        symlink(outside.path(), dir.path().join("t0")).unwrap();
        assert!(write_bytes(&dir.path().join("t0/victim"), b"bad").is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
    }

    #[test]
    fn replay_refuses_special_files_symlinked_parents_and_oversized_files() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("t0/root/proc");
        fs::create_dir_all(&root).unwrap();
        let meta: FixtureMeta = serde_json::from_str(
            r#"{"steps":1,"dt_ms":1000,"euid":1,"page_size":4096,"clock_ticks":100,"redacted":true}"#
        ).unwrap();
        let host = FixtureHost::open(&dir.path().join("t0"), &meta).unwrap();
        symlink("/etc/passwd", root.join("outward")).unwrap();
        symlink("/etc", root.join("escape")).unwrap();
        let fifo = CString::new(root.join("fifo").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let huge = File::create(root.join("huge")).unwrap();
        huge.set_len(MAX_FILE_BYTES + 1).unwrap();
        for path in [
            "/proc/outward",
            "/proc/escape/passwd",
            "/proc/fifo",
            "/proc/huge",
        ] {
            assert!(host.read(path).is_err(), "{path}");
        }
        assert!(host.list("/proc/escape").is_err());
        assert_eq!(host.list("/proc").unwrap(), ["huge"]);
        assert!(read_json::<serde_json::Value>(&root.join("fifo")).is_err());
    }
}
