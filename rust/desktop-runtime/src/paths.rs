use serde::{Deserialize, Serialize};

use crate::trim;

pub const PRODUCT_DATA_DIR: &str = "Morrow Mail";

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
