#![forbid(unsafe_code)]

use morrow_ipc_dispatcher::Window;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    fs, io,
    path::{Component, Path, PathBuf},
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

fn has_non_null_field(payload: &Value, keys: &[&str]) -> bool {
    keys.iter()
        .any(|key| payload.get(*key).is_some_and(|v| !v.is_null()))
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
    if payload_has_cancelled_flag(p) {
        return None;
    }

    let action = p.get("action").and_then(Value::as_str);

    if is_main {
        match channel {
            "mail:mboxPick" | "mail:emlPick" if !has_non_null_field(p, &["paths", "filePaths"]) => {
                return Some(NativeDialogKind::OpenMultiFiles {
                    max_count: MAX_MULTI_PICK_FILES,
                });
            }
            "mail:importGoogleOauth" if !has_non_null_field(p, &["json", "raw", "filePath"]) => {
                return Some(NativeDialogKind::OpenJsonFile);
            }
            "mail:exportLocalMessage"
                if !has_non_null_field(p, &["filePath", "destination", "path"]) =>
            {
                return Some(NativeDialogKind::SaveFile {
                    default_name: sanitize_panel_filename(p.get("filename"), "message.eml"),
                    target_key: SaveTargetKey::FilePath,
                    allow_cancelled_flag: true,
                });
            }
            "mail:exportLocalMbox"
                if action == Some("save")
                    && !has_non_null_field(p, &["filePath", "destination", "path"]) =>
            {
                return Some(NativeDialogKind::SaveFile {
                    default_name: sanitize_panel_filename(p.get("filename"), "local-mail.mbox"),
                    target_key: SaveTargetKey::FilePath,
                    allow_cancelled_flag: true,
                });
            }
            "host:getDebugLog"
                if action == Some("export") && !has_non_null_field(p, &["targetPath", "path"]) =>
            {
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
        "mail:attachmentSaveList"
            if action == Some("prepare") && !has_non_null_field(p, &["directory"]) =>
        {
            Some(NativeDialogKind::PickFolder)
        }
        "mail:downloadAttachment"
            if !has_non_null_field(p, &["targetPath", "path", "filePath", "directory"]) =>
        {
            Some(NativeDialogKind::SaveFile {
                default_name: proposed_download_filename(p),
                target_key: SaveTargetKey::TargetPath,
                allow_cancelled_flag: true,
            })
        }
        "mail:downloadAttachmentsZip"
            if !has_non_null_field(p, &["targetPath", "path", "filePath", "directory"]) =>
        {
            Some(NativeDialogKind::SaveFile {
                default_name: sanitize_panel_filename(p.get("filename"), "attachments.zip"),
                target_key: SaveTargetKey::TargetPath,
                allow_cancelled_flag: true,
            })
        }
        "timeline:export" if !has_non_null_field(p, &["targetPath", "path"]) => {
            let ext = match p.get("format").and_then(Value::as_str) {
                Some("json") => "json",
                Some("pdf") => "pdf",
                Some("html") => "html",
                _ => "md",
            };
            Some(NativeDialogKind::SaveFile {
                default_name: format!("timeline.{ext}"),
                target_key: SaveTargetKey::TargetPath,
                allow_cancelled_flag: false,
            })
        }
        _ => None,
    }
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
    let mut next_req = request.clone();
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
            // timeline:export strict key allowlist rejects `"cancelled"`; leave targetPath absent.
        }
        (_, NativeDialogOutcome::Cancelled) => {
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
        (NativeDialogKind::SaveFile { target_key, .. }, NativeDialogOutcome::SinglePath(path)) => {
            if !is_safe_save_target_path(&path) {
                return Err("Refusing to write to a symbolic or hard link.".to_owned());
            }
            let clean = normalize_clean_path(&path)
                .and_then(|p| p.to_str().map(str::to_owned))
                .ok_or_else(|| "Refusing to write to a symbolic or hard link.".to_owned())?;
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
}
