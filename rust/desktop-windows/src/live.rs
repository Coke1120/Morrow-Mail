#![forbid(unsafe_code)]

use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{mpsc, Arc},
    task::{Context, Poll, Wake, Waker},
    time::{Duration, Instant},
};

use morrow_desktop_runtime::{
    live_core::{
        async_ipc::{is_ai_lane_spoke_channel, is_slow_spoke_channel, SpokePool},
        is_allowed_readable_file, scan_startup_recovery, ClipboardOutput, ExternalUrlDispatch,
        ExternalUrlOutput, LiveCore, MailNotificationRequest, MemorySandboxSecrets,
        NotificationDelivery, PlatformEffects, RecoveryScan,
    },
    paths::{
        resolve as resolve_runtime_paths, select_default_user_data_dir, Environment, Platform,
    },
};
use morrow_ipc_dispatcher::session::WindowKey;
#[cfg(windows)]
use morrow_secrets_store::{DpapiStore, SecretKey, SecretStore, VaultRecord};
use morrow_secrets_store::{
    StoreError, StoreErrorKind, MEMORY_SERVICE, SERVICE as SECRETS_SERVICE,
};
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
    fn prepare_open_url(
        &mut self,
        url: &str,
    ) -> Result<Option<Box<dyn FnOnce() -> Result<(), String> + Send>>, String> {
        self.open_url(url)?;
        Ok(None)
    }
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

#[cfg_attr(not(windows), allow(dead_code))]
pub struct DispatchedExternalUrlSink {
    ui_thread_id: std::thread::ThreadId,
    direct_open: Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
    dispatch_to_ui: Arc<dyn Fn(String) -> Result<(), String> + Send + Sync>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl DispatchedExternalUrlSink {
    pub fn new(
        ui_thread_id: std::thread::ThreadId,
        direct_open: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
        dispatch_to_ui: impl Fn(String) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            ui_thread_id,
            direct_open: Box::new(direct_open),
            dispatch_to_ui: Arc::new(dispatch_to_ui),
        }
    }
}

impl ExternalUrlSink for DispatchedExternalUrlSink {
    fn open_url(&mut self, url: &str) -> Result<(), String> {
        match self.prepare_open_url(url)? {
            None => Ok(()),
            Some(run) => run(),
        }
    }

    fn prepare_open_url(
        &mut self,
        url: &str,
    ) -> Result<Option<Box<dyn FnOnce() -> Result<(), String> + Send>>, String> {
        let validated = morrow_ipc_dispatcher::spoke::validate_external_url(url)?;
        if !validated.starts_with("https://") {
            return Err("Native Windows browser only opens https:// URLs".to_owned());
        }
        if std::thread::current().id() == self.ui_thread_id {
            (self.direct_open)(validated)?;
            Ok(None)
        } else {
            let dispatch = Arc::clone(&self.dispatch_to_ui);
            let target = validated.to_owned();
            Ok(Some(Box::new(move || dispatch(target))))
        }
    }

    fn is_native(&self) -> bool {
        true
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn wait_bool_future_with_timeout<E: std::fmt::Display>(
    mut fut: impl Future<Output = Result<bool, E>> + Unpin,
    timeout: Duration,
) -> Result<(), String> {
    struct ChannelWake(mpsc::SyncSender<()>);

    impl Wake for ChannelWake {
        fn wake(self: Arc<Self>) {
            let _ = self.0.try_send(());
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let _ = self.0.try_send(());
        }
    }

    let (tx, rx) = mpsc::sync_channel(1);
    let waker = Waker::from(Arc::new(ChannelWake(tx)));
    let mut cx = Context::from_waker(&waker);
    let deadline = Instant::now() + timeout;
    loop {
        match Pin::new(&mut fut).poll(&mut cx) {
            Poll::Ready(Ok(true)) => return Ok(()),
            Poll::Ready(Ok(false)) => return Err("Could not open external browser".to_owned()),
            Poll::Ready(Err(err)) => return Err(err.to_string()),
            Poll::Pending => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || rx.recv_timeout(remaining).is_err() {
                    return Err("Could not open external browser".to_owned());
                }
            }
        }
    }
}

pub trait NotificationSink {
    fn is_supported(&self) -> bool;
    fn show(&mut self, request: &MailNotificationRequest) -> Result<NotificationDelivery, String>;
    fn smoke_notifications(&self) -> &[MailNotificationRequest] {
        &[]
    }
}

#[derive(Default)]
pub struct MemoryNotificationSink {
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

    fn smoke_notifications(&self) -> &[MailNotificationRequest] {
        &self.notifications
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProfileMode {
    SandboxedTemp,
    DefaultUser,
}

fn env_secrets_is_memory() -> bool {
    std::env::var("MORROW_MAIL_SECRETS").is_ok_and(|value| value.trim() == "memory")
}

enum WindowsSecrets {
    Memory(SandboxSecretStore),
    #[cfg(windows)]
    Dpapi(DpapiStore),
}

pub struct WindowsEffects {
    profile_mode: ProfileMode,
    sandboxed_effects: bool,
    clipboard: Box<dyn ClipboardSink + Send>,
    external_urls: Box<dyn ExternalUrlSink + Send>,
    notifications: Box<dyn NotificationSink + Send>,
    protocol_registrar: Box<dyn ProtocolRegistrar + Send>,
    secrets: WindowsSecrets,
    reader_open: bool,
    arrange_reader_pair_requested: bool,
}

impl Default for WindowsEffects {
    fn default() -> Self {
        Self {
            profile_mode: ProfileMode::SandboxedTemp,
            sandboxed_effects: true,
            clipboard: Box::new(MemoryClipboardSink::default()),
            external_urls: Box::new(MemoryExternalUrlSink::default()),
            notifications: Box::new(MemoryNotificationSink::default()),
            protocol_registrar: Box::new(NoopProtocolRegistrar),
            secrets: WindowsSecrets::Memory(SandboxSecretStore::default()),
            reader_open: false,
            arrange_reader_pair_requested: false,
        }
    }
}

impl WindowsEffects {
    fn new_with_options(profile_mode: ProfileMode, smoke: bool) -> io::Result<Self> {
        Self::new_with_options_and_memory(profile_mode, smoke, env_secrets_is_memory())
    }

    fn new_with_options_and_memory(
        profile_mode: ProfileMode,
        smoke: bool,
        force_memory: bool,
    ) -> io::Result<Self> {
        let use_memory = profile_mode == ProfileMode::SandboxedTemp || smoke || force_memory;
        let secrets = if use_memory {
            WindowsSecrets::Memory(SandboxSecretStore::default())
        } else {
            #[cfg(windows)]
            {
                let dir = DpapiStore::default_dir()
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
                let store = DpapiStore::open_or_create(dir, SECRETS_SERVICE)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
                WindowsSecrets::Dpapi(store)
            }
            #[cfg(not(windows))]
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Windows DPAPI secrets require Windows",
                ));
            }
        };
        Ok(Self {
            profile_mode,
            sandboxed_effects: use_memory,
            clipboard: Box::new(MemoryClipboardSink::default()),
            external_urls: Box::new(MemoryExternalUrlSink::default()),
            notifications: Box::new(MemoryNotificationSink::default()),
            protocol_registrar: Box::new(NoopProtocolRegistrar),
            secrets,
            reader_open: false,
            arrange_reader_pair_requested: false,
        })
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
        match self.prepare_open_external_url(url)? {
            ExternalUrlDispatch::Output(output) => Ok(output),
            ExternalUrlDispatch::Deferred(run) => run(),
        }
    }

    fn prepare_open_external_url(&mut self, url: &str) -> Result<ExternalUrlDispatch, String> {
        let validated = morrow_ipc_dispatcher::spoke::validate_external_url(url)?;
        let output = if self.external_urls.is_native() {
            ExternalUrlOutput::Launched
        } else {
            ExternalUrlOutput::Recorded
        };
        match self.external_urls.prepare_open_url(validated)? {
            None => Ok(ExternalUrlDispatch::Output(output)),
            Some(run) => Ok(ExternalUrlDispatch::Deferred(Box::new(move || {
                run()?;
                Ok(output)
            }))),
        }
    }

    fn smoke_external_urls(&self) -> &[String] {
        self.external_urls.smoke_urls()
    }

    fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
        let dir = match self.profile_mode {
            ProfileMode::SandboxedTemp => validate_profile_dir(directory)?,
            ProfileMode::DefaultUser => validate_and_create_default_profile_dir(directory)?,
        };
        if matches!(self.secrets, WindowsSecrets::Memory(_)) {
            SandboxSecretStore::validate_isolated_dir(&dir)
                .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;
        }
        Ok(dir)
    }

    fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
        open_regular_profile_file(directory, filename)
    }

    fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
        match &self.secrets {
            WindowsSecrets::Memory(store) => store.memory.get_raw(account),
            #[cfg(windows)]
            WindowsSecrets::Dpapi(store) => {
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
            WindowsSecrets::Memory(store) => store.memory.set_raw(account, secret_json),
            #[cfg(windows)]
            WindowsSecrets::Dpapi(store) => {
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
            WindowsSecrets::Memory(store) => store.memory.delete_raw(account),
            #[cfg(windows)]
            WindowsSecrets::Dpapi(store) => {
                let key = SecretKey::new(account.to_owned())
                    .map_err(|_| "Invalid secret key".to_owned())?;
                store.delete(&key).map_err(|err| err.to_string())
            }
        }
    }

    fn secrets_service(&self) -> &str {
        match &self.secrets {
            WindowsSecrets::Memory(_) => MEMORY_SERVICE,
            #[cfg(windows)]
            WindowsSecrets::Dpapi(store) => store.service(),
        }
    }

    fn secrets_status(&self) -> Value {
        match &self.secrets {
            WindowsSecrets::Memory(store) => store.status(),
            #[cfg(windows)]
            WindowsSecrets::Dpapi(_) => json!({
                "mode": "dpapi",
                "sandboxed": false,
                "defaultAppDataSecretsForbidden": false,
                "legacyDpapiReadOnly": true,
            }),
        }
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
        self.notifications.smoke_notifications()
    }

    fn on_reader_open(&mut self, _seed: &Value) {
        self.reader_open = true;
        self.arrange_reader_pair_requested = false;
    }

    fn on_reader_close(&mut self) {
        self.reader_open = false;
        self.arrange_reader_pair_requested = false;
    }

    fn arrange_reader_pair(&mut self) -> Value {
        if !self.reader_open {
            return json!({
                "ok": false,
                "message": "Could not place the reader windows side by side."
            });
        }
        self.arrange_reader_pair_requested = true;
        json!({ "ok": true })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CascadePlacement {
    pub width: f64,
    pub height: f64,
    pub position: Option<(f64, f64)>,
}

fn primary_work_area(displays: &Value) -> Option<WindowRect> {
    let items = displays.as_array()?;
    items.iter().find_map(|display| {
        let area = display.get("workArea")?;
        let x = area.get("x")?.as_f64().filter(|v| v.is_finite())?;
        let y = area.get("y")?.as_f64().filter(|v| v.is_finite())?;
        let width = area
            .get("width")?
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 1.0)?;
        let height = area
            .get("height")?
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 1.0)?;
        Some(WindowRect {
            x,
            y,
            width,
            height,
        })
    })
}

/// Computes centered-plus-cascade placement for secondary Compose/Translate windows
/// within the target display's `workArea` in logical pixels.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn cascade_secondary_window_bounds(
    default_width: f64,
    default_height: f64,
    min_width: f64,
    min_height: f64,
    active_secondary_count: usize,
    displays: &Value,
) -> CascadePlacement {
    let Some(area) = primary_work_area(displays) else {
        return CascadePlacement {
            width: default_width,
            height: default_height,
            position: None,
        };
    };
    let width = default_width.min(area.width).max(min_width.min(area.width));
    let height = default_height
        .min(area.height)
        .max(min_height.min(area.height));
    let base_x = area.x + ((area.width - width) / 2.0).max(0.0).round();
    let base_y = area.y + ((area.height - height) / 2.0).max(0.0).round();
    let max_x = (area.x + area.width - width).max(area.x);
    let max_y = (area.y + area.height - height).max(area.y);
    let step = active_secondary_count % 8;
    let mut x = base_x + (step as f64) * 28.0;
    let mut y = base_y + (step as f64) * 28.0;
    if x > max_x || y > max_y {
        let wrap = ((step % 4) as f64) * 20.0;
        x = base_x + wrap;
        y = base_y + wrap;
    }
    CascadePlacement {
        width,
        height,
        position: Some((x.clamp(area.x, max_x), y.clamp(area.y, max_y))),
    }
}

/// Splits the active `workArea` into non-overlapping left/right half-width frames.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn arrange_reader_pair_bounds(displays: &Value) -> Option<(WindowRect, WindowRect)> {
    let area = primary_work_area(displays)?;
    if area.width < 2.0 || area.height < 2.0 {
        return None;
    }
    let left_width = (area.width / 2.0).floor();
    let right_width = area.width - left_width;
    Some((
        WindowRect {
            x: area.x,
            y: area.y,
            width: left_width,
            height: area.height,
        },
        WindowRect {
            x: area.x + left_width,
            y: area.y,
            width: right_width,
            height: area.height,
        },
    ))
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
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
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

pub(crate) fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn resolve_default_profile_dir() -> io::Result<PathBuf> {
    let user_data = std::env::var("MORROW_USER_DATA").ok();
    let mail_dir = std::env::var("MORROW_MAIL_DIR").ok();
    let ai_config_dir = std::env::var("MORROW_AI_CONFIG_DIR").ok();
    let portable_dir = std::env::var("PORTABLE_EXECUTABLE_DIR").ok();
    let appdata = std::env::var("APPDATA").ok();
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok();
    resolve_default_profile_dir_from(
        Platform::Win32,
        home.as_deref(),
        appdata.as_deref(),
        portable_dir.as_deref(),
        user_data.as_deref(),
        mail_dir.as_deref(),
        ai_config_dir.as_deref(),
    )
}

fn trim_ecmascript(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{0085}') || c == '\u{FEFF}')
}

fn resolve_default_profile_dir_from(
    platform: Platform,
    home: Option<&str>,
    appdata: Option<&str>,
    portable_dir: Option<&str>,
    morrow_user_data: Option<&str>,
    morrow_mail_dir: Option<&str>,
    morrow_ai_config_dir: Option<&str>,
) -> io::Result<PathBuf> {
    let env = Environment {
        morrow_user_data,
        morrow_mail_dir,
        morrow_ai_config_dir,
        appdata,
    };
    let has_env_override = [morrow_user_data, morrow_mail_dir, morrow_ai_config_dir]
        .into_iter()
        .flatten()
        .find(|v| !v.is_empty())
        .is_some_and(|v| !trim_ecmascript(v).is_empty());
    if has_env_override {
        let resolved = resolve_runtime_paths(platform, "", &env, None, None);
        return Ok(PathBuf::from(resolved.user_data));
    }
    if let Some(portable_root) = portable_dir.map(trim_ecmascript).filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(portable_root).join("morrow-portable-data");
        match fs::symlink_metadata(&candidate) {
            Ok(meta) => {
                if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(&meta) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Portable data directory must be a regular directory without reparse points",
                    ));
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    let appdata_trimmed = appdata.map(trim_ecmascript).unwrap_or("");
    let home_trimmed = home.map(trim_ecmascript).unwrap_or("");
    if appdata_trimmed.is_empty() && home_trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Missing APPDATA and USERPROFILE for Morrow Mail profile",
        ));
    }
    select_default_user_data_dir(platform, home_trimmed, &env)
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
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        #[cfg(unix)]
        if prefix == Path::new("/var") || prefix == Path::new("/tmp") {
            continue;
        }
        if let Component::Normal(part) = component {
            if let Some(name) = part.to_str() {
                if name.contains('\0') || name.ends_with(['.', ' ']) {
                    return Err(invalid("Invalid profile path component"));
                }
            }
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_dir() {
                    return Err(invalid(
                        "Profile path cannot traverse symlinks, reparse points, or non-directory entries",
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&prefix) {
                    Ok(()) => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt as _;
                            fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700))?;
                        }
                    }
                    Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(create_err) => return Err(create_err),
                }
                let meta = fs::symlink_metadata(&prefix)?;
                if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_dir() {
                    return Err(invalid(
                        "Profile path cannot traverse symlinks, reparse points, or non-directory entries",
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }
    let meta = fs::symlink_metadata(directory)?;
    if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(&meta) {
        return Err(invalid(
            "Profile path must be a regular directory without symlinks or reparse points",
        ));
    }
    Ok(directory.to_path_buf())
}

#[derive(Clone)]
pub struct LiveProfile {
    core: LiveCore<WindowsEffects>,
}

impl LiveProfile {
    pub fn new(directory: PathBuf) -> io::Result<Self> {
        Ok(Self {
            core: LiveCore::new(
                directory,
                WindowsEffects::new_with_options(ProfileMode::SandboxedTemp, true)?,
            )?,
        })
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn new_with_mode(directory: PathBuf, smoke: bool) -> io::Result<Self> {
        Ok(Self {
            core: LiveCore::new_with_options(
                directory,
                WindowsEffects::new_with_options(ProfileMode::SandboxedTemp, smoke)?,
                false,
                !smoke,
            )?,
        })
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn new_default(directory: PathBuf, smoke: bool) -> io::Result<Self> {
        Ok(Self {
            core: LiveCore::new_with_settlement(
                directory,
                WindowsEffects::new_with_options(ProfileMode::DefaultUser, smoke)?,
                !smoke,
            )?,
        })
    }

    #[cfg(test)]
    pub fn new_default_memory_for_test(directory: PathBuf, smoke: bool) -> io::Result<Self> {
        Ok(Self {
            core: LiveCore::new_with_settlement(
                directory,
                WindowsEffects::new_with_options_and_memory(ProfileMode::DefaultUser, smoke, true)?,
                !smoke,
            )?,
        })
    }

    #[cfg(test)]
    pub fn debug_lines(&self) -> Vec<Value> {
        self.core.debug_lines()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn directory(&self) -> &Path {
        self.core.directory()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn is_sandboxed_effects(&self) -> bool {
        self.core.with_effects(|effects| effects.sandboxed_effects)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_clipboard_sink(&self, sink: Box<dyn ClipboardSink + Send>) {
        self.core.with_effects(|effects| effects.clipboard = sink);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_protocol_registrar(&self, registrar: Box<dyn ProtocolRegistrar + Send>) {
        self.core
            .with_effects(|effects| effects.protocol_registrar = registrar);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn smoke_clipboard_text(&self) -> Option<String> {
        self.core.smoke_clipboard_text()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_external_url_sink(&self, sink: Box<dyn ExternalUrlSink + Send>) {
        self.core
            .with_effects(|effects| effects.external_urls = sink);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn open_external_url(&self, url: &str) -> Result<ExternalUrlOutput, String> {
        self.core.open_external_url(url)
    }

    #[cfg(test)]
    pub fn open_external_url_for_test(&self, url: &str) -> Result<ExternalUrlOutput, String> {
        self.core.open_external_url(url)
    }

    #[cfg(test)]
    pub fn smoke_external_urls(&self) -> Vec<String> {
        self.core.smoke_external_urls()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_notification_sink(&self, sink: Box<dyn NotificationSink + Send>) {
        self.core
            .with_effects(|effects| effects.notifications = sink);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn activate_notification(&self, notification_id: &str) -> bool {
        self.core.activate_notification(notification_id)
    }

    #[cfg(test)]
    pub fn smoke_mail_notifications(&self) -> Vec<MailNotificationRequest> {
        self.core
            .with_effects(|effects| effects.smoke_mail_notifications().to_vec())
    }

    #[cfg(test)]
    pub fn show_mail_notification_for_test(
        &self,
        request: &MailNotificationRequest,
    ) -> Result<NotificationDelivery, String> {
        self.core
            .with_effects(|effects| effects.show_mail_notification(request))
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn last_link_notice(&self) -> Option<String> {
        self.core.last_link_notice()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn sandbox_status(&self) -> Value {
        self.core.sandbox_status()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn seed_smoke_update_ready(&self, version: &str) {
        self.core.seed_smoke_update_ready(version);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn counts(&self) -> usize {
        self.core.counts()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn close_reader(&self, generation: Option<u64>) {
        self.core.close_reader();
        if let Some(gen_id) = generation {
            self.core.close_window(WindowKey::Reader(gen_id));
        }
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
        &self,
        account_id: &str,
        email_id: &str,
        presentation: &str,
    ) -> Value {
        self.core
            .prepare_receipt_pdf(account_id, email_id, presentation)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn start_receipt_preview(&self, byte_len: usize) -> Value {
        self.core.start_receipt_preview(byte_len)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn cancel_receipt_preview(&self) {
        self.core.cancel_receipt_preview();
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_event_wake(&self, wake: impl Fn() + Send + Sync + 'static) {
        self.core.set_event_wake(wake);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn is_slow_request(window: morrow_ipc_dispatcher::Window, body: &Value) -> bool {
        is_slow_spoke_channel(window, body)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn spawn_slow_reply(
        &self,
        pool: &SpokePool,
        key: WindowKey,
        body: Value,
        on_complete: impl FnOnce(Value) + Send + 'static,
    ) -> Result<(), &'static str> {
        self.spawn_slow_reply_with_shell_save_auth(pool, key, body, false, on_complete)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn spawn_slow_reply_with_shell_save_auth(
        &self,
        pool: &SpokePool,
        key: WindowKey,
        body: Value,
        shell_save_authorized: bool,
        on_complete: impl FnOnce(Value) + Send + 'static,
    ) -> Result<(), &'static str> {
        let live_bg = self.clone();
        let ai_lane = is_ai_lane_spoke_channel(key.window(), &body);
        pool.spawn_on_lane(ai_lane, move || {
            let reply =
                live_bg.reply_for_key_with_shell_save_auth(key, &body, shell_save_authorized);
            on_complete(reply);
        })
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn reply_for_key(&self, key: WindowKey, body: &Value) -> Value {
        self.core.reply_for_key(key, body)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn reply_for_key_with_shell_save_auth(
        &self,
        key: WindowKey,
        body: &Value,
        shell_save_authorized: bool,
    ) -> Value {
        self.core
            .reply_for_key_with_shell_save_auth(key, body, shell_save_authorized)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn drain_all_events(&self) -> Vec<(WindowKey, Vec<Value>)> {
        self.core.drain_all_events()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn cancel_window(&self, key: WindowKey) -> usize {
        self.core.cancel_window(key)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn close_window(&self, key: WindowKey) -> bool {
        self.core.cancel_window(key);
        self.core.close_window(key)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn open_local_message_link(&self, link: Option<&str>) -> Result<Value, &'static str> {
        self.core.open_local_message_link(link)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn take_arrange_reader_pair_request(&self) -> bool {
        self.core.with_effects(|effects| {
            let requested = effects.arrange_reader_pair_requested;
            effects.arrange_reader_pair_requested = false;
            requested
        })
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
        let live = LiveProfile::new(dir.path().to_owned()).unwrap();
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

    #[test]
    fn windows_dispatched_external_url_sink_routes_worker_calls_to_ui_and_keeps_ui_direct() {
        use std::sync::{mpsc, Arc, Mutex};

        let ui_id = std::thread::current().id();
        let direct_urls = Arc::new(Mutex::new(Vec::<String>::new()));
        let ui_dispatched_urls = Arc::new(Mutex::new(Vec::<String>::new()));
        let direct_log = Arc::clone(&direct_urls);
        let (tx, rx) = mpsc::channel::<(String, mpsc::Sender<Result<(), String>>)>();

        let mut sink = DispatchedExternalUrlSink::new(
            ui_id,
            move |url| {
                direct_log.lock().unwrap().push(url.to_owned());
                Ok(())
            },
            move |url| {
                let (reply_tx, reply_rx) = mpsc::channel();
                tx.send((url, reply_tx))
                    .map_err(|_| "UI loop closed".to_owned())?;
                reply_rx.recv().map_err(|_| "UI reply dropped".to_owned())?
            },
        );

        // UI thread calls must run directly without hopping to the event loop.
        assert!(sink.is_native());
        assert_eq!(
            sink.open_url("https://github.com/Coke1120/Morrow-Mail/releases"),
            Ok(())
        );
        assert_eq!(
            *direct_urls.lock().unwrap(),
            vec!["https://github.com/Coke1120/Morrow-Mail/releases"]
        );
        assert!(rx.try_recv().is_err());

        // Non-https and userinfo URLs fail closed before dispatching.
        assert!(sink.open_url("http://127.0.0.1:4321/callback").is_err());
        assert!(sink
            .open_url("https://user:pass@accounts.google.com/auth")
            .is_err());

        // Background SpokePool worker calls must hop onto the UI thread and return its result.
        let sink_cell = Arc::new(Mutex::new(sink));
        let worker_sink = Arc::clone(&sink_cell);
        let worker = std::thread::spawn(move || {
            worker_sink
                .lock()
                .unwrap()
                .open_url("https://accounts.google.com/o/oauth2/v2/auth?client_id=1")
        });

        let (received_url, reply_tx) = rx.recv().unwrap();
        ui_dispatched_urls
            .lock()
            .unwrap()
            .push(received_url.clone());
        assert_eq!(
            received_url,
            "https://accounts.google.com/o/oauth2/v2/auth?client_id=1"
        );
        reply_tx.send(Ok(())).unwrap();
        assert_eq!(worker.join().unwrap(), Ok(()));

        // Failure on the UI thread propagates fail-closed to the OAuth caller.
        let worker_sink = Arc::clone(&sink_cell);
        let worker_fail = std::thread::spawn(move || {
            worker_sink
                .lock()
                .unwrap()
                .open_url("https://accounts.google.com/o/oauth2/v2/auth?client_id=2")
        });
        let (_url, fail_tx) = rx.recv().unwrap();
        fail_tx
            .send(Err("Could not open external browser".to_owned()))
            .unwrap();
        assert_eq!(
            worker_fail.join().unwrap(),
            Err("Could not open external browser".to_owned())
        );

        // Closed event loop fails closed immediately.
        drop(rx);
        let worker_sink = Arc::clone(&sink_cell);
        let worker_closed = std::thread::spawn(move || {
            worker_sink
                .lock()
                .unwrap()
                .open_url("https://accounts.google.com/o/oauth2/v2/auth?client_id=3")
        });
        assert!(worker_closed.join().unwrap().is_err());
    }

    #[test]
    fn windows_open_external_url_releases_effects_lock_before_ui_dispatch_preventing_abba_deadlock()
    {
        use std::sync::{mpsc, Arc};

        let dir = temp_profile();
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);",
        )
        .unwrap();

        let live = Arc::new(
            LiveProfile::new_default_memory_for_test(dir.path().to_owned(), false).unwrap(),
        );
        let (tx, rx) = mpsc::channel::<(String, mpsc::Sender<Result<(), String>>)>();
        live.set_external_url_sink(Box::new(DispatchedExternalUrlSink::new(
            std::thread::current().id(),
            |_| Ok(()),
            move |url| {
                let (reply_tx, reply_rx) = mpsc::channel();
                tx.send((url, reply_tx))
                    .map_err(|_| "Could not open external browser".to_owned())?;
                reply_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| "Could not open external browser".to_owned())?
            },
        )));

        let worker_live = Arc::clone(&live);
        let worker = std::thread::spawn(move || {
            worker_live.open_external_url_for_test(
                "https://accounts.google.com/o/oauth2/v2/auth?client_id=abba",
            )
        });

        let (dispatched_url, reply_tx) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            dispatched_url,
            "https://accounts.google.com/o/oauth2/v2/auth?client_id=abba"
        );
        // Synchronous UI handler queued ahead of OpenExternalUrl must acquire LiveCore.effects without AB-BA deadlock.
        let lock_acquired_on_ui = live
            .core
            .with_effects(|effects| effects.smoke_external_urls().is_empty());
        assert!(lock_acquired_on_ui);

        reply_tx.send(Ok(())).unwrap();
        assert_eq!(worker.join().unwrap(), Ok(ExternalUrlOutput::Launched));

        // Fail-closed error propagation also works without holding LiveCore.effects.
        let worker_fail_live = Arc::clone(&live);
        let worker_fail = std::thread::spawn(move || {
            worker_fail_live.open_external_url_for_test("https://auth.openai.com/oauth/authorize")
        });
        let (_url, fail_tx) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let _ = live
            .core
            .with_effects(|effects| effects.smoke_external_urls().len());
        drop(fail_tx);
        assert!(worker_fail.join().unwrap().is_err());
    }

    #[test]
    fn windows_wait_bool_future_with_timeout_bounds_pending_and_handles_results() {
        struct PendingForever;
        impl Future for PendingForever {
            type Output = Result<bool, String>;
            fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
                Poll::Pending
            }
        }
        struct ReadyValue(Option<Result<bool, String>>);
        impl Future for ReadyValue {
            type Output = Result<bool, String>;
            fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
                Poll::Ready(self.0.take().unwrap())
            }
        }
        struct AsyncWakeValue(Arc<std::sync::Mutex<Option<Result<bool, String>>>>);
        impl Future for AsyncWakeValue {
            type Output = Result<bool, String>;
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                if let Some(res) = self.0.lock().unwrap().take() {
                    return Poll::Ready(res);
                }
                let state = Arc::clone(&self.0);
                let waker = cx.waker().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(10));
                    *state.lock().unwrap() = Some(Ok(true));
                    waker.wake();
                });
                Poll::Pending
            }
        }

        let start = Instant::now();
        let timed_out = wait_bool_future_with_timeout(PendingForever, Duration::from_millis(25));
        assert_eq!(timed_out, Err("Could not open external browser".to_owned()));
        assert!(start.elapsed() < Duration::from_secs(2));

        assert_eq!(
            wait_bool_future_with_timeout(ReadyValue(Some(Ok(true))), Duration::from_millis(50)),
            Ok(())
        );
        assert_eq!(
            wait_bool_future_with_timeout(ReadyValue(Some(Ok(false))), Duration::from_millis(50)),
            Err("Could not open external browser".to_owned())
        );
        assert_eq!(
            wait_bool_future_with_timeout(
                ReadyValue(Some(Err("launch failed".to_owned()))),
                Duration::from_millis(50)
            ),
            Err("launch failed".to_owned())
        );
        assert_eq!(
            wait_bool_future_with_timeout(
                AsyncWakeValue(Arc::new(std::sync::Mutex::new(None))),
                Duration::from_secs(1)
            ),
            Ok(())
        );
    }

    #[test]
    fn windows_default_profile_dir_resolution_and_portable_precedence() {
        let portable_host = temp_profile();
        let portable_data = portable_host.path().join("morrow-portable-data");
        let portable_str = portable_host.path().to_str().unwrap();

        // When morrow-portable-data is absent, falls back to APPDATA\Morrow Mail.
        let fallback = resolve_default_profile_dir_from(
            Platform::Win32,
            Some(r"C:\Users\Alice"),
            Some(r"C:\Users\Alice\AppData\Roaming"),
            Some(portable_str),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            fallback,
            PathBuf::from(r"C:\Users\Alice\AppData\Roaming\Morrow Mail")
        );

        // When morrow-portable-data exists as a real directory, it takes precedence over APPDATA.
        fs::create_dir(&portable_data).unwrap();
        let portable = resolve_default_profile_dir_from(
            Platform::Win32,
            Some(r"C:\Users\Alice"),
            Some(r"C:\Users\Alice\AppData\Roaming"),
            Some(portable_str),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(portable, portable_data);

        // Explicit MORROW_USER_DATA overrides portable and APPDATA.
        let explicit = resolve_default_profile_dir_from(
            Platform::Win32,
            Some(r"C:\Users\Alice"),
            Some(r"C:\Users\Alice\AppData\Roaming"),
            Some(portable_str),
            Some("  D:\\CustomMorrow  "),
            None,
            None,
        )
        .unwrap();
        assert_eq!(explicit, PathBuf::from(r"D:\CustomMorrow"));

        // Safe default directory creation rejects symlinks and relative paths.
        let nested = portable_host.path().join("nested").join("Morrow Mail");
        assert_eq!(
            validate_and_create_default_profile_dir(&nested).unwrap(),
            nested
        );
        assert!(validate_and_create_default_profile_dir(Path::new("relative\\dir")).is_err());

        #[cfg(unix)]
        {
            let linked = portable_host.path().join("linked-dir");
            std::os::unix::fs::symlink(&nested, &linked).unwrap();
            assert!(validate_and_create_default_profile_dir(&linked).is_err());
        }
    }

    #[test]
    fn windows_secrets_fence_enforces_memory_sandbox_in_smoke_and_sandboxed_modes() {
        let sandboxed =
            WindowsEffects::new_with_options(ProfileMode::SandboxedTemp, false).unwrap();
        assert_eq!(sandboxed.secrets_status()["mode"], "memory");
        assert_eq!(sandboxed.secrets_status()["sandboxed"], true);
        assert_eq!(
            sandboxed.secrets_status()["defaultAppDataSecretsForbidden"],
            true
        );

        let default_smoke =
            WindowsEffects::new_with_options(ProfileMode::DefaultUser, true).unwrap();
        assert_eq!(default_smoke.secrets_status()["mode"], "memory");
        assert_eq!(default_smoke.secrets_status()["sandboxed"], true);

        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let forbidden = PathBuf::from(local_app_data)
                .join(SECRETS_SERVICE)
                .join("secrets");
            assert!(SandboxSecretStore::validate_isolated_dir(&forbidden).is_err());
        }
    }

    #[test]
    fn windows_sandboxed_and_memory_secrets_fence_blocks_native_effects() {
        let temp = temp_profile();
        let live = LiveProfile::new(temp.path().to_path_buf()).unwrap();
        assert!(live.is_sandboxed_effects());

        let mut sandboxed =
            WindowsEffects::new_with_options_and_memory(ProfileMode::SandboxedTemp, false, false)
                .unwrap();
        assert!(sandboxed.sandboxed_effects);
        assert_eq!(
            sandboxed.open_external_url("https://accounts.google.com/o/oauth2/auth"),
            Ok(ExternalUrlOutput::Recorded)
        );
        assert!(matches!(
            sandboxed.write_clipboard("sandboxed-win"),
            Ok(ClipboardOutput::InMemory)
        ));

        let mut mem_default =
            WindowsEffects::new_with_options_and_memory(ProfileMode::DefaultUser, false, true)
                .unwrap();
        assert!(mem_default.sandboxed_effects);
        assert_eq!(
            mem_default.open_external_url("https://accounts.google.com/o/oauth2/auth"),
            Ok(ExternalUrlOutput::Recorded)
        );
        assert_eq!(
            mem_default.write_clipboard("memory-win"),
            Ok(ClipboardOutput::InMemory)
        );
    }

    #[test]
    fn windows_async_ipc_pool_offloads_slow_spoke_while_fast_reads_complete_and_joins_cleanly() {
        use morrow_desktop_runtime::live_core::async_ipc::MAX_SPOKE_WORKERS;
        use morrow_ipc_dispatcher::Window;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc, Arc,
        };
        use std::time::Duration;

        let dir = temp_profile();
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');",
        )
        .unwrap();
        drop(db);

        let live = LiveProfile::new(dir.path().to_owned()).unwrap();
        let wake_hits = Arc::new(AtomicUsize::new(0));
        let wake_hits_cb = Arc::clone(&wake_hits);
        live.set_event_wake(move || {
            wake_hits_cb.fetch_add(1, Ordering::SeqCst);
        });

        assert!(LiveProfile::is_slow_request(
            Window::Main,
            &json!({ "channel": "mail:listFromNetwork", "payload": {} })
        ));
        assert!(!LiveProfile::is_slow_request(
            Window::Main,
            &json!({ "channel": "mail:listAccounts" })
        ));

        let mut pool = SpokePool::new(MAX_SPOKE_WORKERS);
        let (tx, rx) = mpsc::channel();
        live.spawn_slow_reply(
            &pool,
            WindowKey::Main,
            json!({
                "operation": "invoke",
                "channel": "mail:listFromNetwork",
                "payload": { "accountId": "syn-1", "folderId": "INBOX" }
            }),
            move |reply| {
                let _ = tx.send(reply);
            },
        )
        .unwrap();

        let fast = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:listAccounts" }),
        );
        assert_eq!(fast["value"]["success"], true);
        assert_eq!(fast["value"]["data"][0]["id"], "syn-1");

        let slow = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(slow["value"]["success"], false);
        pool.shutdown();
    }

    #[test]
    fn windows_open_regular_profile_file_allows_concurrent_fast_read_during_rw_open() {
        use morrow_ipc_dispatcher::session::WindowKey;
        use rusqlite::OpenFlags;

        let dir = temp_profile();
        let db_path = dir.path().join(MAIL_DB);
        let setup = Connection::open(&db_path).unwrap();
        setup
            .execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
                 INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom');
                 CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
                 INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');",
            )
            .unwrap();
        drop(setup);

        let rw_conn =
            Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        let live = LiveProfile::new(dir.path().to_owned()).unwrap();

        let opened = open_regular_profile_file(dir.path(), MAIL_DB).unwrap();
        drop(opened);

        let fast = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:listAccounts" }),
        );
        assert_eq!(fast["value"]["success"], true);
        assert_eq!(fast["value"]["data"][0]["id"], "syn-1");

        drop(rw_conn);
    }

    #[test]
    fn windows_legacy_morrow_mail_dir_and_settlement_cutover() {
        use morrow_sqlite_fts::{Command, Storage};

        let root = temp_profile();
        #[cfg(windows)]
        let (base_dir, platform, home_arg, appdata_arg) = {
            let appdata = root.path().join("AppData").join("Roaming");
            (appdata, Platform::Win32, None, true)
        };
        #[cfg(not(windows))]
        let (base_dir, platform, home_arg, appdata_arg) = {
            let app_support = root.path().join("Library").join("Application Support");
            (
                app_support,
                Platform::Darwin,
                Some(root.path().to_str().unwrap()),
                false,
            )
        };
        let appdata_str = base_dir.to_str().unwrap();
        let standard = base_dir.join("Morrow Mail");
        let legacy = base_dir.join("morrow-mail");
        fs::create_dir_all(standard.join("webview2-ebwebview")).unwrap();
        fs::write(standard.join("window-state.json"), "{}").unwrap();
        fs::write(standard.join("morrow-instance.lock"), "999").unwrap();
        fs::write(standard.join("settings.json"), "{}").unwrap();

        fs::create_dir_all(&legacy).unwrap();
        let db_path = legacy.join(MAIL_DB);
        Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
                 INSERT INTO morrow_storage VALUES (1, 'win-gen', 1);
                 CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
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
                 CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);",
            )
            .unwrap();
        {
            let mut store = Storage::open(&db_path).unwrap();
            store
                .transact(&[Command {
                    sql: "INSERT INTO messages VALUES (
                        'm-win', 'syn-1', 'INBOX', 'Win Journal', 'w@example.invalid', 'w@example.invalid', 'Win',
                        '2026-07-11T10:00:00Z', 'header', 1783764000000, 1, 1, 1, '',
                        'thr-w', 'Win Journal', 'Body', '<p>Body</p>', '[]', '[]', '[]', '[]', 0, 0, '<mw@e>', NULL
                    )".to_owned(),
                    bindings: vec![vec![]],
                }])
                .unwrap();
        }
        fs::write(legacy.join("mail.sqlite.live"), b"stale-live").unwrap();

        let chosen = resolve_default_profile_dir_from(
            platform,
            home_arg,
            appdata_arg.then_some(appdata_str),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(chosen, legacy);

        // Portable mode still outranks legacy APPDATA\morrow-mail when present.
        let portable_host = temp_profile();
        let portable_data = portable_host.path().join("morrow-portable-data");
        fs::create_dir(&portable_data).unwrap();
        let portable_chosen = resolve_default_profile_dir_from(
            platform,
            home_arg,
            appdata_arg.then_some(appdata_str),
            Some(portable_host.path().to_str().unwrap()),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(portable_chosen, portable_data);

        // Smoke mode leaves sidecars untouched.
        let smoke_live = LiveProfile::new_default_memory_for_test(chosen.clone(), true).unwrap();
        assert!(legacy.join("mail.sqlite.journal").exists());
        assert!(legacy.join("mail.sqlite.live").exists());
        drop(smoke_live);

        // DefaultUser (!smoke) settles MORROWJ1 and exposes journaled mail.
        let live = LiveProfile::new_default_memory_for_test(chosen, false).unwrap();
        assert!(!legacy.join("mail.sqlite.journal").exists());
        assert!(!legacy.join("mail.sqlite.live").exists());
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
        assert!(items.iter().any(|m| m["id"] == "m-win"));

        // Corrupt journal fails closed without panic, records storage.replay, preserves .journal.
        drop(live);
        fs::write(legacy.join("mail.sqlite.journal"), b"CORRUPT_WIN").unwrap();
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
    fn notification_sink_supports_memory_recording_and_unsupported_fallback() {
        struct UnsupportedNotificationSink;
        impl NotificationSink for UnsupportedNotificationSink {
            fn is_supported(&self) -> bool {
                false
            }

            fn show(
                &mut self,
                _request: &MailNotificationRequest,
            ) -> Result<NotificationDelivery, String> {
                Ok(NotificationDelivery::Unsupported)
            }
        }

        let dir = temp_profile();
        let live = LiveProfile::new(dir.path().to_path_buf()).unwrap();

        let ready = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(ready["value"]["data"]["state"], "ready");

        let delivery = live.show_mail_notification_for_test(&MailNotificationRequest {
            id: "notif-win-1".to_owned(),
            title: "Morrow Mail".to_owned(),
            body: "New mail received".to_owned(),
        });
        assert_eq!(delivery, Ok(NotificationDelivery::Recorded));
        assert_eq!(live.smoke_mail_notifications().len(), 1);
        assert_eq!(live.smoke_mail_notifications()[0].id, "notif-win-1");

        live.set_notification_sink(Box::new(UnsupportedNotificationSink));
        let unsupported = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(unsupported["value"]["data"]["state"], "unsupported");
    }

    #[test]
    fn windows_secondary_window_cascade_offsets_and_clamps_within_work_area() {
        let displays = json!([{
            "workArea": { "x": 1920.0, "y": 40.0, "width": 1920.0, "height": 1040.0 }
        }]);
        let first = cascade_secondary_window_bounds(1200.0, 900.0, 720.0, 560.0, 0, &displays);
        let second = cascade_secondary_window_bounds(1200.0, 900.0, 720.0, 560.0, 1, &displays);
        let third = cascade_secondary_window_bounds(1200.0, 900.0, 720.0, 560.0, 2, &displays);
        assert_eq!(first.width, 1200.0);
        assert_eq!(first.height, 900.0);
        assert_eq!(first.position, Some((2280.0, 110.0)));
        assert_eq!(second.position, Some((2308.0, 138.0)));
        assert_eq!(third.position, Some((2336.0, 166.0)));

        // Small display triggers wrap/clamp without overflowing right or bottom edges.
        let small = json!([{
            "workArea": { "x": 0.0, "y": 0.0, "width": 1280.0, "height": 960.0 }
        }]);
        let wrapped = cascade_secondary_window_bounds(1200.0, 900.0, 720.0, 560.0, 5, &small);
        let (wx, wy) = wrapped.position.unwrap();
        assert!(wx >= 0.0 && wx + wrapped.width <= 1280.0);
        assert!(wy >= 0.0 && wy + wrapped.height <= 960.0);

        let fallback =
            cascade_secondary_window_bounds(1100.0, 760.0, 760.0, 480.0, 1, &Value::Null);
        assert_eq!(fallback.position, None);
    }

    #[test]
    fn windows_arrange_reader_pair_gates_on_open_reader_and_splits_work_area() {
        let dir = temp_profile();
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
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
             INSERT INTO messages VALUES (
               'm-1', 'syn-1', 'INBOX', 'Hello', 's@example.invalid', 's@example.invalid', 'Sender',
               '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '',
               'thr-1', 'Hello', 'Plain', '<p>Plain</p>', '[]', '[]', '[]', '[]', 0, 0, '<m@e>', NULL
             );",
        )
        .unwrap();
        drop(db);

        let live = LiveProfile::new(dir.path().to_owned()).unwrap();
        let closed = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "reader:arrangePair" }),
        );
        assert_eq!(closed["value"]["ok"], false);
        assert!(!live.take_arrange_reader_pair_request());

        let opened = live.reply_for_key(
            WindowKey::Main,
            &json!({
                "operation": "invoke",
                "channel": "reader:open",
                "payload": { "accountId": "syn-1", "messageId": "m-1" }
            }),
        );
        assert_eq!(opened["value"]["ok"], true);

        let arranged = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "reader:arrangePair" }),
        );
        assert_eq!(arranged["value"]["ok"], true);
        assert!(live.take_arrange_reader_pair_request());
        assert!(!live.take_arrange_reader_pair_request());

        live.close_reader(Some(1));
        let after_close = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "reader:arrangePair" }),
        );
        assert_eq!(after_close["value"]["ok"], false);

        let (left, right) = arrange_reader_pair_bounds(&json!([{
            "workArea": { "x": 100.0, "y": 20.0, "width": 1601.0, "height": 900.0 }
        }]))
        .unwrap();
        assert_eq!(left.x, 100.0);
        assert_eq!(left.width, 800.0);
        assert_eq!(right.x, 900.0);
        assert_eq!(right.width, 801.0);
        assert_eq!(left.height, 900.0);
        assert_eq!(right.height, 900.0);
    }

    #[test]
    fn live_profile_new_with_mode_respects_smoke_flag_for_live_sqlite() {
        let live_dir = temp_profile();
        let live = LiveProfile::new_with_mode(live_dir.path().to_owned(), false).unwrap();
        assert!(live.is_sandboxed_effects());
        assert!(
            live_dir.path().join(MAIL_DB).is_file(),
            "--live-profile without --smoke must open live_sqlite == true and initialize mail.sqlite"
        );
        let accounts = live.reply_for_key(
            WindowKey::Main,
            &json!({ "operation": "invoke", "channel": "mail:listAccounts" }),
        );
        assert_eq!(accounts["value"]["success"], true);

        let smoke_dir = temp_profile();
        let smoke = LiveProfile::new_with_mode(smoke_dir.path().to_owned(), true).unwrap();
        assert!(smoke.is_sandboxed_effects());
        assert!(
            !smoke_dir.path().join(MAIL_DB).exists(),
            "--live-profile --smoke must keep live_sqlite == false without creating mail.sqlite"
        );
    }

    #[test]
    fn close_reader_scopes_teardown_by_generation_and_closes_receipt_and_ai_setup() {
        let dir = temp_profile();
        let live = LiveProfile::new(dir.path().to_owned()).unwrap();

        let sub1 = live.reply_for_key(
            WindowKey::Reader(1),
            &json!({ "operation": "subscribe", "channel": "mail:emailsUpdated" }),
        );
        assert!(sub1["value"]["subscriptionId"].is_u64());
        let sub2 = live.reply_for_key(
            WindowKey::Reader(2),
            &json!({ "operation": "subscribe", "channel": "mail:emailsUpdated" }),
        );
        assert!(sub2["value"]["subscriptionId"].is_u64());

        // Closing Reader generation 1 must not dispose generation 2's session.
        live.close_reader(Some(1));
        assert!(!live.close_window(WindowKey::Reader(1)));
        assert!(live.close_window(WindowKey::Reader(2)));
        assert!(!live.close_window(WindowKey::Reader(2)));

        // ReceiptPdf(gen) and AiSetup windows are cleanly closed via close_window.
        let _ = live.reply_for_key(
            WindowKey::ReceiptPdf(7),
            &json!({ "operation": "invoke", "channel": "receipt-pdf:ready" }),
        );
        assert!(live.close_window(WindowKey::ReceiptPdf(7)));
        assert!(!live.close_window(WindowKey::ReceiptPdf(7)));

        let _ = live.reply_for_key(
            WindowKey::AiSetup,
            &json!({ "operation": "invoke", "channel": "host:aiGetConfig" }),
        );
        assert!(live.close_window(WindowKey::AiSetup));
        assert!(!live.close_window(WindowKey::AiSetup));
    }

    #[test]
    fn p2_w4a_windows_cancel_window_isolates_secondary_window_close() {
        use morrow_ipc_dispatcher::cancel::CancelSurface;

        let dir = temp_profile();
        let live = LiveProfile::new(dir.path().to_owned()).unwrap();
        let tree = live.core.app_runtime().cancel_tree();

        let main_tok = tree.request("acct-1", WindowKey::Main, CancelSurface::MailList, 1, "r-m1");
        let reader1_tok =
            tree.request("acct-1", WindowKey::Reader(1), CancelSurface::OpenEmail, 1, "r-r1");
        let compose1_tok =
            tree.request("acct-1", WindowKey::Compose(1), CancelSurface::Compose, 1, "r-c1");

        live.close_window(WindowKey::Reader(1));
        assert!(reader1_tok.is_cancelled());
        assert!(!compose1_tok.is_cancelled());
        assert!(!main_tok.is_cancelled());

        assert_eq!(live.cancel_window(WindowKey::Compose(1)), 1);
        assert!(compose1_tok.is_cancelled());
        assert!(!main_tok.is_cancelled());
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_PENDING_INSTALL_COMMIT_FILE: &str = "pending-install-commit.json";
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_PENDING_INSTALL_RECOVERY_FILE: &str = "pending-install-recovery.json";
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_PENDING_INSTALL_MAX_AGE_MS: u64 = 120_000;
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_MAX_COMMIT_BYTES: u64 = 16 * 1024;
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_UNINSTALL_REG_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\MorrowMail";

#[cfg_attr(not(windows), allow(dead_code))]
pub fn windows_wait_pid_arg(pid: u32) -> String {
    format!("/WAIT_PID={pid}")
}

#[cfg_attr(not(windows), allow(dead_code))]
pub trait InstallLocationRegistry {
    fn read_uninstall_install_location(&self) -> Result<Option<String>, String>;
}

#[cfg(windows)]
pub struct Win32InstallRegistry;

#[cfg(windows)]
impl InstallLocationRegistry for Win32InstallRegistry {
    fn read_uninstall_install_location(&self) -> Result<Option<String>, String> {
        fn map_not_found<T>(res: windows_registry::Result<T>) -> Result<Option<T>, String> {
            match res {
                Ok(value) => Ok(Some(value)),
                Err(err) if matches!(err.code().0 as u32, 0x8007_0002 | 0x8007_0003) => Ok(None),
                Err(err) => Err(err.to_string()),
            }
        }
        let Some(key) =
            map_not_found(windows_registry::CURRENT_USER.open(WINDOWS_UNINSTALL_REG_SUBKEY))?
        else {
            return Ok(None);
        };
        map_not_found(key.get_string("InstallLocation"))
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedWindowsInstaller {
    pub version: String,
    pub artifact_path: PathBuf,
    pub install_dir: PathBuf,
    pub expected_size: u64,
    pub expected_digest: String,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn has_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

#[cfg_attr(not(windows), allow(dead_code))]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                if !rest.starts_with(r"UNC\") {
                    return PathBuf::from(rest);
                }
            }
        }
    }
    path
}

#[cfg_attr(not(windows), allow(dead_code))]
fn verify_clean_existing_path(path: &Path) -> Result<PathBuf, String> {
    morrow_updater_policy::execution::ensure_clean_path(path).map_err(|e| e.to_string())?;
    let meta = fs::symlink_metadata(path).map_err(|_| "Target path does not exist".to_owned())?;
    if has_reparse_or_symlink(&meta) {
        return Err("Target path is a symlink or reparse point".to_owned());
    }
    let canon = fs::canonicalize(path).map_err(|_| "Failed canonicalizing path".to_owned())?;
    Ok(strip_verbatim_prefix(canon))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn validate_safe_cli_dir_string(path: &Path) -> Result<(), String> {
    let raw = path
        .to_str()
        .ok_or_else(|| "Install directory is not valid UTF-8".to_owned())?;
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c == '"') {
        return Err("Install directory contains disallowed characters".to_owned());
    }
    Ok(())
}

#[cfg_attr(not(windows), allow(dead_code))]
fn open_commit_file_nofollow(path: &Path) -> Result<fs::File, String> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|_| "Failed opening pending install commit safely".to_owned())
    }
    #[cfg(not(windows))]
    {
        fs::OpenOptions::new()
            .read(true)
            .open(path)
            .map_err(|_| "Failed opening pending install commit".to_owned())
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn clear_pending_install_commit(profile_dir: &Path) {
    let updates_dir = profile_dir.join("updates");
    let Ok(dir_meta) = fs::symlink_metadata(&updates_dir) else {
        return;
    };
    if !dir_meta.is_dir() || has_reparse_or_symlink(&dir_meta) {
        return;
    }
    let commit_path = updates_dir.join(WINDOWS_PENDING_INSTALL_COMMIT_FILE);
    let Ok(file_meta) = fs::symlink_metadata(&commit_path) else {
        return;
    };
    if file_meta.is_file() && !has_reparse_or_symlink(&file_meta) {
        let _ = fs::remove_file(&commit_path);
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn remove_regular_updates_file_if_present(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("Failed inspecting updates file: {err}")),
    };
    if !meta.is_file() || has_reparse_or_symlink(&meta) {
        return Err("Refusing to remove non-regular or reparse-point updates file".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 || (meta.mode() & 0o077) != 0 {
            return Err("Refusing to remove updates file with unsafe permissions".to_owned());
        }
    }
    fs::remove_file(path).map_err(|err| format!("Failed removing updates file: {err}"))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn read_verified_commit_json(path: &Path, lmeta: &fs::Metadata) -> Result<Value, String> {
    use std::io::Read as _;

    if lmeta.len() == 0 || lmeta.len() > WINDOWS_MAX_COMMIT_BYTES {
        return Err("Pending install commit size out of bounds".to_owned());
    }
    let file = open_commit_file_nofollow(path)?;
    let fmeta = file
        .metadata()
        .map_err(|_| "Failed reading commit file metadata".to_owned())?;
    if !fmeta.is_file() || has_reparse_or_symlink(&fmeta) || fmeta.len() != lmeta.len() {
        return Err("Pending install commit identity mismatch".to_owned());
    }
    let mut bytes = Vec::new();
    file.take(WINDOWS_MAX_COMMIT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Failed reading pending install commit".to_owned())?;
    if bytes.len() as u64 > WINDOWS_MAX_COMMIT_BYTES {
        return Err("Pending install commit exceeds size limit".to_owned());
    }
    serde_json::from_slice(&bytes).map_err(|_| "Invalid pending install commit JSON".to_owned())
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn verify_windows_install_commit_with_env(
    profile_dir: &Path,
    current_exe: &Path,
    current_app_version: &str,
    current_pid: u32,
    now_ms: u64,
    has_portable_env: bool,
    registry: &dyn InstallLocationRegistry,
) -> Result<Option<VerifiedWindowsInstaller>, String> {
    verify_windows_install_commit_with_env_and_key(
        profile_dir,
        current_exe,
        current_app_version,
        current_pid,
        now_ms,
        has_portable_env,
        registry,
        &morrow_updater_policy::manifest::PRODUCTION_KEY,
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub fn verify_windows_install_commit_with_env_and_key(
    profile_dir: &Path,
    current_exe: &Path,
    current_app_version: &str,
    current_pid: u32,
    now_ms: u64,
    has_portable_env: bool,
    registry: &dyn InstallLocationRegistry,
    trusted_key: &morrow_updater_policy::manifest::TrustedKey,
) -> Result<Option<VerifiedWindowsInstaller>, String> {
    let updates_dir = profile_dir.join("updates");
    let dir_meta = match fs::symlink_metadata(&updates_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("Failed inspecting updates directory: {err}")),
    };
    if !dir_meta.is_dir() || has_reparse_or_symlink(&dir_meta) {
        return Err("Unsafe updates directory".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (dir_meta.mode() & 0o077) != 0 {
            return Err("Unsafe updates directory permissions".to_owned());
        }
    }

    let commit_path = updates_dir.join(WINDOWS_PENDING_INSTALL_COMMIT_FILE);
    let lmeta = match fs::symlink_metadata(&commit_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("Failed inspecting pending install commit: {err}")),
    };
    if !lmeta.is_file() || has_reparse_or_symlink(&lmeta) {
        return Err("Unsafe pending install commit file".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if lmeta.nlink() != 1 || (lmeta.mode() & 0o077) != 0 {
            return Err("Unsafe pending install commit permissions".to_owned());
        }
    }

    let validate = || -> Result<VerifiedWindowsInstaller, String> {
        let parsed = read_verified_commit_json(&commit_path, &lmeta)?;

        if has_portable_env {
            return Err("Portable executable builds do not auto-install updates".to_owned());
        }

        if parsed["schemaVersion"].as_u64() != Some(1) {
            return Err("Unsupported pending install commit schema".to_owned());
        }
        if parsed["pid"].as_u64() != Some(u64::from(current_pid)) {
            return Err("Pending install commit PID mismatch".to_owned());
        }
        if !matches!(parsed["platform"].as_str(), Some("win32" | "windows")) {
            return Err("Pending install commit platform mismatch".to_owned());
        }
        let created_at_ms = parsed["createdAtMs"]
            .as_u64()
            .ok_or_else(|| "Missing pending install commit timestamp".to_owned())?;
        if now_ms.saturating_sub(created_at_ms) > WINDOWS_PENDING_INSTALL_MAX_AGE_MS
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

        let canon_exe = verify_clean_existing_path(current_exe)?;
        let exe_dir = canon_exe
            .parent()
            .ok_or_else(|| "Running executable has no parent directory".to_owned())?;
        let canon_exe_dir = verify_clean_existing_path(exe_dir)?;
        validate_safe_cli_dir_string(&canon_exe_dir)?;

        let uninstall_exe = canon_exe_dir.join("Uninstall.exe");
        let uninstall_meta = fs::symlink_metadata(&uninstall_exe)
            .map_err(|_| "Missing Uninstall.exe beside running executable".to_owned())?;
        if !uninstall_meta.is_file() || has_reparse_or_symlink(&uninstall_meta) {
            return Err("Invalid Uninstall.exe beside running executable".to_owned());
        }

        let raw_install_loc = registry
            .read_uninstall_install_location()?
            .ok_or_else(|| "Missing HKCU Uninstall InstallLocation".to_owned())?;
        let trimmed_install_loc = raw_install_loc.trim_end_matches(['\\', '/']);
        let install_loc_path = Path::new(trimmed_install_loc);
        validate_safe_cli_dir_string(install_loc_path)?;
        let canon_reg_dir = verify_clean_existing_path(install_loc_path)?;
        if canon_reg_dir != canon_exe_dir {
            return Err("HKCU InstallLocation does not match running directory".to_owned());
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

        let canon_target = verify_clean_existing_path(Path::new(target_str))?;
        if canon_target != canon_exe && canon_target != canon_exe_dir {
            return Err("Pending install target does not match running installation".to_owned());
        }

        let canon_updates_dir = verify_clean_existing_path(&updates_dir)?;
        let canon_staging = verify_clean_existing_path(Path::new(staging_str))?;
        let staging_meta = fs::symlink_metadata(&canon_staging)
            .map_err(|_| "Missing update staging directory".to_owned())?;
        if !staging_meta.is_dir()
            || has_reparse_or_symlink(&staging_meta)
            || !canon_staging.starts_with(&canon_updates_dir)
            || canon_staging == canon_updates_dir
        {
            return Err("Invalid update staging directory".to_owned());
        }

        let canon_artifact = verify_clean_existing_path(Path::new(artifact_str))?;
        if canon_artifact.file_name().and_then(|n| n.to_str())
            != Some(morrow_updater_policy::manifest::WINDOWS_SETUP_NAME)
            || canon_artifact.parent() != Some(canon_staging.as_path())
        {
            return Err("Update installer path outside verified staging directory".to_owned());
        }
        let art_meta = fs::symlink_metadata(&canon_artifact)
            .map_err(|_| "Missing update installer executable".to_owned())?;
        if !art_meta.is_file() || has_reparse_or_symlink(&art_meta) {
            return Err("Invalid update installer file type".to_owned());
        }

        morrow_updater_policy::manifest::verify_sha512_file(
            &canon_artifact,
            expected_size,
            expected_digest,
        )
        .map_err(|e| e.to_string())?;

        // Fail-closed Ed25519 `.sig` verification, target/version binding, and anti-replay check.
        crate::updater_verify::verify_staged_windows_signature_with_key(
            &canon_updates_dir,
            &canon_staging,
            &canon_artifact,
            current_app_version,
            version,
            trusted_key,
        )?;

        Ok(VerifiedWindowsInstaller {
            version: version.to_owned(),
            artifact_path: canon_artifact,
            install_dir: canon_exe_dir,
            expected_size,
            expected_digest: expected_digest.to_owned(),
        })
    };

    match validate() {
        Ok(verified) => Ok(Some(verified)),
        Err(err) => {
            clear_pending_install_commit(profile_dir);
            Err(err)
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn dispatch_windows_install_commit<F>(
    profile_dir: &Path,
    current_exe: &Path,
    current_app_version: &str,
    registry: &dyn InstallLocationRegistry,
    spawn_installer: F,
) -> Result<Option<VerifiedWindowsInstaller>, String>
where
    F: FnOnce(&VerifiedWindowsInstaller) -> io::Result<()>,
{
    let has_portable_env = std::env::var_os("PORTABLE_EXECUTABLE_FILE").is_some();
    let now_ms = morrow_desktop_runtime::live_core::now_epoch_ms();
    dispatch_windows_install_commit_with_env(
        profile_dir,
        current_exe,
        current_app_version,
        std::process::id(),
        now_ms,
        has_portable_env,
        registry,
        spawn_installer,
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub fn dispatch_windows_install_commit_with_env<F>(
    profile_dir: &Path,
    current_exe: &Path,
    current_app_version: &str,
    current_pid: u32,
    now_ms: u64,
    has_portable_env: bool,
    registry: &dyn InstallLocationRegistry,
    spawn_installer: F,
) -> Result<Option<VerifiedWindowsInstaller>, String>
where
    F: FnOnce(&VerifiedWindowsInstaller) -> io::Result<()>,
{
    dispatch_windows_install_commit_with_env_and_key(
        profile_dir,
        current_exe,
        current_app_version,
        current_pid,
        now_ms,
        has_portable_env,
        registry,
        &morrow_updater_policy::manifest::PRODUCTION_KEY,
        spawn_installer,
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub fn dispatch_windows_install_commit_with_env_and_key<F>(
    profile_dir: &Path,
    current_exe: &Path,
    current_app_version: &str,
    current_pid: u32,
    now_ms: u64,
    has_portable_env: bool,
    registry: &dyn InstallLocationRegistry,
    trusted_key: &morrow_updater_policy::manifest::TrustedKey,
    spawn_installer: F,
) -> Result<Option<VerifiedWindowsInstaller>, String>
where
    F: FnOnce(&VerifiedWindowsInstaller) -> io::Result<()>,
{
    let Some(verified) = verify_windows_install_commit_with_env_and_key(
        profile_dir,
        current_exe,
        current_app_version,
        current_pid,
        now_ms,
        has_portable_env,
        registry,
        trusted_key,
    )?
    else {
        return Ok(None);
    };

    if let Err(err) = spawn_installer(&verified) {
        return Err(format!(
            "Failed spawning Windows update installer (pending commit preserved): {err}"
        ));
    }

    let canon_updates_dir = verify_clean_existing_path(&profile_dir.join("updates"))?;
    let commit_path = canon_updates_dir.join(WINDOWS_PENDING_INSTALL_COMMIT_FILE);
    let recovery_path = canon_updates_dir.join(WINDOWS_PENDING_INSTALL_RECOVERY_FILE);
    remove_regular_updates_file_if_present(&recovery_path)?;
    fs::rename(&commit_path, &recovery_path).map_err(|err| {
        format!("Installer spawned, but failed recording install recovery marker: {err}")
    })?;
    Ok(Some(verified))
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn reconcile_windows_install_recovery(
    profile_dir: &Path,
    current_app_version: &str,
) -> Result<Option<String>, String> {
    let updates_dir = profile_dir.join("updates");
    let dir_meta = match fs::symlink_metadata(&updates_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("Failed inspecting updates directory: {err}")),
    };
    if !dir_meta.is_dir() || has_reparse_or_symlink(&dir_meta) {
        return Err("Unsafe updates directory".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (dir_meta.mode() & 0o077) != 0 {
            return Err("Unsafe updates directory permissions".to_owned());
        }
    }

    let canon_updates_dir = verify_clean_existing_path(&updates_dir)?;
    crate::updater_verify::record_replay_floor(&canon_updates_dir, current_app_version)?;

    let recovery_path = canon_updates_dir.join(WINDOWS_PENDING_INSTALL_RECOVERY_FILE);
    let lmeta = match fs::symlink_metadata(&recovery_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("Failed inspecting install recovery file: {err}")),
    };
    if !lmeta.is_file() || has_reparse_or_symlink(&lmeta) {
        return Err("Unsafe install recovery file".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if lmeta.nlink() != 1 || (lmeta.mode() & 0o077) != 0 {
            return Err("Unsafe install recovery file permissions".to_owned());
        }
    }

    let parsed = match read_verified_commit_json(&recovery_path, &lmeta) {
        Ok(val) => val,
        Err(err) => {
            let _ = remove_regular_updates_file_if_present(&recovery_path);
            return Err(err);
        }
    };
    let Some(target_version) = parsed["version"].as_str() else {
        let _ = remove_regular_updates_file_if_present(&recovery_path);
        return Err("Missing version in Windows install recovery file".to_owned());
    };
    let cmp = match morrow_updater_policy::manifest::compare_versions(
        current_app_version,
        target_version,
    ) {
        Ok(cmp) => cmp,
        Err(err) => {
            let _ = remove_regular_updates_file_if_present(&recovery_path);
            return Err(err.to_string());
        }
    };
    if cmp != std::cmp::Ordering::Less {
        remove_regular_updates_file_if_present(&recovery_path)?;
        return Ok(None);
    }
    Ok(Some(format!(
        "Previous Windows update to v{target_version} did not complete (running v{current_app_version})."
    )))
}

#[cfg(test)]
mod updater_commit_tests {
    use super::*;

    struct StubRegistry(Result<Option<String>, String>);
    impl InstallLocationRegistry for StubRegistry {
        fn read_uninstall_install_location(&self) -> Result<Option<String>, String> {
            self.0.clone()
        }
    }

    fn set_private_mode(path: &Path, mode: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = mode;
            fs::set_permissions(
                path,
                fs::Permissions::from_mode(if fs::metadata(path).unwrap().is_dir() {
                    0o700
                } else {
                    0o600
                }),
            )
            .unwrap();
        }
        #[cfg(not(unix))]
        let _ = (path, mode);
    }

    #[test]
    fn windows_install_commit_verifies_registry_uninstall_sha512_and_consumes_once() {
        let root = tempfile::Builder::new()
            .prefix("morrow-win-commit-")
            .tempdir()
            .unwrap();
        let profile_dir = root.path().join("profile");
        let updates_dir = profile_dir.join("updates");
        let staging_dir = updates_dir.join("v2.3.0");
        let install_dir = root.path().join("Programs").join("MorrowMail");
        fs::create_dir_all(&staging_dir).unwrap();
        fs::create_dir_all(&install_dir).unwrap();
        set_private_mode(&profile_dir, 0o700);
        set_private_mode(&updates_dir, 0o700);
        set_private_mode(&staging_dir, 0o700);

        let exe_path = install_dir.join("morrow-desktop-windows.exe");
        let uninstall_path = install_dir.join("Uninstall.exe");
        fs::write(&exe_path, b"exe").unwrap();
        fs::write(&uninstall_path, b"uninst").unwrap();

        let installer_path = staging_dir.join(morrow_updater_policy::manifest::WINDOWS_SETUP_NAME);
        let installer_bytes = crate::updater_verify::test_fixtures::SYNTHETIC_INSTALLER_BYTES;
        fs::write(&installer_path, installer_bytes).unwrap();
        let manifest_path = staging_dir.join(morrow_updater_policy::manifest::WINDOWS_MANIFEST_NAME);
        let sig_path = staging_dir.join(morrow_updater_policy::manifest::WINDOWS_SIGNATURE_NAME);
        fs::write(&manifest_path, crate::updater_verify::test_fixtures::MANIFEST_V230_JSON).unwrap();
        fs::write(&sig_path, crate::updater_verify::test_fixtures::MANIFEST_V230_SIG).unwrap();
        let test_key = crate::updater_verify::test_fixtures::test_trusted_key();
        let sha512_b64 =
            "rCh+wpt4JMa+WE9s1r26M2UKl3YO88Lyy9RttG9WCn2DMKk7Cyo+AmncV3XS9cQd7MkU1rw+8RjrCKZ75Qc3sw==";

        let commit_path = updates_dir.join(WINDOWS_PENDING_INSTALL_COMMIT_FILE);
        let commit_payload = json!({
            "schemaVersion": 1,
            "pid": 4242,
            "createdAtMs": 1_796_880_000_000u64,
            "platform": "win32",
            "version": "2.3.0",
            "targetPath": install_dir.to_string_lossy(),
            "stagingDir": staging_dir.to_string_lossy(),
            "artifactPath": installer_path.to_string_lossy(),
            "expectedDigest": sha512_b64,
            "expectedSize": installer_bytes.len(),
        });
        fs::write(&commit_path, commit_payload.to_string()).unwrap();
        set_private_mode(&commit_path, 0o600);

        let reg = StubRegistry(Ok(Some(install_dir.to_string_lossy().into_owned())));
        let recovery_path = updates_dir.join(WINDOWS_PENDING_INSTALL_RECOVERY_FILE);

        // 0. Default production key rejects test-signed update fail-closed.
        assert!(verify_windows_install_commit_with_env(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            false,
            &reg,
        )
        .is_err());
        assert!(!commit_path.exists());
        fs::write(&commit_path, commit_payload.to_string()).unwrap();
        set_private_mode(&commit_path, 0o600);

        // 0b. Missing `.sig` fails closed and consumes commit.
        fs::remove_file(&sig_path).unwrap();
        assert!(verify_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            false,
            &reg,
            &test_key,
        )
        .is_err());
        assert!(!commit_path.exists());
        fs::write(&sig_path, crate::updater_verify::test_fixtures::MANIFEST_V230_SIG).unwrap();
        fs::write(&commit_path, commit_payload.to_string()).unwrap();
        set_private_mode(&commit_path, 0o600);

        // 1. Verify alone does NOT delete commit_path before installer spawn.
        let pre_verified = verify_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            false,
            &reg,
            &test_key,
        )
        .unwrap()
        .expect("verified installer");
        assert_eq!(pre_verified.version, "2.3.0");
        assert!(
            commit_path.exists(),
            "commit file must remain until installer spawn succeeds"
        );

        // 2. Spawn failure preserves commit_path for retry without irreversible deletion.
        let spawn_fail = dispatch_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            false,
            &reg,
            &test_key,
            |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "spawn blocked")),
        );
        assert!(spawn_fail.is_err());
        assert!(
            commit_path.exists(),
            "failed spawn must not delete pending-install-commit.json"
        );
        assert!(!recovery_path.exists());

        // 3. Successful spawn consumes commit_path into recovery marker WITHOUT advancing replay floor prematurely.
        let mut spawned_args: Option<(PathBuf, String)> = None;
        let verified = dispatch_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            false,
            &reg,
            &test_key,
            |v| {
                spawned_args = Some((v.install_dir.clone(), windows_wait_pid_arg(4242)));
                Ok(())
            },
        )
        .unwrap()
        .expect("verified installer");
        assert_eq!(verified.version, "2.3.0");
        assert_eq!(verified.expected_size, installer_bytes.len() as u64);
        assert_eq!(
            spawned_args,
            Some((verified.install_dir.clone(), "/WAIT_PID=4242".to_owned()))
        );
        assert!(
            !commit_path.exists(),
            "commit file must be single-shot consumed after spawn"
        );
        assert!(
            recovery_path.exists(),
            "recovery marker must be kept until new version boots"
        );
        assert_eq!(
            crate::updater_verify::read_replay_floor(&updates_dir).unwrap(),
            None,
            "dispatch must not advance replay floor before the new version boots"
        );

        // 3b. UAC cancel / NSIS failure: reopening old v2.2.0 warns, sets floor to 2.2.0, and allows retrying v2.3.0.
        assert!(reconcile_windows_install_recovery(&profile_dir, "2.2.0")
            .unwrap()
            .is_some());
        assert!(recovery_path.exists());
        assert_eq!(
            crate::updater_verify::read_replay_floor(&updates_dir)
                .unwrap()
                .as_deref(),
            Some("2.2.0")
        );

        fs::write(&commit_path, commit_payload.to_string()).unwrap();
        set_private_mode(&commit_path, 0o600);
        let retried = dispatch_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            false,
            &reg,
            &test_key,
            |_| Ok(()),
        )
        .unwrap()
        .expect("retry after UAC cancel / NSIS failure must succeed");
        assert_eq!(retried.version, "2.3.0");
        assert!(!commit_path.exists());
        assert!(recovery_path.exists());

        // 3c. Booting the upgraded v2.3.0 clears recovery marker and locks replay floor at 2.3.0.
        assert_eq!(
            reconcile_windows_install_recovery(&profile_dir, "2.3.0").unwrap(),
            None
        );
        assert!(!recovery_path.exists());
        assert_eq!(
            crate::updater_verify::read_replay_floor(&updates_dir)
                .unwrap()
                .as_deref(),
            Some("2.3.0")
        );

        // Replaying the already-installed v2.3.0 commit is now rejected by the replay floor.
        fs::write(&commit_path, commit_payload.to_string()).unwrap();
        set_private_mode(&commit_path, 0o600);
        let replay_err = dispatch_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            false,
            &reg,
            &test_key,
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(replay_err.contains("replay"), "unexpected replay error: {replay_err}");
        assert!(!commit_path.exists());

        // Second dispatch call sees no pending commit.
        assert!(dispatch_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            false,
            &reg,
            &test_key,
            |_| Ok(()),
        )
        .unwrap()
        .is_none());

        // Tampered installer digest or mismatched InstallLocation fails & consumes commit file.
        fs::write(&commit_path, commit_payload.to_string()).unwrap();
        set_private_mode(&commit_path, 0o600);
        let wrong_reg = StubRegistry(Ok(Some(root.path().to_string_lossy().into_owned())));
        assert!(dispatch_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            false,
            &wrong_reg,
            &test_key,
            |_| Ok(()),
        )
        .is_err());
        assert!(!commit_path.exists());

        // Portable env variable rejects & consumes commit file.
        fs::write(&commit_path, commit_payload.to_string()).unwrap();
        set_private_mode(&commit_path, 0o600);
        assert!(dispatch_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            true,
            &reg,
            &test_key,
            |_| Ok(()),
        )
        .is_err());
        assert!(!commit_path.exists());

        // Corrupted installer payload fails SHA-512 check.
        fs::write(&installer_path, b"corrupted-nsis-bytes-same-len-ish!").unwrap();
        fs::write(&commit_path, commit_payload.to_string()).unwrap();
        set_private_mode(&commit_path, 0o600);
        assert!(dispatch_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            4242,
            1_796_880_010_000,
            false,
            &reg,
            &test_key,
            |_| Ok(()),
        )
        .is_err());
        assert!(!commit_path.exists());
    }

    #[test]
    fn windows_runtime_persisted_manifest_and_sig_pass_commit_verification_end_to_end() {
        let root = tempfile::Builder::new()
            .prefix("morrow-win-e2e-stage-")
            .tempdir()
            .unwrap();
        let profile_dir = root.path().join("profile");
        let updates_dir = profile_dir.join("updates");
        let staging_dir = updates_dir.join("v2.3.0");
        let install_dir = root.path().join("Programs").join("MorrowMail");
        fs::create_dir_all(&staging_dir).unwrap();
        fs::create_dir_all(&install_dir).unwrap();
        set_private_mode(&profile_dir, 0o700);
        set_private_mode(&updates_dir, 0o700);
        set_private_mode(&staging_dir, 0o700);

        let exe_path = install_dir.join("morrow-desktop-windows.exe");
        let uninstall_path = install_dir.join("Uninstall.exe");
        fs::write(&exe_path, b"exe").unwrap();
        fs::write(&uninstall_path, b"uninst").unwrap();

        let installer_path = staging_dir.join(morrow_updater_policy::manifest::WINDOWS_SETUP_NAME);
        let installer_bytes = crate::updater_verify::test_fixtures::SYNTHETIC_INSTALLER_BYTES;
        fs::write(&installer_path, installer_bytes).unwrap();

        // Persist signed manifest + .sig using the exact live_core::updater atomic helper.
        morrow_desktop_runtime::live_core::updater::persist_verified_windows_manifest_files(
            &staging_dir,
            crate::updater_verify::test_fixtures::MANIFEST_V230_JSON.as_bytes(),
            crate::updater_verify::test_fixtures::MANIFEST_V230_SIG.as_bytes(),
        )
        .unwrap();

        let sha512_b64 =
            "rCh+wpt4JMa+WE9s1r26M2UKl3YO88Lyy9RttG9WCn2DMKk7Cyo+AmncV3XS9cQd7MkU1rw+8RjrCKZ75Qc3sw==";
        let commit_path = updates_dir.join(WINDOWS_PENDING_INSTALL_COMMIT_FILE);
        let commit_payload = json!({
            "schemaVersion": 1,
            "pid": 5151,
            "createdAtMs": 1_796_880_000_000u64,
            "platform": "win32",
            "version": "2.3.0",
            "targetPath": install_dir.to_string_lossy(),
            "stagingDir": staging_dir.to_string_lossy(),
            "artifactPath": installer_path.to_string_lossy(),
            "expectedDigest": sha512_b64,
            "expectedSize": installer_bytes.len(),
        });
        fs::write(&commit_path, commit_payload.to_string()).unwrap();
        set_private_mode(&commit_path, 0o600);

        let reg = StubRegistry(Ok(Some(install_dir.to_string_lossy().into_owned())));
        let test_key = crate::updater_verify::test_fixtures::test_trusted_key();
        let verified = verify_windows_install_commit_with_env_and_key(
            &profile_dir,
            &exe_path,
            "2.2.0",
            5151,
            1_796_880_010_000,
            false,
            &reg,
            &test_key,
        )
        .unwrap()
        .expect("persisted Windows manifest + .sig must pass install commit verification");
        assert_eq!(verified.version, "2.3.0");
        assert_eq!(verified.expected_size, installer_bytes.len() as u64);
    }
}
