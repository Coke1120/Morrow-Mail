use crate::{lower_hex, Error, Result, JS_SPACE};
use regex::Regex;
use std::{collections::BTreeMap, sync::LazyLock};

const STAGING_PREFIX: &str = ".morrow-update-";
const APPLICATIONS: &str = "/Applications";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathKind {
    Directory,
    File,
    Symlink,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct Metadata {
    pub kind: PathKind,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

pub fn private_path(stat: Metadata, directory: bool, uid: u32) -> Result<()> {
    let required = if directory {
        PathKind::Directory
    } else {
        PathKind::File
    };
    if stat.kind != required || stat.uid != uid || stat.mode & 0o077 != 0 {
        return Err(Error::new("Unsafe update staging permissions."));
    }
    Ok(())
}

pub fn trusted_parent(parent: &str, stat: Metadata, platform: &str, uid: u32) -> bool {
    if stat.mode & 0o002 != 0 {
        return false;
    }
    if stat.mode & 0o020 != 0 {
        return platform == "darwin" && parent == APPLICATIONS && stat.uid == 0 && stat.gid == 80;
    }
    stat.uid == uid || stat.uid == 0
}

/// Evaluate a parent using the host's realpath, stat and ACL observations.
pub fn validate_parent(
    parent: &str,
    real_parent: &str,
    stat: Metadata,
    platform: &str,
    uid: u32,
    acl: &str,
) -> Result<()> {
    macro_rules! manual_location {
        ($reason:literal) => {
            Error::coded(concat!($reason, " Use Show downloaded update for manual installation; no system permissions will be changed."), "UPDATE_MANUAL_LOCATION")
        };
    }
    if real_parent != parent {
        return Err(manual_location!(
            "Symlinked installation parent is unsupported."
        ));
    }
    if !trusted_parent(parent, stat, platform, uid) {
        return Err(manual_location!(
            "The installation folder is shared with untrusted writers."
        ));
    }
    static ACL_ALLOW: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"\A[{JS_SPACE}]*[0-9]+:.*(?-u:\ballow\b)")).unwrap());
    if platform == "darwin"
        && acl
            .split(['\n', '\r', '\u{2028}', '\u{2029}'])
            .any(|line| ACL_ALLOW.is_match(line))
    {
        return Err(manual_location!(
            "The installation folder has an additional access-control grant."
        ));
    }
    Ok(())
}

pub fn validate_staging_location(staging: &str, target: &str) -> Result<()> {
    if !target.ends_with(".app")
        || basename(target) == ".app"
        || !canonical_absolute(target)
        || !canonical_absolute(staging)
        || dirname(staging) != dirname(target)
        || !basename(staging).starts_with(STAGING_PREFIX)
    {
        return Err(Error::new("Invalid update staging location."));
    }
    Ok(())
}

/// Check the lexical boundary for paths passed to the host's privileged replacement.
pub fn allowed_privileged_path(path: &str) -> bool {
    let Some(relative) = path
        .strip_prefix("/Applications/")
        .filter(|_| canonical_absolute(path))
    else {
        return false;
    };
    let mut parts = relative.split('/');
    let top = parts.next().unwrap_or_default();
    if top.starts_with(STAGING_PREFIX) {
        (1..4).contains(&parts.count())
    } else {
        parts.next().is_none() && top.ends_with(".app") && top != ".app"
    }
}

pub struct StartupReceipt<'a> {
    pub staging: &'a str,
    pub receipt: &'a str,
    pub nonce: &'a str,
    pub version: &'a str,
    target: &'a str,
}

impl StartupReceipt<'_> {
    /// Compare the arguments to the host's owner-private configuration record.
    pub fn check_identity(
        &self,
        nonce: Option<&str>,
        target: Option<&str>,
        version: Option<&str>,
    ) -> Result<()> {
        if nonce != Some(self.nonce) || target != Some(self.target) || version != Some(self.version)
        {
            return Err(Error::new("Update startup identity mismatch."));
        }
        Ok(())
    }
}

pub fn startup_arguments<'a>(
    argv: &'a [String],
    target: &'a str,
    version: &'a str,
) -> Result<Option<StartupReceipt<'a>>> {
    let mut receipts = argv
        .iter()
        .filter_map(|arg| arg.strip_prefix("--morrow-update-receipt="));
    let mut nonces = argv
        .iter()
        .filter_map(|arg| arg.strip_prefix("--morrow-update-nonce="));
    let (receipt, nonce) = match (receipts.next(), nonces.next()) {
        (None, None) => return Ok(None),
        (Some(receipt), Some(nonce)) if receipts.next().is_none() && nonces.next().is_none() => {
            (receipt, nonce)
        }
        _ => return Err(Error::new("Invalid update startup receipt arguments.")),
    };
    if !lower_hex(nonce, 64) || basename(receipt) != "receipt.json" {
        return Err(Error::new("Invalid update startup receipt."));
    }
    let staging = dirname(receipt);
    validate_staging_location(staging, target)?;
    Ok(Some(StartupReceipt {
        staging,
        receipt,
        nonce,
        version,
        target,
    }))
}

pub fn child_environment(
    env: &BTreeMap<String, String>,
    run_as_node: bool,
) -> BTreeMap<&'static str, &str> {
    let mut child = BTreeMap::from([("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")]);
    for name in ["HOME", "TMPDIR", "LANG", "LC_ALL"] {
        if let Some(value) = env.get(name) {
            child.insert(name, value.as_str());
        }
    }
    if run_as_node {
        child.insert("ELECTRON_RUN_AS_NODE", "1");
    }
    child
}

fn canonical_absolute(path: &str) -> bool {
    path == "/"
        || path
            .strip_prefix('/')
            .is_some_and(|tail| tail.split('/').all(|part| !matches!(part, "" | "." | "..")))
}

fn dirname(path: &str) -> &str {
    match path.trim_end_matches('/').rfind('/') {
        Some(1) if path.starts_with("//") => "//",
        Some(0) => "/",
        Some(index) => &path[..index],
        None if path.starts_with('/') => "/",
        None => ".",
    }
}

fn basename(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_writable_exception_is_system_applications_only() {
        let stat = Metadata {
            kind: PathKind::Directory,
            uid: 0,
            gid: 80,
            mode: 0o40775,
        };
        assert!(trusted_parent(APPLICATIONS, stat, "darwin", 501));
        assert!(!trusted_parent("/Shared", stat, "darwin", 501));
        assert!(!trusted_parent(APPLICATIONS, stat, "linux", 501));
    }

    #[test]
    fn r13_s7_validate_staging_location_rejects_non_canonical_staging_and_dot_app_target() {
        assert!(validate_staging_location(
            "/Applications/.morrow-update-v2.0.0",
            "/Applications/Morrow Mail.app",
        )
        .is_ok());

        for (staging, target) in [
            (
                "/Applications/.morrow-update-v2.0.0/",
                "/Applications/Morrow Mail.app",
            ),
            ("///", "/Applications/Morrow Mail.app"),
            (
                "/Applications/./.morrow-update-v2.0.0",
                "/Applications/Morrow Mail.app",
            ),
            (
                "/Applications/../Applications/.morrow-update-v2.0.0",
                "/Applications/Morrow Mail.app",
            ),
            (
                "/Applications//.morrow-update-v2.0.0",
                "/Applications/Morrow Mail.app",
            ),
            (".morrow-update-v2.0.0", "/Applications/Morrow Mail.app"),
            ("/Applications/.morrow-update-v2.0.0", "/Applications/.app"),
            ("/.morrow-update-v2.0.0", "/.app"),
        ] {
            assert!(
                validate_staging_location(staging, target).is_err(),
                "expected rejection for staging={staging:?} target={target:?}"
            );
        }

        let nonce = "a".repeat(64);
        let valid_argv = vec![
            "--morrow-update-receipt=/Applications/.morrow-update-v2.0.0/receipt.json".to_owned(),
            format!("--morrow-update-nonce={nonce}"),
        ];
        let parsed = startup_arguments(&valid_argv, "/Applications/Morrow Mail.app", "2.0.0")
            .unwrap()
            .unwrap();
        assert_eq!(parsed.staging, "/Applications/.morrow-update-v2.0.0");
        assert_eq!(
            parsed.receipt,
            "/Applications/.morrow-update-v2.0.0/receipt.json"
        );

        let non_canonical_receipt_argv = vec![
            "--morrow-update-receipt=/Applications/.morrow-update-v2.0.0//receipt.json".to_owned(),
            format!("--morrow-update-nonce={nonce}"),
        ];
        assert!(startup_arguments(
            &non_canonical_receipt_argv,
            "/Applications/Morrow Mail.app",
            "2.0.0",
        )
        .is_err());
    }
}
