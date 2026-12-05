use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsString,
    fs::File,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

const SETTINGS: &str = "settings.json";
const MAX_SETTINGS_BYTES: u64 = 4096;

pub const WRITER_SNAPSHOT_FLAG: &str = "--writer-snapshot";
pub const ISOLATED_MAIL_FLAG: &str = "--isolated-mail-profile";

pub enum LaunchMode {
    Default,
    Smoke,
    DevProfile(PathBuf),
    IsolatedMail(PathBuf),
    WriterSnapshot { smoke: bool },
}

impl LaunchMode {
    pub fn parse(mut args: impl Iterator<Item = OsString>) -> Option<Self> {
        match (args.next().as_deref(), args.next(), args.next()) {
            (None, None, None) => Some(Self::Default),
            (Some(flag), None, None) if flag == "--smoke" => Some(Self::Smoke),
            (Some(flag), mode, None) if cfg!(debug_assertions) && flag == WRITER_SNAPSHOT_FLAG => {
                match mode.as_deref() {
                    None => Some(Self::WriterSnapshot { smoke: false }),
                    Some(arg) if arg == "--smoke" => Some(Self::WriterSnapshot { smoke: true }),
                    _ => None,
                }
            }
            (Some(flag), Some(dir), None) if flag == "--dev-profile" => {
                let path = PathBuf::from(dir);
                path.is_absolute().then_some(Self::DevProfile(path))
            }
            (Some(flag), Some(dir), None) if flag == ISOLATED_MAIL_FLAG => {
                let path = PathBuf::from(dir);
                path.is_absolute().then_some(Self::IsolatedMail(path))
            }
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct Settings {
    theme: Theme,
    #[serde(default)]
    snooze: serde_json::Value,
    #[serde(default, rename = "conversationView")]
    conversation_view: serde_json::Value,
    #[serde(default, rename = "compactMessageList")]
    compact_message_list: serde_json::Value,
    #[serde(default, rename = "showFolderChips")]
    show_folder_chips: serde_json::Value,
    #[serde(default, rename = "dateFormat")]
    date_format: serde_json::Value,
    #[serde(default, rename = "timeFormat")]
    time_format: serde_json::Value,
    #[serde(default, rename = "mailView")]
    mail_view: serde_json::Value,
    #[serde(default, rename = "mailHiddenColumns")]
    mail_hidden_columns: serde_json::Value,
}

#[derive(Debug)]
pub struct ProfileSettings {
    pub theme: &'static str,
    pub snooze: bool,
    pub conversation_view: bool,
    pub compact_message_list: bool,
    pub show_folder_chips: bool,
    pub date_format: &'static str,
    pub time_format: &'static str,
    pub mail_view: MailView,
    pub mail_hidden_columns: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailView {
    layout: &'static str,
    list_height: u16,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Theme {
    Light,
    Dark,
}

fn display_format_token(value: &serde_json::Value) -> Option<&str> {
    // Match ECMAScript String.prototype.trim.
    value.as_str().map(|value| {
        value.trim_matches(|c: char| (c.is_whitespace() && c != '\u{0085}') || c == '\u{FEFF}')
    })
}

pub fn read_settings(directory: &Path) -> io::Result<ProfileSettings> {
    let mut bytes = Vec::new();
    open_profile_file(directory, SETTINGS)?
        .take(MAX_SETTINGS_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Dev profile settings exceed 4096 bytes",
        ));
    }
    let settings: Settings = serde_json::from_slice(&bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Dev profile settings require a light or dark theme",
        )
    })?;
    let theme = match settings.theme {
        Theme::Light => "light",
        Theme::Dark => "dark",
    };
    let date_format = match display_format_token(&settings.date_format) {
        Some("dd/mm/yyyy") => "dd/mm/yyyy",
        Some("dd/mmmm/yyyy") => "dd/mmmm/yyyy",
        Some("mm/dd/yyyy") => "mm/dd/yyyy",
        Some("yyyy-mm-dd") => "yyyy-mm-dd",
        Some("d mmm yyyy") => "d mmm yyyy",
        _ => "system",
    };
    let time_format = match display_format_token(&settings.time_format) {
        Some("12h") => "12h",
        Some("24h") => "24h",
        _ => "system",
    };
    let layout = match settings.mail_view["layout"].as_str() {
        Some("right") => Some("right"),
        Some("bottom") => Some("bottom"),
        Some("window") => Some("window"),
        _ => None,
    };
    let mail_view = match (layout, settings.mail_view["listHeight"].as_f64()) {
        (Some(layout), Some(height))
            if (200.0..=1600.0).contains(&height) && height.fract() == 0.0 =>
        {
            MailView {
                layout,
                list_height: height as u16,
            }
        }
        _ => MailView {
            layout: "right",
            list_height: 320,
        },
    };
    let hidden = settings
        .mail_hidden_columns
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mail_hidden_columns = ["star", "date", "recipient", "sender", "location"]
        .into_iter()
        .filter(|&key| hidden.iter().any(|value| value.as_str() == Some(key)))
        .collect();
    Ok(ProfileSettings {
        theme,
        snooze: settings.snooze.as_bool().unwrap_or(false),
        conversation_view: settings.conversation_view.as_bool().unwrap_or(true),
        compact_message_list: settings.compact_message_list.as_bool().unwrap_or(true),
        show_folder_chips: settings.show_folder_chips.as_bool().unwrap_or(true),
        date_format,
        time_format,
        mail_view,
        mail_hidden_columns,
    })
}

pub fn read_sqlite_snapshot(directory: &Path, filename: &str) -> io::Result<Option<Vec<u8>>> {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let file = match open_profile_file(directory, filename) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    for suffix in ["-journal", "-wal", "-shm"] {
        match open_profile_file(directory, &format!("{filename}{suffix}")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "SQLite snapshot has a sidecar",
                ))
            }
        }
    }
    // shortcut: small stationary development snapshots only, use asynchronous reads for live stores.
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SQLite snapshot is too large",
        ));
    }
    Ok(Some(bytes))
}

pub fn open_profile_file(directory: &Path, filename: &str) -> io::Result<File> {
    let temp: PathBuf = env::temp_dir().components().collect();
    let invalid_path = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "--dev-profile and --isolated-mail-profile need an absolute morrow-dev-profile-* child of the OS temporary directory",
        )
    };
    let name = match directory.strip_prefix(&temp).map(Path::components) {
        Ok(mut parts) => match (parts.next(), parts.next()) {
            (Some(Component::Normal(name)), None) if temp.is_absolute() => {
                name.to_str().ok_or_else(invalid_path)?
            }
            _ => return Err(invalid_path()),
        },
        Err(_) => return Err(invalid_path()),
    };
    if !name
        .strip_prefix("morrow-dev-profile-")
        .is_some_and(|suffix| !suffix.is_empty())
        || name.contains(['\0', ':'])
        || name.ends_with(['.', ' '])
    {
        return Err(invalid_path());
    }

    if !matches!(
        filename,
        SETTINGS
            | "local-folders.sqlite"
            | "local-folders.sqlite-journal"
            | "local-folders.sqlite-wal"
            | "local-folders.sqlite-shm"
            | "templates.sqlite"
            | "templates.sqlite-journal"
            | "templates.sqlite-wal"
            | "templates.sqlite-shm"
            | "cached-mail.sqlite"
            | "cached-mail.sqlite-journal"
            | "cached-mail.sqlite-wal"
            | "cached-mail.sqlite-shm"
            | "mail.sqlite"
            | "mail.sqlite-journal"
            | "mail.sqlite-wal"
            | "mail.sqlite-shm"
            | "mail.sqlite.journal"
            | "mail.sqlite.journal.pending"
            | "mail.sqlite.live"
            | "mail.sqlite.tmp"
    ) {
        return Err(invalid_file(filename));
    }
    open_file(&temp, name, filename)
}

#[cfg(unix)]
fn open_file(temp: &Path, name: &str, filename: &str) -> io::Result<File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let temp = open(temp, flags | OFlags::DIRECTORY, Mode::empty())?;
    let profile = openat(&temp, name, flags | OFlags::DIRECTORY, Mode::empty())?;
    // A FIFO must not block before the regular-file check on the opened descriptor.
    let file = File::from(openat(
        &profile,
        filename,
        flags | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(invalid_file(filename));
    }
    Ok(file)
}

#[cfg(windows)]
fn open_file(temp: &Path, name: &str, filename: &str) -> io::Result<File> {
    use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt};
    use cap_std::fs::{Dir, MetadataExt as _, OpenOptions, OpenOptionsExt as _};
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let temp = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(temp)?;
    let metadata = temp.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid_file(filename));
    }
    // cap-std opens each name relative to the existing directory handle via NtCreateFile.
    let profile = Dir::from_std_file(temp).open_dir_nofollow(name)?;
    if profile.dir_metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid_file(filename));
    }
    let file = profile.open_with(
        filename,
        OpenOptions::new()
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
        return Err(invalid_file(filename));
    }
    Ok(file.into_std())
}

fn invalid_file(filename: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("Dev profile requires a regular {filename} and no links"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::Desktop;
    use serde_json::json;
    use std::fs;

    fn profile() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap()
    }

    #[test]
    fn launch_modes_are_exclusive() {
        let parse = |args: &[&str]| LaunchMode::parse(args.iter().map(OsString::from));
        assert!(matches!(parse(&[]), Some(LaunchMode::Default)));
        assert!(matches!(parse(&["--smoke"]), Some(LaunchMode::Smoke)));
        let dir = profile();
        let args = ["--dev-profile".into(), dir.path().as_os_str().to_owned()];
        assert!(
            matches!(LaunchMode::parse(args.clone().into_iter()), Some(LaunchMode::DevProfile(path)) if path == dir.path())
        );
        assert!(parse(&["--dev-profile"]).is_none());
        assert!(parse(&["--dev-profile", "--smoke"]).is_none());
        assert!(LaunchMode::parse(args.clone().into_iter().chain(["--smoke".into()])).is_none());
        assert!(LaunchMode::parse(["--smoke".into()].into_iter().chain(args)).is_none());
    }

    #[test]
    fn the_bridge_reads_theme_and_snooze_without_writes() {
        let dir = profile();
        let file = dir.path().join(SETTINGS);
        let request = r#"{"channel":"config:getTheme"}"#;
        let desktop = |mode| Desktop::new(PathBuf::new(), dir.path(), mode).unwrap();
        assert_eq!(
            desktop(LaunchMode::Default).reply(request),
            json!({"value": null})
        );
        let smoke = dir.path().join("rust/desktop-fixture/profile");
        fs::create_dir_all(&smoke).unwrap();
        fs::write(smoke.join(SETTINGS), include_str!("profile/settings.json")).unwrap();
        assert_eq!(
            desktop(LaunchMode::Smoke).reply(request),
            json!({"value": "dark"})
        );
        for (theme, snooze, enabled) in [
            ("dark", json!(true), true),
            ("light", json!(false), false),
            ("dark", json!("true"), false),
        ] {
            let settings =
                json!({"theme": theme, "accent": "#112233", "snooze": snooze}).to_string();
            fs::write(&file, &settings).unwrap();
            let mut desktop = desktop(LaunchMode::DevProfile(dir.path().to_owned()));
            assert_eq!(desktop.reply(request), json!({"value": theme}));
            assert_eq!(
                desktop.reply(r#"{"channel":"morrow:configGetSnoozeEffective"}"#),
                json!({"value": enabled})
            );
            assert_eq!(
                desktop.reply(r#"{"channel":"morrow:configSetSnoozeEffective","payload":false}"#),
                json!({"error": "Unsupported channel"})
            );
            assert_eq!(
                desktop.reply(r#"{"channel":"morrow:configGetAccent"}"#),
                json!({"value": null})
            );
            assert_eq!(
                desktop.reply(r#"{"channel":"config:setTheme"}"#),
                json!({"error": "Unsupported channel"})
            );
            assert_eq!(fs::read_to_string(&file).unwrap(), settings);
        }
    }

    #[test]
    fn saved_date_formats_match_renderer_tokens() {
        let dir = profile();
        let file = dir.path().join(SETTINGS);
        for (value, expected) in [
            (json!(" dd/mm/yyyy "), "dd/mm/yyyy"),
            (json!("dd/mmmm/yyyy"), "dd/mmmm/yyyy"),
            (json!("mm/dd/yyyy"), "mm/dd/yyyy"),
            (json!("yyyy-mm-dd"), "yyyy-mm-dd"),
            (json!("\u{FEFF}yyyy-mm-dd\u{FEFF}"), "yyyy-mm-dd"),
            (json!("\u{0085}yyyy-mm-dd\u{0085}"), "system"),
            (json!("d mmm yyyy"), "d mmm yyyy"),
            (json!("system"), "system"),
            (json!("invalid"), "system"),
            (json!(false), "system"),
        ] {
            fs::write(
                &file,
                json!({"theme": "dark", "dateFormat": value}).to_string(),
            )
            .unwrap();
            assert_eq!(read_settings(dir.path()).unwrap().date_format, expected);
        }
        fs::write(&file, r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(read_settings(dir.path()).unwrap().date_format, "system");
    }

    #[test]
    fn saved_time_formats_match_renderer_tokens() {
        let dir = profile();
        let file = dir.path().join(SETTINGS);
        for (value, expected) in [
            (json!(" 12h "), "12h"),
            (json!("\u{FEFF}24h\u{FEFF}"), "24h"),
            (json!("system"), "system"),
            (json!("\u{0085}24h\u{0085}"), "system"),
            (json!("24H"), "system"),
            (json!(24), "system"),
        ] {
            fs::write(
                &file,
                json!({"theme": "dark", "timeFormat": value}).to_string(),
            )
            .unwrap();
            assert_eq!(read_settings(dir.path()).unwrap().time_format, expected);
        }
        fs::write(&file, r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(read_settings(dir.path()).unwrap().time_format, "system");
        let mut desktop = Desktop::new(PathBuf::new(), dir.path(), LaunchMode::Default).unwrap();
        assert_eq!(
            desktop.reply(r#"{"channel":"morrow:configGetTimeFormat"}"#),
            json!({"value": null})
        );
    }

    #[test]
    fn hidden_columns_use_canonical_order_and_keep_subject() {
        let dir = profile();
        fs::write(
            dir.path().join(SETTINGS),
            r#"{"theme":"dark","mailHiddenColumns":["location","subject","sender","recipient","date","star"]}"#,
        )
        .unwrap();
        let request = r#"{"channel":"morrow:configGetMailHiddenColumns"}"#;
        let mut desktop = Desktop::new(PathBuf::new(), dir.path(), LaunchMode::Default).unwrap();
        assert_eq!(desktop.reply(request), json!({"value": null}));
        let mut desktop = Desktop::new(
            PathBuf::new(),
            dir.path(),
            LaunchMode::DevProfile(dir.path().to_owned()),
        )
        .unwrap();
        assert_eq!(
            desktop.reply(request),
            json!({"value": ["star", "date", "recipient", "sender", "location"]})
        );
    }

    #[test]
    fn rejects_non_fixture_paths() {
        let dir = profile();
        let unprefixed = tempfile::tempdir().unwrap();
        let nested = dir.path().join("morrow-dev-profile-nested");
        fs::create_dir(&nested).unwrap();
        for path in [
            unprefixed.path(),
            &nested,
            &dir.path().join("..").join(dir.path().file_name().unwrap()),
        ] {
            fs::write(path.join(SETTINGS), r#"{"theme":"dark"}"#).unwrap();
            assert_eq!(
                read_settings(path).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn rejects_bad_settings() {
        let dir = profile();
        let file = dir.path().join(SETTINGS);
        assert!(read_settings(dir.path()).is_err());
        fs::create_dir(&file).unwrap();
        assert!(read_settings(dir.path()).is_err());
        fs::remove_dir(&file).unwrap();
        let oversized = format!(
            "{{\"theme\":\"dark\"}}{}",
            " ".repeat(MAX_SETTINGS_BYTES as usize)
        );
        for content in ["{", "{}", r#"{"theme":"system"}"#, &oversized] {
            fs::write(&file, content).unwrap();
            assert_eq!(
                read_settings(dir.path()).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        fs::write(&file, r#"{"theme":"dark"}"#).unwrap();
        fs::hard_link(&file, dir.path().join("other.json")).unwrap();
        assert!(read_settings(dir.path()).is_err());
    }

    #[test]
    fn local_folders_require_an_isolated_regular_archive() {
        let dir = profile();
        let settings = dir.path().join(SETTINGS);
        let archive = dir.path().join("local-folders.sqlite");
        fs::write(&settings, r#"{"theme":"dark"}"#).unwrap();
        let request = r#"{"channel":"mail:localFolders"}"#;
        let mut desktop = Desktop::new(
            dir.path().join("morrow-template-list"),
            dir.path(),
            LaunchMode::DevProfile(dir.path().to_owned()),
        )
        .unwrap();
        let absent = json!({"value":{"success":true,"data":null}});
        assert_eq!(desktop.reply(request), absent);
        fs::hard_link(&settings, &archive).unwrap();
        let reply = desktop.reply(request);
        assert_eq!(reply["value"]["error"]["code"], "local_archive");
        assert_eq!(
            reply["value"]["error"]["message"],
            "Expected a standalone archive inside the development profile."
        );
        assert!(open_profile_file(dir.path(), "../settings.json").is_err());
        let mut default = Desktop::new(PathBuf::new(), dir.path(), LaunchMode::Default).unwrap();
        assert_eq!(default.reply(request), absent);
    }

    #[test]
    fn sqlite_snapshot_rejects_sidecars() {
        let dir = profile();
        let name = "cached-mail.sqlite";
        assert!(read_sqlite_snapshot(dir.path(), name).unwrap().is_none());
        fs::write(dir.path().join(name), b"fixture bytes").unwrap();
        assert_eq!(
            read_sqlite_snapshot(dir.path(), name).unwrap().as_deref(),
            Some(b"fixture bytes".as_slice())
        );
        fs::write(dir.path().join("cached-mail.sqlite-wal"), []).unwrap();
        assert_eq!(
            read_sqlite_snapshot(dir.path(), name).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_links_at_both_levels() {
        let target = profile();
        let target_file = target.path().join(SETTINGS);
        fs::write(&target_file, r#"{"theme":"dark"}"#).unwrap();
        let dir = profile();
        let placeholder = profile();
        let link = placeholder.path().to_owned();
        placeholder.close().unwrap();
        let settings = dir.path().join(SETTINGS);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(target.path(), &link).unwrap();
            symlink(&target_file, &settings).unwrap();
        }
        #[cfg(windows)]
        for path in [&link, &settings] {
            let output = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", "New-Item -ItemType Junction -Path $env:MORROW_TEST_LINK -Target $env:MORROW_TEST_TARGET -ErrorAction Stop"])
                .env("MORROW_TEST_LINK", path)
                .env("MORROW_TEST_TARGET", target.path())
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let rejected_dir = read_settings(&link).is_err();
        let rejected_settings = read_settings(dir.path()).is_err();
        #[cfg(unix)]
        fs::remove_file(link).unwrap();
        #[cfg(windows)]
        {
            fs::remove_dir(link).unwrap();
            fs::remove_dir(settings).unwrap();
        }
        assert!(rejected_dir && rejected_settings);
    }
}
