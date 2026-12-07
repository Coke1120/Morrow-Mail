use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, Metadata, MetadataExt as _, OpenOptions, OpenOptionsExt as _};
use std::{
    fs, io,
    os::windows::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Component, Path, PathBuf, Prefix},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

pub const SHARE_NO_DELETE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;

fn invalid_directory() -> io::Error {
    io::Error::other(
        "Expected a private canonical startup-upgrade fixture directory (morrow-startup-upgrade-XXXXXX) directly under the Windows per-user temporary directory",
    )
}

fn local_path(path: &Path) -> io::Result<&Path> {
    let text = path.to_str().ok_or_else(invalid_directory)?;
    let path = Path::new(text.strip_prefix(r"\\?\").unwrap_or(text));
    if !path.is_absolute()
        || !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
        || path.components().any(|part| match part {
            Component::Normal(name) => name
                .to_str()
                .is_none_or(|name| name.contains([':', '\0']) || name.ends_with([' ', '.'])),
            Component::ParentDir | Component::CurDir => true,
            _ => false,
        })
    {
        return Err(invalid_directory());
    }
    Ok(path)
}

fn is_reparse(attributes: u32) -> bool {
    attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub struct PinnedDirectory {
    pub dir: Dir,
    _ancestors: Vec<Dir>,
}

impl PinnedDirectory {
    pub fn open(path: &Path) -> io::Result<Self> {
        let path = local_path(path)?;
        let root: PathBuf = path.components().take(2).collect();
        let base = fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE_NO_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&root)?;
        let metadata = base.metadata()?;
        if !metadata.is_dir() || is_reparse(metadata.file_attributes()) {
            return Err(invalid_directory());
        }
        let mut pinned = Self {
            dir: Dir::from_std_file(base),
            _ancestors: Vec::new(),
        };
        for component in path
            .strip_prefix(&root)
            .map_err(io::Error::other)?
            .components()
        {
            pinned = pinned.child(Path::new(component.as_os_str()))?;
        }
        Ok(pinned)
    }

    fn child(mut self, name: &Path) -> io::Result<Self> {
        // cap-std's Windows directory opens omit FILE_SHARE_DELETE.
        let child = self.dir.open_dir_nofollow(name)?;
        if is_reparse(child.dir_metadata()?.file_attributes()) {
            return Err(invalid_directory());
        }
        self._ancestors.push(self.dir);
        self.dir = child;
        Ok(self)
    }
}

pub struct RunDirectory {
    pub path: PathBuf,
    pub pinned: PinnedDirectory,
}

impl RunDirectory {
    pub fn open(directory: &Path) -> io::Result<Self> {
        let directory = local_path(directory)?;
        let name = directory.file_name().ok_or_else(invalid_directory)?;
        if !cfg!(target_arch = "x86_64")
            || !name
                .to_str()
                .and_then(|n| n.strip_prefix("morrow-startup-upgrade-"))
                .is_some_and(|n| n.len() == 6 && n.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err(invalid_directory());
        }
        let temp = dirs::data_local_dir()
            .ok_or_else(invalid_directory)?
            .join("Temp");
        let parent = PinnedDirectory::open(&temp).map_err(|_| invalid_directory())?;
        let canonical = fs::canonicalize(&temp)?;
        let temp = local_path(&canonical)?;
        if directory.parent() != Some(temp) {
            return Err(invalid_directory());
        }
        Ok(Self {
            path: temp.join(name),
            pinned: parent
                .child(Path::new(name))
                .map_err(|_| invalid_directory())?,
        })
    }
}

pub fn open_regular(
    dir: &Dir,
    name: &str,
    write: bool,
    create: bool,
    share: u32,
) -> io::Result<(File, Metadata)> {
    let invalid = || format!("Expected a regular, single-link fixture file: {name}");
    let file = dir
        .open_with(
            name,
            OpenOptions::new()
                .read(true)
                .write(write)
                .create_new(create)
                .share_mode(share)
                .follow(FollowSymlinks::No)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT),
        )
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", invalid())))?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || is_reparse(metadata.file_attributes())
        || metadata.nlink() != 1
        || metadata.ino() == 0
    {
        return Err(io::Error::other(invalid()));
    }
    Ok((file, metadata))
}
