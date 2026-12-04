use std::{fs, io, os::unix::fs::MetadataExt, path::Path};

pub fn source(directory: &Path, target: &Path) -> io::Result<fs::Metadata> {
    check(directory, target, "startup-upgrade-")
}

#[cfg(target_os = "macos")]
pub fn packaged(directory: &Path) -> io::Result<fs::Metadata> {
    if !cfg!(target_arch = "aarch64") {
        return Err(io::Error::other(
            "Packaged startup upgrades require macOS ARM64",
        ));
    }
    let temp = std::process::Command::new("/usr/bin/getconf")
        .arg("DARWIN_USER_TEMP_DIR")
        .env_clear()
        .output()?;
    let path = std::str::from_utf8(&temp.stdout).map_err(io::Error::other)?;
    let parent = Path::new(path.trim_end_matches('\n'));
    if !temp.status.success() || !parent.is_absolute() {
        return Err(io::Error::other("Could not resolve DARWIN_USER_TEMP_DIR"));
    }
    let parent = parent.canonicalize()?;
    let metadata = check(directory, &parent, "morrow-startup-upgrade-")?;
    if metadata.uid() != fs::metadata(parent)?.uid() {
        return Err(io::Error::other(
            "Fixture directory must belong to the owner of the macOS per-user temporary directory",
        ));
    }
    Ok(metadata)
}

fn check(directory: &Path, parent: &Path, prefix: &str) -> io::Result<fs::Metadata> {
    let invalid = || {
        io::Error::other(format!(
            "Expected a private canonical startup-upgrade fixture directory ({prefix}XXXXXX) directly under {}",
            parent.display()
        ))
    };
    let suffix = directory
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(prefix));
    if directory.parent() != Some(parent)
        || !suffix.is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Err(invalid());
    }
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.mode() & 0o077 != 0
        || directory.canonicalize()?.as_os_str() != directory.as_os_str()
    {
        return Err(invalid());
    }
    Ok(metadata)
}

#[cfg(target_os = "macos")]
pub fn check_backup(directory: &Path, owner: &fs::Metadata) -> io::Result<()> {
    let backup = fs::symlink_metadata(directory.join("legacy-backup.sqlite"))
        .map_err(|error| io::Error::new(error.kind(), format!("Fixture backup: {error}")))?;
    if !backup.is_file()
        || backup.nlink() != 1
        || backup.uid() != owner.uid()
        || backup.mode() & 0o7777 != 0o400
    {
        return Err(io::Error::other(
            "Expected a single-link legacy-backup.sqlite owned by the fixture directory owner with mode 0400",
        ));
    }
    Ok(())
}
