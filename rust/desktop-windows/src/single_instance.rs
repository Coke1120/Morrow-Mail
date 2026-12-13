use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub const LOCK_FILE: &str = "morrow-instance.lock";
pub const HANDOFF_FILE: &str = "morrow-instance.handoff";
const MAX_HANDOFF_FILE_BYTES: u64 = 1024;
const MAX_HANDOFF_WIRE_BYTES: usize = 4096;
const MAX_HANDOFF_ARGS: usize = 16;
const MAX_ARG_BYTES: usize = 2048;

pub enum AcquireOutcome {
    Primary(SingleInstanceGuard),
    SecondaryForwarded,
}

pub struct SingleInstanceGuard {
    lock_file: Option<File>,
    lock_path: PathBuf,
    handoff_path: PathBuf,
    port: u16,
    shutdown: Arc<AtomicBool>,
    listener_thread: Option<JoinHandle<()>>,
}

impl SingleInstanceGuard {
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)),
            Duration::from_millis(200),
        );
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.handoff_path);
        drop(self.lock_file.take());
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn validate_dir(profile_dir: &Path) -> io::Result<()> {
    if profile_dir.as_os_str().is_empty()
        || profile_dir
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid profile directory for single-instance lock",
        ));
    }
    let meta = fs::symlink_metadata(profile_dir)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Profile directory must be a regular directory",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Profile directory cannot be a reparse point",
            ));
        }
    }
    Ok(())
}

fn try_open_exclusive_lock(lock_path: &Path) -> io::Result<Option<File>> {
    if let Ok(meta) = fs::symlink_metadata(lock_path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Instance lock file cannot be a symlink or directory",
            ));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Instance lock file cannot be a reparse point",
                ));
            }
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }

    let file = match opts.open(lock_path) {
        Ok(file) => file,
        #[cfg(windows)]
        Err(err) if err.raw_os_error() == Some(32) => return Ok(None), // ERROR_SHARING_VIOLATION
        Err(err) => return Err(err),
    };

    #[cfg(not(windows))]
    {
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(err)) => return Err(err),
        }
    }

    Ok(Some(file))
}

fn write_handoff_file(profile_dir: &Path, port: u16, token: &str) -> io::Result<PathBuf> {
    let dest = profile_dir.join(HANDOFF_FILE);
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Handoff file cannot be a symlink or directory",
            ));
        }
    }
    let tmp = profile_dir.join(format!("{HANDOFF_FILE}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let payload = Zeroizing::new(
        serde_json::to_vec(&json!({ "port": port, "token": token }))
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
    );
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(&payload)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &dest)?;
    Ok(dest)
}

fn read_handoff_file(profile_dir: &Path) -> io::Result<(u16, Zeroizing<String>)> {
    validate_dir(profile_dir)?;
    let path = profile_dir.join(HANDOFF_FILE);
    let meta = fs::symlink_metadata(&path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid handoff file type",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 || (meta.mode() & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unsafe handoff file permissions",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Handoff file cannot be a reparse point",
            ));
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts.open(&path)?;
    let fmeta = file.metadata()?;
    if !fmeta.is_file() || fmeta.len() == 0 || fmeta.len() > MAX_HANDOFF_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Handoff file size out of bounds",
        ));
    }
    let mut raw = Zeroizing::new(Vec::new());
    file.take(MAX_HANDOFF_FILE_BYTES + 1)
        .read_to_end(&mut raw)?;
    let parsed: Value = serde_json::from_slice(&raw)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let port = parsed["port"]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok())
        .filter(|&p| p > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid handoff port"))?;
    let token = parsed["token"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid handoff token"))?;
    Ok((port, Zeroizing::new(token.to_owned())))
}

fn generate_bearer_token() -> io::Result<Zeroizing<String>> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(&mut *bytes)
        .map_err(|err| io::Error::other(format!("Unable to generate instance token: {err}")))?;
    let mut hex = Zeroizing::new(String::with_capacity(64));
    for byte in bytes.iter() {
        use std::fmt::Write as _;
        let _ = write!(&mut *hex, "{byte:02x}");
    }
    Ok(hex)
}

fn parse_handoff_request(line: &str, expected_token: &str) -> Option<Vec<String>> {
    let parsed: Value = serde_json::from_str(line.trim_end_matches(['\r', '\n'])).ok()?;
    let token = parsed.get("token")?.as_str()?;
    if token.len() != expected_token.len()
        || !bool::from(token.as_bytes().ct_eq(expected_token.as_bytes()))
    {
        return None;
    }
    let raw_args = parsed.get("args")?.as_array()?;
    if raw_args.len() > MAX_HANDOFF_ARGS {
        return None;
    }
    let mut args = Vec::with_capacity(raw_args.len());
    for item in raw_args {
        let text = item.as_str()?;
        if text.len() > MAX_ARG_BYTES {
            return None;
        }
        args.push(text.to_owned());
    }
    Some(args)
}

fn handle_client<F>(stream: TcpStream, expected_token: &str, on_args: &F)
where
    F: Fn(Vec<String>),
{
    let Ok(peer) = stream.peer_addr() else {
        return;
    };
    if peer.ip() != Ipv4Addr::LOCALHOST {
        return;
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut reader = BufReader::new(stream);
    let mut line = Zeroizing::new(String::new());
    let read_result = {
        let mut limited = (&mut reader).take((MAX_HANDOFF_WIRE_BYTES + 1) as u64);
        limited.read_line(&mut line)
    };
    let mut stream = reader.into_inner();
    if read_result.is_err() || line.len() > MAX_HANDOFF_WIRE_BYTES {
        let _ = stream.write_all(b"ERR\n");
        return;
    }
    if let Some(args) = parse_handoff_request(&line, expected_token) {
        on_args(args);
        let _ = stream.write_all(b"OK\n");
    } else {
        let _ = stream.write_all(b"ERR\n");
    }
}

fn try_forward_handoff(profile_dir: &Path, args: &[String]) -> io::Result<()> {
    let (port, token) = read_handoff_file(profile_dir)?;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let capped_args: Vec<&str> = args
        .iter()
        .take(MAX_HANDOFF_ARGS)
        .filter(|s| s.len() <= MAX_ARG_BYTES)
        .map(String::as_str)
        .collect();
    let payload = Zeroizing::new(
        serde_json::to_string(&json!({ "token": token.as_str(), "args": capped_args }))
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
    );
    stream.write_all(payload.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut reply = String::new();
    BufReader::new(stream).take(64).read_line(&mut reply)?;
    if reply.trim() == "OK" {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Secondary instance handoff rejected",
        ))
    }
}

pub fn acquire_or_handoff<F>(
    profile_dir: &Path,
    args: &[String],
    on_second_instance: F,
) -> io::Result<AcquireOutcome>
where
    F: Fn(Vec<String>) + Send + 'static,
{
    validate_dir(profile_dir)?;
    let lock_path = profile_dir.join(LOCK_FILE);
    if let Some(lock_file) = try_open_exclusive_lock(&lock_path)? {
        let token = generate_bearer_token()?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let handoff_path = write_handoff_file(profile_dir, port, &token)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let listener_thread = thread::spawn(move || {
            for conn in listener.incoming() {
                if thread_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = conn {
                    if thread_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    handle_client(stream, &token, &on_second_instance);
                }
            }
        });
        return Ok(AcquireOutcome::Primary(SingleInstanceGuard {
            lock_file: Some(lock_file),
            lock_path,
            handoff_path,
            port,
            shutdown,
            listener_thread: Some(listener_thread),
        }));
    }

    for attempt in 0..10 {
        match try_forward_handoff(profile_dir, args) {
            Ok(()) => return Ok(AcquireOutcome::SecondaryForwarded),
            Err(_) if attempt < 9 => thread::sleep(Duration::from_millis(40)),
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

/// Extract `morrow-message:` link arguments using `host/main.js` semantics:
/// `None` if no link argument is present, `Some(Some(url))` for a single link,
/// or `Some(None)` if multiple `morrow-message:` arguments were supplied.
pub fn extract_message_link_args(args: &[String]) -> Option<Option<String>> {
    let mut candidates = args
        .iter()
        .filter(|value| value.to_ascii_lowercase().starts_with("morrow-message:"))
        .cloned();
    let first = candidates.next()?;
    if candidates.next().is_some() {
        Some(None)
    } else {
        Some(Some(first))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn listener_survives_abrupt_disconnect_and_malformed_handoff() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-win-si-")
            .tempdir()
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let guard = match acquire_or_handoff(dir.path(), &[], move |args| {
            let _ = tx.send(args);
        })
        .unwrap()
        {
            AcquireOutcome::Primary(guard) => guard,
            AcquireOutcome::SecondaryForwarded => panic!("expected primary"),
        };

        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, guard.port()));

        // 1. Abrupt connect + immediate drop (EOF without payload).
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1)).unwrap();
        drop(stream);

        // 2. Invalid UTF-8 bytes without newline + drop.
        {
            let mut bad_utf8 = TcpStream::connect_timeout(&addr, Duration::from_secs(1)).unwrap();
            let _ = bad_utf8.write_all(&[0xff, 0xfe, b'\n']);
            let mut reply = String::new();
            let _ = BufReader::new(bad_utf8).read_line(&mut reply);
            assert_eq!(reply.trim(), "ERR");
        }

        // 3. Oversized line (> MAX_HANDOFF_WIRE_BYTES) returns ERR without panicking listener.
        {
            let mut oversized = TcpStream::connect_timeout(&addr, Duration::from_secs(1)).unwrap();
            let payload = format!("{}\n", "a".repeat(MAX_HANDOFF_WIRE_BYTES + 16));
            let _ = oversized.write_all(payload.as_bytes());
            let mut reply = String::new();
            let _ = BufReader::new(oversized).read_line(&mut reply);
            assert_eq!(reply.trim(), "ERR");
        }

        // 4. Subsequent valid handoff still succeeds because listener_thread remained alive.
        let link = "morrow-message://open/v1/survived";
        let outcome = acquire_or_handoff(dir.path(), &[link.to_owned()], |_| {
            panic!("secondary should not start listener")
        })
        .unwrap();
        assert!(matches!(outcome, AcquireOutcome::SecondaryForwarded));
        let received = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            extract_message_link_args(&received),
            Some(Some(link.to_owned()))
        );
    }
}
