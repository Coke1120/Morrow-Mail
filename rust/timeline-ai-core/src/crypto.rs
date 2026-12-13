use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

pub fn sha256_hex(data: &[u8]) -> String {
    let mut state = H0;
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut out = String::with_capacity(64);
    for word in state {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

fn new_uuid_v4_with(fill: impl FnOnce(&mut [u8]) -> Result<(), getrandom::Error>) -> io::Result<String> {
    let mut bytes = [0u8; 16];
    fill(&mut bytes).map_err(|_| io::Error::other("System CSPRNG unavailable for UUID generation"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    ))
}

pub fn new_uuid_v4() -> io::Result<String> {
    new_uuid_v4_with(getrandom::getrandom)
}

pub fn is_valid_uuid(text: &str) -> bool {
    let b = text.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

#[cfg(unix)]
const O_NOFOLLOW_FLAG: i32 = {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100
    }
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    {
        0o400000
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )
    ))]
    {
        0o100000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")),
        all(
            target_os = "linux",
            any(
                target_arch = "aarch64",
                target_arch = "riscv64",
                target_arch = "loongarch64"
            )
        )
    )))]
    {
        0
    }
};

pub fn ensure_clean_path(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Relative path"));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Traversal segment",
        ));
    }
    Ok(())
}

fn open_regular_file_verified(path: &Path) -> io::Result<Option<File>> {
    ensure_clean_path(path)?;
    let lmeta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if lmeta.file_type().is_symlink() || !lmeta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Symlinks are not allowed",
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    if O_NOFOLLOW_FLAG != 0 {
        opts.custom_flags(O_NOFOLLOW_FLAG);
    }
    let file = opts.open(path)?;
    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Not a file"));
    }
    #[cfg(unix)]
    if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() || fmeta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "File identity changed or extra links",
        ));
    }
    Ok(Some(file))
}

/// Verifies a regular file without reading its contents (rejecting symlinks and extra hardlinks).
pub fn verify_regular_file_nofollow(path: &Path) -> io::Result<()> {
    let Some(file) = open_regular_file_verified(path)? else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Mailbox database is unavailable.",
        ));
    };
    drop(file);
    Ok(())
}

pub fn read_regular_file_nofollow(path: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let Some(file) = open_regular_file_verified(path)? else {
        return Ok(None);
    };
    let mut out = Vec::new();
    file.take((max_bytes + 1) as u64).read_to_end(&mut out)?;
    if out.len() > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "File too large"));
    }
    Ok(Some(out))
}

pub fn write_atomic_nofollow(dest: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    ensure_clean_path(dest)?;
    let parent = dest
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing parent"))?;
    let pmeta = fs::symlink_metadata(parent)?;
    if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Destination directory cannot be a symlink",
        ));
    }
    let real_parent = fs::canonicalize(parent)?;
    let leaf = dest
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid filename"))?;
    let clean_dest = real_parent.join(leaf);
    if let Ok(existing) = fs::symlink_metadata(&clean_dest) {
        if existing.file_type().is_symlink() || !existing.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Destination cannot be a symlink",
            ));
        }
    }
    let tmp = real_parent.join(format!(".timeline-{}.tmp", new_uuid_v4()?));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
        if O_NOFOLLOW_FLAG != 0 {
            opts.custom_flags(O_NOFOLLOW_FLAG);
        }
    }
    let mut file = opts.open(&tmp)?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    drop(file);
    if let Err(e) = fs::rename(&tmp, &clean_dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(clean_dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_uuid_v4_uses_csprng_and_fails_closed_when_unavailable() {
        let u1 = new_uuid_v4().unwrap();
        let u2 = new_uuid_v4().unwrap();
        assert_ne!(u1, u2);
        assert!(is_valid_uuid(&u1));
        assert!(is_valid_uuid(&u2));

        let err = new_uuid_v4_with(|_| Err(getrandom::Error::UNSUPPORTED)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
    }
}
