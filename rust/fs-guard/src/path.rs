use std::path::{Component, Path, PathBuf};

use crate::FsGuardError;

/// Ensure `path` is absolute and contains no `.` or `..` components.
pub fn ensure_clean_absolute_path(path: &Path) -> Result<(), FsGuardError> {
    if !path.is_absolute() {
        return Err(FsGuardError::new("invalid", "Choose an absolute path."));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir | Component::CurDir) {
            return Err(FsGuardError::new(
                "invalid",
                "Relative path segments are not allowed.",
            ));
        }
    }
    Ok(())
}

/// Ensure `filename` is a single safe path segment without separators or NUL.
pub fn validate_single_filename(filename: &str) -> Result<(), FsGuardError> {
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains(['/', '\\', '\0'])
    {
        return Err(FsGuardError::new("invalid", "Invalid destination filename."));
    }
    Ok(())
}

/// Strip Windows verbatim prefix (`\\?\`) with case-insensitive `UNC\` handling.
///
/// - `\\?\C:\dir` -> `Some("C:\\dir")`
/// - `\\?\UNC\server\share\dir` -> `Some("\\\\server\\share\\dir")`
/// - `\\?\unc\server\share\dir` -> `Some("\\\\server\\share\\dir")`
/// - Non-verbatim strings -> `None`
pub fn strip_windows_verbatim_str(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix(r"\\?\")?;
    if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(br"UNC\") {
        Some(format!(r"\\{}", &rest[4..]))
    } else {
        Some(rest.to_owned())
    }
}

/// Normalize a `PathBuf` by stripping Windows verbatim prefixes when present.
pub fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(stripped) = path.to_str().and_then(strip_windows_verbatim_str) {
        return PathBuf::from(stripped);
    }
    path
}

/// Detect whether `path` refers to a Windows UNC or network share path.
///
/// Recognizes `\\server\share`, `\\?\UNC\server\share` (case-insensitive),
/// `\\.\UNC\server\share` (case-insensitive), and forward-slash `//server/share`.
/// Returns `false` for local verbatim drive paths like `\\?\C:\Mail` and Unix
/// local absolute paths like `/Users/alice/Mail`.
pub fn is_unc_or_network_path(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(br"UNC\");
    }
    if let Some(rest) = raw.strip_prefix(r"\\.\") {
        return rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(br"UNC\");
    }
    if let Some(rest) = raw.strip_prefix(r"\\") {
        return !rest.is_empty() && !rest.starts_with(['\\', '?', '.']);
    }
    if let Some(rest) = raw.strip_prefix("//") {
        // Distinguish `//server/share` from `///triple/slash` (collapsed Unix root).
        return !rest.is_empty() && !rest.starts_with('/');
    }
    false
}
