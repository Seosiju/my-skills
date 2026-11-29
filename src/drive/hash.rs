//! Deterministic directory hashing. Stream A. Spec §8.5.
//!
//! Matches v0.4.1 `hashing.py` for regular files and directories, so existing
//! copy records keep their FRESH/STALE status after the switch (decision D6).

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{MAIN_SEPARATOR, Path};

use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::drive::ignore::{IGNORED_DIRS, is_ignored};
use crate::{Error, Result};

/// Lowercase hex SHA-256 of the supplied bytes (no prefix).
pub fn hash_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Hash in-memory files with the same format and ignore rules as `hash_directory`.
pub fn hash_entries<'a>(entries: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> String {
    let mut files: Vec<_> = entries
        .into_iter()
        .filter_map(|(name, bytes)| {
            let name = name.replace('\\', "/");
            (!is_ignored(Path::new(&name))).then_some((name, bytes))
        })
        .collect();
    files.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    let mut hasher = Sha256::new();
    for (name, bytes) in files {
        hash_entry(&mut hasher, &name, &hash_bytes(bytes));
    }
    format!("sha256:{:x}", hasher.finalize())
}

/// Lowercase hex SHA-256 of one file's bytes (no prefix).
pub fn hash_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).map_err(|err| Error::io(path, err))?;
    let mut hasher = Sha256::new();
    let mut chunk = [0; 64 * 1024];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(size) => hasher.update(&chunk[..size]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(Error::io(path, err)),
        }
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// `"sha256:" + hex` over every regular file under `path`.
///
/// - Skip entries where `crate::drive::ignore::is_ignored(rel)` is true.
/// - Sort by the relative path with `/` separators, compared as UTF-8 bytes.
/// - For each file, feed `rel_path` UTF-8 bytes, `0x00`, `hash_file` hex
///   (ASCII), `0x00`.
/// - Skip links, including a symlink passed as the root.
pub fn hash_directory(path: &Path) -> Result<String> {
    hash_directory_with(path, hash_file)
}

/// Lowercase hex SHA-256 of the supplied bytes after normalizing CRLF to LF.
pub fn hash_bytes_lf(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        if let Some(content) = line.strip_suffix(b"\r\n") {
            hasher.update(content);
            hasher.update(b"\n");
        } else {
            hasher.update(line);
        }
    }
    format!("{:x}", hasher.finalize())
}

/// Hash a directory after normalizing CRLF to LF in each file's bytes.
pub fn hash_directory_lf(path: &Path) -> Result<String> {
    hash_directory_with(path, |file| {
        let bytes = fs::read(file).map_err(|err| Error::io(file, err))?;
        Ok(hash_bytes_lf(&bytes))
    })
}

fn hash_entry(hasher: &mut Sha256, name: &str, digest: &str) {
    hasher.update(name.as_bytes());
    hasher.update(b"\0");
    hasher.update(digest.as_bytes());
    hasher.update(b"\0");
}

fn hash_directory_with(path: &Path, file_hash: impl Fn(&Path) -> Result<String>) -> Result<String> {
    // The ignored directory names exclude whole subtrees. Ignored file
    // names are checked separately, since a .DS_Store directory can hold files.
    let entries = WalkDir::new(path)
        .min_depth(1)
        .follow_links(false)
        .follow_root_links(false)
        .into_iter()
        .filter_entry(|entry| !IGNORED_DIRS.iter().any(|name| entry.file_name() == *name));

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            let path = err.path().unwrap_or(path).to_path_buf();
            let source = err
                .into_io_error()
                .unwrap_or_else(|| io::Error::other("filesystem loop while walking directory"));
            Error::io(path, source)
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(path)
            .expect("walkdir returns paths under its root");
        if is_ignored(relative) {
            continue;
        }
        let name = relative.to_str().ok_or_else(|| {
            Error::io(
                entry.path(),
                io::Error::new(io::ErrorKind::InvalidData, "file path is not valid UTF-8"),
            )
        })?;
        let name = if MAIN_SEPARATOR == '/' {
            name.to_owned()
        } else {
            name.replace(MAIN_SEPARATOR, "/")
        };
        files.push((name, entry.into_path()));
    }

    files.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    let mut hasher = Sha256::new();
    for (name, file) in files {
        hash_entry(&mut hasher, &name, &file_hash(&file)?);
    }
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_and_directory_hashes_share_paths_and_ignore_rules() {
        let dir = tempfile::tempdir().unwrap();
        let raw = b"\xff\r\nsecond\r\r\nend\r";
        let lf = b"\xff\nsecond\r\nend\r";
        let files: [(&str, &[u8]); 4] = [
            ("nested/file", raw),
            ("first", b"other"),
            ("nested/.DS_Store", b"ignored file"),
            ("nested/.git/file", b"ignored directory"),
        ];
        for (name, bytes) in files {
            let file = dir.path().join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        }
        let entries = [
            ("nested\\file", raw.as_slice()),
            ("nested\\.DS_Store", b"different ignored bytes".as_slice()),
            ("nested\\.git\\file", b"different ignored bytes".as_slice()),
            ("first", b"other".as_slice()),
        ];
        assert_eq!(hash_entries(entries), hash_directory(dir.path()).unwrap());
        assert_eq!(
            hash_entries([
                ("first", b"other".as_slice()),
                ("nested/file", lf.as_slice())
            ]),
            hash_directory_lf(dir.path()).unwrap()
        );
    }
}
