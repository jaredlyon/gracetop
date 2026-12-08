use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use super::{FsStat, Host};
use crate::model::Smart;

const BODY_LIMIT: usize = 8 * 1024 * 1024;
const HEADER_LIMIT: usize = 64 * 1024;

pub struct RealHost;

impl RealHost {
    pub fn new() -> RealHost {
        RealHost
    }
}

impl Default for RealHost {
    fn default() -> Self {
        Self::new()
    }
}

impl Host for RealHost {
    fn read(&self, path: &str) -> io::Result<String> {
        if super::fixture::forbidden(path) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(String::from_utf8_lossy(&fs::read(path)?).into_owned())
    }

    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut names = fs::read_dir(dir)?
            .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    fn read_link(&self, path: &str) -> io::Result<String> {
        Ok(fs::read_link(path)?.to_string_lossy().into_owned())
    }

    fn statvfs(&self, mount: &str) -> io::Result<FsStat> {
        let path = CString::new(mount).map_err(io::Error::other)?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: path is NUL-terminated and stat points to writable storage.
        if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful statvfs initialized the structure.
        let stat = unsafe { stat.assume_init() };
        Ok(FsStat {
            total_bytes: stat.f_blocks.saturating_mul(stat.f_frsize),
            avail_bytes: stat.f_bavail.saturating_mul(stat.f_frsize),
            free_bytes: Some(stat.f_bfree.saturating_mul(stat.f_frsize)),
        })
    }

    fn http_get(&self, port: u16, path: &str, timeout: Duration) -> io::Result<String> {
        let deadline = Instant::now() + timeout;
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let stream = TcpStream::connect_timeout(&address, remaining(deadline)?)?;
        http_exchange(
            TimedStream { stream, deadline },
            &format!("127.0.0.1:{port}"),
            path,
            deadline,
        )
    }

    fn docker_get(&self, path: &str) -> io::Result<String> {
        let deadline = Instant::now() + Duration::from_secs(1);
        docker_exchange(Path::new("/var/run/docker.sock"), path, deadline)
    }

    fn nvme_smart(&self, ctrl: &str) -> io::Result<Smart> {
        if !ctrl.starts_with("nvme")
            || ctrl.len() == 4
            || !ctrl[4..].bytes().all(|b| b.is_ascii_digit())
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let file = File::open(format!("/dev/{ctrl}"))?;
        let mut data = [0_u8; 512];
        let mut cmd = NvmeAdminCmd {
            opcode: 0x02,
            nsid: u32::MAX,
            addr: data.as_mut_ptr() as u64,
            data_len: 512,
            cdw10: ((512 / 4 - 1) << 16) | 0x02,
            ..Default::default()
        };
        // SAFETY: this read-only GET LOG PAGE command points to a live 512-byte buffer.
        let result = unsafe { libc::ioctl(file.as_raw_fd(), 0xC048_4E41, &mut cmd) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        if result != 0 {
            return Err(io::Error::other(format!("NVMe status {result}")));
        }
        let mut media_errors = [0; 8];
        media_errors.copy_from_slice(&data[160..168]);
        Ok(Smart {
            critical_warning: data[0],
            available_spare_pct: data[3],
            percentage_used: data[5],
            media_errors: u64::from_le_bytes(media_errors),
        })
    }

    fn euid(&self) -> u32 {
        // SAFETY: geteuid has no arguments or memory requirements.
        unsafe { libc::geteuid() }
    }

    fn page_size(&self) -> u64 {
        // SAFETY: these sysconf selectors require no additional arguments.
        unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(0) as u64
    }

    fn clock_ticks(&self) -> u64 {
        // SAFETY: these sysconf selectors require no additional arguments.
        unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(0) as u64
    }
}

#[repr(C)]
#[derive(Default)]
struct NvmeAdminCmd {
    opcode: u8,
    flags: u8,
    rsvd1: u16,
    nsid: u32,
    cdw2: u32,
    cdw3: u32,
    metadata: u64,
    addr: u64,
    metadata_len: u32,
    data_len: u32,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
    timeout_ms: u32,
    result: u32,
}

fn docker_exchange(socket: &Path, path: &str, deadline: Instant) -> io::Result<String> {
    let stream = unix_connect(socket, deadline)?;
    http_exchange(TimedStream { stream, deadline }, "docker", path, deadline)
}

fn unix_connect(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    // SAFETY: an all-zero sockaddr_un is valid storage before filling its family and path.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let path = path.as_os_str().as_bytes();
    if path.is_empty() || path.len() >= address.sun_path.len() || path.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(path) {
        *slot = *byte as libc::c_char;
    }
    let address_len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1) as libc::socklen_t;
    // SAFETY: socket takes integer constants and returns a fresh owned descriptor.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh AF_UNIX stream descriptor, now exclusively owned by stream.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    loop {
        remaining(deadline)?;
        // SAFETY: address is initialized and address_len covers only its family and path.
        if unsafe {
            libc::connect(
                fd,
                (&address as *const libc::sockaddr_un).cast(),
                address_len,
            )
        } == 0
        {
            stream.set_nonblocking(false)?;
            return Ok(stream);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        let backlog_full = error.raw_os_error() == Some(libc::EAGAIN);
        if !backlog_full && error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
        loop {
            let wait = remaining(deadline)?;
            // AF_UNIX EAGAIN queues nothing; polling that fd reports HUP immediately.
            // Wait briefly without an fd before retrying the nonblocking connect.
            let wait = if backlog_full {
                wait.min(Duration::from_millis(10))
            } else {
                wait
            };
            let mut pollfd = libc::pollfd {
                fd: if backlog_full { -1 } else { fd },
                events: libc::POLLOUT,
                revents: 0,
            };
            let millis = wait.as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
            // SAFETY: pollfd is writable storage for exactly one poll descriptor.
            let result = unsafe { libc::poll(&mut pollfd, 1, millis) };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            remaining(deadline)?;
            if backlog_full {
                break;
            }
            if result > 0 {
                if let Some(error) = stream.take_error()? {
                    return Err(error);
                }
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
        }
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

trait SocketTimeout {
    fn read_timeout(&self, duration: Duration) -> io::Result<()>;
    fn write_timeout(&self, duration: Duration) -> io::Result<()>;
}

macro_rules! socket_timeout {
    ($ty:ty) => {
        impl SocketTimeout for $ty {
            fn read_timeout(&self, duration: Duration) -> io::Result<()> {
                self.set_read_timeout(Some(duration))
            }
            fn write_timeout(&self, duration: Duration) -> io::Result<()> {
                self.set_write_timeout(Some(duration))
            }
        }
    };
}
socket_timeout!(TcpStream);
socket_timeout!(UnixStream);

struct TimedStream<S> {
    stream: S,
    deadline: Instant,
}

fn timeout_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::WouldBlock {
        io::ErrorKind::TimedOut.into()
    } else {
        error
    }
}

impl<S: Read + SocketTimeout> Read for TimedStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read_timeout(remaining(self.deadline)?)?;
        self.stream.read(buf).map_err(timeout_error)
    }
}

impl<S: Write + SocketTimeout> Write for TimedStream<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write_timeout(remaining(self.deadline)?)?;
        self.stream.write(buf).map_err(timeout_error)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.write_timeout(remaining(self.deadline)?)?;
        self.stream.flush().map_err(timeout_error)
    }
}

fn line(reader: &mut impl BufRead, budget: &mut usize, deadline: Instant) -> io::Result<String> {
    remaining(deadline)?;
    let mut bytes = Vec::new();
    let count = reader
        .take((*budget + 1) as u64)
        .read_until(b'\n', &mut bytes)?;
    if count > *budget {
        return Err(io::Error::other("HTTP headers too large"));
    }
    *budget -= count;
    if !bytes.ends_with(b"\r\n") {
        return Err(io::Error::other("incomplete HTTP line"));
    }
    String::from_utf8(bytes).map_err(io::Error::other)
}

fn http_exchange(
    mut stream: impl Read + Write,
    host_hdr: &str,
    path: &str,
    deadline: Instant,
) -> io::Result<String> {
    if !path.starts_with('/') || path.bytes().any(|b| b <= b' ' || b == 127) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    remaining(deadline)?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: gracetop/{}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        env!("CARGO_PKG_VERSION")
    )?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut budget = HEADER_LIMIT;
    let status = line(&mut reader, &mut budget, deadline)?;
    let mut fields = status.split_whitespace();
    let protocol = fields.next().unwrap_or("");
    let code = fields
        .next()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|_| protocol.starts_with("HTTP/"));
    let Some(code) = code else {
        return Err(io::Error::other("invalid HTTP status"));
    };
    if !(200..300).contains(&code) {
        return Err(io::Error::other(format!("HTTP {code}")));
    }
    let mut length = None;
    let mut chunked = false;
    loop {
        let header = line(&mut reader, &mut budget, deadline)?;
        if header == "\r\n" {
            break;
        }
        let Some((name, value)) = header.split_once(':') else {
            return Err(io::Error::other("invalid HTTP header"));
        };
        if name.eq_ignore_ascii_case("content-length") {
            let parsed = value.trim().parse::<usize>().map_err(io::Error::other)?;
            if length.is_some_and(|old| old != parsed) {
                return Err(io::Error::other("conflicting Content-Length"));
            }
            length = Some(parsed);
        }
        if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.trim().eq_ignore_ascii_case("chunked");
            if !chunked {
                return Err(io::Error::other("unsupported Transfer-Encoding"));
            }
        }
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            let header = line(&mut reader, &mut budget, deadline)?;
            let size = usize::from_str_radix(header.trim().split(';').next().unwrap_or(""), 16)
                .map_err(io::Error::other)?;
            if size > BODY_LIMIT - body.len() {
                return Err(io::Error::other("HTTP body exceeds 8 MiB"));
            }
            if size == 0 {
                while line(&mut reader, &mut budget, deadline)? != "\r\n" {}
                break;
            }
            let start = body.len();
            body.resize(start + size, 0);
            remaining(deadline)?;
            reader.read_exact(&mut body[start..])?;
            let mut crlf = [0; 2];
            reader.read_exact(&mut crlf)?;
            if crlf != *b"\r\n" {
                return Err(io::Error::other("invalid HTTP chunk terminator"));
            }
        }
    } else if let Some(length) = length {
        if length > BODY_LIMIT {
            return Err(io::Error::other("HTTP body exceeds 8 MiB"));
        }
        body.resize(length, 0);
        remaining(deadline)?;
        reader.read_exact(&mut body)?;
    } else {
        reader
            .take((BODY_LIMIT + 1) as u64)
            .read_to_end(&mut body)?;
        if body.len() > BODY_LIMIT {
            return Err(io::Error::other("HTTP body exceeds 8 MiB"));
        }
    }
    remaining(deadline)?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Exchange(Cursor<Vec<u8>>);
    impl Read for Exchange {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl Write for Exchange {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn exchange(bytes: &[u8]) -> io::Result<String> {
        http_exchange(
            Exchange(Cursor::new(bytes.to_vec())),
            "docker",
            "/metrics",
            Instant::now() + Duration::from_secs(1),
        )
    }
    #[test]
    fn docker_exchange_connects_and_preserves_http_framing() {
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docker.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            assert_eq!(request, "GET /containers/json HTTP/1.1\r\n");
            loop {
                let mut header = String::new();
                assert_ne!(reader.read_line(&mut header).unwrap(), 0);
                if header == "\r\n" {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]")
                .unwrap();
        });
        let response = docker_exchange(
            &path,
            "/containers/json",
            Instant::now() + Duration::from_secs(1),
        );
        server.join().unwrap();
        assert_eq!(response.unwrap(), "[]");
        assert_eq!(
            unix_connect(
                &dir.path().join("missing.sock"),
                Instant::now() + Duration::from_secs(1)
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn docker_connect_full_backlog_obeys_deadline() {
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docker.sock");
        let listener = UnixListener::bind(&path).unwrap();
        // SAFETY: the descriptor belongs to a live listener; a zero backlog is valid.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _queued = UnixStream::connect(&path).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            listener.accept().unwrap();
        });
        let start = Instant::now();
        let result = docker_exchange(&path, "/containers/json", start + Duration::from_millis(50));
        let elapsed = start.elapsed();
        release.join().unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(elapsed < Duration::from_millis(250), "{elapsed:?}");
    }

    #[test]
    fn nvme_command_layout() {
        assert_eq!(std::mem::size_of::<NvmeAdminCmd>(), 72);
    }
    #[test]
    fn http_chunked_and_fixed_and_eof() {
        assert_eq!(exchange(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4;foo=bar\r\nWiki\r\n5\r\npedia\r\n0\r\nTrailer: yes\r\n\r\n").unwrap(), "Wikipedia");
        assert_eq!(
            exchange(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabcignored").unwrap(),
            "abc"
        );
        assert_eq!(exchange(b"HTTP/1.0 200 OK\r\n\r\nabc").unwrap(), "abc");
        assert!(
            exchange(b"HTTP/1.1 500 Error\r\n\r\n")
                .unwrap_err()
                .to_string()
                .contains("HTTP 500")
        );
        assert!(exchange(b"HTTP/1.1 200 OK\r\nContent-Length: 8388609\r\n\r\n").is_err());
        assert!(
            exchange(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n800001\r\n").is_err()
        );
        assert!(exchange(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabc").is_err());
    }
    #[test]
    fn expired_deadline() {
        let error = http_exchange(
            Exchange(Cursor::new(Vec::new())),
            "docker",
            "/",
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
