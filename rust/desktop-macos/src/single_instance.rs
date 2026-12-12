#![forbid(unsafe_code)]

use rustix::fs::{open, Mode, OFlags};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub const LOCK_FILE: &str = "morrow-instance.lock";
pub const HANDOFF_FILE: &str = "morrow-instance.handoff";
const MAX_HANDOFF_FILE_BYTES: u64 = 1024;
const MAX_HANDOFF_WIRE_BYTES: usize = 4096;
const MAX_HANDOFF_ARGS: usize = 16;
const MAX_ARG_BYTES: usize = 2048;

struct SecretBuf(Vec<u8>);

impl Drop for SecretBuf {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

pub enum AcquireOutcome {
    Primary(SingleInstanceGuard),
    SecondaryForwarded,
}

pub struct SingleInstanceGuard {
    lock_file: Option<File>,
    handoff_path: PathBuf,
    port: u16,
    shutdown: Arc<AtomicBool>,
    listener_thread: Option<JoinHandle<()>>,
}

impl SingleInstanceGuard {
    #[allow(dead_code)]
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
        // Release flock by dropping the open file descriptor without unlinking
        // morrow-instance.lock, avoiding the Unix flock+unlink inode race.
        drop(self.lock_file.take());
    }
}

pub fn random_hex(num_bytes: usize) -> io::Result<String> {
    if num_bytes == 0 || num_bytes > 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid random byte count",
        ));
    }
    let fd = open(
        "/dev/urandom",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut file = File::from(fd);
    let mut raw = SecretBuf(vec![0u8; num_bytes]);
    file.read_exact(&mut raw.0)?;
    let mut hex = String::with_capacity(num_bytes * 2);
    for byte in &raw.0 {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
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
    Ok(())
}

fn try_open_exclusive_lock(lock_path: &Path) -> io::Result<Option<File>> {
    if let Ok(meta) = fs::symlink_metadata(lock_path) {
        if meta.file_type().is_symlink()
            || !meta.file_type().is_file()
            || meta.nlink() != 1
            || (meta.mode() & 0o077) != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Instance lock file must be a private single-link regular file",
            ));
        }
    }

    let fd = open(
        lock_path,
        OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )?;
    let file = File::from(fd);
    let fmeta = file.metadata()?;
    if !fmeta.is_file() || fmeta.nlink() != 1 || (fmeta.mode() & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Instance lock file must be a private single-link regular file",
        ));
    }

    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

fn write_handoff_file(profile_dir: &Path, port: u16, token: &str) -> io::Result<PathBuf> {
    let dest = profile_dir.join(HANDOFF_FILE);
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Handoff file cannot be a symlink, directory, or hard link",
            ));
        }
    }
    let tmp = profile_dir.join(format!("{HANDOFF_FILE}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let payload = SecretBuf(
        serde_json::to_vec(&json!({
            "port": port,
            "token": token,
            "pid": std::process::id(),
        }))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
    );
    let fd = open(
        &tmp,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )?;
    let mut file = File::from(fd);
    let fmeta = file.metadata()?;
    if !fmeta.is_file() || fmeta.nlink() != 1 || (fmeta.mode() & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Temporary handoff file has invalid metadata",
        ));
    }
    file.write_all(&payload.0)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &dest)?;
    Ok(dest)
}

fn read_handoff_record(profile_dir: &Path) -> io::Result<(u16, SecretBuf, Option<u32>)> {
    validate_dir(profile_dir)?;
    let path = profile_dir.join(HANDOFF_FILE);
    let meta = fs::symlink_metadata(&path)?;
    if meta.file_type().is_symlink()
        || !meta.file_type().is_file()
        || meta.nlink() != 1
        || (meta.mode() & 0o077) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe handoff file metadata or permissions",
        ));
    }

    let fd = open(
        &path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = File::from(fd);
    let fmeta = file.metadata()?;
    if !fmeta.is_file()
        || fmeta.nlink() != 1
        || (fmeta.mode() & 0o077) != 0
        || fmeta.len() == 0
        || fmeta.len() > MAX_HANDOFF_FILE_BYTES
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Handoff file metadata or size out of bounds",
        ));
    }
    let mut raw = SecretBuf(Vec::new());
    file.take(MAX_HANDOFF_FILE_BYTES + 1)
        .read_to_end(&mut raw.0)?;
    let parsed: Value = serde_json::from_slice(&raw.0)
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
    let pid = parsed["pid"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&p| p > 1);
    Ok((port, SecretBuf(token.as_bytes().to_vec()), pid))
}

fn read_handoff_file(profile_dir: &Path) -> io::Result<(u16, SecretBuf)> {
    let (port, token, _) = read_handoff_record(profile_dir)?;
    Ok((port, token))
}

pub fn read_handoff_pid(profile_dir: &Path) -> io::Result<Option<u32>> {
    match read_handoff_record(profile_dir) {
        Ok((_, _, pid)) => Ok(pid),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn open_existing_lock_for_probe(lock_path: &Path) -> io::Result<Option<File>> {
    let lmeta = match fs::symlink_metadata(lock_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if lmeta.file_type().is_symlink()
        || !lmeta.file_type().is_file()
        || lmeta.nlink() != 1
        || (lmeta.mode() & 0o077) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Instance lock file must be a private single-link regular file",
        ));
    }
    let fd = open(
        lock_path,
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = File::from(fd);
    let fmeta = file.metadata()?;
    if !fmeta.is_file()
        || fmeta.nlink() != 1
        || (fmeta.mode() & 0o077) != 0
        || fmeta.dev() != lmeta.dev()
        || fmeta.ino() != lmeta.ino()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Instance lock file identity mismatch",
        ));
    }
    Ok(Some(file))
}

pub fn is_instance_lock_free(profile_dir: &Path) -> io::Result<bool> {
    validate_dir(profile_dir)?;
    let lock_path = profile_dir.join(LOCK_FILE);
    let Some(file) = open_existing_lock_for_probe(&lock_path)? else {
        return Ok(true);
    };
    match file.try_lock() {
        Ok(()) => {
            drop(file);
            Ok(true)
        }
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

pub fn wait_for_instance_lock_released(profile_dir: &Path, timeout: Duration) -> io::Result<bool> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if is_instance_lock_free(profile_dir)? {
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return is_instance_lock_free(profile_dir);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub fn remove_stale_handoff_if_lock_free(profile_dir: &Path) -> io::Result<bool> {
    if !is_instance_lock_free(profile_dir)? {
        return Ok(false);
    }
    let handoff_path = profile_dir.join(HANDOFF_FILE);
    let meta = match fs::symlink_metadata(&handoff_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink()
        || !meta.file_type().is_file()
        || meta.nlink() != 1
        || (meta.mode() & 0o077) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe stale handoff file metadata or permissions",
        ));
    }
    fs::remove_file(&handoff_path)?;
    Ok(true)
}

fn parse_handoff_request(line: &str, expected_token: &[u8]) -> Option<Vec<String>> {
    let parsed: Value = serde_json::from_str(line.trim_end_matches(['\r', '\n'])).ok()?;
    let token = parsed.get("token")?.as_str()?;
    if !constant_time_eq(token.as_bytes(), expected_token) {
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

fn handle_client<F>(mut stream: TcpStream, expected_token: &[u8], on_args: &F)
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
    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned);
    let mut line_bytes = SecretBuf(Vec::new());
    let mut limited = (&mut reader).take((MAX_HANDOFF_WIRE_BYTES + 1) as u64);
    if limited.read_until(b'\n', &mut line_bytes.0).is_err()
        || line_bytes.0.len() > MAX_HANDOFF_WIRE_BYTES
    {
        let _ = stream.write_all(b"ERR\n");
        return;
    }
    let Ok(line) = std::str::from_utf8(&line_bytes.0) else {
        let _ = stream.write_all(b"ERR\n");
        return;
    };
    if let Some(args) = parse_handoff_request(line, expected_token) {
        on_args(args);
        let _ = stream.write_all(b"OK\n");
    } else {
        let _ = stream.write_all(b"ERR\n");
    }
}

fn try_forward_handoff(profile_dir: &Path, args: &[String]) -> io::Result<()> {
    let (port, token_buf) = read_handoff_file(profile_dir)?;
    let token = std::str::from_utf8(&token_buf.0)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid handoff token"))?;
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
    let payload = SecretBuf(
        serde_json::to_vec(&json!({ "token": token, "args": capped_args }))
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
    );
    stream.write_all(&payload.0)?;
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
        let token_hex = random_hex(32)?;
        let token_bytes = SecretBuf(token_hex.into_bytes());
        let token_str = std::str::from_utf8(&token_bytes.0)
            .map_err(|_| io::Error::other("Invalid hex token"))?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let handoff_path = write_handoff_file(profile_dir, port, token_str)?;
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
                    handle_client(stream, &token_bytes.0, &on_second_instance);
                }
            }
        });
        return Ok(AcquireOutcome::Primary(SingleInstanceGuard {
            lock_file: Some(lock_file),
            handoff_path,
            port,
            shutdown,
            listener_thread: Some(listener_thread),
        }));
    }

    for attempt in 0..20 {
        match try_forward_handoff(profile_dir, args) {
            Ok(()) => return Ok(AcquireOutcome::SecondaryForwarded),
            Err(_) if attempt < 19 => thread::sleep(Duration::from_millis(50)),
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn single_instance_lock_forwards_urls_and_cleans_handoff_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel::<Vec<String>>();

        let primary = match acquire_or_handoff(dir.path(), &[], move |urls| {
            let _ = tx.send(urls);
        })
        .unwrap()
        {
            AcquireOutcome::Primary(guard) => guard,
            AcquireOutcome::SecondaryForwarded => panic!("Expected primary outcome"),
        };

        let handoff_meta = fs::symlink_metadata(dir.path().join(HANDOFF_FILE)).unwrap();
        assert_eq!(handoff_meta.mode() & 0o777, 0o600);
        let lock_meta = fs::symlink_metadata(dir.path().join(LOCK_FILE)).unwrap();
        assert_eq!(lock_meta.mode() & 0o777, 0o600);

        let url = "morrow-message://open/v1/test-payload".to_owned();
        let secondary = acquire_or_handoff(dir.path(), std::slice::from_ref(&url), |_| {}).unwrap();
        assert!(matches!(secondary, AcquireOutcome::SecondaryForwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), vec![url]);

        let port = primary.port();
        let mut bad_conn = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        bad_conn
            .write_all(b"{\"token\":\"0000\",\"args\":[]}\n")
            .unwrap();
        bad_conn.flush().unwrap();
        let mut reply = String::new();
        BufReader::new(bad_conn).read_line(&mut reply).unwrap();
        assert_eq!(reply.trim(), "ERR");

        drop(primary);
        assert!(!dir.path().join(HANDOFF_FILE).exists());

        let reacquired = acquire_or_handoff(dir.path(), &[], |_| {}).unwrap();
        assert!(matches!(reacquired, AcquireOutcome::Primary(_)));
    }

    #[test]
    fn single_instance_rejects_symlink_lock_and_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        fs::write(&target, "x").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(LOCK_FILE)).unwrap();
        assert!(acquire_or_handoff(dir.path(), &[], |_| {}).is_err());

        fs::remove_file(dir.path().join(LOCK_FILE)).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(HANDOFF_FILE)).unwrap();
        assert!(acquire_or_handoff(dir.path(), &[], |_| {}).is_err());
    }

    #[test]
    fn random_hex_and_constant_time_eq_behave_accurately() {
        let a = random_hex(32).unwrap();
        let b = random_hex(32).unwrap();
        assert_eq!(a.len(), 64);
        assert_eq!(b.len(), 64);
        assert_ne!(a, b);
        assert!(constant_time_eq(a.as_bytes(), a.as_bytes()));
        assert!(!constant_time_eq(a.as_bytes(), b.as_bytes()));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn instance_lock_probe_and_stale_handoff_cleanup_respect_active_lock() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_instance_lock_free(dir.path()).unwrap());
        assert!(!dir.path().join(LOCK_FILE).exists());

        let guard = match acquire_or_handoff(dir.path(), &[], |_| {}).unwrap() {
            AcquireOutcome::Primary(guard) => guard,
            AcquireOutcome::SecondaryForwarded => panic!("Expected primary outcome"),
        };

        assert_eq!(read_handoff_pid(dir.path()).unwrap(), Some(std::process::id()));
        assert!(!is_instance_lock_free(dir.path()).unwrap());
        assert!(!wait_for_instance_lock_released(dir.path(), Duration::from_millis(120)).unwrap());
        assert!(!remove_stale_handoff_if_lock_free(dir.path()).unwrap());
        assert!(dir.path().join(HANDOFF_FILE).exists());

        // Simulate abrupt death leaving morrow-instance.handoff behind while releasing lock.
        let mut guard = guard;
        let lock_file = guard.lock_file.take();
        let handoff_path = guard.handoff_path.clone();
        guard.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, guard.port)),
            Duration::from_millis(200),
        );
        if let Some(handle) = guard.listener_thread.take() {
            let _ = handle.join();
        }
        std::mem::forget(guard);
        drop(lock_file);

        assert!(handoff_path.exists());
        assert!(wait_for_instance_lock_released(dir.path(), Duration::from_millis(250)).unwrap());
        assert!(remove_stale_handoff_if_lock_free(dir.path()).unwrap());
        assert!(!handoff_path.exists());
    }
}
