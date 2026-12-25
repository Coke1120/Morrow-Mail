#![forbid(unsafe_code)]

//! Shared filesystem and SQLite open-guard primitives for Morrow Mail.
//!
//! Consolidates Unix `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, `lstat`/`fstat`
//! identity matching, `nlink == 1`, `0o600`/`0o700` owner/mode verification,
//! deferred-truncate and CSPRNG atomic writes, Windows reparse-point and NTFS
//! `number_of_links() == 1` checks, case-insensitive verbatim/UNC path
//! normalization, and optional (`feature = "sqlite"`) guarded SQLite opening.

mod error;
mod fs_ops;
mod identity;
mod path;
#[cfg(feature = "sqlite")]
pub mod sqlite;

pub use error::FsGuardError;
#[cfg(unix)]
pub use fs_ops::current_uid;
pub use fs_ops::{
    create_private_dir_nofollow, ensure_clean_dir_chain, inspect_regular_dir,
    open_private_file_nofollow, open_regular_file_nofollow, random_hex_token,
    read_private_file_bounded, read_regular_file_bounded, remove_matching_regular_file,
    stat_regular_nofollow, write_file_atomic_nofollow, write_file_nofollow,
    write_file_nofollow_tracking_create, TempFileGuard,
};
pub use identity::{
    entry_identity_from_meta, file_identity_from_meta, file_identity_from_open_file, EntryIdentity,
    FileIdentity,
};
pub use path::{
    ensure_clean_absolute_path, is_unc_or_network_path, strip_windows_verbatim,
    strip_windows_verbatim_str, validate_single_filename,
};
