#![forbid(unsafe_code)]

use morrow_ipc_dispatcher::Window;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    fs, io,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub const MAX_SAVED_LOCATIONS: usize = 32;
pub const MAX_MULTI_PICK_FILES: usize = 21;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveTargetKey {
    TargetPath,
    FilePath,
}

impl SaveTargetKey {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TargetPath => "targetPath",
            Self::FilePath => "filePath",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeDialogKind {
    OpenMultiFiles {
        max_count: usize,
    },
    OpenJsonFile,
    PickFolder,
    SaveFile {
        default_name: String,
        target_key: SaveTargetKey,
        allow_cancelled_flag: bool,
    },
    ConfirmUnsubscribe,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeDialogOutcome {
    Cancelled,
    MultiPaths(Vec<PathBuf>),
    SinglePath(PathBuf),
    Confirmed(bool),
    ValidationError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellActionKind {
    LaunchFile(PathBuf),
    SelectInFolder(PathBuf),
}

impl ShellActionKind {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn path(&self) -> &Path {
        match self {
            Self::LaunchFile(p) | Self::SelectInFolder(p) => p.as_path(),
        }
    }
}

#[derive(Default)]
pub struct SavedLocationLru {
    order: VecDeque<String>,
    paths: HashMap<String, PathBuf>,
}

impl SavedLocationLru {
    pub fn insert(&mut self, token: String, path: PathBuf) {
        if token.is_empty() || path.as_os_str().is_empty() {
            return;
        }
        if self.paths.contains_key(&token) {
            self.order.retain(|existing| existing != &token);
        } else if self.order.len() >= MAX_SAVED_LOCATIONS {
            if let Some(oldest) = self.order.pop_front() {
                self.paths.remove(&oldest);
            }
        }
        self.order.push_back(token.clone());
        self.paths.insert(token, path);
    }

    pub fn get(&self, token: &str) -> Option<&Path> {
        self.paths.get(token).map(PathBuf::as_path)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.paths.len()
    }
}

pub fn payload_has_cancelled_flag(payload: &Value) -> bool {
    payload.get("cancelled").and_then(Value::as_bool) == Some(true)
        || payload.get("canceled").and_then(Value::as_bool) == Some(true)
}

pub fn native_dialog_spec(
    window: Window,
    operation: &str,
    channel: &str,
    payload: &Value,
) -> Option<NativeDialogKind> {
    if operation != "invoke" {
        return None;
    }
    let is_main = window == Window::Main;
    let is_reader_or_main = matches!(window, Window::Main | Window::Reader);
    if !is_reader_or_main {
        return None;
    }

    if channel == "mail:unsubscribe" {
        return Some(NativeDialogKind::ConfirmUnsubscribe);
    }

    let p = payload.as_object().map_or(&Value::Null, |_| payload);
    if channel == "timeline:export" {
        let ext = match p.get("format").and_then(Value::as_str) {
            Some("json") => "json",
            Some("pdf") => "pdf",
            Some("html") => "html",
            _ => "md",
        };
        return Some(NativeDialogKind::SaveFile {
            default_name: format!("timeline.{ext}"),
            target_key: SaveTargetKey::TargetPath,
            allow_cancelled_flag: false,
        });
    }
    if payload_has_cancelled_flag(p) {
        return None;
    }

    let action = p.get("action").and_then(Value::as_str);

    if is_main {
        match channel {
            "mail:mboxPick" | "mail:emlPick" => {
                return Some(NativeDialogKind::OpenMultiFiles {
                    max_count: MAX_MULTI_PICK_FILES,
                });
            }
            "mail:importGoogleOauth" => {
                return Some(NativeDialogKind::OpenJsonFile);
            }
            "mail:exportLocalMbox" if action == Some("save") => {
                return Some(NativeDialogKind::SaveFile {
                    default_name: sanitize_panel_filename(p.get("filename"), "local-mail.mbox"),
                    target_key: SaveTargetKey::FilePath,
                    allow_cancelled_flag: true,
                });
            }
            "host:getDebugLog" if action == Some("export") => {
                return Some(NativeDialogKind::SaveFile {
                    default_name: sanitize_panel_filename(
                        p.get("filename"),
                        "morrow-debug-log.txt",
                    ),
                    target_key: SaveTargetKey::TargetPath,
                    allow_cancelled_flag: true,
                });
            }
            _ => {}
        }
    }

    match channel {
        "mail:attachmentSaveList" if action == Some("prepare") => {
            Some(NativeDialogKind::PickFolder)
        }
        "mail:downloadAttachment" => Some(NativeDialogKind::SaveFile {
            default_name: proposed_download_filename(p),
            target_key: SaveTargetKey::TargetPath,
            allow_cancelled_flag: true,
        }),
        "mail:downloadAttachmentsZip" => Some(NativeDialogKind::SaveFile {
            default_name: sanitize_panel_filename(p.get("filename"), "attachments.zip"),
            target_key: SaveTargetKey::TargetPath,
            allow_cancelled_flag: true,
        }),
        "mail:exportLocalMessage"
            if is_main && action == Some("chooseBatchFolder") && p.get("directory").is_none() =>
        {
            Some(NativeDialogKind::PickFolder)
        }
        "mail:exportLocalMessage" if p.get("action").is_none() || action == Some("saveSingle") => {
            Some(NativeDialogKind::SaveFile {
                default_name: sanitize_panel_filename(p.get("filename"), "message.eml"),
                target_key: SaveTargetKey::FilePath,
                allow_cancelled_flag: true,
            })
        }
        _ => None,
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn sanitize_unhandled_timeline_export_request(channel: &str, request: &Value) -> Value {
    let action = request
        .get("payload")
        .and_then(|p| p.get("action"))
        .and_then(Value::as_str);
    let keys: &[&str] = match channel {
        "timeline:export" => &["targetPath", "path"],
        "host:getDebugLog" if action == Some("export") => &["targetPath", "path"],
        "mail:mboxPick" | "mail:emlPick" => &["paths", "filePaths"],
        "mail:importGoogleOauth" => &["json", "raw", "filePath"],
        "mail:attachmentSaveList" if action == Some("prepare") => &["directory"],
        "mail:downloadAttachment" | "mail:downloadAttachmentsZip" => {
            &["targetPath", "path", "filePath", "directory"]
        }
        "mail:exportLocalMbox" if action == Some("save") => &["filePath", "destination", "path"],
        "mail:exportLocalMessage" => &["filePath", "destination", "path", "directory"],
        _ => return request.clone(),
    };
    let mut next_req = request.clone();
    if let Some(payload) = next_req.get_mut("payload").and_then(Value::as_object_mut) {
        for key in keys {
            payload.remove(*key);
        }
    }
    next_req
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn dialog_error_envelope(message: &str) -> Value {
    json!({
        "value": {
            "success": false,
            "error": {
                "code": "invalid",
                "message": message,
                "status": 0,
                "retryable": false
            }
        }
    })
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_smoke_native_panel(kind: &NativeDialogKind, sim: &Value) -> NativeDialogOutcome {
    if payload_has_cancelled_flag(sim) {
        return NativeDialogOutcome::Cancelled;
    }
    match kind {
        NativeDialogKind::OpenMultiFiles { .. } => {
            let Some(arr) = sim.get("paths").and_then(Value::as_array) else {
                return NativeDialogOutcome::MultiPaths(Vec::new());
            };
            let mut paths = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(raw) = item.as_str().filter(|s| !s.is_empty()) else {
                    return NativeDialogOutcome::ValidationError(
                        "Refusing to open a symbolic or hard link.".to_owned(),
                    );
                };
                paths.push(PathBuf::from(raw));
            }
            NativeDialogOutcome::MultiPaths(paths)
        }
        NativeDialogKind::OpenJsonFile => match sim.get("path").and_then(Value::as_str) {
            Some(p) if !p.is_empty() => NativeDialogOutcome::SinglePath(PathBuf::from(p)),
            _ => NativeDialogOutcome::ValidationError(
                "Refusing to open a symbolic or hard link.".to_owned(),
            ),
        },
        NativeDialogKind::PickFolder => match sim.get("directory").and_then(Value::as_str) {
            Some(dir) if !dir.is_empty() => NativeDialogOutcome::SinglePath(PathBuf::from(dir)),
            _ => NativeDialogOutcome::ValidationError(
                "Refusing to use a symbolic link directory.".to_owned(),
            ),
        },
        NativeDialogKind::SaveFile { .. } => match sim.get("path").and_then(Value::as_str) {
            Some(p) if !p.is_empty() => NativeDialogOutcome::SinglePath(PathBuf::from(p)),
            _ => NativeDialogOutcome::ValidationError(
                "Refusing to write to a symbolic or hard link.".to_owned(),
            ),
        },
        NativeDialogKind::ConfirmUnsubscribe => NativeDialogOutcome::Confirmed(false),
    }
}

pub fn apply_dialog_outcome(
    kind: &NativeDialogKind,
    request: &Value,
    outcome: NativeDialogOutcome,
) -> Result<Value, String> {
    let channel = request["channel"].as_str().unwrap_or("");
    let mut next_req = sanitize_unhandled_timeline_export_request(channel, request);
    if !next_req.is_object() {
        next_req = json!({});
    }
    let mut next_payload = next_req
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match (kind, outcome) {
        (_, NativeDialogOutcome::ValidationError(reason)) => return Err(reason),
        (NativeDialogKind::ConfirmUnsubscribe, NativeDialogOutcome::Cancelled) => {
            next_payload.insert("confirmed".to_owned(), json!(false));
        }
        (NativeDialogKind::ConfirmUnsubscribe, NativeDialogOutcome::Confirmed(confirmed)) => {
            next_payload.insert("confirmed".to_owned(), json!(confirmed));
        }
        (NativeDialogKind::ConfirmUnsubscribe, _) => {
            next_payload.insert("confirmed".to_owned(), json!(false));
        }
        (
            NativeDialogKind::SaveFile {
                allow_cancelled_flag: false,
                ..
            },
            NativeDialogOutcome::Cancelled,
        ) => {
            // timeline:export strict key allowlist rejects `"cancelled"`; strip any renderer path keys.
            next_payload.remove("targetPath");
            next_payload.remove("path");
            next_payload.remove("cancelled");
            next_payload.remove("canceled");
        }
        (_, NativeDialogOutcome::Cancelled) => {
            for key in ["filePath", "destination", "path", "targetPath"] {
                next_payload.remove(key);
            }
            next_payload.insert("cancelled".to_owned(), json!(true));
        }
        (
            NativeDialogKind::OpenMultiFiles { max_count },
            NativeDialogOutcome::MultiPaths(paths),
        ) => {
            let mut safe = Vec::with_capacity(paths.len().min(*max_count));
            for path in paths {
                if !is_safe_regular_single_link_file(&path) {
                    return Err("Refusing to open a symbolic or hard link.".to_owned());
                }
                let Some(clean) = normalize_clean_path(&path) else {
                    return Err("Refusing to open a symbolic or hard link.".to_owned());
                };
                let Some(s) = clean.to_str() else {
                    return Err("Refusing to open a non-UTF-8 path.".to_owned());
                };
                safe.push(Value::String(s.to_owned()));
                if safe.len() >= *max_count {
                    break;
                }
            }
            next_payload.insert("paths".to_owned(), Value::Array(safe));
        }
        (NativeDialogKind::OpenJsonFile, NativeDialogOutcome::SinglePath(path)) => {
            if !is_safe_regular_single_link_file(&path) {
                return Err("Refusing to open a symbolic or hard link.".to_owned());
            }
            let clean = normalize_clean_path(&path)
                .and_then(|p| p.to_str().map(str::to_owned))
                .ok_or_else(|| "Refusing to open a symbolic or hard link.".to_owned())?;
            next_payload.insert("filePath".to_owned(), Value::String(clean));
        }
        (NativeDialogKind::PickFolder, NativeDialogOutcome::SinglePath(path)) => {
            if !is_safe_regular_dir(&path) {
                return Err("Refusing to use a symbolic link directory.".to_owned());
            }
            let clean = normalize_clean_path(&path)
                .and_then(|p| p.to_str().map(str::to_owned))
                .ok_or_else(|| "Refusing to use a symbolic link directory.".to_owned())?;
            next_payload.insert("directory".to_owned(), Value::String(clean));
        }
        (
            NativeDialogKind::SaveFile {
                target_key,
                allow_cancelled_flag,
                ..
            },
            NativeDialogOutcome::SinglePath(path),
        ) => {
            if !is_safe_save_target_path(&path) {
                return Err("Refusing to write to a symbolic or hard link.".to_owned());
            }
            let clean = normalize_clean_path(&path)
                .and_then(|p| p.to_str().map(str::to_owned))
                .ok_or_else(|| "Refusing to write to a symbolic or hard link.".to_owned())?;
            match target_key {
                SaveTargetKey::TargetPath => {
                    next_payload.remove("path");
                }
                SaveTargetKey::FilePath => {
                    next_payload.remove("destination");
                    next_payload.remove("path");
                }
            }
            if !allow_cancelled_flag {
                next_payload.remove("cancelled");
                next_payload.remove("canceled");
            }
            next_payload.insert(target_key.as_str().to_owned(), Value::String(clean));
        }
        _ => return Err("Unexpected native dialog outcome.".to_owned()),
    }

    if let Some(obj) = next_req.as_object_mut() {
        obj.insert("payload".to_owned(), Value::Object(next_payload));
    }
    Ok(next_req)
}

pub fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    let lower = stem.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) || lower
        .strip_prefix("com")
        .or_else(|| lower.strip_prefix("lpt"))
        .is_some_and(|rest| {
            matches!(
                rest,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

pub fn sanitize_panel_filename(raw: Option<&Value>, fallback: &str) -> String {
    let text = raw.and_then(Value::as_str).unwrap_or("");
    let base = text
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if (ch as u32) < 0x20
            || ch == '\x7f'
            || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || is_windows_reserved_device_name(trimmed)
    {
        return fallback.to_owned();
    }
    let truncated: String = trimmed.chars().take(240).collect();
    let final_name = truncated.trim().trim_end_matches(['.', ' ']).trim();
    if final_name.is_empty()
        || final_name == "."
        || final_name == ".."
        || is_windows_reserved_device_name(final_name)
    {
        return fallback.to_owned();
    }
    final_name.to_owned()
}

pub fn attachment_extension_suffix(original: &str) -> &str {
    if original.is_empty() {
        return "";
    }
    let lower = original.to_ascii_lowercase();
    for tar_suffix in [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst"] {
        if lower.len() > tar_suffix.len() && lower.ends_with(tar_suffix) {
            let split_at = original.len() - tar_suffix.len();
            if original.is_char_boundary(split_at) {
                return &original[split_at..];
            }
        }
    }
    let Some(dot) = original.rfind('.') else {
        return "";
    };
    if dot == 0 || dot + 1 >= original.len() {
        return "";
    }
    let ext = &original[dot..];
    if ext.chars().count() > 17 {
        return "";
    }
    ext
}

pub fn proposed_download_filename(payload: &Value) -> String {
    if let Some(proposed) = payload
        .get("proposedFilename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return sanitize_panel_filename(Some(&Value::String(proposed.to_owned())), "attachment");
    }
    let stem = payload
        .get("renameStem")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let orig = payload
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let (Some(stem), Some(orig)) = (stem, orig) {
        let trimmed_stem = stem.trim();
        if !trimmed_stem.is_empty() {
            let ext = attachment_extension_suffix(orig);
            let combined = if ext.is_empty() {
                trimmed_stem.to_owned()
            } else {
                format!("{trimmed_stem}{ext}")
            };
            return sanitize_panel_filename(Some(&Value::String(combined)), "attachment");
        }
    }
    sanitize_panel_filename(payload.get("filename"), "attachment")
}

pub fn is_dangerous_external_extension(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let trimmed = name.trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    let Some((_, raw_ext)) = trimmed.rsplit_once('.') else {
        return false;
    };
    if raw_ext.is_empty() {
        return false;
    }
    let ext = raw_ext.to_ascii_lowercase();
    matches!(
        ext.as_str(),
        // macOS 22 items
        "app"
            | "command"
            | "pkg"
            | "mpkg"
            | "terminal"
            | "tool"
            | "workflow"
            | "action"
            | "scpt"
            | "applescript"
            | "osascript"
            | "sh"
            | "zsh"
            | "bash"
            | "csh"
            | "pl"
            | "py"
            | "rb"
            | "dmg"
            | "inetloc"
            | "webloc"
            | "fileloc"
            // Windows executable / script / shortcut / installer / settings vectors
            | "exe"
            | "com"
            | "scr"
            | "pif"
            | "msi"
            | "msp"
            | "mst"
            | "cab"
            | "cpl"
            | "dll"
            | "ocx"
            | "sys"
            | "drv"
            | "gadget"
            | "bat"
            | "cmd"
            | "ps1"
            | "ps1xml"
            | "psc1"
            | "psd1"
            | "psm1"
            | "vbs"
            | "vbe"
            | "js"
            | "jse"
            | "ws"
            | "wsf"
            | "wsc"
            | "wsh"
            | "hta"
            | "sct"
            | "pyw"
            | "lnk"
            | "url"
            | "scf"
            | "inf"
            | "reg"
            | "msc"
            | "chm"
            | "hlp"
            | "application"
            | "appref-ms"
            | "appx"
            | "appxbundle"
            | "msix"
            | "msixbundle"
            | "diagcab"
            | "settingcontent-ms"
            | "search-ms"
            | "library-ms"
            | "printerexport"
            | "theme"
            | "themepack"
            | "deskthemepack"
            | "iso"
            | "img"
            | "vhd"
            | "vhdx"
            | "jar"
            | "jnlp"
            | "xbap"
            | "xll"
            | "wll"
            | "msh"
            | "msh1"
            | "msh2"
            | "mshxml"
    )
}

fn is_valid_normal_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains(['\0', ':', '*', '?', '"', '<', '>', '|'])
        && !seg.chars().any(|c| (c as u32) < 0x20 || c == '\x7f')
        && !seg.ends_with(['.', ' '])
        && !is_windows_reserved_device_name(seg)
}

pub fn validate_windows_path_str(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let body = if let Some(after_verb) = raw.strip_prefix(r"\\?\") {
        let bytes = after_verb.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            after_verb
        } else {
            return None;
        }
    } else if raw.starts_with(r"\\") || raw.starts_with("//") {
        return None;
    } else {
        raw
    };

    let bytes = body.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return None;
    }

    let drive = bytes[0].to_ascii_uppercase() as char;
    let rest = &body[3..];
    let rest_trimmed = rest.trim_end_matches(['\\', '/']);
    if rest_trimmed.is_empty() {
        return Some(format!("{drive}:\\"));
    }

    let mut normalized = format!("{drive}:");
    for seg in rest_trimmed.split(['\\', '/']) {
        if !is_valid_normal_segment(seg) {
            return None;
        }
        normalized.push('\\');
        normalized.push_str(seg);
    }
    Some(normalized)
}

pub fn normalize_clean_path(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let raw = path.to_str()?;
        validate_windows_path_str(raw).map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        let raw = path.to_str()?;
        if raw.is_empty() || raw.contains('\0') || !path.is_absolute() {
            return None;
        }
        for comp in path.components() {
            match comp {
                Component::RootDir => {}
                Component::Normal(seg) => {
                    let s = seg.to_str()?;
                    if !is_valid_normal_segment(s) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        Some(path.to_path_buf())
    }
}

#[cfg(windows)]
pub fn is_safe_regular_dir(path: &Path) -> bool {
    use cap_std::fs::MetadataExt as _;
    use std::{
        fs::OpenOptions,
        os::windows::fs::{MetadataExt as _, OpenOptionsExt as _},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    let Some(clean) = normalize_clean_path(path) else {
        return false;
    };
    let Ok(root_meta) = fs::symlink_metadata(&clean) else {
        return false;
    };
    if root_meta.file_type().is_symlink()
        || !root_meta.is_dir()
        || (root_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return false;
    }

    let mut cur = PathBuf::new();
    for component in clean.components() {
        cur.push(component);
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        let Ok(lmeta) = fs::symlink_metadata(&cur) else {
            return false;
        };
        if lmeta.file_type().is_symlink()
            || !lmeta.is_dir()
            || (lmeta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return false;
        }
        let Ok(file) = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&cur)
        else {
            return false;
        };
        let Ok(cap_meta) = cap_std::fs::File::from_std(file).metadata() else {
            return false;
        };
        let attrs = cap_meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return false;
        }
    }
    true
}

#[cfg(not(windows))]
pub fn is_safe_regular_dir(path: &Path) -> bool {
    let Some(clean) = normalize_clean_path(path) else {
        return false;
    };
    let mut cur = PathBuf::new();
    for component in clean.components() {
        cur.push(component);
        if matches!(component, Component::RootDir) {
            continue;
        }
        #[cfg(target_os = "macos")]
        if cur == Path::new("/var") || cur == Path::new("/tmp") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&cur) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return false;
        }
    }
    fs::symlink_metadata(&clean).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

#[cfg(windows)]
pub fn is_safe_regular_single_link_file(path: &Path) -> bool {
    use cap_fs_ext::MetadataExt as _;
    use cap_std::fs::MetadataExt as _;
    use std::{
        fs::OpenOptions,
        os::windows::fs::{MetadataExt as _, OpenOptionsExt as _},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let Some(clean) = normalize_clean_path(path) else {
        return false;
    };
    let Some(parent) = clean.parent() else {
        return false;
    };
    if !is_safe_regular_dir(parent) {
        return false;
    }
    let Ok(lmeta) = fs::symlink_metadata(&clean) else {
        return false;
    };
    if lmeta.file_type().is_symlink()
        || !lmeta.is_file()
        || (lmeta.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY))
            != 0
    {
        return false;
    }
    let Ok(file) = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&clean)
    else {
        return false;
    };
    let Ok(cap_meta) = cap_std::fs::File::from_std(file).metadata() else {
        return false;
    };
    let attrs = cap_meta.file_attributes();
    cap_meta.is_file()
        && (attrs & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) == 0
        && cap_meta.nlink() == 1
}

#[cfg(not(windows))]
pub fn is_safe_regular_single_link_file(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Some(clean) = normalize_clean_path(path) else {
        return false;
    };
    let Some(parent) = clean.parent() else {
        return false;
    };
    if !is_safe_regular_dir(parent) {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(&clean) else {
        return false;
    };
    !meta.file_type().is_symlink() && meta.is_file() && meta.nlink() == 1
}

pub fn is_safe_save_target_path(path: &Path) -> bool {
    let Some(clean) = normalize_clean_path(path) else {
        return false;
    };
    let Some(name) = clean.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if !is_valid_normal_segment(name) {
        return false;
    }
    let Some(parent) = clean.parent() else {
        return false;
    };
    if !is_safe_regular_dir(parent) {
        return false;
    }
    match fs::symlink_metadata(&clean) {
        Ok(_) => is_safe_regular_single_link_file(&clean),
        Err(err) => err.kind() == io::ErrorKind::NotFound,
    }
}

pub fn plan_external_open_action(path: &Path) -> Option<(ShellActionKind, bool)> {
    let clean = normalize_clean_path(path)?;
    if !is_safe_regular_single_link_file(&clean) {
        return None;
    }
    if is_dangerous_external_extension(&clean) {
        Some((ShellActionKind::SelectInFolder(clean), true))
    } else {
        Some((ShellActionKind::LaunchFile(clean), false))
    }
}

pub fn plan_reveal_saved_action(
    lru: &SavedLocationLru,
    reveal_token: Option<&str>,
) -> Option<ShellActionKind> {
    let token = reveal_token.filter(|s| !s.is_empty())?;
    let saved_path = lru.get(token)?;
    let clean = normalize_clean_path(saved_path)?;
    if !is_safe_regular_single_link_file(&clean) {
        return None;
    }
    Some(ShellActionKind::SelectInFolder(clean))
}

#[cfg_attr(not(windows), allow(dead_code))]
pub const REVEAL_UNAVAILABLE_ERROR: &str =
    "This save location is no longer available. The file may have moved or changed.";
#[cfg_attr(not(windows), allow(dead_code))]
pub const ATTACHMENT_OPEN_FAILED_ERROR: &str = "That attachment could not be opened.";

#[cfg_attr(not(windows), allow(dead_code))]
pub fn shell_action_error_message(channel: &str) -> &'static str {
    if matches!(
        channel,
        "mail:revealSavedAttachment" | "mail:exportLocalMessage"
    ) {
        REVEAL_UNAVAILABLE_ERROR
    } else {
        ATTACHMENT_OPEN_FAILED_ERROR
    }
}

pub fn resolve_reveal_saved_reply(
    reply: &mut Value,
    saved_locations: &SavedLocationLru,
    reveal_token: Option<&str>,
) -> Option<ShellActionKind> {
    if reply.get("value").and_then(|v| v.get("success")) != Some(&Value::Bool(true)) {
        return None;
    }
    let revealed_flag = reply
        .get("value")
        .and_then(|v| v.get("data"))
        .and_then(|d| d.get("revealed"))
        == Some(&Value::Bool(true));
    let planned = if revealed_flag {
        plan_reveal_saved_action(saved_locations, reveal_token)
    } else {
        None
    };
    if planned.is_none() {
        let mut err = dialog_error_envelope(REVEAL_UNAVAILABLE_ERROR);
        reply["value"] = err["value"].take();
    }
    planned
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DialogSlot {
    Main,
    Reader,
    ReceiptPdf,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub struct ActiveDialogEntry {
    pub token: u64,
    pub owner_hwnd: isize,
    pub request_id: Option<String>,
    pub cancel_requested: Arc<AtomicBool>,
    pub finished: Arc<AtomicBool>,
    pub handle: Option<JoinHandle<()>>,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Default)]
pub struct ActiveDialogTracker {
    entries: HashMap<DialogSlot, ActiveDialogEntry>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl ActiveDialogTracker {
    pub fn is_slot_occupied(&self, slot: DialogSlot) -> bool {
        self.entries.contains_key(&slot)
    }

    pub fn any_active(&self) -> bool {
        !self.entries.is_empty()
    }

    pub fn reclaim_finished(&mut self, slot: DialogSlot) {
        if self
            .entries
            .get(&slot)
            .is_some_and(|entry| entry.finished.load(Ordering::Acquire))
        {
            if let Some(mut entry) = self.entries.remove(&slot) {
                if let Some(handle) = entry.handle.take() {
                    let _ = handle.join();
                }
            }
        }
    }

    pub fn insert(&mut self, slot: DialogSlot, entry: ActiveDialogEntry) {
        self.entries.insert(slot, entry);
    }

    pub fn complete(&mut self, slot: DialogSlot, token: u64) -> Option<ActiveDialogEntry> {
        if self
            .entries
            .get(&slot)
            .is_some_and(|entry| entry.token == token)
        {
            let mut entry = self.entries.remove(&slot)?;
            if let Some(handle) = entry.handle.take() {
                let _ = handle.join();
            }
            Some(entry)
        } else {
            None
        }
    }

    pub fn cancel_slot(
        &mut self,
        slot: DialogSlot,
        mut cancel_hwnd: impl FnMut(isize) -> bool,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(&slot) else {
            return false;
        };
        entry.cancel_requested.store(true, Ordering::Release);
        if !entry.finished.load(Ordering::Acquire) {
            let _ = cancel_hwnd(entry.owner_hwnd);
        }
        true
    }

    pub fn cancel_by_request_id(
        &mut self,
        slot: DialogSlot,
        request_id: &str,
        mut cancel_hwnd: impl FnMut(isize) -> bool,
    ) -> bool {
        let target = request_id.trim();
        if target.is_empty() {
            return false;
        }
        let Some(entry) = self.entries.get(&slot) else {
            return false;
        };
        if entry.request_id.as_deref() != Some(target) {
            return false;
        }
        entry.cancel_requested.store(true, Ordering::Release);
        if !entry.finished.load(Ordering::Acquire) {
            let _ = cancel_hwnd(entry.owner_hwnd);
        }
        true
    }

    pub fn cancel_all(&mut self, mut cancel_hwnd: impl FnMut(isize) -> bool) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        for entry in self.entries.values() {
            entry.cancel_requested.store(true, Ordering::Release);
            if !entry.finished.load(Ordering::Acquire) {
                let _ = cancel_hwnd(entry.owner_hwnd);
            }
        }
        true
    }

    pub fn has_pending_cancellations(&self) -> bool {
        self.entries.values().any(|entry| {
            entry.cancel_requested.load(Ordering::Acquire)
                && !entry.finished.load(Ordering::Acquire)
        })
    }

    pub fn retry_cancellations(&self, mut cancel_hwnd: impl FnMut(isize) -> bool) {
        for entry in self.entries.values() {
            if entry.cancel_requested.load(Ordering::Acquire)
                && !entry.finished.load(Ordering::Acquire)
            {
                let _ = cancel_hwnd(entry.owner_hwnd);
            }
        }
    }

    pub fn cleanup_on_exit(
        &mut self,
        mut cancel_hwnd: impl FnMut(isize) -> bool,
        mut pump_messages: impl FnMut(),
        timeout: Duration,
    ) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        self.cancel_all(&mut cancel_hwnd);
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self
                .entries
                .values()
                .all(|entry| entry.finished.load(Ordering::Acquire))
            {
                break;
            }
            self.retry_cancellations(&mut cancel_hwnd);
            pump_messages();
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut joined = 0;
        let remaining: Vec<DialogSlot> = self.entries.keys().copied().collect();
        for slot in remaining {
            if self
                .entries
                .get(&slot)
                .is_some_and(|entry| entry.finished.load(Ordering::Acquire))
            {
                if let Some(mut entry) = self.entries.remove(&slot) {
                    if let Some(handle) = entry.handle.take() {
                        let _ = handle.join();
                    }
                    joined += 1;
                }
            }
        }
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_path_lexical_and_filename_sanitization_block_unc_ads_and_reserved_names() {
        assert_eq!(
            validate_windows_path_str(r"\\?\C:\Users\Ada\Downloads\invoice.pdf"),
            Some(r"C:\Users\Ada\Downloads\invoice.pdf".to_owned())
        );
        assert_eq!(
            validate_windows_path_str("c:/Users/Ada/notes.txt"),
            Some(r"C:\Users\Ada\notes.txt".to_owned())
        );
        for rejected in [
            "",
            r"\\?\UNC\server\share\evil.exe",
            r"\\server\share\evil.exe",
            "//server/share/evil.exe",
            r"\\.\PhysicalDrive0",
            "relative/path.txt",
            r"C:\Users\..\evil.txt",
            r"C:\Users\Ada\file.txt:Zone.Identifier",
            r"C:\Users\Ada\CON.txt",
            r"C:\Users\Ada\nul",
            r"C:\Users\Ada\trailing.",
            r"C:\Users\Ada\trailing ",
            "C:\\Users\\Ada\\bad\0.txt",
        ] {
            assert_eq!(
                validate_windows_path_str(rejected),
                None,
                "expected rejection for {rejected:?}"
            );
        }

        assert_eq!(
            sanitize_panel_filename(Some(&json!("../../dir\\bad:name*?.eml.")), "message.eml"),
            "bad_name__.eml"
        );
        assert_eq!(
            sanitize_panel_filename(Some(&json!("CON.txt")), "message.eml"),
            "message.eml"
        );
        assert_eq!(
            proposed_download_filename(&json!({
                "renameStem": "report",
                "filename": "archive.tar.gz"
            })),
            "report.tar.gz"
        );
        assert_eq!(
            proposed_download_filename(&json!({
                "proposedFilename": "custom:doc?.pdf",
                "filename": "ignored.txt"
            })),
            "custom_doc_.pdf"
        );
    }

    #[test]
    fn dangerous_extension_guard_and_saved_location_lru_enforce_policy() {
        for dangerous in [
            Path::new("payload.bat"),
            Path::new("payload.BAT "),
            Path::new("evil.lnk."),
            Path::new("setup.msi"),
            Path::new("run.ps1"),
            Path::new("archive.iso"),
            Path::new("helper.app"),
            Path::new("script.sh"),
        ] {
            assert!(
                is_dangerous_external_extension(dangerous),
                "expected dangerous extension: {}",
                dangerous.display()
            );
        }
        for safe in [
            Path::new("notes.txt"),
            Path::new("invoice.pdf"),
            Path::new("photo.png"),
            Path::new("dir.exe/notes"),
            Path::new("README"),
        ] {
            assert!(
                !is_dangerous_external_extension(safe),
                "expected safe extension: {}",
                safe.display()
            );
        }

        let mut lru = SavedLocationLru::default();
        for idx in 0..35 {
            lru.insert(
                format!("tok-{idx}"),
                PathBuf::from(format!("/tmp/f-{idx}.txt")),
            );
        }
        assert_eq!(lru.len(), MAX_SAVED_LOCATIONS);
        assert!(lru.get("tok-0").is_none());
        assert!(lru.get("tok-2").is_none());
        assert_eq!(lru.get("tok-3"), Some(Path::new("/tmp/f-3.txt")));
        assert_eq!(lru.get("tok-34"), Some(Path::new("/tmp/f-34.txt")));
    }

    #[test]
    fn eleven_channel_window_gate_and_timeline_cancel_rule_match_design() {
        assert!(matches!(
            native_dialog_spec(Window::Main, "invoke", "mail:mboxPick", &json!({})),
            Some(NativeDialogKind::OpenMultiFiles { max_count: 21 })
        ));
        assert!(
            native_dialog_spec(Window::Reader, "invoke", "mail:mboxPick", &json!({})).is_none()
        );
        assert!(native_dialog_spec(
            Window::Compose,
            "invoke",
            "mail:downloadAttachment",
            &json!({})
        )
        .is_none());
        assert!(
            native_dialog_spec(Window::Translate, "invoke", "mail:unsubscribe", &json!({}))
                .is_none()
        );

        let unsub_spec = native_dialog_spec(
            Window::Reader,
            "invoke",
            "mail:unsubscribe",
            &json!({ "confirmed": true }),
        )
        .expect("unsubscribe always gated");
        let applied_unsub = apply_dialog_outcome(
            &unsub_spec,
            &json!({ "operation": "invoke", "channel": "mail:unsubscribe", "payload": { "accountId": "a", "emailId": "m", "confirmed": true } }),
            NativeDialogOutcome::Cancelled,
        )
        .unwrap();
        assert_eq!(applied_unsub["payload"]["confirmed"], false);

        let tl_spec = native_dialog_spec(
            Window::Reader,
            "invoke",
            "timeline:export",
            &json!({ "id": "t1", "revision": 1, "format": "pdf", "confirmed": true }),
        )
        .expect("timeline export spec");
        assert_eq!(
            tl_spec,
            NativeDialogKind::SaveFile {
                default_name: "timeline.pdf".to_owned(),
                target_key: SaveTargetKey::TargetPath,
                allow_cancelled_flag: false,
            }
        );
        let tl_cancelled = apply_dialog_outcome(
            &tl_spec,
            &json!({ "operation": "invoke", "channel": "timeline:export", "payload": { "id": "t1", "revision": 1, "format": "pdf", "confirmed": true } }),
            NativeDialogOutcome::Cancelled,
        )
        .unwrap();
        assert!(tl_cancelled["payload"].get("cancelled").is_none());
        assert!(tl_cancelled["payload"].get("targetPath").is_none());

        // Pre-filled targetPath/path/cancelled from renderer MUST NOT bypass Save dialog on timeline:export.
        let tl_bypass_attempt = json!({
            "id": "t1",
            "revision": 1,
            "format": "markdown",
            "confirmed": true,
            "targetPath": "C:\\temp\\evil.md",
            "path": "C:\\temp\\evil2.md",
            "cancelled": true,
        });
        let forced_tl_spec = native_dialog_spec(
            Window::Reader,
            "invoke",
            "timeline:export",
            &tl_bypass_attempt,
        )
        .expect("timeline:export with pre-filled path must still open native Save dialog");
        let tl_bypass_cancelled = apply_dialog_outcome(
            &forced_tl_spec,
            &json!({ "operation": "invoke", "channel": "timeline:export", "payload": tl_bypass_attempt }),
            NativeDialogOutcome::Cancelled,
        )
        .unwrap();
        assert!(tl_bypass_cancelled["payload"].get("targetPath").is_none());
        assert!(tl_bypass_cancelled["payload"].get("path").is_none());
    }

    #[test]
    fn reader_save_eml_gate_and_path_stripping_match_design() {
        let local_payload = json!({
            "accountId": "__morrow_local__",
            "emailId": "local-message:1",
            "filename": "Quarterly:Report?.eml"
        });
        assert_eq!(
            native_dialog_spec(
                Window::Reader,
                "invoke",
                "mail:exportLocalMessage",
                &local_payload
            ),
            Some(NativeDialogKind::SaveFile {
                default_name: "Quarterly_Report_.eml".to_owned(),
                target_key: SaveTargetKey::FilePath,
                allow_cancelled_flag: true,
            })
        );
        assert_eq!(
            native_dialog_spec(
                Window::Main,
                "invoke",
                "mail:exportLocalMessage",
                &local_payload
            ),
            Some(NativeDialogKind::SaveFile {
                default_name: "Quarterly_Report_.eml".to_owned(),
                target_key: SaveTargetKey::FilePath,
                allow_cancelled_flag: true,
            })
        );
        for forbidden_win in [
            Window::Compose,
            Window::Translate,
            Window::ReceiptPdf,
            Window::AiSetup,
        ] {
            assert!(
                native_dialog_spec(
                    forbidden_win,
                    "invoke",
                    "mail:exportLocalMessage",
                    &local_payload
                )
                .is_none(),
                "{forbidden_win:?} must not open native Save dialog for mail:exportLocalMessage"
            );
        }
        assert!(native_dialog_spec(
            Window::Reader,
            "invoke",
            "mail:exportLocalMbox",
            &json!({ "accountId": "__morrow_local__", "action": "save" })
        )
        .is_none());
        assert!(native_dialog_spec(
            Window::Reader,
            "invoke",
            "mail:exportLocalMessage",
            &json!({
                "accountId": "__morrow_local__",
                "emailId": "local-message:1",
                "cancelled": true,
                "filePath": r"C:\Users\ada\evil.eml"
            })
        )
        .is_none());

        let batch = |window, payload: Value| {
            native_dialog_spec(window, "invoke", "mail:exportLocalMessage", &payload)
        };
        assert_eq!(
            batch(Window::Main, json!({ "action": "chooseBatchFolder" })),
            Some(NativeDialogKind::PickFolder)
        );
        assert!(batch(Window::Reader, json!({ "action": "chooseBatchFolder" })).is_none());
        for action in ["reviewBatch", "exportBatchItem", "reveal", "unknown"] {
            assert!(batch(Window::Main, json!({ "action": action })).is_none());
        }
        assert!(batch(
            Window::Main,
            json!({ "action": "chooseBatchFolder", "directory": r"C:\untrusted" })
        )
        .is_none());
        let request = json!({ "channel": "mail:exportLocalMessage", "payload": {
            "action": "chooseBatchFolder", "directory": r"C:\untrusted", "filePath": "untrusted"
        } });
        let outcome = apply_dialog_outcome(
            &NativeDialogKind::PickFolder,
            &request,
            NativeDialogOutcome::Cancelled,
        )
        .unwrap();
        assert_eq!(
            outcome["payload"],
            json!({ "action": "chooseBatchFolder", "cancelled": true })
        );

        // Pre-filled filePath / destination / path MUST NOT bypass Save dialog on Main or Reader.
        let bypass_attempt = json!({
            "accountId": "__morrow_local__",
            "emailId": "local-message:1",
            "filePath": r"C:\Users\ada\evil-filepath.eml",
            "destination": r"C:\Users\ada\evil-dest.eml",
            "path": r"C:\Users\ada\evil-path.eml",
            "directory": r"C:\Users\ada\evil-directory",
        });
        for window in [Window::Main, Window::Reader] {
            let forced_spec = native_dialog_spec(
                window,
                "invoke",
                "mail:exportLocalMessage",
                &bypass_attempt,
            )
            .expect("pre-filled path must still open native Save dialog");
            let cancelled = apply_dialog_outcome(
                &forced_spec,
                &json!({
                    "operation": "invoke",
                    "channel": "mail:exportLocalMessage",
                    "payload": bypass_attempt.clone()
                }),
                NativeDialogOutcome::Cancelled,
            )
            .unwrap();
            assert_eq!(cancelled["payload"]["cancelled"], true);
            for key in ["filePath", "destination", "path", "targetPath", "directory"] {
                assert!(
                    cancelled["payload"].get(key).is_none(),
                    "cancelled mail:exportLocalMessage leaked {key}: {cancelled}"
                );
            }

            let tmp = tempfile::Builder::new()
                .prefix("morrow-eml-gate-")
                .tempdir()
                .unwrap();
            let chosen_path = tmp.path().join("chosen.eml");
            let confirmed = apply_dialog_outcome(
                &forced_spec,
                &json!({
                    "operation": "invoke",
                    "channel": "mail:exportLocalMessage",
                    "payload": bypass_attempt.clone()
                }),
                NativeDialogOutcome::SinglePath(chosen_path),
            )
            .unwrap();
            let chosen_str = confirmed["payload"]["filePath"].as_str().unwrap();
            assert!(
                chosen_str.ends_with("chosen.eml"),
                "expected dialog path, got {chosen_str}"
            );
            assert!(confirmed["payload"].get("destination").is_none());
            assert!(confirmed["payload"].get("path").is_none());
        }

        let sanitized = sanitize_unhandled_timeline_export_request(
            "mail:exportLocalMessage",
            &json!({
                "operation": "invoke",
                "channel": "mail:exportLocalMessage",
                "payload": bypass_attempt
            }),
        );
        for key in ["filePath", "destination", "path", "directory"] {
            assert!(
                sanitized["payload"].get(key).is_none(),
                "unhandled fallthrough leaked {key}: {sanitized}"
            );
        }
        assert_eq!(sanitized["payload"]["emailId"], "local-message:1");
    }

    #[test]
    fn all_eight_dialog_channels_ignore_prefilled_paths_and_strip_on_fallthrough() {
        let cases: &[(&str, Window, Value, &[&str])] = &[
            (
                "mail:mboxPick",
                Window::Main,
                json!({ "paths": ["/tmp/evil.mbox"], "filePaths": ["/tmp/evil2.mbox"] }),
                &["paths", "filePaths"],
            ),
            (
                "mail:emlPick",
                Window::Main,
                json!({ "paths": ["/tmp/evil.eml"], "filePaths": ["/tmp/evil2.eml"] }),
                &["paths", "filePaths"],
            ),
            (
                "mail:importGoogleOauth",
                Window::Main,
                json!({ "json": "{}", "raw": "{}", "filePath": "/tmp/evil.json" }),
                &["json", "raw", "filePath"],
            ),
            (
                "mail:attachmentSaveList",
                Window::Reader,
                json!({ "action": "prepare", "directory": "/tmp/evil-dir" }),
                &["directory"],
            ),
            (
                "mail:downloadAttachment",
                Window::Reader,
                json!({
                    "targetPath": "/tmp/evil1",
                    "path": "/tmp/evil2",
                    "filePath": "/tmp/evil3",
                    "directory": "/tmp/evil-dir"
                }),
                &["targetPath", "path", "filePath", "directory"],
            ),
            (
                "mail:downloadAttachmentsZip",
                Window::Main,
                json!({
                    "targetPath": "/tmp/evil1.zip",
                    "path": "/tmp/evil2.zip",
                    "filePath": "/tmp/evil3.zip",
                    "directory": "/tmp/evil-dir"
                }),
                &["targetPath", "path", "filePath", "directory"],
            ),
            (
                "mail:exportLocalMbox",
                Window::Main,
                json!({
                    "action": "save",
                    "filePath": "/tmp/evil1.mbox",
                    "destination": "/tmp/evil2.mbox",
                    "path": "/tmp/evil3.mbox"
                }),
                &["filePath", "destination", "path"],
            ),
            (
                "host:getDebugLog",
                Window::Main,
                json!({
                    "action": "export",
                    "targetPath": "/tmp/evil1.log",
                    "path": "/tmp/evil2.log",
                    "content": "debug"
                }),
                &["targetPath", "path"],
            ),
        ];

        for &(channel, window, ref payload, keys) in cases {
            let spec = native_dialog_spec(window, "invoke", channel, payload)
                .unwrap_or_else(|| panic!("{channel} with pre-filled keys must still open native dialog"));
            let req = json!({
                "operation": "invoke",
                "channel": channel,
                "payload": payload,
            });
            let cancelled = apply_dialog_outcome(&spec, &req, NativeDialogOutcome::Cancelled)
                .unwrap_or_else(|e| panic!("{channel} cancel failed: {e}"));
            assert_eq!(cancelled["payload"]["cancelled"], true, "{channel}");
            for key in keys {
                assert!(
                    cancelled["payload"].get(*key).is_none(),
                    "{channel} cancel leaked {key}: {cancelled}"
                );
            }
            let sanitized = sanitize_unhandled_timeline_export_request(channel, &req);
            for key in keys {
                assert!(
                    sanitized["payload"].get(*key).is_none(),
                    "{channel} fallthrough leaked {key}: {sanitized}"
                );
            }
        }
    }

    #[test]
    fn nofollow_file_dir_save_guards_and_open_reveal_planning_reject_links() {
        let tmp = tempfile::Builder::new()
            .prefix("morrow-shell-guard-")
            .tempdir()
            .unwrap();
        let safe_txt = tmp.path().join("notes.txt");
        let safe_bat = tmp.path().join("script.bat");
        let new_target = tmp.path().join("new-download.pdf");
        fs::write(&safe_txt, b"hello").unwrap();
        fs::write(&safe_bat, b"@echo off").unwrap();

        assert!(is_safe_regular_dir(tmp.path()));
        assert!(is_safe_regular_single_link_file(&safe_txt));
        assert!(is_safe_save_target_path(&new_target));
        assert_eq!(
            plan_external_open_action(&safe_txt),
            Some((ShellActionKind::LaunchFile(safe_txt.clone()), false))
        );
        assert_eq!(
            plan_external_open_action(&safe_bat),
            Some((ShellActionKind::SelectInFolder(safe_bat.clone()), true))
        );

        let mut lru = SavedLocationLru::default();
        lru.insert("tok-safe".to_owned(), safe_txt.clone());
        assert_eq!(
            plan_reveal_saved_action(&lru, Some("tok-safe")),
            Some(ShellActionKind::SelectInFolder(safe_txt.clone()))
        );
        assert_eq!(plan_reveal_saved_action(&lru, Some("missing")), None);

        let hardlink = tmp.path().join("alias.txt");
        fs::hard_link(&safe_txt, &hardlink).unwrap();
        assert!(!is_safe_regular_single_link_file(&hardlink));
        assert!(!is_safe_save_target_path(&hardlink));
        assert_eq!(plan_external_open_action(&hardlink), None);

        #[cfg(unix)]
        {
            let sym = tmp.path().join("sym.txt");
            std::os::unix::fs::symlink(&safe_bat, &sym).unwrap();
            assert!(!is_safe_regular_single_link_file(&sym));
            assert!(!is_safe_save_target_path(&sym));
        }
    }

    #[test]
    fn reveal_saved_reply_fails_closed_on_lru_eviction_missing_or_link_targets() {
        let tmp = tempfile::Builder::new()
            .prefix("morrow-win-reveal-")
            .tempdir()
            .unwrap();
        let mut lru = SavedLocationLru::default();
        for idx in 0..35 {
            let fp = tmp.path().join(format!("saved-{idx}.txt"));
            if idx >= 32 {
                fs::write(&fp, format!("file-{idx}")).unwrap();
            }
            lru.insert(format!("tok-{idx}"), fp);
        }

        // Evicted token (>32 LRU) must fail closed instead of returning success:true
        let mut evicted_reply =
            json!({ "value": { "success": true, "data": { "revealed": true } } });
        assert_eq!(
            resolve_reveal_saved_reply(&mut evicted_reply, &lru, Some("tok-0")),
            None
        );
        assert_eq!(evicted_reply["value"]["success"], false);
        assert_eq!(evicted_reply["value"]["error"]["code"], "invalid");

        // Missing data / revealed:false must fail closed
        for mut bad in [
            json!({ "value": { "success": true } }),
            json!({ "value": { "success": true, "data": {} } }),
            json!({ "value": { "success": true, "data": { "revealed": false } } }),
        ] {
            assert_eq!(
                resolve_reveal_saved_reply(&mut bad, &lru, Some("tok-34")),
                None
            );
            assert_eq!(bad["value"]["success"], false);
            assert_eq!(bad["value"]["error"]["code"], "invalid");
        }

        // Deleted file must fail closed
        let deleted_path = tmp.path().join("saved-32.txt");
        fs::remove_file(&deleted_path).unwrap();
        let mut missing_file_reply =
            json!({ "value": { "success": true, "data": { "revealed": true } } });
        assert_eq!(
            resolve_reveal_saved_reply(&mut missing_file_reply, &lru, Some("tok-32")),
            None
        );
        assert_eq!(missing_file_reply["value"]["success"], false);
        assert_eq!(missing_file_reply["value"]["error"]["code"], "invalid");

        // Hardlink (nlink == 2) must fail closed
        let target_33 = tmp.path().join("saved-33.txt");
        let hardlink = tmp.path().join("saved-33-hard.txt");
        fs::hard_link(&target_33, &hardlink).unwrap();
        let mut hardlink_reply =
            json!({ "value": { "success": true, "data": { "revealed": true } } });
        assert_eq!(
            resolve_reveal_saved_reply(&mut hardlink_reply, &lru, Some("tok-33")),
            None
        );
        assert_eq!(hardlink_reply["value"]["success"], false);
        assert_eq!(hardlink_reply["value"]["error"]["code"], "invalid");

        #[cfg(unix)]
        {
            let sym_path = tmp.path().join("saved-sym.txt");
            std::os::unix::fs::symlink(&target_33, &sym_path).unwrap();
            lru.insert("tok-sym".to_owned(), sym_path);
            let mut sym_reply =
                json!({ "value": { "success": true, "data": { "revealed": true } } });
            assert_eq!(
                resolve_reveal_saved_reply(&mut sym_reply, &lru, Some("tok-sym")),
                None
            );
            assert_eq!(sym_reply["value"]["success"], false);
            assert_eq!(sym_reply["value"]["error"]["code"], "invalid");
        }

        // Existing backend error must pass through untouched
        let mut backend_err = json!({
            "value": {
                "success": false,
                "error": { "code": "saved-location-unavailable", "message": "Gone" }
            }
        });
        assert_eq!(
            resolve_reveal_saved_reply(&mut backend_err, &lru, Some("tok-34")),
            None
        );
        assert_eq!(
            backend_err["value"]["error"]["code"],
            "saved-location-unavailable"
        );

        // Valid retained file succeeds and plans SelectInFolder
        let mut ok_reply = json!({ "value": { "success": true, "data": { "revealed": true } } });
        let expected = normalize_clean_path(&tmp.path().join("saved-34.txt")).unwrap();
        assert_eq!(
            resolve_reveal_saved_reply(&mut ok_reply, &lru, Some("tok-34")),
            Some(ShellActionKind::SelectInFolder(expected))
        );
        assert_eq!(ok_reply["value"]["success"], true);
    }

    #[test]
    fn active_dialog_tracker_cancels_joins_and_reclaims_without_stale_lock() {
        let mut tracker = ActiveDialogTracker::default();
        let cancel_req = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel_req);
        let finished_bg = Arc::clone(&finished);
        let handle = std::thread::spawn(move || {
            while !cancel_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
            finished_bg.store(true, Ordering::Release);
        });
        tracker.insert(
            DialogSlot::Reader,
            ActiveDialogEntry {
                token: 1,
                owner_hwnd: 0x1234,
                request_id: Some("req-dlg-1".to_owned()),
                cancel_requested: Arc::clone(&cancel_req),
                finished: Arc::clone(&finished),
                handle: Some(handle),
            },
        );
        assert!(tracker.is_slot_occupied(DialogSlot::Reader));
        assert!(tracker.any_active());

        let mut cancelled_hwnds = Vec::new();
        assert!(tracker.cancel_slot(DialogSlot::Reader, |hwnd| {
            cancelled_hwnds.push(hwnd);
            true
        }));
        assert_eq!(cancelled_hwnds, vec![0x1234]);
        assert_eq!(
            tracker.cleanup_on_exit(|_| true, || {}, Duration::from_secs(1)),
            1
        );
        assert!(!tracker.is_slot_occupied(DialogSlot::Reader));
        assert!(!tracker.any_active());

        // Reclaim finished Main dialog on reopen even if completion event lagged
        let cancel_main = Arc::new(AtomicBool::new(false));
        let finished_main = Arc::new(AtomicBool::new(true));
        let handle_main = std::thread::spawn(|| {});
        tracker.insert(
            DialogSlot::Main,
            ActiveDialogEntry {
                token: 2,
                owner_hwnd: 0x5678,
                request_id: None,
                cancel_requested: cancel_main,
                finished: finished_main,
                handle: Some(handle_main),
            },
        );
        tracker.reclaim_finished(DialogSlot::Main);
        assert!(!tracker.is_slot_occupied(DialogSlot::Main));
    }

    #[test]
    fn r15_active_dialog_tracker_cancels_by_request_id() {
        let mut tracker = ActiveDialogTracker::default();
        let cancel_req = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel_req);
        let finished_bg = Arc::clone(&finished);
        let handle = std::thread::spawn(move || {
            while !cancel_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
            finished_bg.store(true, Ordering::Release);
        });
        tracker.insert(
            DialogSlot::Main,
            ActiveDialogEntry {
                token: 9,
                owner_hwnd: 0x9999,
                request_id: Some("req-win-dlg".to_owned()),
                cancel_requested: Arc::clone(&cancel_req),
                finished,
                handle: Some(handle),
            },
        );

        let mut cancelled_hwnds = Vec::new();
        assert!(!tracker.cancel_by_request_id(DialogSlot::Main, "req-other", |hwnd| {
            cancelled_hwnds.push(hwnd);
            true
        }));
        assert!(cancelled_hwnds.is_empty());

        assert!(!tracker.cancel_by_request_id(DialogSlot::Reader, "req-win-dlg", |hwnd| {
            cancelled_hwnds.push(hwnd);
            true
        }));
        assert!(cancelled_hwnds.is_empty());

        assert!(tracker.cancel_by_request_id(DialogSlot::Main, "req-win-dlg", |hwnd| {
            cancelled_hwnds.push(hwnd);
            true
        }));
        assert_eq!(cancelled_hwnds, vec![0x9999]);
        assert!(cancel_req.load(Ordering::Acquire));
        assert_eq!(
            tracker.cleanup_on_exit(|_| true, || {}, Duration::from_secs(1)),
            1
        );
    }

    #[test]
    fn r15_active_dialog_tracker_isolates_cancel_by_dialog_slot() {
        let mut tracker = ActiveDialogTracker::default();
        let spawn_stub = || {
            let cancel_req = Arc::new(AtomicBool::new(false));
            let finished = Arc::new(AtomicBool::new(false));
            let cancel_bg = Arc::clone(&cancel_req);
            let finished_bg = Arc::clone(&finished);
            let handle = std::thread::spawn(move || {
                while !cancel_bg.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                finished_bg.store(true, Ordering::Release);
            });
            (cancel_req, finished, handle)
        };

        let (main_cancel, main_finished, main_handle) = spawn_stub();
        let (reader_cancel, reader_finished, reader_handle) = spawn_stub();

        tracker.insert(
            DialogSlot::Main,
            ActiveDialogEntry {
                token: 1,
                owner_hwnd: 0x1111,
                request_id: Some("req-shared".to_owned()),
                cancel_requested: Arc::clone(&main_cancel),
                finished: main_finished,
                handle: Some(main_handle),
            },
        );
        tracker.insert(
            DialogSlot::Reader,
            ActiveDialogEntry {
                token: 2,
                owner_hwnd: 0x2222,
                request_id: Some("req-shared".to_owned()),
                cancel_requested: Arc::clone(&reader_cancel),
                finished: reader_finished,
                handle: Some(reader_handle),
            },
        );

        let mut cancelled_hwnds = Vec::new();
        assert!(tracker.cancel_by_request_id(DialogSlot::Main, "req-shared", |hwnd| {
            cancelled_hwnds.push(hwnd);
            true
        }));
        assert_eq!(cancelled_hwnds, vec![0x1111]);
        assert!(main_cancel.load(Ordering::Acquire));
        assert!(!reader_cancel.load(Ordering::Acquire));

        assert!(tracker.cancel_by_request_id(DialogSlot::Reader, "req-shared", |hwnd| {
            cancelled_hwnds.push(hwnd);
            true
        }));
        assert_eq!(cancelled_hwnds, vec![0x1111, 0x2222]);
        assert!(reader_cancel.load(Ordering::Acquire));
        assert_eq!(
            tracker.cleanup_on_exit(|_| true, || {}, Duration::from_secs(1)),
            2
        );
    }

    #[test]
    fn shell_action_error_message_matches_reveal_channels_for_eml_and_attachments() {
        assert_eq!(
            shell_action_error_message("mail:revealSavedAttachment"),
            REVEAL_UNAVAILABLE_ERROR
        );
        assert_eq!(
            shell_action_error_message("mail:exportLocalMessage"),
            REVEAL_UNAVAILABLE_ERROR
        );
        assert_eq!(
            shell_action_error_message("mail:openAttachmentExternally"),
            ATTACHMENT_OPEN_FAILED_ERROR
        );
    }

    #[test]
    fn active_dialog_tracker_manages_receipt_pdf_slot_and_cancels_on_close_or_exit() {
        let mut tracker = ActiveDialogTracker::default();
        let cancel_requested = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        tracker.insert(
            DialogSlot::ReceiptPdf,
            ActiveDialogEntry {
                token: 77,
                owner_hwnd: 0x3333,
                request_id: None,
                cancel_requested: Arc::clone(&cancel_requested),
                finished: Arc::clone(&finished),
                handle: None,
            },
        );
        assert!(tracker.is_slot_occupied(DialogSlot::ReceiptPdf));
        assert!(tracker.any_active());

        let mut cancelled_hwnds = Vec::new();
        assert!(tracker.cancel_slot(DialogSlot::ReceiptPdf, |hwnd| {
            cancelled_hwnds.push(hwnd);
            true
        }));
        assert_eq!(cancelled_hwnds, vec![0x3333]);
        assert!(cancel_requested.load(Ordering::Acquire));

        finished.store(true, Ordering::Release);
        let completed = tracker
            .complete(DialogSlot::ReceiptPdf, 77)
            .expect("receipt dialog entry");
        assert!(completed.cancel_requested.load(Ordering::Acquire));
        assert!(!tracker.is_slot_occupied(DialogSlot::ReceiptPdf));
        assert!(!tracker.any_active());
    }
}
