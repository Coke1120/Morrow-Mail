#![forbid(unsafe_code)]

use std::{
    fs::{self, DirBuilder, File, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use morrow_desktop_runtime::{
    live_core::{
        is_allowed_readable_file, now_epoch_ms, scan_startup_recovery, ClipboardOutput,
        ExternalUrlOutput, LiveCore, MailNotificationRequest, MemorySandboxSecrets,
        NotificationDelivery, PlatformEffects, RecoveryScan,
    },
    paths::{
        resolve as resolve_runtime_paths, select_default_user_data_dir, Environment, Platform,
    },
};
use morrow_ipc_dispatcher::session::WindowKey;
#[cfg(test)]
use morrow_ipc_dispatcher::Window;
use morrow_secrets_store::{
    MacKeychainVaultStore, SecretKey, SecretStore, VaultRecord, MACOS_MASTER_KEY_SERVICE, SERVICE,
};
use serde_json::{json, Value};

pub use morrow_desktop_runtime::live_core::WindowKind;

pub enum ClipboardWrite {
    NativePasteboard(String),
    InMemory,
}

pub trait ClipboardSink {
    fn write_text(&mut self, text: &str) -> ClipboardWrite;
    fn read_smoke_text(&self) -> Option<&str>;
}

#[derive(Default)]
struct NativeClipboardSink;

impl ClipboardSink for NativeClipboardSink {
    fn write_text(&mut self, text: &str) -> ClipboardWrite {
        ClipboardWrite::NativePasteboard(text.to_owned())
    }

    fn read_smoke_text(&self) -> Option<&str> {
        None
    }
}

#[derive(Default)]
struct MemoryClipboardSink {
    text: Option<String>,
}

impl ClipboardSink for MemoryClipboardSink {
    fn write_text(&mut self, text: &str) -> ClipboardWrite {
        self.text = Some(text.to_owned());
        ClipboardWrite::InMemory
    }

    fn read_smoke_text(&self) -> Option<&str> {
        self.text.as_deref()
    }
}

enum LiveClipboard {
    Native(NativeClipboardSink),
    Memory(MemoryClipboardSink),
}

impl ClipboardSink for LiveClipboard {
    fn write_text(&mut self, text: &str) -> ClipboardWrite {
        match self {
            Self::Native(sink) => sink.write_text(text),
            Self::Memory(sink) => sink.write_text(text),
        }
    }

    fn read_smoke_text(&self) -> Option<&str> {
        match self {
            Self::Native(sink) => sink.read_smoke_text(),
            Self::Memory(sink) => sink.read_smoke_text(),
        }
    }
}

pub trait ExternalUrlSink {
    fn open_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String>;
    fn read_smoke_urls(&self) -> &[String];
}

#[derive(Default)]
struct PipeExternalUrlSink {
    pipe: Option<Arc<Mutex<Box<dyn io::Write + Send>>>>,
}

impl PipeExternalUrlSink {
    fn attach_pipe(&mut self, pipe: Arc<Mutex<Box<dyn io::Write + Send>>>) {
        self.pipe = Some(pipe);
    }
}

impl ExternalUrlSink for PipeExternalUrlSink {
    fn open_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String> {
        if !url.starts_with("https://") {
            return Err("Native macOS browser only opens https:// URLs".to_owned());
        }
        let pipe = self
            .pipe
            .as_ref()
            .ok_or_else(|| "Could not open external browser".to_owned())?;
        let frame = json!({
            "hostAction": "openExternalUrl",
            "url": url,
        })
        .to_string();
        let mut guard = pipe
            .lock()
            .map_err(|_| "Could not open external browser".to_owned())?;
        writeln!(guard, "{frame}").map_err(|_| "Could not open external browser".to_owned())?;
        guard
            .flush()
            .map_err(|_| "Could not open external browser".to_owned())?;
        Ok(ExternalUrlOutput::Launched)
    }

    fn read_smoke_urls(&self) -> &[String] {
        &[]
    }
}

#[derive(Default)]
struct MemoryExternalUrlSink {
    urls: Vec<String>,
}

impl ExternalUrlSink for MemoryExternalUrlSink {
    fn open_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String> {
        self.urls.push(url.to_owned());
        Ok(ExternalUrlOutput::Recorded)
    }

    fn read_smoke_urls(&self) -> &[String] {
        &self.urls
    }
}

enum LiveExternalUrl {
    Pipe(PipeExternalUrlSink),
    Memory(MemoryExternalUrlSink),
}

impl ExternalUrlSink for LiveExternalUrl {
    fn open_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String> {
        match self {
            Self::Pipe(sink) => sink.open_url(url),
            Self::Memory(sink) => sink.open_url(url),
        }
    }

    fn read_smoke_urls(&self) -> &[String] {
        match self {
            Self::Pipe(sink) => sink.read_smoke_urls(),
            Self::Memory(sink) => sink.read_smoke_urls(),
        }
    }
}

pub trait NotificationSink {
    fn is_supported(&self) -> bool;
    fn show(&mut self, request: &MailNotificationRequest) -> Result<NotificationDelivery, String>;
    fn read_smoke_notifications(&self) -> &[MailNotificationRequest];
}

#[derive(Default)]
struct PipeNotificationSink {
    pipe: Option<Arc<Mutex<Box<dyn io::Write + Send>>>>,
    supported: AtomicBool,
}

impl PipeNotificationSink {
    fn attach_pipe(&mut self, pipe: Arc<Mutex<Box<dyn io::Write + Send>>>) {
        self.pipe = Some(pipe);
    }

    fn set_supported(&self, supported: bool) {
        self.supported.store(supported, Ordering::Relaxed);
    }
}

impl NotificationSink for PipeNotificationSink {
    fn is_supported(&self) -> bool {
        self.supported.load(Ordering::Relaxed)
    }

    fn show(&mut self, request: &MailNotificationRequest) -> Result<NotificationDelivery, String> {
        if !self.is_supported() {
            return Ok(NotificationDelivery::Unsupported);
        }
        let pipe = self
            .pipe
            .as_ref()
            .ok_or_else(|| "Notification host pipe unavailable".to_owned())?;
        let frame = json!({
            "hostAction": "showNotification",
            "id": request.id,
            "title": request.title,
            "body": request.body,
        })
        .to_string();
        let mut guard = pipe
            .lock()
            .map_err(|_| "Notification host pipe poisoned".to_owned())?;
        writeln!(guard, "{frame}").map_err(|_| "Failed to write notification frame".to_owned())?;
        guard
            .flush()
            .map_err(|_| "Failed to flush notification frame".to_owned())?;
        Ok(NotificationDelivery::Dispatched)
    }

    fn read_smoke_notifications(&self) -> &[MailNotificationRequest] {
        &[]
    }
}

#[derive(Default)]
struct MemoryNotificationSink {
    notifications: Vec<MailNotificationRequest>,
}

impl NotificationSink for MemoryNotificationSink {
    fn is_supported(&self) -> bool {
        true
    }

    fn show(&mut self, request: &MailNotificationRequest) -> Result<NotificationDelivery, String> {
        self.notifications.push(request.clone());
        Ok(NotificationDelivery::Recorded)
    }

    fn read_smoke_notifications(&self) -> &[MailNotificationRequest] {
        &self.notifications
    }
}

enum LiveNotifications {
    Pipe(PipeNotificationSink),
    Memory(MemoryNotificationSink),
}

impl NotificationSink for LiveNotifications {
    fn is_supported(&self) -> bool {
        match self {
            Self::Pipe(sink) => sink.is_supported(),
            Self::Memory(sink) => sink.is_supported(),
        }
    }

    fn show(&mut self, request: &MailNotificationRequest) -> Result<NotificationDelivery, String> {
        match self {
            Self::Pipe(sink) => sink.show(request),
            Self::Memory(sink) => sink.show(request),
        }
    }

    fn read_smoke_notifications(&self) -> &[MailNotificationRequest] {
        match self {
            Self::Pipe(sink) => sink.read_smoke_notifications(),
            Self::Memory(sink) => sink.read_smoke_notifications(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProfileMode {
    SandboxedTemp,
    DefaultUser,
}

fn env_secrets_is_memory() -> bool {
    std::env::var("MORROW_MAIL_SECRETS").is_ok_and(|value| value.trim() == "memory")
}

enum MacOsSecrets {
    Memory(MemorySandboxSecrets),
    Vault(MacKeychainVaultStore),
}

pub struct MacOsEffects {
    profile_mode: ProfileMode,
    clipboard: LiveClipboard,
    external_urls: LiveExternalUrl,
    notifications: LiveNotifications,
    secrets: MacOsSecrets,
    window_pipe: Option<Arc<Mutex<Box<dyn io::Write + Send>>>>,
    reader_open: bool,
}

impl MacOsEffects {
    #[cfg(test)]
    fn new(smoke: bool, profile_dir: &Path) -> Self {
        Self::new_with_options(ProfileMode::SandboxedTemp, smoke, profile_dir)
    }

    fn new_with_options_and_memory(
        profile_mode: ProfileMode,
        smoke: bool,
        force_memory: bool,
        profile_dir: &Path,
    ) -> Self {
        let use_memory = profile_mode == ProfileMode::SandboxedTemp || smoke || force_memory;
        Self {
            profile_mode,
            clipboard: if use_memory {
                LiveClipboard::Memory(MemoryClipboardSink::default())
            } else {
                LiveClipboard::Native(NativeClipboardSink)
            },
            external_urls: if use_memory {
                LiveExternalUrl::Memory(MemoryExternalUrlSink::default())
            } else {
                LiveExternalUrl::Pipe(PipeExternalUrlSink::default())
            },
            notifications: if use_memory {
                LiveNotifications::Memory(MemoryNotificationSink::default())
            } else {
                LiveNotifications::Pipe(PipeNotificationSink::default())
            },
            secrets: if use_memory {
                MacOsSecrets::Memory(MemorySandboxSecrets::default())
            } else {
                MacOsSecrets::Vault(MacKeychainVaultStore::new(
                    profile_dir.join("secrets"),
                    SERVICE,
                ))
            },
            window_pipe: None,
            reader_open: false,
        }
    }

    fn new_with_options(profile_mode: ProfileMode, smoke: bool, profile_dir: &Path) -> Self {
        Self::new_with_options_and_memory(profile_mode, smoke, env_secrets_is_memory(), profile_dir)
    }

    fn attach_window_pipe(&mut self, pipe: Arc<Mutex<Box<dyn io::Write + Send>>>) {
        self.window_pipe = Some(pipe);
    }

    fn attach_host_pipe(&mut self, pipe: Arc<Mutex<Box<dyn io::Write + Send>>>) {
        self.attach_window_pipe(Arc::clone(&pipe));
        if let LiveExternalUrl::Pipe(sink) = &mut self.external_urls {
            sink.attach_pipe(Arc::clone(&pipe));
        }
        if let LiveNotifications::Pipe(sink) = &mut self.notifications {
            sink.attach_pipe(pipe);
        }
    }

    fn set_notifications_supported(&mut self, supported: bool) {
        if let LiveNotifications::Pipe(sink) = &self.notifications {
            sink.set_supported(supported);
        }
    }
}

impl PlatformEffects for MacOsEffects {
    fn platform_tag(&self) -> &'static str {
        "darwin"
    }

    fn update_nonce_prefix(&self) -> &'static str {
        "mac-upd"
    }

    fn manual_update_message(&self) -> &'static str {
        "Sandbox updater cannot open Finder or external browsers. Use a verified manual release installation."
    }

    fn write_clipboard(&mut self, text: &str) -> Result<ClipboardOutput, String> {
        Ok(match self.clipboard.write_text(text) {
            ClipboardWrite::NativePasteboard(val) => ClipboardOutput::NativePasteboard(val),
            ClipboardWrite::InMemory => ClipboardOutput::InMemory,
        })
    }

    fn smoke_clipboard_text(&self) -> Option<&str> {
        self.clipboard.read_smoke_text()
    }

    fn open_external_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String> {
        let validated = morrow_ipc_dispatcher::spoke::validate_external_url(url)?;
        self.external_urls.open_url(validated)
    }

    fn smoke_external_urls(&self) -> &[String] {
        self.external_urls.read_smoke_urls()
    }

    fn mail_notifications_supported(&self) -> bool {
        self.notifications.is_supported()
    }

    fn show_mail_notification(
        &mut self,
        request: &MailNotificationRequest,
    ) -> Result<NotificationDelivery, String> {
        self.notifications.show(request)
    }

    fn smoke_mail_notifications(&self) -> &[MailNotificationRequest] {
        self.notifications.read_smoke_notifications()
    }

    fn on_reader_open(&mut self, _seed: &Value) {
        self.reader_open = true;
    }

    fn on_reader_close(&mut self) {
        self.reader_open = false;
    }

    fn arrange_reader_pair(&mut self) -> Value {
        if !self.reader_open {
            return json!({
                "ok": false,
                "message": "Could not place the reader windows side by side."
            });
        }
        let Some(pipe) = self.window_pipe.as_ref() else {
            return json!({
                "ok": false,
                "message": "Could not place the reader windows side by side."
            });
        };
        let frame = json!({ "hostAction": "arrangeReaderPair" }).to_string();
        let sent = pipe
            .lock()
            .ok()
            .and_then(|mut guard| {
                writeln!(guard, "{frame}").ok()?;
                guard.flush().ok()
            })
            .is_some();
        if sent {
            json!({ "ok": true })
        } else {
            json!({
                "ok": false,
                "message": "Could not place the reader windows side by side."
            })
        }
    }

    fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
        match self.profile_mode {
            ProfileMode::SandboxedTemp => {
                let temp: PathBuf = std::env::temp_dir().components().collect();
                validate_profile_dir_under(directory, &temp)
            }
            ProfileMode::DefaultUser => validate_and_create_default_profile_dir(directory),
        }
    }

    fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
        use rustix::fs::{open, Mode, OFlags};
        use std::os::unix::fs::MetadataExt;

        if !is_allowed_readable_file(filename) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid profile file",
            ));
        }
        let map_err = |err: morrow_fs_guard::FsGuardError| {
            let kind = match err.code {
                "ENOENT" => io::ErrorKind::NotFound,
                "EACCES" => io::ErrorKind::PermissionDenied,
                _ => io::ErrorKind::InvalidInput,
            };
            io::Error::new(kind, err.message)
        };
        let (canon_dir, _) = morrow_fs_guard::inspect_regular_dir(directory).map_err(map_err)?;
        let target = canon_dir.join(filename);
        let lmeta = fs::symlink_metadata(&target)?;
        if lmeta.file_type().is_symlink() || !lmeta.is_file() || lmeta.nlink() > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Live profile requires a regular file without extra links",
            ));
        }
        let fd = open(
            &target,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )?;
        let file = File::from(fd);
        let fmeta = file.metadata()?;
        if !fmeta.is_file()
            || fmeta.nlink() > 1
            || fmeta.dev() != lmeta.dev()
            || fmeta.ino() != lmeta.ino()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Live profile requires a regular file without extra links",
            ));
        }
        Ok(file)
    }

    fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
        match &self.secrets {
            MacOsSecrets::Memory(store) => store.get_raw(account),
            MacOsSecrets::Vault(store) => {
                let key = SecretKey::new(account.to_owned())
                    .map_err(|_| "Invalid secret key".to_owned())?;
                store
                    .get(&key)
                    .map(|opt| opt.map(|rec| rec.as_storage().to_owned()))
                    .map_err(|err| err.to_string())
            }
        }
    }

    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
        match &mut self.secrets {
            MacOsSecrets::Memory(store) => store.set_raw(account, secret_json),
            MacOsSecrets::Vault(store) => {
                let key = SecretKey::new(account.to_owned())
                    .map_err(|_| "Invalid secret key".to_owned())?;
                store
                    .set(&key, &VaultRecord::from_storage(secret_json.to_owned()))
                    .map_err(|err| err.to_string())
            }
        }
    }

    fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
        match &mut self.secrets {
            MacOsSecrets::Memory(store) => store.delete_raw(account),
            MacOsSecrets::Vault(store) => {
                let key = SecretKey::new(account.to_owned())
                    .map_err(|_| "Invalid secret key".to_owned())?;
                store.delete(&key).map_err(|err| err.to_string())
            }
        }
    }

    fn secrets_service(&self) -> &str {
        match &self.secrets {
            MacOsSecrets::Memory(store) => store.service(),
            MacOsSecrets::Vault(store) => store.service(),
        }
    }

    fn secrets_status(&self) -> Value {
        match &self.secrets {
            MacOsSecrets::Memory(store) => json!({
                "mode": "memory",
                "sandboxed": true,
                "service": store.service(),
            }),
            MacOsSecrets::Vault(store) => json!({
                "mode": "keychain",
                "envelope": "master-key-aead-v1",
                "masterKeyService": MACOS_MASTER_KEY_SERVICE,
                "sandboxed": false,
                "service": store.service(),
            }),
        }
    }

    fn startup_recovery(&self, directory: &Path) -> RecoveryScan {
        let bundle_and_parent = current_app_bundle_and_parent();
        startup_recovery_with_bundle(
            directory,
            bundle_and_parent
                .as_ref()
                .map(|(bundle, parent)| (bundle.as_path(), parent.as_path())),
        )
    }
}

fn validate_profile_dir_under(directory: &Path, temp: &Path) -> io::Result<PathBuf> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "--live-profile requires an existing morrow-dev-profile-* directory inside OS temp",
        )
    };
    if directory.as_os_str().is_empty()
        || !directory.is_absolute()
        || directory
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(invalid());
    }
    let temp_canon = fs::canonicalize(temp)?;
    let name = [temp, temp_canon.as_path()]
        .into_iter()
        .find_map(|base| {
            let mut parts = directory.strip_prefix(base).ok()?.components();
            match (parts.next(), parts.next()) {
                (Some(Component::Normal(name)), None) => name.to_str(),
                _ => None,
            }
        })
        .ok_or_else(invalid)?;
    if !name
        .strip_prefix("morrow-dev-profile-")
        .is_some_and(|suffix| !suffix.is_empty())
    {
        return Err(invalid());
    }
    let mut prefix = PathBuf::new();
    for component in directory.components() {
        prefix.push(component);
        if matches!(component, Component::RootDir) {
            continue;
        }
        if prefix == Path::new("/var") || prefix == Path::new("/tmp") {
            continue;
        }
        if fs::symlink_metadata(&prefix)?.file_type().is_symlink() {
            return Err(invalid());
        }
    }
    let meta = fs::symlink_metadata(directory)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(invalid());
    }
    if fs::canonicalize(directory)? != temp_canon.join(name) {
        return Err(invalid());
    }
    Ok(directory.to_path_buf())
}

pub fn resolve_default_profile_dir() -> io::Result<PathBuf> {
    let home = std::env::var("HOME").ok();
    let user_data = std::env::var("MORROW_USER_DATA").ok();
    let mail_dir = std::env::var("MORROW_MAIL_DIR").ok();
    let ai_config_dir = std::env::var("MORROW_AI_CONFIG_DIR").ok();
    resolve_default_profile_dir_from(
        home.as_deref(),
        user_data.as_deref(),
        mail_dir.as_deref(),
        ai_config_dir.as_deref(),
    )
}

fn trim_ecmascript(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{0085}') || c == '\u{FEFF}')
}

fn resolve_default_profile_dir_from(
    home: Option<&str>,
    morrow_user_data: Option<&str>,
    morrow_mail_dir: Option<&str>,
    morrow_ai_config_dir: Option<&str>,
) -> io::Result<PathBuf> {
    let env = Environment {
        morrow_user_data,
        morrow_mail_dir,
        morrow_ai_config_dir,
        appdata: None,
    };
    let has_env_override = [morrow_user_data, morrow_mail_dir, morrow_ai_config_dir]
        .into_iter()
        .flatten()
        .find(|v| !v.is_empty())
        .is_some_and(|v| !trim_ecmascript(v).is_empty());
    let home_trimmed = home.map(trim_ecmascript).unwrap_or("");
    if !has_env_override {
        if home_trimmed.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Missing HOME directory for Morrow Mail profile",
            ));
        }
        return select_default_user_data_dir(Platform::Darwin, home_trimmed, &env);
    }
    let resolved = resolve_runtime_paths(Platform::Darwin, home_trimmed, &env, None, None);
    Ok(PathBuf::from(resolved.user_data))
}

fn validate_and_create_default_profile_dir(directory: &Path) -> io::Result<PathBuf> {
    let invalid = |msg: &'static str| io::Error::new(io::ErrorKind::InvalidInput, msg);
    if directory.as_os_str().is_empty()
        || !directory.is_absolute()
        || directory
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(invalid(
            "Default profile requires an absolute path without relative traversal",
        ));
    }
    let mut prefix = PathBuf::new();
    for component in directory.components() {
        prefix.push(component);
        if matches!(component, Component::RootDir) {
            continue;
        }
        if prefix == Path::new("/var") || prefix == Path::new("/tmp") {
            continue;
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(invalid(
                        "Profile path cannot traverse symlinks or non-directory entries",
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match DirBuilder::new().mode(0o700).create(&prefix) {
                    Ok(()) => {
                        fs::set_permissions(&prefix, Permissions::from_mode(0o700))?;
                    }
                    Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(create_err) => return Err(create_err),
                }
                let meta = fs::symlink_metadata(&prefix)?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(invalid(
                        "Profile path cannot traverse symlinks or non-directory entries",
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }
    let meta = fs::symlink_metadata(directory)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(invalid(
            "Profile path must be a regular directory without symlinks",
        ));
    }
    Ok(directory.to_path_buf())
}

#[derive(Clone)]
pub struct LiveProfile {
    core: LiveCore<MacOsEffects>,
    active_reader_id: Arc<AtomicU64>,
    active_receipt_pdf_id: Arc<AtomicU64>,
}

impl LiveProfile {
    pub fn new_with_mode(directory: PathBuf, smoke: bool) -> io::Result<Self> {
        let effects = MacOsEffects::new_with_options(ProfileMode::SandboxedTemp, smoke, &directory);
        Ok(Self {
            core: LiveCore::new_with_options(directory, effects, false, !smoke)?,
            active_reader_id: Arc::new(AtomicU64::new(0)),
            active_receipt_pdf_id: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn new_default(directory: PathBuf, smoke: bool) -> io::Result<Self> {
        let effects = MacOsEffects::new_with_options(ProfileMode::DefaultUser, smoke, &directory);
        Ok(Self {
            core: LiveCore::new_with_settlement(directory, effects, !smoke)?,
            active_reader_id: Arc::new(AtomicU64::new(0)),
            active_receipt_pdf_id: Arc::new(AtomicU64::new(0)),
        })
    }

    #[cfg(test)]
    pub fn new_default_memory_for_test(directory: PathBuf, smoke: bool) -> io::Result<Self> {
        let effects = MacOsEffects::new_with_options_and_memory(
            ProfileMode::DefaultUser,
            smoke,
            true,
            &directory,
        );
        Ok(Self {
            core: LiveCore::new_with_settlement(directory, effects, !smoke)?,
            active_reader_id: Arc::new(AtomicU64::new(0)),
            active_receipt_pdf_id: Arc::new(AtomicU64::new(0)),
        })
    }

    #[cfg(test)]
    pub fn debug_lines(&self) -> Vec<Value> {
        self.core.debug_lines()
    }

    #[cfg(test)]
    pub fn new_native_pipe_for_test(directory: PathBuf) -> io::Result<Self> {
        let mut effects = MacOsEffects::new_with_options_and_memory(
            ProfileMode::DefaultUser,
            false,
            false,
            &directory,
        );
        // Never touch the real macOS Keychain during unit tests.
        effects.secrets = MacOsSecrets::Memory(MemorySandboxSecrets::default());
        Ok(Self {
            core: LiveCore::new(directory, effects)?,
            active_reader_id: Arc::new(AtomicU64::new(0)),
            active_receipt_pdf_id: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn attach_window_pipe(&self, pipe: Arc<Mutex<Box<dyn io::Write + Send>>>) {
        self.core
            .with_effects(|effects| effects.attach_window_pipe(pipe));
    }

    pub fn attach_host_pipe(&self, pipe: Arc<Mutex<Box<dyn io::Write + Send>>>) {
        self.core
            .with_effects(|effects| effects.attach_host_pipe(pipe));
    }

    pub fn set_event_wake(&self, wake: impl Fn() + Send + Sync + 'static) {
        self.core.set_event_wake(wake);
    }

    pub fn clear_event_wake(&self) {
        self.core.clear_event_wake();
    }

    pub fn drain_all_events(&self) -> Vec<(WindowKey, Vec<Value>)> {
        self.core.drain_all_events()
    }

    pub fn counts(&self) -> usize {
        self.core.counts()
    }

    pub fn smoke_clipboard_text(&self) -> Option<String> {
        self.core.smoke_clipboard_text()
    }

    pub fn close_cached_db(&self) {
        self.core.close_cached_db();
    }

    pub fn smoke_external_urls(&self) -> Vec<String> {
        self.core.smoke_external_urls()
    }

    pub fn secrets_service(&self) -> String {
        self.core.secrets_service()
    }

    pub fn set_notifications_supported(&self, supported: bool) {
        self.core
            .with_effects(|effects| effects.set_notifications_supported(supported));
    }

    pub fn record_notification_delivery_result(&self, ok: bool, unsupported: bool) {
        self.core
            .record_notification_delivery_result(ok, unsupported);
    }

    pub fn activate_notification(&self, notification_id: &str) -> bool {
        self.core.activate_notification(notification_id)
    }

    #[allow(dead_code)]
    pub fn smoke_mail_notifications(&self) -> Vec<MailNotificationRequest> {
        self.core
            .with_effects(|effects| effects.smoke_mail_notifications().to_vec())
    }

    #[cfg(test)]
    pub fn updater_startup_ready(&self) -> bool {
        self.core.updater_startup_ready()
    }

    pub fn close_reader(&self) {
        let id = self.active_reader_id.load(Ordering::SeqCst).max(1);
        self.close_reader_generation(id);
    }

    pub fn close_reader_generation(&self, id: u64) {
        let gen_id = id.max(1);
        let _ = self.active_reader_id.compare_exchange(
            gen_id,
            0,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        self.core.close_reader();
        self.core.close_window(WindowKey::Reader(gen_id));
        let prev_pdf = self.active_receipt_pdf_id.swap(0, Ordering::SeqCst);
        if prev_pdf != 0 {
            self.core.close_window(WindowKey::ReceiptPdf(prev_pdf));
        }
    }

    pub fn place_window(
        &self,
        kind: WindowKind,
        width: f64,
        height: f64,
        displays: &Value,
    ) -> Value {
        self.core.place_window(kind, width, height, displays)
    }

    pub fn save_window_state(&self, kind: WindowKind, patch: &Value) -> Value {
        self.core.save_window_state(kind, patch)
    }

    pub fn prepare_receipt_pdf(
        &self,
        account_id: &str,
        email_id: &str,
        presentation: &str,
    ) -> Value {
        self.core
            .prepare_receipt_pdf(account_id, email_id, presentation)
    }

    pub fn start_receipt_preview(&self, byte_len: usize) -> Value {
        let result = self.core.start_receipt_preview(byte_len);
        if let Some(id) = result["value"]["id"].as_u64() {
            let prev = self.active_receipt_pdf_id.swap(id, Ordering::SeqCst);
            if prev != 0 && prev != id {
                self.core.close_window(WindowKey::ReceiptPdf(prev));
            }
        }
        result
    }

    pub fn cancel_receipt_preview(&self) {
        self.core.cancel_receipt_preview();
        let prev = self.active_receipt_pdf_id.swap(0, Ordering::SeqCst);
        if prev != 0 {
            self.core.close_window(WindowKey::ReceiptPdf(prev));
        }
    }

    pub fn reply_receipt_pdf(&self, channel: &str) -> Value {
        self.core.reply_receipt_pdf(channel)
    }

    pub fn directory(&self) -> &Path {
        self.core.directory()
    }

    pub fn is_sandboxed_effects(&self) -> bool {
        self.core
            .with_effects(|effects| matches!(effects.secrets, MacOsSecrets::Memory(_)))
    }

    pub fn open_external_url(&self, url: &str) -> Result<ExternalUrlOutput, String> {
        self.core
            .with_effects(|effects| effects.open_external_url(url))
    }

    #[cfg(test)]
    pub fn reply(&self, window: Window, body: &Value) -> Value {
        self.core.reply(window, body)
    }

    #[cfg(test)]
    pub fn open_external_url_for_test(&self, url: &str) -> Result<ExternalUrlOutput, String> {
        self.open_external_url(url)
    }

    #[cfg(test)]
    pub fn show_mail_notification_for_test(
        &self,
        request: &MailNotificationRequest,
    ) -> Result<NotificationDelivery, String> {
        self.core
            .with_effects(|effects| effects.show_mail_notification(request))
    }

    pub fn reply_for_key(&self, key: WindowKey, body: &Value) -> Value {
        if let WindowKey::Reader(id) = key {
            self.active_reader_id.store(id.max(1), Ordering::SeqCst);
        }
        self.core.reply_for_key(key, body)
    }

    pub fn reply_for_key_with_shell_save_auth(
        &self,
        key: WindowKey,
        body: &Value,
        shell_save_authorized: bool,
    ) -> Value {
        if let WindowKey::Reader(id) = key {
            self.active_reader_id.store(id.max(1), Ordering::SeqCst);
        }
        self.core
            .reply_for_key_with_shell_save_auth(key, body, shell_save_authorized)
    }

    pub fn close_window(&self, key: WindowKey) -> bool {
        if let WindowKey::Reader(id) = key {
            let _ = self.active_reader_id.compare_exchange(
                id.max(1),
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        } else if let WindowKey::ReceiptPdf(id) = key {
            let _ = self.active_receipt_pdf_id.compare_exchange(
                id,
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
        self.core.close_window(key)
    }

    pub fn open_local_link_url(&self, url: Option<&str>) -> Value {
        match self.core.open_local_message_link(url) {
            Ok(seed) => {
                let prev = self.active_reader_id.swap(0, Ordering::SeqCst);
                self.core.close_window(WindowKey::Reader(prev.max(1)));
                json!({
                    "value": { "ok": true },
                    "openReader": true,
                    "readerTarget": seed,
                })
            }
            Err(msg) => json!({ "error": msg }),
        }
    }
}

pub const PENDING_INSTALL_COMMIT_FILE: &str = "pending-install-commit.json";
pub const PENDING_INSTALL_MAX_AGE_MS: u64 = 120_000;
const MAX_COMMIT_BYTES: u64 = 32 * 1024;
const MAX_UPDATE_JSON_BYTES: u64 = 16 * 1024;
const MACOS_APP_ID: &str = "com.coke1120.morrow-mail";
const MACOS_EXECUTABLE_NAME: &str = "morrow-desktop-macos";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMacosInstallCommit {
    pub version: String,
    pub target_path: PathBuf,
    pub staging_dir: PathBuf,
    pub artifact_path: PathBuf,
    pub expected_digest: String,
    pub expected_size: u64,
}

pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

pub fn app_bundle_and_parent_from_exe(executable: &Path) -> Option<(PathBuf, PathBuf)> {
    let macos_dir = executable
        .parent()
        .filter(|dir| dir.ends_with("Contents/MacOS"))?;
    let contents_dir = macos_dir.parent()?;
    let bundle = contents_dir.parent()?;
    let name = bundle.file_name()?.to_str()?;
    if !name.ends_with(".app") || name == ".app" {
        return None;
    }
    let parent = bundle.parent()?.to_path_buf();
    Some((bundle.to_path_buf(), parent))
}

pub fn current_app_bundle_and_parent() -> Option<(PathBuf, PathBuf)> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    app_bundle_and_parent_from_exe(&exe)
}

pub fn ensure_clean_abs_path(path: &Path) -> Result<(), String> {
    morrow_updater_policy::execution::ensure_clean_path(path).map_err(|e| e.to_string())
}

pub fn write_private_atomic_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use rustix::fs::{open, Mode, OFlags};
    use std::io::Write as _;
    use std::os::unix::fs::MetadataExt as _;

    ensure_clean_abs_path(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| "Missing parent directory".to_owned())?;
    let parent_meta =
        fs::symlink_metadata(parent).map_err(|_| "Missing parent directory".to_owned())?;
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Err("Unsafe parent directory".to_owned());
    }
    if let Ok(existing) = fs::symlink_metadata(path) {
        if existing.file_type().is_symlink() || !existing.is_file() {
            return Err("Unsafe existing target file".to_owned());
        }
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid filename".to_owned())?;
    let seq = now_epoch_ms();
    let tmp = parent.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let fd = open(
        &tmp,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|e| format!("Failed creating temporary file: {e}"))?;
    let mut file = File::from(fd);
    let fmeta = file.metadata().map_err(|e| e.to_string())?;
    if !fmeta.is_file() || fmeta.nlink() != 1 || (fmeta.mode() & 0o077) != 0 {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err("Unsafe temporary file permissions".to_owned());
    }
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed writing temporary file: {err}"));
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed committing atomic file: {err}"));
    }
    Ok(())
}

pub fn read_private_json_nofollow(
    path: &Path,
    expected_uid: u32,
    max_bytes: u64,
) -> Result<Value, String> {
    use rustix::fs::{open, Mode, OFlags};
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    ensure_clean_abs_path(path)?;
    let lmeta = fs::symlink_metadata(path).map_err(|_| "Missing private JSON file".to_owned())?;
    if lmeta.file_type().is_symlink()
        || !lmeta.is_file()
        || lmeta.nlink() != 1
        || lmeta.uid() != expected_uid
        || (lmeta.mode() & 0o077) != 0
        || lmeta.len() == 0
        || lmeta.len() > max_bytes
    {
        return Err("Unsafe private JSON metadata".to_owned());
    }
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "Failed opening private JSON safely".to_owned())?;
    let file = File::from(fd);
    let fmeta = file
        .metadata()
        .map_err(|_| "Failed stating JSON file".to_owned())?;
    if !fmeta.is_file()
        || fmeta.nlink() != 1
        || fmeta.uid() != expected_uid
        || (fmeta.mode() & 0o077) != 0
        || fmeta.dev() != lmeta.dev()
        || fmeta.ino() != lmeta.ino()
        || fmeta.len() != lmeta.len()
    {
        return Err("Private JSON identity mismatch".to_owned());
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Failed reading private JSON".to_owned())?;
    if bytes.len() as u64 > max_bytes {
        return Err("Private JSON exceeds size limit".to_owned());
    }
    serde_json::from_slice(&bytes).map_err(|_| "Invalid private JSON".to_owned())
}

pub fn verify_private_staging_dir(dir: &Path, expected_uid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;

    ensure_clean_abs_path(dir)?;
    let meta = fs::symlink_metadata(dir).map_err(|_| "Missing staging directory".to_owned())?;
    if meta.file_type().is_symlink()
        || !meta.is_dir()
        || meta.uid() != expected_uid
        || (meta.mode() & 0o077) != 0
    {
        return Err("Unsafe update staging directory permissions".to_owned());
    }
    if fs::canonicalize(dir).map_err(|_| "Invalid staging directory".to_owned())? != dir {
        return Err("Staging directory traverses symlink".to_owned());
    }
    Ok(())
}

pub fn verify_macho_64_executable(exe_path: &Path, expected_arch: &str) -> Result<(), String> {
    use rustix::fs::{open, Mode, OFlags};
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    ensure_clean_abs_path(exe_path)?;
    let lmeta =
        fs::symlink_metadata(exe_path).map_err(|_| "Missing bundle executable".to_owned())?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() || lmeta.len() < 32 {
        return Err("Invalid bundle executable".to_owned());
    }
    let fd = open(
        exe_path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "Failed opening bundle executable".to_owned())?;
    let mut file = File::from(fd);
    let fmeta = file
        .metadata()
        .map_err(|_| "Invalid bundle executable".to_owned())?;
    if !fmeta.is_file() || fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
        return Err("Bundle executable identity mismatch".to_owned());
    }
    let mut header = [0u8; 32];
    file.read_exact(&mut header)
        .map_err(|_| "Invalid bundle Mach-O header".to_owned())?;
    let expected_cputype: u32 = match expected_arch {
        "arm64" => 0x0100_000c,
        "x64" => 0x0100_0007,
        _ => return Err("Unsupported architecture".to_owned()),
    };
    let magic = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let (cputype, filetype) = match magic {
        0xfeed_facf => (
            u32::from_le_bytes(header[4..8].try_into().unwrap()),
            u32::from_le_bytes(header[12..16].try_into().unwrap()),
        ),
        0xcffa_edfe => (
            u32::from_be_bytes(header[4..8].try_into().unwrap()),
            u32::from_be_bytes(header[12..16].try_into().unwrap()),
        ),
        _ => return Err("Unsupported Mach-O architecture".to_owned()),
    };
    if cputype != expected_cputype || filetype != 2 {
        return Err("Mach-O architecture or executable type mismatch".to_owned());
    }
    Ok(())
}

pub fn validate_plist_json(plist: &Value, expected_version: &str) -> Result<(), String> {
    if plist["CFBundleIdentifier"].as_str() != Some(MACOS_APP_ID) {
        return Err("Application bundle identifier mismatch".to_owned());
    }
    if plist["CFBundleShortVersionString"].as_str() != Some(expected_version) {
        return Err("Application bundle version mismatch".to_owned());
    }
    if plist["CFBundleExecutable"].as_str() != Some(MACOS_EXECUTABLE_NAME) {
        return Err("Application bundle executable mismatch".to_owned());
    }
    Ok(())
}

pub fn clear_pending_install_commit(profile_dir: &Path) {
    let updates_dir = profile_dir.join("updates");
    let Ok(dir_meta) = fs::symlink_metadata(&updates_dir) else {
        return;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return;
    }
    let commit_path = updates_dir.join(PENDING_INSTALL_COMMIT_FILE);
    let Ok(file_meta) = fs::symlink_metadata(&commit_path) else {
        return;
    };
    if !file_meta.file_type().is_symlink() && file_meta.is_file() {
        let _ = fs::remove_file(&commit_path);
    }
}

pub fn take_and_validate_macos_install_commit(
    profile_dir: &Path,
    expected_target_app: &Path,
    current_app_version: &str,
    current_pid: u32,
    now_ms: u64,
) -> Result<Option<PendingMacosInstallCommit>, String> {
    use rustix::fs::{open, Mode, OFlags};
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    let updates_dir = profile_dir.join("updates");
    let dir_meta = match fs::symlink_metadata(&updates_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("Failed inspecting updates directory: {err}")),
    };
    let uid = current_uid();
    if dir_meta.file_type().is_symlink()
        || !dir_meta.is_dir()
        || dir_meta.uid() != uid
        || (dir_meta.mode() & 0o077) != 0
    {
        return Err("Unsafe updates directory permissions".to_owned());
    }

    let commit_path = updates_dir.join(PENDING_INSTALL_COMMIT_FILE);
    let lmeta = match fs::symlink_metadata(&commit_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("Failed inspecting pending install commit: {err}")),
    };
    if lmeta.file_type().is_symlink()
        || !lmeta.is_file()
        || lmeta.nlink() != 1
        || lmeta.uid() != uid
        || (lmeta.mode() & 0o077) != 0
    {
        return Err("Unsafe pending install commit metadata".to_owned());
    }
    if lmeta.len() == 0 || lmeta.len() > MAX_COMMIT_BYTES {
        let _ = fs::remove_file(&commit_path);
        return Err("Pending install commit size out of bounds".to_owned());
    }

    let fd = open(
        &commit_path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "Failed opening pending install commit safely".to_owned())?;
    let file = File::from(fd);
    let fmeta = file
        .metadata()
        .map_err(|_| "Failed stating pending install commit".to_owned())?;
    if !fmeta.is_file()
        || fmeta.nlink() != 1
        || fmeta.uid() != uid
        || (fmeta.mode() & 0o077) != 0
        || fmeta.dev() != lmeta.dev()
        || fmeta.ino() != lmeta.ino()
        || fmeta.len() != lmeta.len()
    {
        return Err("Pending install commit identity mismatch".to_owned());
    }
    let mut bytes = Vec::new();
    let read_res = file.take(MAX_COMMIT_BYTES + 1).read_to_end(&mut bytes);
    let _ = fs::remove_file(&commit_path);
    read_res.map_err(|_| "Failed reading pending install commit".to_owned())?;
    if bytes.len() as u64 > MAX_COMMIT_BYTES {
        return Err("Pending install commit exceeds size limit".to_owned());
    }

    let parsed: Value = serde_json::from_slice(&bytes)
        .map_err(|_| "Invalid pending install commit JSON".to_owned())?;
    if parsed["schemaVersion"].as_u64() != Some(1) {
        return Err("Unsupported pending install commit schema".to_owned());
    }
    if parsed["pid"].as_u64() != Some(u64::from(current_pid)) {
        return Err("Pending install commit PID mismatch".to_owned());
    }
    if parsed["platform"].as_str() != Some("darwin") {
        return Err("Pending install commit platform mismatch".to_owned());
    }
    let created_at_ms = parsed["createdAtMs"]
        .as_u64()
        .ok_or_else(|| "Missing pending install commit timestamp".to_owned())?;
    if now_ms.saturating_sub(created_at_ms) > PENDING_INSTALL_MAX_AGE_MS
        || created_at_ms.saturating_sub(now_ms) > 5_000
    {
        return Err("Expired pending install commit".to_owned());
    }

    let version = parsed["version"]
        .as_str()
        .ok_or_else(|| "Missing pending install commit version".to_owned())?;
    if morrow_updater_policy::manifest::compare_versions(version, current_app_version)
        .map_err(|e| e.to_string())?
        != std::cmp::Ordering::Greater
    {
        return Err("Pending install commit is not newer than running version".to_owned());
    }

    let target_str = parsed["targetPath"]
        .as_str()
        .ok_or_else(|| "Missing targetPath".to_owned())?;
    let staging_str = parsed["stagingDir"]
        .as_str()
        .ok_or_else(|| "Missing stagingDir".to_owned())?;
    let artifact_str = parsed["artifactPath"]
        .as_str()
        .ok_or_else(|| "Missing artifactPath".to_owned())?;
    let expected_digest = parsed["expectedDigest"]
        .as_str()
        .ok_or_else(|| "Missing expectedDigest".to_owned())?;
    let expected_size = parsed["expectedSize"]
        .as_u64()
        .filter(|&sz| (1..=morrow_updater_policy::manifest::ARCHIVE_LIMIT).contains(&sz))
        .ok_or_else(|| "Invalid expectedSize".to_owned())?;
    if expected_digest.len() != 64
        || !expected_digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("Invalid expectedDigest".to_owned());
    }

    let target_path = PathBuf::from(target_str);
    let staging_dir = PathBuf::from(staging_str);
    let artifact_path = PathBuf::from(artifact_str);
    ensure_clean_abs_path(&target_path)?;
    ensure_clean_abs_path(&staging_dir)?;
    ensure_clean_abs_path(&artifact_path)?;

    let canon_expected_target = fs::canonicalize(expected_target_app)
        .map_err(|_| "Invalid running application bundle".to_owned())?;
    let canon_target = fs::canonicalize(&target_path)
        .map_err(|_| "Invalid target application bundle".to_owned())?;
    if canon_target != canon_expected_target {
        return Err("Pending install target does not match running bundle".to_owned());
    }

    let canon_target_str = canon_target
        .to_str()
        .ok_or_else(|| "Invalid target UTF-8 path".to_owned())?;
    let canon_staging =
        fs::canonicalize(&staging_dir).map_err(|_| "Missing staging directory".to_owned())?;
    let canon_staging_str = canon_staging
        .to_str()
        .ok_or_else(|| "Invalid staging UTF-8 path".to_owned())?;
    morrow_updater_policy::launcher::validate_staging_location(canon_staging_str, canon_target_str)
        .map_err(|e| e.to_string())?;
    verify_private_staging_dir(&canon_staging, uid)?;

    let art_meta =
        fs::symlink_metadata(&artifact_path).map_err(|_| "Missing update artifact".to_owned())?;
    if art_meta.file_type().is_symlink() || !art_meta.is_file() || art_meta.len() != expected_size {
        return Err("Invalid update artifact metadata".to_owned());
    }

    Ok(Some(PendingMacosInstallCommit {
        version: version.to_owned(),
        target_path: canon_target,
        staging_dir: canon_staging,
        artifact_path,
        expected_digest: expected_digest.to_owned(),
        expected_size,
    }))
}

fn read_rolled_back_manual_trust_reason(dir: &Path, expected_target: Option<&Path>) -> bool {
    let Ok(canon_base) = fs::canonicalize(dir) else {
        return false;
    };
    let Ok(entries) = fs::read_dir(&canon_base) else {
        return false;
    };
    let uid = current_uid();
    let mut newest: Option<(std::time::SystemTime, Value)> = None;
    for entry in entries.flatten().take(100) {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(".morrow-update-") {
            continue;
        }
        let staging = canon_base.join(name_str);
        let Ok(meta) = fs::symlink_metadata(&staging) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let journal_path = staging.join("journal.json");
        let Ok(jmeta) = fs::symlink_metadata(&journal_path) else {
            continue;
        };
        let Ok(journal) = read_private_json_nofollow(&journal_path, uid, MAX_UPDATE_JSON_BYTES)
        else {
            continue;
        };
        if let Some(target) = expected_target {
            if journal["target"].as_str() != target.to_str() {
                continue;
            }
        }
        let modified = jmeta.modified().unwrap_or(std::time::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(prev, _)| modified > *prev) {
            newest = Some((modified, journal));
        }
    }
    newest.is_some_and(|(_, j)| {
        j["state"].as_str() == Some("rolled-back")
            && j["reason"].as_str() == Some("UPDATE_MANUAL_TRUST")
    })
}

pub fn startup_recovery_with_bundle(
    profile_dir: &Path,
    app_bundle_and_parent: Option<(&Path, &Path)>,
) -> RecoveryScan {
    let mut scan = scan_startup_recovery(profile_dir, "darwin");
    let canon_profile = fs::canonicalize(profile_dir).ok();
    if let Some((app_bundle, app_parent)) = app_bundle_and_parent {
        let canon_parent = fs::canonicalize(app_parent).ok();
        let canon_bundle = fs::canonicalize(app_bundle).ok();
        if canon_parent.is_some() && canon_parent != canon_profile {
            let parent_scan = scan_startup_recovery(app_parent, "darwin");
            let bundle_str = canon_bundle
                .as_ref()
                .and_then(|p| p.to_str())
                .map(str::to_owned);
            let mut merged: Vec<Value> = Vec::new();
            if let Some(Value::Array(items)) = parent_scan.records {
                for item in items {
                    let staging_name = item["staging"].as_str().unwrap_or_default();
                    let matches_bundle = bundle_str.as_deref().is_some_and(|target| {
                        read_private_json_nofollow(
                            &app_parent.join(staging_name).join("journal.json"),
                            current_uid(),
                            MAX_UPDATE_JSON_BYTES,
                        )
                        .ok()
                        .and_then(|j| j["target"].as_str().map(|s| s == target))
                        .unwrap_or(false)
                    });
                    if matches_bundle {
                        merged.push(item);
                    }
                }
            }
            if let Some(Value::Array(items)) = scan.records {
                merged.extend(items);
            }
            scan.records = (!merged.is_empty()).then_some(Value::Array(merged));
            if scan.diagnostic.is_none() {
                let has_matching_record = scan
                    .records
                    .as_ref()
                    .and_then(Value::as_array)
                    .is_some_and(|arr| !arr.is_empty());
                if has_matching_record {
                    scan.diagnostic = parent_scan.diagnostic;
                }
            }
        }
        let has_recovered = scan
            .records
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|r| r["recovered"] == true));
        if !has_recovered
            && read_rolled_back_manual_trust_reason(
                app_parent,
                canon_bundle.as_deref().or(Some(app_bundle)),
            )
        {
            scan.diagnostic =
                Some(morrow_updater_policy::execution::MANUAL_TRUST_MESSAGE.to_owned());
        }
    }
    if scan
        .diagnostic
        .as_ref()
        .is_some_and(|d| d.contains("rolled-back"))
        && read_rolled_back_manual_trust_reason(profile_dir, None)
    {
        scan.diagnostic = Some(morrow_updater_policy::execution::MANUAL_TRUST_MESSAGE.to_owned());
    }
    scan
}

pub fn website_data_store_uuid(profile_dir: &Path) -> io::Result<String> {
    use sha2::{Digest, Sha256};

    let canon = fs::canonicalize(profile_dir)?;
    let mut hasher = Sha256::new();
    hasher.update(b"morrow-mail-wkwebsitedatastore-v1:");
    hasher.update(canon.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_desktop_runtime::live_core::MAIL_DB;
    use morrow_secrets_store::MEMORY_SERVICE;
    use rusqlite::Connection;

    fn temp_profile() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap()
    }

    fn seed_db(dir: &Path) {
        let db = Connection::open(dir.join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT,
               from_addr TEXT, from_address TEXT, from_display_name TEXT,
               date_iso TEXT, date_source TEXT, list_sort_ts INTEGER, unread INTEGER,
               has_body INTEGER, body_complete INTEGER, body_warning TEXT,
               thread_id TEXT, snippet TEXT, text_body TEXT, html_body TEXT,
               to_json TEXT, cc_json TEXT, bcc_json TEXT, attachments_json TEXT,
               is_draft INTEGER, draft_pending INTEGER, rfc_message_id TEXT, in_reply_to TEXT
             );
             CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
             INSERT INTO messages VALUES (
               'm-1', 'syn-1', 'INBOX', 'Hello', 's@example.invalid', 's@example.invalid', 'Sender',
               '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '',
               'thr-1', 'Hello', 'Plain', '<p>Plain</p>', '[]', '[]', '[]', '[]', 0, 0, '<m@e>', NULL
             );",
        )
        .unwrap();
    }

    #[test]
    fn macos_live_adapter_wires_shared_core_quiescence_and_sandbox_secrets() {
        let dir = temp_profile();
        seed_db(dir.path());
        let live = LiveProfile::new_with_mode(dir.path().to_owned(), true).unwrap();
        assert_eq!(live.secrets_service(), MEMORY_SERVICE);

        let install = live.reply(Window::Main, &json!({ "channel": "host:updateInstall" }));
        let nonce = install["updatePrepareForInstall"]["nonce"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(nonce.starts_with("mac-upd-"));
        let blocked = live.reply(
            Window::Main,
            &json!({ "channel": "config:setTheme", "payload": "dark" }),
        );
        assert!(blocked["error"].is_string());

        let rejected = live.reply(
            Window::Main,
            &json!({ "channel": "host:updatePrepared", "payload": { "nonce": nonce, "ok": false } }),
        );
        assert_eq!(rejected["updateState"]["installing"], false);
        live.reply(
            Window::Main,
            &json!({ "channel": "host:updateStartupReady" }),
        );
        assert!(live.updater_startup_ready());

        let copy = live.reply(
            Window::Main,
            &json!({
                "channel": "reader:copyLocalMessageLink",
                "payload": { "accountId": "syn-1", "messageId": "m-1", "bodyEpoch": 0 }
            }),
        );
        assert_eq!(copy["value"]["ok"], true);
        let link = live.smoke_clipboard_text().unwrap().to_owned();
        let opened = live.open_local_link_url(Some(&link));
        assert_eq!(opened["openReader"], true);
    }

    #[test]
    fn macos_external_url_fence_records_in_smoke_and_streams_over_pipe_in_native_mode() {
        let dir = tempfile::tempdir().unwrap();
        let mut smoke = MacOsEffects::new(true, dir.path());
        assert_eq!(
            smoke.open_external_url("https://accounts.google.com/o/oauth2/auth"),
            Ok(ExternalUrlOutput::Recorded)
        );
        assert_eq!(
            smoke.open_external_url("http://127.0.0.1:4321/callback?code=1"),
            Ok(ExternalUrlOutput::Recorded)
        );
        assert!(smoke.open_external_url("http://example.com/bad").is_err());
        assert_eq!(
            smoke.smoke_external_urls(),
            [
                "https://accounts.google.com/o/oauth2/auth",
                "http://127.0.0.1:4321/callback?code=1"
            ]
        );

        let mut native_unattached = MacOsEffects::new_with_options_and_memory(
            ProfileMode::DefaultUser,
            false,
            false,
            dir.path(),
        );
        assert!(native_unattached
            .open_external_url("https://auth.openai.com/oauth/authorize")
            .is_err());

        #[derive(Clone, Default)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let buf = SharedBuf::default();
        let pipe: Arc<Mutex<Box<dyn io::Write + Send>>> =
            Arc::new(Mutex::new(Box::new(buf.clone())));
        let mut native = MacOsEffects::new_with_options_and_memory(
            ProfileMode::DefaultUser,
            false,
            false,
            dir.path(),
        );
        native.attach_host_pipe(pipe);
        assert!(native
            .open_external_url("http://127.0.0.1:4321/callback?code=1")
            .is_err());
        assert_eq!(
            native.open_external_url("https://auth.openai.com/oauth/authorize"),
            Ok(ExternalUrlOutput::Launched)
        );
        assert!(native.smoke_external_urls().is_empty());
        let written = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let frame: Value = serde_json::from_str(written.trim()).unwrap();
        assert_eq!(
            frame,
            json!({
                "hostAction": "openExternalUrl",
                "url": "https://auth.openai.com/oauth/authorize"
            })
        );
    }

    #[test]
    fn macos_default_profile_dir_resolution_and_safe_creation() {
        use std::os::unix::fs::PermissionsExt;

        let resolved_home =
            resolve_default_profile_dir_from(Some("/Users/alice"), None, None, None).unwrap();
        assert_eq!(
            resolved_home,
            PathBuf::from("/Users/alice/Library/Application Support/Morrow Mail")
        );
        let resolved_override = resolve_default_profile_dir_from(
            Some("/Users/alice"),
            Some("  /tmp/custom-user-data  "),
            Some("/tmp/ignored-mail-dir"),
            None,
        )
        .unwrap();
        assert_eq!(resolved_override, PathBuf::from("/tmp/custom-user-data"));
        assert!(resolve_default_profile_dir_from(None, Some(" \u{FEFF} "), None, None).is_err());

        let base = temp_profile();
        let nested = base.path().join("sub").join("Morrow Mail");
        let validated = validate_and_create_default_profile_dir(&nested).unwrap();
        assert_eq!(validated, nested);
        let mode = fs::symlink_metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let link = base.path().join("linked-profile");
        std::os::unix::fs::symlink(&nested, &link).unwrap();
        assert!(validate_and_create_default_profile_dir(&link).is_err());
        assert!(validate_and_create_default_profile_dir(&link.join("child")).is_err());
        assert!(validate_and_create_default_profile_dir(Path::new("relative/dir")).is_err());
    }

    #[test]
    fn macos_secrets_fence_isolates_sandbox_and_smoke_from_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let sandboxed =
            MacOsEffects::new_with_options(ProfileMode::SandboxedTemp, false, dir.path());
        assert_eq!(
            sandboxed.secrets_service(),
            morrow_secrets_store::MEMORY_SERVICE
        );
        assert_eq!(sandboxed.secrets_status()["mode"], "memory");
        assert_eq!(sandboxed.secrets_status()["sandboxed"], true);

        let default_smoke =
            MacOsEffects::new_with_options(ProfileMode::DefaultUser, true, dir.path());
        assert_eq!(
            default_smoke.secrets_service(),
            morrow_secrets_store::MEMORY_SERVICE
        );
        assert_eq!(default_smoke.secrets_status()["mode"], "memory");
        assert_eq!(default_smoke.secrets_status()["sandboxed"], true);

        if !env_secrets_is_memory() {
            let default_live =
                MacOsEffects::new_with_options(ProfileMode::DefaultUser, false, dir.path());
            assert_eq!(default_live.secrets_service(), SERVICE);
            assert_eq!(default_live.secrets_status()["mode"], "keychain");
            assert_eq!(
                default_live.secrets_status()["envelope"],
                "master-key-aead-v1"
            );
            assert_eq!(
                default_live.secrets_status()["masterKeyService"],
                MACOS_MASTER_KEY_SERVICE
            );
            assert_eq!(default_live.secrets_status()["sandboxed"], false);
        }
        assert!(!dir.path().join("secrets").exists());
    }

    #[test]
    fn macos_vault_envelope_status_and_sandbox_fence_remain_lazy() {
        let dir = tempfile::tempdir().unwrap();
        let expected_secrets_dir = dir.path().join("secrets");

        let vault_live = MacOsEffects::new_with_options_and_memory(
            ProfileMode::DefaultUser,
            false,
            false,
            dir.path(),
        );
        assert_eq!(vault_live.secrets_service(), SERVICE);
        assert_eq!(
            vault_live.secrets_status(),
            json!({
                "mode": "keychain",
                "envelope": "master-key-aead-v1",
                "masterKeyService": MACOS_MASTER_KEY_SERVICE,
                "sandboxed": false,
                "service": SERVICE,
            })
        );
        assert!(matches!(
            &vault_live.secrets,
            MacOsSecrets::Vault(store) if store.dir() == expected_secrets_dir
        ));
        assert!(
            !expected_secrets_dir.exists(),
            "Vault construction must remain lazy with zero directory or Keychain writes"
        );

        let memory_cases = [
            MacOsEffects::new_with_options_and_memory(
                ProfileMode::SandboxedTemp,
                false,
                false,
                dir.path(),
            ),
            MacOsEffects::new_with_options_and_memory(
                ProfileMode::DefaultUser,
                true,
                false,
                dir.path(),
            ),
            MacOsEffects::new_with_options_and_memory(
                ProfileMode::DefaultUser,
                false,
                true,
                dir.path(),
            ),
        ];
        for effects in memory_cases {
            assert_eq!(effects.secrets_service(), MEMORY_SERVICE);
            let status = effects.secrets_status();
            assert_eq!(status["mode"], "memory");
            assert_eq!(status["sandboxed"], true);
            assert!(status.get("envelope").is_none());
            assert!(matches!(effects.secrets, MacOsSecrets::Memory(_)));
            assert!(!expected_secrets_dir.exists());
        }
    }

    #[test]
    fn macos_sandboxed_and_memory_secrets_fence_external_urls_and_clipboard() {
        let dir = tempfile::tempdir().unwrap();
        let mut sandboxed = MacOsEffects::new_with_options_and_memory(
            ProfileMode::SandboxedTemp,
            false,
            false,
            dir.path(),
        );
        assert_eq!(
            sandboxed.open_external_url("https://accounts.google.com/o/oauth2/auth"),
            Ok(ExternalUrlOutput::Recorded)
        );
        assert!(matches!(
            sandboxed.write_clipboard("sandboxed-clip"),
            Ok(ClipboardOutput::InMemory)
        ));
        assert_eq!(sandboxed.smoke_clipboard_text(), Some("sandboxed-clip"));

        let mut mem_default = MacOsEffects::new_with_options_and_memory(
            ProfileMode::DefaultUser,
            false,
            true,
            dir.path(),
        );
        assert_eq!(
            mem_default.open_external_url("https://accounts.google.com/o/oauth2/auth"),
            Ok(ExternalUrlOutput::Recorded)
        );
        assert!(matches!(
            mem_default.write_clipboard("memory-clip"),
            Ok(ClipboardOutput::InMemory)
        ));
        assert_eq!(mem_default.smoke_clipboard_text(), Some("memory-clip"));
    }

    #[test]
    fn macos_legacy_morrow_mail_dir_and_settlement_cutover() {
        use morrow_sqlite_fts::{Command, Storage};

        // 1. Legacy morrow-mail/ with Rank 2 DB is chosen over Morrow Mail/ with Rank 0/1 shell/config.
        let fake_home = tempfile::tempdir().unwrap();
        let app_support = fake_home.path().join("Library").join("Application Support");
        let standard = app_support.join("Morrow Mail");
        let legacy = app_support.join("morrow-mail");
        fs::create_dir_all(&standard).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(standard.join("window-state.json"), "{}").unwrap();
        fs::write(standard.join("settings.json"), "{}").unwrap();

        let db_path = legacy.join(MAIL_DB);
        seed_db(&legacy);
        Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
                 INSERT INTO morrow_storage VALUES (1, 'mac-gen', 1);",
            )
            .unwrap();
        {
            let mut store = Storage::open(&db_path).unwrap();
            store
                .transact(&[Command {
                    sql: "INSERT INTO messages VALUES (
                        'm-2', 'syn-1', 'INBOX', 'From Journal', 'j@example.invalid', 'j@example.invalid', 'Journal',
                        '2026-07-11T10:00:00Z', 'header', 1783764000000, 1, 1, 1, '',
                        'thr-2', 'From Journal', 'Body', '<p>Body</p>', '[]', '[]', '[]', '[]', 0, 0, '<m2@e>', NULL
                    )".to_owned(),
                    bindings: vec![vec![]],
                }])
                .unwrap();
        }
        fs::write(legacy.join("mail.sqlite.live"), b"stale-live").unwrap();

        let chosen = resolve_default_profile_dir_from(
            Some(fake_home.path().to_str().unwrap()),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(chosen, legacy);

        // 2. Smoke mode (smoke=true) must NOT touch .journal or .live.
        let smoke_live = LiveProfile::new_default_memory_for_test(chosen.clone(), true).unwrap();
        assert!(legacy.join("mail.sqlite.journal").exists());
        assert!(legacy.join("mail.sqlite.live").exists());
        let blocked = smoke_live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:listAccounts" }),
        );
        assert_eq!(blocked["value"]["error"]["code"], "mail_journal");
        drop(smoke_live);

        // 3. DefaultUser (!smoke) settles MORROWJ1 in place and immediately reads journaled mail.
        let live = LiveProfile::new_default_memory_for_test(chosen, false).unwrap();
        assert!(!legacy.join("mail.sqlite.journal").exists());
        assert!(!legacy.join("mail.sqlite.live").exists());
        let accounts = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:listAccounts" }),
        );
        assert_eq!(accounts["value"]["success"], true);
        assert_eq!(accounts["value"]["data"][0]["id"], "syn-1");

        let list = live.reply_for_key(
            WindowKey::Main,
            &json!({
                "operation": "invoke",
                "channel": "mail:listFromCache",
                "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }
            }),
        );
        assert_eq!(list["value"]["success"], true);
        let items = list["value"]["data"]["emails"].as_array().unwrap();
        assert!(items.iter().any(|m| m["id"] == "m-2"));

        // 4. Corrupt journal fails closed without crashing window, logs storage.replay, preserves .journal.
        drop(live);
        fs::write(legacy.join("mail.sqlite.journal"), b"CORRUPT_HEADER").unwrap();
        let degraded = LiveProfile::new_default_memory_for_test(legacy.clone(), false).unwrap();
        assert!(legacy.join("mail.sqlite.journal").exists());
        assert!(degraded
            .debug_lines()
            .iter()
            .any(|line| line["stage"] == "storage.replay"));
        let err_reply = degraded.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:listAccounts" }),
        );
        assert_eq!(err_reply["value"]["error"]["code"], "mail_journal");
    }

    #[test]
    fn pipe_notification_sink_tracks_support_dispatches_and_updates_delivery_status() {
        use std::sync::mpsc;

        struct ChannelWriter {
            tx: mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl io::Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    let _ = self.tx.send(String::from_utf8_lossy(&line).into_owned());
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::TempDir::new().unwrap();
        let (tx, rx) = mpsc::channel::<String>();
        let shared_out: Arc<Mutex<Box<dyn io::Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter {
                tx,
                pending: Vec::new(),
            })));
        let live = LiveProfile::new_native_pipe_for_test(dir.path().to_path_buf()).unwrap();
        live.attach_host_pipe(shared_out);

        let initial = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(initial["value"]["data"]["state"], "unsupported");

        live.set_notifications_supported(true);
        let ready = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(ready["value"]["data"]["state"], "ready");

        let delivery = live.show_mail_notification_for_test(&MailNotificationRequest {
            id: "notif-mac-1".to_owned(),
            title: "Morrow Mail".to_owned(),
            body: "New mail received".to_owned(),
        });
        assert_eq!(delivery, Ok(NotificationDelivery::Dispatched));
        let wire: Value = serde_json::from_str(rx.recv().unwrap().trim()).unwrap();
        assert_eq!(wire["hostAction"], "showNotification");
        assert_eq!(wire["id"], "notif-mac-1");
        assert_eq!(wire["title"], "Morrow Mail");
        assert_eq!(wire["body"], "New mail received");

        live.record_notification_delivery_result(false, false);
        let failed = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(failed["value"]["data"]["state"], "failed");

        live.record_notification_delivery_result(true, false);
        let recovered = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(recovered["value"]["data"]["state"], "ready");
    }

    #[test]
    fn website_data_store_uuid_is_deterministic_per_canonical_profile_and_valid_rfc4122() {
        let dir_a = tempfile::TempDir::new().unwrap();
        let dir_b = tempfile::TempDir::new().unwrap();
        let uuid_a1 = website_data_store_uuid(dir_a.path()).unwrap();
        let uuid_a2 = website_data_store_uuid(&dir_a.path().join(".")).unwrap();
        let uuid_b = website_data_store_uuid(dir_b.path()).unwrap();

        assert_eq!(uuid_a1, uuid_a2);
        assert_ne!(uuid_a1, uuid_b);
        assert_eq!(uuid_a1.len(), 36);
        let parts: Vec<&str> = uuid_a1.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert!(parts[2].starts_with('5'));
        assert!(matches!(
            parts[3].chars().next(),
            Some('8' | '9' | 'a' | 'b')
        ));
    }

    #[test]
    fn macos_arrange_reader_pair_gates_on_open_reader_and_streams_host_action() {
        use std::sync::mpsc;

        struct ChannelWriter(mpsc::Sender<String>);
        impl io::Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let text = String::from_utf8_lossy(buf).into_owned();
                self.0
                    .send(text)
                    .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))?;
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = temp_profile();
        seed_db(dir.path());
        let (tx, rx) = mpsc::channel::<String>();
        let pipe: Arc<Mutex<Box<dyn io::Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter(tx))));
        let live = LiveProfile::new_with_mode(dir.path().to_owned(), true).unwrap();
        live.attach_window_pipe(pipe);

        let closed = live.reply(Window::Main, &json!({ "channel": "reader:arrangePair" }));
        assert_eq!(closed["value"]["ok"], false);
        assert!(rx.try_recv().is_err());

        let opened = live.reply(
            Window::Main,
            &json!({
                "channel": "reader:open",
                "payload": { "accountId": "syn-1", "messageId": "m-1" }
            }),
        );
        assert_eq!(opened["value"]["ok"], true);

        let arranged = live.reply(Window::Main, &json!({ "channel": "reader:arrangePair" }));
        assert_eq!(arranged["value"]["ok"], true);
        let frame: Value = serde_json::from_str(rx.recv().unwrap().trim()).unwrap();
        assert_eq!(frame, json!({ "hostAction": "arrangeReaderPair" }));

        live.close_reader();
        let after_close = live.reply(Window::Main, &json!({ "channel": "reader:arrangePair" }));
        assert_eq!(after_close["value"]["ok"], false);
    }

    #[test]
    fn macos_prepare_receipt_pdf_supports_html_and_plain_presentations() {
        let dir = temp_profile();
        seed_db(dir.path());
        let live = LiveProfile::new_with_mode(dir.path().to_owned(), true).unwrap();

        let html_res = live.prepare_receipt_pdf("syn-1", "m-1", "html");
        let html_doc = html_res["value"]["html"].as_str().unwrap();
        assert!(html_doc.contains("<p>Plain</p>"));

        let plain_res = live.prepare_receipt_pdf("syn-1", "m-1", "plain");
        let plain_doc = plain_res["value"]["html"].as_str().unwrap();
        assert!(plain_doc.contains("<div class=\"plain\""));
    }

    #[test]
    fn macos_pending_install_commit_consumes_once_and_rejects_tamper() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_profile();
        let canon_root = fs::canonicalize(root.path()).unwrap();
        let profile = canon_root.join("profile");
        let updates = profile.join("updates");
        fs::create_dir_all(&updates).unwrap();
        fs::set_permissions(&updates, fs::Permissions::from_mode(0o700)).unwrap();

        let target_app = canon_root.join("Morrow Mail.app");
        let staging = canon_root.join(".morrow-update-v2.2.1");
        fs::create_dir_all(&target_app).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();

        let artifact = updates.join("Morrow-Mail-arm64-mac.zip");
        fs::write(&artifact, b"zip-bytes").unwrap();

        let now = 1_796_880_000_000u64;
        let pid = std::process::id();
        let commit_path = updates.join(PENDING_INSTALL_COMMIT_FILE);

        assert_eq!(
            take_and_validate_macos_install_commit(&profile, &target_app, "2.2.0", pid, now)
                .unwrap(),
            None
        );

        let valid_payload = json!({
            "schemaVersion": 1,
            "pid": pid,
            "createdAtMs": now - 5_000,
            "platform": "darwin",
            "version": "2.2.1",
            "targetPath": target_app,
            "stagingDir": staging,
            "artifactPath": artifact,
            "expectedDigest": "a".repeat(64),
            "expectedSize": 9
        });
        write_private_atomic_file(&commit_path, &serde_json::to_vec(&valid_payload).unwrap())
            .unwrap();
        let parsed =
            take_and_validate_macos_install_commit(&profile, &target_app, "2.2.0", pid, now)
                .unwrap()
                .expect("valid commit");
        assert_eq!(parsed.version, "2.2.1");
        assert_eq!(parsed.target_path, target_app);
        assert_eq!(parsed.staging_dir, staging);
        assert!(
            !commit_path.exists(),
            "commit must be removed on single read"
        );

        // Same-version and downgrade commits must be rejected and still deleted.
        for bad_ver in ["2.2.0", "2.1.9"] {
            let mut non_newer = valid_payload.clone();
            non_newer["version"] = json!(bad_ver);
            write_private_atomic_file(&commit_path, &serde_json::to_vec(&non_newer).unwrap())
                .unwrap();
            assert!(
                take_and_validate_macos_install_commit(&profile, &target_app, "2.2.0", pid, now)
                    .is_err(),
                "expected version {bad_ver} vs 2.2.0 to be rejected"
            );
            assert!(!commit_path.exists());
        }

        // Expired and wrong-PID commits must fail and still be deleted.
        let mut expired = valid_payload.clone();
        expired["createdAtMs"] = json!(now - PENDING_INSTALL_MAX_AGE_MS - 1);
        write_private_atomic_file(&commit_path, &serde_json::to_vec(&expired).unwrap()).unwrap();
        assert!(
            take_and_validate_macos_install_commit(&profile, &target_app, "2.2.0", pid, now)
                .is_err()
        );
        assert!(!commit_path.exists());

        let mut wrong_pid = valid_payload.clone();
        wrong_pid["pid"] = json!(pid + 1);
        write_private_atomic_file(&commit_path, &serde_json::to_vec(&wrong_pid).unwrap()).unwrap();
        assert!(
            take_and_validate_macos_install_commit(&profile, &target_app, "2.2.0", pid, now)
                .is_err()
        );
        assert!(!commit_path.exists());

        // Group/world-readable commit must be rejected.
        write_private_atomic_file(&commit_path, &serde_json::to_vec(&valid_payload).unwrap())
            .unwrap();
        fs::set_permissions(&commit_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            take_and_validate_macos_install_commit(&profile, &target_app, "2.2.0", pid, now)
                .is_err()
        );
    }

    #[test]
    fn macos_startup_recovery_scans_bundle_parent_for_manual_trust_rollback() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_profile();
        let canon_root = fs::canonicalize(root.path()).unwrap();
        let profile = canon_root.join("profile");
        let apps_dir = canon_root.join("apps");
        let target_app = apps_dir.join("Morrow Mail.app");
        let other_app = apps_dir.join("Other.app");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&target_app).unwrap();
        fs::create_dir_all(&other_app).unwrap();

        let our_staging = apps_dir.join(".morrow-update-v2.2.1");
        let other_staging = apps_dir.join(".morrow-update-v9.9.9");
        fs::create_dir_all(&our_staging).unwrap();
        fs::create_dir_all(&other_staging).unwrap();
        fs::set_permissions(&our_staging, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&other_staging, fs::Permissions::from_mode(0o700)).unwrap();

        write_private_atomic_file(
            &our_staging.join("journal.json"),
            &serde_json::to_vec(&json!({
                "state": "rolled-back",
                "version": "2.2.1",
                "target": target_app,
                "sha256": "0".repeat(64),
                "size": 100,
                "bytesWritten": 100,
                "reason": "UPDATE_MANUAL_TRUST"
            }))
            .unwrap(),
        )
        .unwrap();
        write_private_atomic_file(
            &other_staging.join("journal.json"),
            &serde_json::to_vec(&json!({
                "state": "failed",
                "version": "9.9.9",
                "target": other_app,
                "sha256": "1".repeat(64),
                "size": 100,
                "bytesWritten": 100
            }))
            .unwrap(),
        )
        .unwrap();

        let scan = startup_recovery_with_bundle(&profile, Some((&target_app, &apps_dir)));
        assert_eq!(
            scan.diagnostic.as_deref(),
            Some(morrow_updater_policy::execution::MANUAL_TRUST_MESSAGE)
        );
        let recs = scan.records.unwrap();
        let arr = recs.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["staging"], ".morrow-update-v2.2.1");
        assert_eq!(arr[0]["state"], "rolled-back");
    }

    #[test]
    fn p1_w5_a_macos_event_wake_exit_settles_mail_sqlite_to_delete_1_1() {
        let dir = temp_profile();
        let live = LiveProfile::new_with_mode(dir.path().to_path_buf(), false).unwrap();
        let db_path = dir.path().join("mail.sqlite");

        // Mirror main.rs wiring where the event_wake closure captures a LiveProfile clone.
        let event_live = live.clone();
        live.set_event_wake(move || {
            let _ = event_live.drain_all_events();
        });

        // Exercise a live SQLite write/read so mail.sqlite is opened in LiveWal mode.
        let _ = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:listAccounts", "payload": {} }),
        );
        assert!(db_path.exists(), "mail.sqlite must be initialized");

        // Mirror main.rs shutdown: break the event_wake cycle and settle the cached DB.
        live.clear_event_wake();
        live.close_cached_db();
        drop(live);

        assert_eq!(
            morrow_storage_core::read_sqlite_header_versions(&db_path).unwrap(),
            [1, 1],
            "macOS exit with event_wake must settle mail.sqlite back to DELETE [1, 1]"
        );
        assert!(
            !dir.path().join("mail.sqlite-wal").exists(),
            "mail.sqlite-wal must be removed on clean exit"
        );
        assert!(
            !dir.path().join("mail.sqlite-shm").exists(),
            "mail.sqlite-shm must be removed on clean exit"
        );
    }
}
