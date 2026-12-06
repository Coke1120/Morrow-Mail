#![forbid(unsafe_code)]

use std::{
    fs::{self, File},
    io,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

use morrow_desktop_runtime::live_core::{
    is_allowed_readable_file, ClipboardOutput, ExternalUrlOutput, LiveCore, MemorySandboxSecrets,
    PlatformEffects,
};
use morrow_ipc_dispatcher::session::WindowKey;
#[cfg(test)]
use morrow_ipc_dispatcher::Window;
use morrow_secrets_store::SecretStore;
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

pub struct MacOsEffects {
    clipboard: LiveClipboard,
    external_urls: LiveExternalUrl,
    secrets: MemorySandboxSecrets,
}

impl MacOsEffects {
    fn new(smoke: bool) -> Self {
        Self {
            clipboard: if smoke {
                LiveClipboard::Memory(MemoryClipboardSink::default())
            } else {
                LiveClipboard::Native(NativeClipboardSink)
            },
            external_urls: if smoke {
                LiveExternalUrl::Memory(MemoryExternalUrlSink::default())
            } else {
                LiveExternalUrl::Pipe(PipeExternalUrlSink::default())
            },
            secrets: MemorySandboxSecrets::default(),
        }
    }

    fn attach_host_pipe(&mut self, pipe: Arc<Mutex<Box<dyn io::Write + Send>>>) {
        if let LiveExternalUrl::Pipe(sink) = &mut self.external_urls {
            sink.attach_pipe(pipe);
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

    fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
        let temp: PathBuf = std::env::temp_dir().components().collect();
        validate_profile_dir_under(directory, &temp)
    }

    fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
        use rustix::fs::{open, openat, Mode, OFlags};
        use std::os::unix::fs::MetadataExt;

        if !is_allowed_readable_file(filename) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid profile file",
            ));
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir_fd = open(directory, flags | OFlags::DIRECTORY, Mode::empty())?;
        let file = File::from(openat(
            &dir_fd,
            filename,
            flags | OFlags::NONBLOCK,
            Mode::empty(),
        )?);
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Live profile requires a regular file without extra links",
            ));
        }
        Ok(file)
    }

    fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
        self.secrets.get_raw(account)
    }

    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
        self.secrets.set_raw(account, secret_json)
    }

    fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
        self.secrets.delete_raw(account)
    }

    fn secrets_service(&self) -> &str {
        self.secrets.service()
    }

    fn secrets_status(&self) -> Value {
        json!({
            "mode": "memory",
            "sandboxed": true,
            "service": self.secrets.service(),
        })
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

pub struct LiveProfile {
    core: LiveCore<MacOsEffects>,
}

impl LiveProfile {
    pub fn new_with_mode(directory: PathBuf, smoke: bool) -> io::Result<Self> {
        Ok(Self {
            core: LiveCore::new(directory, MacOsEffects::new(smoke))?,
        })
    }

    pub fn attach_host_pipe(&mut self, pipe: Arc<Mutex<Box<dyn io::Write + Send>>>) {
        self.core.effects.attach_host_pipe(pipe);
    }

    pub fn counts(&self) -> usize {
        self.core.counts()
    }

    pub fn smoke_clipboard_text(&self) -> Option<&str> {
        self.core.smoke_clipboard_text()
    }

    pub fn smoke_external_urls(&self) -> &[String] {
        self.core.smoke_external_urls()
    }

    pub fn secrets_service(&self) -> &str {
        self.core.secrets_service()
    }

    #[cfg(test)]
    pub fn updater_startup_ready(&self) -> bool {
        self.core.updater_startup_ready()
    }

    pub fn close_reader(&mut self) {
        self.core.close_reader();
        self.core.session.close_window(WindowKey::Reader(1));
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
        &mut self,
        account_id: &str,
        email_id: &str,
        presentation: &str,
    ) -> Value {
        self.core
            .prepare_receipt_pdf(account_id, email_id, presentation)
    }

    pub fn start_receipt_preview(&mut self, byte_len: usize) -> Value {
        self.core.start_receipt_preview(byte_len)
    }

    pub fn cancel_receipt_preview(&mut self) {
        self.core.cancel_receipt_preview();
    }

    pub fn reply_receipt_pdf(&mut self, channel: &str) -> Value {
        self.core.reply_receipt_pdf(channel)
    }

    #[cfg(test)]
    pub fn reply(&mut self, window: Window, body: &Value) -> Value {
        self.core.reply(window, body)
    }

    #[cfg(test)]
    pub fn open_external_url_for_test(&mut self, url: &str) -> Result<ExternalUrlOutput, String> {
        self.core.effects.open_external_url(url)
    }

    pub fn reply_for_key(&mut self, key: WindowKey, body: &Value) -> Value {
        self.core.reply_for_key(key, body)
    }

    pub fn close_window(&mut self, key: WindowKey) -> bool {
        self.core.session.close_window(key)
    }

    pub fn open_local_link_url(&mut self, url: Option<&str>) -> Value {
        match self.core.open_local_message_link(url) {
            Ok(seed) => json!({
                "value": { "ok": true },
                "openReader": true,
                "readerTarget": seed,
            }),
            Err(msg) => json!({ "error": msg }),
        }
    }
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
        let mut live = LiveProfile::new_with_mode(dir.path().to_owned(), true).unwrap();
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
        let mut smoke = MacOsEffects::new(true);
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

        let mut native_unattached = MacOsEffects::new(false);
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
        let mut native = MacOsEffects::new(false);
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
}
