#![forbid(unsafe_code)]

use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Component, Path, PathBuf},
};

use morrow_desktop_runtime::live_core::{
    is_allowed_readable_file, scan_startup_recovery, ClipboardOutput, ExternalUrlOutput, LiveCore,
    MemorySandboxSecrets, PlatformEffects, RecoveryScan,
};
use morrow_ipc_dispatcher::session::WindowKey;
use morrow_secrets_store::{StoreError, StoreErrorKind, SERVICE as SECRETS_SERVICE};
use serde_json::{json, Value};

#[cfg_attr(not(windows), allow(unused_imports))]
pub use morrow_desktop_runtime::live_core::{
    receipt_render_script_blocked, WindowKind, LOCAL_LINK_UNAVAILABLE,
};

pub trait ClipboardSink {
    fn write_text(&mut self, text: &str) -> Result<(), String>;
    fn smoke_text(&self) -> Option<&str> {
        None
    }
}

#[derive(Default)]
pub struct MemoryClipboardSink {
    last_text: Option<String>,
}

impl ClipboardSink for MemoryClipboardSink {
    fn write_text(&mut self, text: &str) -> Result<(), String> {
        self.last_text = Some(text.to_owned());
        Ok(())
    }

    fn smoke_text(&self) -> Option<&str> {
        self.last_text.as_deref()
    }
}

pub trait ExternalUrlSink {
    fn open_url(&mut self, url: &str) -> Result<(), String>;
    fn is_native(&self) -> bool {
        false
    }
    fn smoke_urls(&self) -> &[String] {
        &[]
    }
}

#[derive(Default)]
pub struct MemoryExternalUrlSink {
    urls: Vec<String>,
}

impl ExternalUrlSink for MemoryExternalUrlSink {
    fn open_url(&mut self, url: &str) -> Result<(), String> {
        self.urls.push(url.to_owned());
        Ok(())
    }

    fn smoke_urls(&self) -> &[String] {
        &self.urls
    }
}

pub trait ProtocolRegistrar {
    fn ensure_registered(&mut self) -> Result<(), String>;
}

#[derive(Default)]
pub struct NoopProtocolRegistrar;

impl ProtocolRegistrar for NoopProtocolRegistrar {
    fn ensure_registered(&mut self) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Default)]
pub struct SandboxSecretStore {
    memory: MemorySandboxSecrets,
}

impl SandboxSecretStore {
    pub fn validate_isolated_dir(dir: &Path) -> Result<(), StoreError> {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let forbidden = PathBuf::from(local_app_data)
                .join(SECRETS_SERVICE)
                .join("secrets");
            if dir == forbidden || dir.starts_with(&forbidden) {
                return Err(StoreError::new(
                    StoreErrorKind::UnsafePath,
                    "Sandboxed launcher cannot access default user secrets directory",
                ));
            }
        }
        Ok(())
    }

    pub fn status(&self) -> Value {
        json!({
            "mode": "memory",
            "sandboxed": true,
            "defaultAppDataSecretsForbidden": true,
            "legacyDpapiReadOnly": true,
        })
    }
}

pub struct WindowsEffects {
    clipboard: Box<dyn ClipboardSink>,
    external_urls: Box<dyn ExternalUrlSink>,
    protocol_registrar: Box<dyn ProtocolRegistrar>,
    secret_store: SandboxSecretStore,
}

impl Default for WindowsEffects {
    fn default() -> Self {
        Self {
            clipboard: Box::new(MemoryClipboardSink::default()),
            external_urls: Box::new(MemoryExternalUrlSink::default()),
            protocol_registrar: Box::new(NoopProtocolRegistrar),
            secret_store: SandboxSecretStore::default(),
        }
    }
}

impl PlatformEffects for WindowsEffects {
    fn platform_tag(&self) -> &'static str {
        "win32"
    }

    fn update_nonce_prefix(&self) -> &'static str {
        "win-upd"
    }

    fn manual_update_message(&self) -> &'static str {
        "Sandbox updater cannot open external browsers. Use a verified manual release installation."
    }

    fn write_clipboard(&mut self, text: &str) -> Result<ClipboardOutput, String> {
        self.clipboard.write_text(text)?;
        Ok(ClipboardOutput::InMemory)
    }

    fn smoke_clipboard_text(&self) -> Option<&str> {
        self.clipboard.smoke_text()
    }

    fn open_external_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String> {
        let validated = morrow_ipc_dispatcher::spoke::validate_external_url(url)?;
        self.external_urls.open_url(validated)?;
        if self.external_urls.is_native() {
            Ok(ExternalUrlOutput::Launched)
        } else {
            Ok(ExternalUrlOutput::Recorded)
        }
    }

    fn smoke_external_urls(&self) -> &[String] {
        self.external_urls.smoke_urls()
    }

    fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
        let dir = validate_profile_dir(directory)?;
        SandboxSecretStore::validate_isolated_dir(&dir)
            .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;
        Ok(dir)
    }

    fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
        open_regular_profile_file(directory, filename)
    }

    fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
        self.secret_store.memory.get_raw(account)
    }

    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
        self.secret_store.memory.set_raw(account, secret_json)
    }

    fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
        self.secret_store.memory.delete_raw(account)
    }

    fn secrets_service(&self) -> &str {
        SECRETS_SERVICE
    }

    fn secrets_status(&self) -> Value {
        self.secret_store.status()
    }

    fn startup_recovery(&self, directory: &Path) -> RecoveryScan {
        let clean = strip_windows_verbatim(
            fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf()),
        );
        scan_startup_recovery(&clean, self.platform_tag())
    }

    fn ensure_protocol_registered(&mut self) -> Result<(), String> {
        self.protocol_registrar.ensure_registered()
    }
}

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(raw) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        if !raw.starts_with("UNC\\") {
            return PathBuf::from(raw);
        }
    }
    path
}

fn validate_profile_dir(directory: &Path) -> io::Result<PathBuf> {
    let temp: PathBuf = std::env::temp_dir().components().collect();
    let temp_canon = fs::canonicalize(&temp).unwrap_or_else(|_| temp.clone());
    let temp_canon_plain = strip_windows_verbatim(temp_canon.clone());
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "--live-profile requires an existing morrow-dev-profile-* direct child of the OS temporary directory",
        )
    };
    if directory
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(invalid());
    }
    let name = [
        temp.as_path(),
        temp_canon.as_path(),
        temp_canon_plain.as_path(),
    ]
    .into_iter()
    .find_map(|base| {
        let mut parts = directory.strip_prefix(base).ok()?.components();
        match (parts.next(), parts.next()) {
            (Some(Component::Normal(name)), None) if base.is_absolute() => name.to_str(),
            _ => None,
        }
    })
    .ok_or_else(invalid)?;
    if !name
        .strip_prefix("morrow-dev-profile-")
        .is_some_and(|suffix| !suffix.is_empty())
        || name.contains(['\0', ':'])
        || name.ends_with(['.', ' '])
    {
        return Err(invalid());
    }
    let meta = fs::symlink_metadata(directory)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(invalid());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid());
        }
    }
    Ok(directory.to_path_buf())
}

#[cfg(windows)]
fn open_regular_profile_file(directory: &Path, filename: &str) -> io::Result<File> {
    use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt};
    use cap_std::fs::{Dir, MetadataExt as _, OpenOptions as CapOpenOptions, OpenOptionsExt as _};
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    if !is_allowed_readable_file(filename) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid profile file",
        ));
    }
    let dir_file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(directory)?;
    let dir_meta = dir_file.metadata()?;
    if !dir_meta.is_dir() || dir_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular directory without reparse points",
        ));
    }
    let dir = Dir::from_std_file(dir_file);
    let file = dir.open_with(
        filename,
        CapOpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .follow(FollowSymlinks::No)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT),
    )?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || metadata.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular file without extra links",
        ));
    }
    Ok(file.into_std())
}

#[cfg(not(windows))]
fn open_regular_profile_file(directory: &Path, filename: &str) -> io::Result<File> {
    if !is_allowed_readable_file(filename) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid profile file",
        ));
    }
    let dir_meta = fs::symlink_metadata(directory)?;
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular directory without links",
        ));
    }
    let path = directory.join(filename);
    let link_meta = fs::symlink_metadata(&path)?;
    if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular file without extra links",
        ));
    }
    let file = OpenOptions::new().read(true).open(&path)?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    let extra_links = {
        use std::os::unix::fs::MetadataExt as _;
        metadata.nlink() != 1
    };
    #[cfg(not(unix))]
    let extra_links = false;
    if !metadata.is_file() || extra_links {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Live profile requires a regular file without extra links",
        ));
    }
    Ok(file)
}

pub struct LiveProfile {
    core: LiveCore<WindowsEffects>,
}

impl LiveProfile {
    pub fn new(directory: PathBuf) -> io::Result<Self> {
        Ok(Self {
            core: LiveCore::new(directory, WindowsEffects::default())?,
        })
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn directory(&self) -> &Path {
        self.core.directory()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_clipboard_sink(&mut self, sink: Box<dyn ClipboardSink>) {
        self.core.effects.clipboard = sink;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_protocol_registrar(&mut self, registrar: Box<dyn ProtocolRegistrar>) {
        self.core.effects.protocol_registrar = registrar;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn smoke_clipboard_text(&self) -> Option<&str> {
        self.core.smoke_clipboard_text()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_external_url_sink(&mut self, sink: Box<dyn ExternalUrlSink>) {
        self.core.effects.external_urls = sink;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn smoke_external_urls(&self) -> &[String] {
        self.core.smoke_external_urls()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn last_link_notice(&self) -> Option<&str> {
        self.core.last_link_notice()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn sandbox_status(&self) -> Value {
        self.core.sandbox_status()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn seed_smoke_update_ready(&mut self, version: &str) {
        self.core.seed_smoke_update_ready(version);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn counts(&self) -> usize {
        self.core.counts()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn close_reader(&mut self) {
        self.core.close_reader();
        self.core.session.close_window(WindowKey::Reader(1));
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn place_window(
        &self,
        kind: WindowKind,
        width: f64,
        height: f64,
        displays: &Value,
    ) -> Value {
        self.core.place_window(kind, width, height, displays)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn save_window_state(&self, kind: WindowKind, patch: &Value) -> Value {
        self.core.save_window_state(kind, patch)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn prepare_receipt_pdf(
        &mut self,
        account_id: &str,
        email_id: &str,
        presentation: &str,
    ) -> Value {
        self.core
            .prepare_receipt_pdf(account_id, email_id, presentation)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn start_receipt_preview(&mut self, byte_len: usize) -> Value {
        self.core.start_receipt_preview(byte_len)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn cancel_receipt_preview(&mut self) {
        self.core.cancel_receipt_preview();
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn reply_for_key(&mut self, key: WindowKey, body: &Value) -> Value {
        self.core.reply_for_key(key, body)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn drain_all_events(&mut self) -> Vec<(WindowKey, Vec<Value>)> {
        self.core.session.drain_all()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn close_window(&mut self, key: WindowKey) -> bool {
        self.core.session.close_window(key)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn open_local_message_link(&mut self, link: Option<&str>) -> Result<Value, &'static str> {
        self.core.open_local_message_link(link)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_desktop_runtime::live_core::MAIL_DB;
    use rusqlite::Connection;
    use std::io::Write;

    fn temp_profile() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap()
    }

    #[test]
    fn windows_protocol_registration_preserves_external_handlers() {
        use crate::windows_protocol::{
            register_message_link_protocol, ProtocolRegistry, RegistryHive,
            PROTOCOL_COMMAND_SUBKEY, PROTOCOL_REGISTER_ERROR, PROTOCOL_SUBKEY,
        };

        #[derive(Default)]
        struct MockRegistry {
            hkcu_cmd: Option<String>,
            hkcu_url_proto: bool,
            hklm_cmd: Option<String>,
            writes: usize,
        }

        impl ProtocolRegistry for MockRegistry {
            fn read_default_string(
                &self,
                hive: RegistryHive,
                subkey: &str,
            ) -> Result<Option<String>, String> {
                if subkey != PROTOCOL_COMMAND_SUBKEY {
                    return Ok(None);
                }
                Ok(match hive {
                    RegistryHive::CurrentUser => self.hkcu_cmd.clone(),
                    RegistryHive::LocalMachine => self.hklm_cmd.clone(),
                })
            }

            fn has_url_protocol(&self, hive: RegistryHive, subkey: &str) -> Result<bool, String> {
                Ok(hive == RegistryHive::CurrentUser
                    && subkey == PROTOCOL_SUBKEY
                    && self.hkcu_url_proto)
            }

            fn write_protocol_handler(
                &mut self,
                _protocol_subkey: &str,
                _command_subkey: &str,
                _description: &str,
                command: &str,
            ) -> Result<(), String> {
                self.hkcu_cmd = Some(command.to_owned());
                self.hkcu_url_proto = true;
                self.writes += 1;
                Ok(())
            }
        }

        let our_exe = Path::new(r"C:\Apps\MorrowMail\morrow-desktop-windows.exe");
        let mut reg = MockRegistry::default();
        assert_eq!(
            register_message_link_protocol(&mut reg, our_exe, None),
            Ok(())
        );
        let mut ext = MockRegistry {
            hkcu_cmd: Some(r#""C:\OtherApp\other.exe" "%1""#.to_owned()),
            hkcu_url_proto: true,
            ..MockRegistry::default()
        };
        assert_eq!(
            register_message_link_protocol(&mut ext, our_exe, None),
            Err(PROTOCOL_REGISTER_ERROR)
        );
    }

    #[test]
    fn single_instance_lock_and_loopback_bearer_handoff() {
        use crate::single_instance::{
            acquire_or_handoff, extract_message_link_args, AcquireOutcome, HANDOFF_FILE,
        };
        use std::io::{BufRead, BufReader};
        use std::net::{Ipv4Addr, SocketAddr, TcpStream};
        use std::sync::{mpsc, Arc, Mutex};
        use std::time::Duration;

        let dir = temp_profile();
        let (tx, rx) = mpsc::channel();
        let tx = Arc::new(Mutex::new(tx));
        let guard = match acquire_or_handoff(dir.path(), &[], move |args| {
            let _ = tx.lock().unwrap().send(args);
        })
        .unwrap()
        {
            AcquireOutcome::Primary(guard) => guard,
            AcquireOutcome::SecondaryForwarded => panic!("expected primary"),
        };

        let mut bad_stream = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, guard.port())),
            Duration::from_secs(1),
        )
        .unwrap();
        bad_stream
            .write_all(b"{\"token\":\"0000000000000000000000000000000000000000000000000000000000000000\",\"args\":[\"morrow-message://open/v1/abc\"]}\n")
            .unwrap();
        let mut resp = String::new();
        BufReader::new(bad_stream).read_line(&mut resp).unwrap();
        assert_eq!(resp.trim(), "ERR");
        assert!(rx.try_recv().is_err());

        let link = "morrow-message://open/v1/abc";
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
        drop(guard);
        assert!(!dir.path().join(HANDOFF_FILE).exists());
    }

    #[test]
    fn windows_live_adapter_wires_shared_core_and_journal_recovery() {
        let dir = temp_profile();
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);",
        )
        .unwrap();
        let live = LiveProfile::new(dir.path().to_owned()).unwrap();
        assert_eq!(live.sandbox_status()["secrets"]["mode"], "memory");
        assert_eq!(live.sandbox_status()["updater"]["platform"], "win32");
    }

    #[test]
    fn windows_external_url_fence_records_valid_urls_in_memory_without_spawning() {
        let dir = temp_profile();
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);",
        )
        .unwrap();
        let mut live = LiveProfile::new(dir.path().to_owned()).unwrap();
        let mut effects = WindowsEffects::default();
        assert_eq!(
            effects.open_external_url("https://accounts.google.com/o/oauth2/auth"),
            Ok(ExternalUrlOutput::Recorded)
        );
        assert!(effects.open_external_url("javascript:alert(1)").is_err());
        assert!(effects.open_external_url("http://example.com/bad").is_err());
        assert_eq!(
            effects.smoke_external_urls(),
            ["https://accounts.google.com/o/oauth2/auth"]
        );
        live.set_external_url_sink(Box::new(MemoryExternalUrlSink::default()));
        assert!(live.smoke_external_urls().is_empty());

        struct NativeMockSink(Vec<String>);
        impl ExternalUrlSink for NativeMockSink {
            fn open_url(&mut self, url: &str) -> Result<(), String> {
                if !url.starts_with("https://") {
                    return Err("https required".to_owned());
                }
                self.0.push(url.to_owned());
                Ok(())
            }
            fn is_native(&self) -> bool {
                true
            }
        }
        effects.external_urls = Box::new(NativeMockSink(Vec::new()));
        assert!(effects
            .open_external_url("http://127.0.0.1:4321/callback?code=1")
            .is_err());
        assert_eq!(
            effects.open_external_url("https://auth.openai.com/oauth/authorize"),
            Ok(ExternalUrlOutput::Launched)
        );
    }
}
