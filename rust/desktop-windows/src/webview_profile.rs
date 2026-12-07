use serde_json::Value;
use std::{
    error::Error,
    fmt::Display,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

pub const PERSISTENT_UDF_DIR_NAME: &str = "webview2-ebwebview";
pub const CLEAR_UDF_MARKER_NAME: &str = "webview2-ebwebview.clear-pending";
pub const TEMP_UDF_PREFIX: &str = "morrow-webview2-";
pub const FALLBACK_UDF_PREFIX: &str = "morrow-webview2-fallback-";
pub const RECEIPT_UDF_PREFIX: &str = "morrow-webview2-receipt-";

#[derive(Debug)]
pub enum MainProfileStorage {
    Persistent(PathBuf),
    Temporary(tempfile::TempDir),
}

impl MainProfileStorage {
    pub fn path(&self) -> &Path {
        match self {
            Self::Persistent(path) => path.as_path(),
            Self::Temporary(dir) => dir.path(),
        }
    }

    pub fn is_persistent(&self) -> bool {
        matches!(self, Self::Persistent(_))
    }
}

#[derive(Default)]
pub struct LazyTempProfile {
    dir: Option<tempfile::TempDir>,
}

impl LazyTempProfile {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_initialized(&self) -> bool {
        self.dir.is_some()
    }

    pub fn get_or_create(&mut self, prefix: &str) -> io::Result<&Path> {
        if self.dir.is_none() {
            self.dir = Some(tempfile::Builder::new().prefix(prefix).tempdir()?);
        }
        Ok(self.dir.as_ref().expect("initialized tempdir").path())
    }
}

pub fn should_use_persistent_udf(
    live_mode: bool,
    live_smoke: bool,
    sandboxed_effects: bool,
) -> bool {
    live_mode && !live_smoke && !sandboxed_effects
}

pub fn is_account_cache_clear_channel(channel: &str, reply: &Value) -> bool {
    matches!(channel, "mail:removeAccount" | "mail:clearGoogleOauth")
        && reply["value"]["success"] == true
}

fn validate_regular_dir(dir: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.file_type().is_symlink() || crate::live::is_reparse_point(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WebView2 profile path must be a regular directory without symlinks or reparse points",
        ));
    }
    Ok(())
}

fn validate_regular_file_if_present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_file()
                || meta.file_type().is_symlink()
                || crate::live::is_reparse_point(&meta)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "WebView2 clear marker must be a regular file without symlinks or reparse points",
                ));
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn remove_dir_no_follow(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir()
                || meta.file_type().is_symlink()
                || crate::live::is_reparse_point(&meta)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Refusing to remove non-regular or reparse-point WebView2 directory",
                ));
            }
            fs::remove_dir_all(dir)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub fn mark_udf_clear_pending(profile_dir: &Path) -> io::Result<()> {
    validate_regular_dir(profile_dir)?;
    let marker = profile_dir.join(CLEAR_UDF_MARKER_NAME);
    if validate_regular_file_if_present(&marker)? {
        return Ok(());
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(&marker) {
        Ok(mut file) => {
            file.write_all(b"clear\n")?;
            file.sync_all()
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let _ = validate_regular_file_if_present(&marker)?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub fn consume_pending_udf_clear(profile_dir: &Path) -> io::Result<bool> {
    validate_regular_dir(profile_dir)?;
    let marker = profile_dir.join(CLEAR_UDF_MARKER_NAME);
    if !validate_regular_file_if_present(&marker)? {
        return Ok(false);
    }
    let udf_dir = profile_dir.join(PERSISTENT_UDF_DIR_NAME);
    remove_dir_no_follow(&udf_dir)?;
    fs::remove_file(&marker)?;
    Ok(true)
}

pub fn prepare_persistent_udf_dir(profile_dir: &Path) -> io::Result<PathBuf> {
    validate_regular_dir(profile_dir)?;
    let _ = consume_pending_udf_clear(profile_dir)?;
    let udf_dir = profile_dir.join(PERSISTENT_UDF_DIR_NAME);
    match fs::symlink_metadata(&udf_dir) {
        Ok(_) => validate_regular_dir(&udf_dir)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match fs::create_dir(&udf_dir) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(create_err) => return Err(create_err),
            }
            validate_regular_dir(&udf_dir)?;
        }
        Err(err) => return Err(err),
    }
    Ok(udf_dir)
}

pub fn select_main_profile(
    live_dir: Option<&Path>,
    live_mode: bool,
    live_smoke: bool,
    sandboxed_effects: bool,
) -> io::Result<MainProfileStorage> {
    if should_use_persistent_udf(live_mode, live_smoke, sandboxed_effects) {
        match live_dir {
            Some(dir) => match prepare_persistent_udf_dir(dir) {
                Ok(udf_dir) => return Ok(MainProfileStorage::Persistent(udf_dir)),
                Err(err) => {
                    eprintln!(
                        "Persistent WebView2 profile unavailable ({err}); falling back to temporary profile"
                    );
                }
            },
            None => {
                eprintln!(
                    "Persistent WebView2 profile missing live directory; falling back to temporary profile"
                );
            }
        }
        return Ok(MainProfileStorage::Temporary(
            tempfile::Builder::new()
                .prefix(FALLBACK_UDF_PREFIX)
                .tempdir()?,
        ));
    }
    Ok(MainProfileStorage::Temporary(
        tempfile::Builder::new().prefix(TEMP_UDF_PREFIX).tempdir()?,
    ))
}

pub fn open_main_with_fallback<T, E, F>(
    initial: MainProfileStorage,
    mut build: F,
) -> Result<(MainProfileStorage, T), Box<dyn Error>>
where
    E: Display + Into<Box<dyn Error>>,
    F: FnMut(&Path, bool) -> Result<T, E>,
{
    let is_persistent = initial.is_persistent();
    match build(initial.path(), is_persistent) {
        Ok(value) => Ok((initial, value)),
        Err(err) if is_persistent => {
            eprintln!(
                "Persistent WebView2 profile failed to initialize ({err}); falling back to temporary profile"
            );
            drop(initial);
            let fallback = MainProfileStorage::Temporary(
                tempfile::Builder::new()
                    .prefix(FALLBACK_UDF_PREFIX)
                    .tempdir()?,
            );
            let value = build(fallback.path(), false).map_err(Into::into)?;
            Ok((fallback, value))
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn persistent_udf_selection_only_enables_for_unsandboxed_non_smoke_live_mode() {
        assert!(should_use_persistent_udf(true, false, false));
        assert!(!should_use_persistent_udf(false, false, false));
        assert!(!should_use_persistent_udf(true, true, false));
        assert!(!should_use_persistent_udf(true, false, true));

        let live_dir = tempfile::tempdir().unwrap();
        let persistent = select_main_profile(Some(live_dir.path()), true, false, false).unwrap();
        assert!(persistent.is_persistent());
        assert_eq!(
            persistent.path(),
            live_dir.path().join(PERSISTENT_UDF_DIR_NAME)
        );
        assert!(persistent.path().is_dir());

        let smoke_dir = tempfile::tempdir().unwrap();
        let smoke_profile = select_main_profile(Some(smoke_dir.path()), true, true, false).unwrap();
        assert!(!smoke_profile.is_persistent());
        assert!(!smoke_dir.path().join(PERSISTENT_UDF_DIR_NAME).exists());

        let sandboxed_dir = tempfile::tempdir().unwrap();
        let sandboxed_profile =
            select_main_profile(Some(sandboxed_dir.path()), true, false, true).unwrap();
        assert!(!sandboxed_profile.is_persistent());
        assert!(!sandboxed_dir.path().join(PERSISTENT_UDF_DIR_NAME).exists());
    }

    #[test]
    fn persistent_udf_rejects_non_regular_directory_and_falls_back_to_temp() {
        let live_dir = tempfile::tempdir().unwrap();
        let udf_path = live_dir.path().join(PERSISTENT_UDF_DIR_NAME);
        #[cfg(unix)]
        {
            let target = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(target.path(), &udf_path).unwrap();
            let selected = select_main_profile(Some(live_dir.path()), true, false, false).unwrap();
            assert!(!selected.is_persistent());
            assert_ne!(selected.path(), udf_path);
            assert!(target.path().is_dir());
        }
        #[cfg(not(unix))]
        {
            fs::write(&udf_path, b"not-a-dir").unwrap();
            let selected = select_main_profile(Some(live_dir.path()), true, false, false).unwrap();
            assert!(!selected.is_persistent());
            assert_ne!(selected.path(), udf_path);
            assert!(udf_path.is_file());
        }
    }

    #[test]
    fn open_main_with_fallback_recovers_from_locked_persistent_udf_error() {
        let live_dir = tempfile::tempdir().unwrap();
        let initial = select_main_profile(Some(live_dir.path()), true, false, false).unwrap();
        assert!(initial.is_persistent());

        let mut seen = Vec::new();
        let (final_profile, opened) = open_main_with_fallback(initial, |path, is_persistent| {
            seen.push((path.to_path_buf(), is_persistent));
            if is_persistent {
                Err::<&'static str, Box<dyn Error>>(
                    io::Error::other("WebView2 UDF locked by leftover msedgewebview2.exe").into(),
                )
            } else {
                Ok("fallback-opened")
            }
        })
        .unwrap();

        assert_eq!(opened, "fallback-opened");
        assert!(!final_profile.is_persistent());
        assert_eq!(seen.len(), 2);
        assert!(seen[0].1);
        assert!(!seen[1].1);
        assert_ne!(seen[0].0, seen[1].0);
        assert!(final_profile.path().is_dir());

        let temp_initial = select_main_profile(None, false, false, false).unwrap();
        let err = open_main_with_fallback(temp_initial, |_, _| {
            Err::<(), io::Error>(io::Error::other("runtime missing"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("runtime missing"));
    }

    #[test]
    fn logout_clear_marker_wipes_persistent_udf_before_init() {
        assert!(is_account_cache_clear_channel(
            "mail:removeAccount",
            &json!({ "value": { "success": true } })
        ));
        assert!(is_account_cache_clear_channel(
            "mail:clearGoogleOauth",
            &json!({ "value": { "success": true } })
        ));
        assert!(!is_account_cache_clear_channel(
            "mail:removeAccount",
            &json!({ "value": { "success": false } })
        ));
        assert!(!is_account_cache_clear_channel(
            "mail:listAccounts",
            &json!({ "value": { "success": true } })
        ));

        let live_dir = tempfile::tempdir().unwrap();
        let udf_dir = prepare_persistent_udf_dir(live_dir.path()).unwrap();
        let stale_cache = udf_dir.join("EBWebView").join("Cache");
        fs::create_dir_all(&stale_cache).unwrap();
        let stale_file = stale_cache.join("cached-body.bin");
        fs::write(&stale_file, b"secret-inline-resource").unwrap();

        mark_udf_clear_pending(live_dir.path()).unwrap();
        assert!(live_dir.path().join(CLEAR_UDF_MARKER_NAME).is_file());

        let fresh_udf = prepare_persistent_udf_dir(live_dir.path()).unwrap();
        assert_eq!(fresh_udf, udf_dir);
        assert!(!stale_file.exists());
        assert!(!live_dir.path().join(CLEAR_UDF_MARKER_NAME).exists());
        assert!(fresh_udf.is_dir());

        #[cfg(unix)]
        {
            let outside_dir = tempfile::tempdir().unwrap();
            let outside_keep = outside_dir.path().join("keep.txt");
            fs::write(&outside_keep, b"untouched").unwrap();
            fs::remove_dir_all(&fresh_udf).unwrap();
            std::os::unix::fs::symlink(outside_dir.path(), &fresh_udf).unwrap();
            mark_udf_clear_pending(live_dir.path()).unwrap();
            let fallback = select_main_profile(Some(live_dir.path()), true, false, false).unwrap();
            assert!(!fallback.is_persistent());
            assert!(outside_keep.exists());
        }
    }

    #[test]
    fn lazy_receipt_profile_defers_tempdir_creation_until_first_use() {
        let mut lazy = LazyTempProfile::default();
        assert!(!lazy.is_initialized());

        let first = lazy
            .get_or_create(RECEIPT_UDF_PREFIX)
            .unwrap()
            .to_path_buf();
        assert!(lazy.is_initialized());
        assert!(first.is_dir());

        let second = lazy
            .get_or_create(RECEIPT_UDF_PREFIX)
            .unwrap()
            .to_path_buf();
        assert_eq!(first, second);
    }
}
