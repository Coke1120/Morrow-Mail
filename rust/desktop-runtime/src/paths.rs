use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::trim;

pub const PRODUCT_DATA_DIR: &str = "Morrow Mail";
pub const LEGACY_PRODUCT_DATA_DIR: &str = "morrow-mail";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProfileDataRank {
    EmptyOrShellOnly = 0,
    SubstantiveConfig = 1,
    MailboxDb = 2,
}

const MAILBOX_DB_MARKERS: &[&str] = &[
    "mail.sqlite",
    "mail.sqlite.live",
    "mail.sqlite.journal",
    "mail.sqlite.journal.pending",
    "local-folders.sqlite",
    "templates.sqlite",
];

const SUBSTANTIVE_CONFIG_MARKERS: &[&str] = &[
    "settings.json",
    "ai.json",
    "ai-consent.json",
    "brain.json",
    "agent.json",
    "agent-learning.json",
    "agent-chat.json",
    "agent-memory.json",
    "custom-skills.json",
    "bot-access.json",
    "bot-draft-proposals.json",
    "bot-send-receipts.json",
    "bot-mail-action-receipts.json",
    "private-checklists.json",
];

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn is_regular_non_reparse_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_file() {
                return Ok(false);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                if meta.nlink() != 1 {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn probe_regular_dir_rank(dir: &Path) -> io::Result<ProfileDataRank> {
    for marker in MAILBOX_DB_MARKERS {
        if is_regular_non_reparse_file(&dir.join(marker))? {
            return Ok(ProfileDataRank::MailboxDb);
        }
    }
    for marker in SUBSTANTIVE_CONFIG_MARKERS {
        if is_regular_non_reparse_file(&dir.join(marker))? {
            return Ok(ProfileDataRank::SubstantiveConfig);
        }
    }
    Ok(ProfileDataRank::EmptyOrShellOnly)
}

/// Inspects a profile directory and classifies its user data rank without following symlinks.
pub fn probe_profile_data_rank(dir: &Path) -> io::Result<ProfileDataRank> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(&meta) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Profile directory must be a regular directory without symlinks or reparse points",
                ));
            }
            probe_regular_dir_rank(dir)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(ProfileDataRank::EmptyOrShellOnly),
        Err(err) => Err(err),
    }
}

/// Selects the default user data directory, preserving legacy `morrow-mail` profiles
/// when they carry higher-ranked data than the standard `Morrow Mail` directory.
pub fn select_default_user_data_dir(
    platform: Platform,
    home: &str,
    env: &Environment<'_>,
) -> io::Result<PathBuf> {
    let standard_dir =
        PathBuf::from(resolve(platform, home, env, None, Some(PRODUCT_DATA_DIR)).user_data);
    let legacy_dir =
        PathBuf::from(resolve(platform, home, env, None, Some(LEGACY_PRODUCT_DATA_DIR)).user_data);

    let standard_rank = probe_profile_data_rank(&standard_dir)?;
    if standard_rank == ProfileDataRank::MailboxDb {
        return Ok(standard_dir);
    }

    match fs::symlink_metadata(&legacy_dir) {
        Ok(meta) => {
            if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(&meta) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Legacy profile directory must be a regular directory without symlinks or reparse points",
                ));
            }
            let legacy_rank = probe_regular_dir_rank(&legacy_dir)?;
            if legacy_rank > standard_rank {
                Ok(legacy_dir)
            } else {
                Ok(standard_dir)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(standard_dir),
        Err(err) => Err(err),
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Darwin,
    Win32,
    #[serde(other)]
    Other,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Environment<'a> {
    pub morrow_user_data: Option<&'a str>,
    pub morrow_mail_dir: Option<&'a str>,
    pub morrow_ai_config_dir: Option<&'a str>,
    pub appdata: Option<&'a str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resolved {
    pub user_data: String,
    pub preload: String,
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

/// The Electron path is a captured answer from a ready app.
pub fn resolve(
    platform: Platform,
    home: &str,
    env: &Environment<'_>,
    electron_user_data: Option<&str>,
    fallback: Option<&str>,
) -> Resolved {
    let fallback = fallback.unwrap_or(PRODUCT_DATA_DIR);
    // JavaScript picks the first truthy variable before trimming it.
    let env_path = [
        env.morrow_user_data,
        env.morrow_mail_dir,
        env.morrow_ai_config_dir,
    ]
    .into_iter()
    .find_map(nonempty)
    .map(trim);
    let user_data = |name| {
        if let Some(path) = nonempty(env_path).or_else(|| nonempty(electron_user_data)) {
            return path.to_owned();
        }
        match platform {
            Platform::Darwin => join(platform, &[home, "Library", "Application Support", name]),
            Platform::Win32 => match nonempty(env.appdata) {
                Some(appdata) => join(platform, &[appdata, name]),
                None => join(
                    platform,
                    &[&join(platform, &[home, "AppData", "Roaming"]), name],
                ),
            },
            Platform::Other => join(platform, &[home, ".config", name]),
        }
    };
    Resolved {
        user_data: user_data(fallback),
        preload: join(platform, &[&user_data(PRODUCT_DATA_DIR), "preload.mjs"]),
    }
}

pub fn join(platform: Platform, parts: &[&str]) -> String {
    let win = platform == Platform::Win32;
    let sep = if win { '\\' } else { '/' };
    let mut parts = parts.iter().copied().filter(|part| !part.is_empty());
    let Some(first) = parts.next() else {
        return ".".into();
    };
    let mut path = first.to_owned();
    for part in parts {
        path.push(sep);
        path.push_str(part);
    }

    let mut root = String::new();
    let mut absolute = path.starts_with(sep);
    let mut rest = path.as_str();
    if win {
        if path == ":" {
            return path;
        }
        let first = first.as_bytes();
        let is_sep = |byte| matches!(byte, b'/' | b'\\');
        let unc = first.len() > 2 && is_sep(first[0]) && is_sep(first[1]) && !is_sep(first[2]);
        if !unc && path.as_bytes().first().is_some_and(|&byte| is_sep(byte)) {
            path = format!("\\{}", path.trim_start_matches(['/', '\\']));
        }
        path = path.replace('/', "\\");
        rest = &path;
        absolute = path.starts_with(sep);
        if unc {
            let mut unc = path[2..].splitn(2, sep);
            if let Some((server, share_tail)) = unc.next().zip(unc.next()) {
                let (share, tail) = share_tail
                    .trim_start_matches(sep)
                    .split_once(sep)
                    .unwrap_or((share_tail.trim_start_matches(sep), ""));
                if !share.is_empty() {
                    if matches!(server, "." | "?") {
                        root = format!("\\\\{server}\\");
                        rest = &path[4..];
                    } else {
                        root = format!("\\\\{server}\\{share}\\");
                        rest = tail;
                    }
                }
            }
        } else if path.as_bytes().get(1) == Some(&b':') && path.as_bytes()[0].is_ascii_alphabetic()
        {
            root.push_str(&path[..2]);
            rest = &path[2..];
            absolute = rest.starts_with(sep);
        } else if let Some((name, tail)) = path.split_once(':').filter(|(name, _)| reserved(name)) {
            root.push_str(".\\");
            root.push_str(name);
            root.push(':');
            rest = tail;
        }
    }
    if absolute && !root.ends_with(sep) {
        root.push(sep);
    }

    let mut normalized = Vec::new();
    for part in rest.split(sep) {
        match part {
            "" | "." => {}
            ".." if normalized.last().is_some_and(|last| *last != "..") => {
                normalized.pop();
            }
            ".." if absolute => {}
            _ => normalized.push(part),
        }
    }
    if normalized.is_empty() && !absolute {
        normalized.push(".");
    }
    if win
        && !absolute
        && root.is_empty()
        && (normalized.first().is_some_and(|name| {
            name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && name.as_bytes().get(1) == Some(&b':')
        }) || path.contains(":\\")
            || path.ends_with(':'))
    {
        root.push_str(".\\");
    }
    root.push_str(&normalized.join(&sep.to_string()));
    if path.ends_with(sep) && !root.ends_with(sep) {
        root.push(sep);
    }
    root
}

fn reserved(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    matches!(name.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || name
            .strip_prefix("COM")
            .or_else(|| name.strip_prefix("LPT"))
            .is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_data_rank_treats_shell_artifacts_and_symlinks_as_rank_zero() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Morrow Mail");
        assert_eq!(
            probe_profile_data_rank(&dir).unwrap(),
            ProfileDataRank::EmptyOrShellOnly
        );

        fs::create_dir_all(dir.join("webview2-ebwebview")).unwrap();
        fs::write(dir.join("window-state.json"), "{}").unwrap();
        fs::write(dir.join("reader-window-state.json"), "{}").unwrap();
        fs::write(dir.join("morrow-instance.lock"), "123").unwrap();
        fs::write(dir.join("preload.mjs"), "").unwrap();

        #[cfg(unix)]
        {
            let outside = root.path().join("outside.sqlite");
            fs::write(&outside, b"sqlite").unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("mail.sqlite")).unwrap();
        }
        assert_eq!(
            probe_profile_data_rank(&dir).unwrap(),
            ProfileDataRank::EmptyOrShellOnly
        );

        fs::write(dir.join("settings.json"), "{}").unwrap();
        assert_eq!(
            probe_profile_data_rank(&dir).unwrap(),
            ProfileDataRank::SubstantiveConfig
        );

        fs::write(dir.join("mail.sqlite.journal"), b"MORROWJ1").unwrap();
        assert_eq!(
            probe_profile_data_rank(&dir).unwrap(),
            ProfileDataRank::MailboxDb
        );
    }

    #[test]
    fn select_default_user_data_dir_prefers_higher_ranked_legacy_profile_and_rejects_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().to_str().unwrap();
        let app_support = root.path().join("Library").join("Application Support");
        let standard = app_support.join("Morrow Mail");
        let legacy = app_support.join("morrow-mail");
        let env = Environment::default();

        // 1. Fresh install -> standard.
        assert_eq!(
            select_default_user_data_dir(Platform::Darwin, home, &env).unwrap(),
            standard
        );

        // 2. Standard has shell artifacts (or settings.json Rank 1), legacy has mail.sqlite (Rank 2) -> legacy.
        fs::create_dir_all(standard.join("webview2-ebwebview")).unwrap();
        fs::write(standard.join("window-state.json"), "{}").unwrap();
        fs::write(standard.join("settings.json"), "{}").unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("mail.sqlite"), b"db").unwrap();
        assert_eq!(
            select_default_user_data_dir(Platform::Darwin, home, &env).unwrap(),
            legacy
        );

        // 3. Tie at Rank 2 -> standard.
        fs::write(standard.join("mail.sqlite"), b"db").unwrap();
        assert_eq!(
            select_default_user_data_dir(Platform::Darwin, home, &env).unwrap(),
            standard
        );

        // 4. Tie at Rank 1 -> standard.
        fs::remove_file(standard.join("mail.sqlite")).unwrap();
        fs::remove_file(legacy.join("mail.sqlite")).unwrap();
        fs::write(legacy.join("settings.json"), "{}").unwrap();
        assert_eq!(
            select_default_user_data_dir(Platform::Darwin, home, &env).unwrap(),
            standard
        );

        // 5. Legacy symlink fails closed when standard is not Rank 2, but is ignored if standard is Rank 2.
        #[cfg(unix)]
        {
            fs::remove_dir_all(&legacy).unwrap();
            let decoy = root.path().join("decoy");
            fs::create_dir_all(&decoy).unwrap();
            std::os::unix::fs::symlink(&decoy, &legacy).unwrap();
            assert!(select_default_user_data_dir(Platform::Darwin, home, &env).is_err());

            fs::write(standard.join("mail.sqlite"), b"db").unwrap();
            assert_eq!(
                select_default_user_data_dir(Platform::Darwin, home, &env).unwrap(),
                standard
            );
        }
    }
}
