use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};
use similar::TextDiff;
use walkdir::WalkDir;

use crate::drive::hash::{hash_directory, hash_file};
use crate::drive::ignore::{IGNORED_DIRS, is_ignored};
use crate::drive::link::{self, EntryKind};
use crate::drive::plan::Status;
use crate::drive::state::InstallRecord;
use crate::registry::manifest::InstallMode;
use crate::{Error, Result};

const MAX_PATCH_BYTES: u64 = 1024 * 1024;

#[derive(Default, Serialize)]
pub struct FileChanges {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub modified: Vec<String>,
}

impl FileChanges {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.modified.is_empty()
    }
}

enum FileSource<'a> {
    Disk(PathBuf),
    Bundled(&'a [u8]),
}

struct FileEntry<'a> {
    source: FileSource<'a>,
    hash: String,
}

/// Compare regular files using the same inclusion rules and per-file SHA-256
/// as the drive's directory hash. Added and removed are relative to canonical.
pub fn compare(
    canonical: &Path,
    installed: &Path,
    include_patch: bool,
) -> Result<(FileChanges, Option<String>)> {
    let source = if canonical.is_dir() {
        inventory(canonical, hash_file)?
    } else {
        BTreeMap::new()
    };
    let dest = inventory(installed, hash_file)?;
    compare_inventories(&source, &dest, include_patch, false)
}

/// Compare registry files (a/) with bundled seed files (b/), ignoring CRLF
/// versus LF differences in file contents and unified patches.
pub fn compare_entries_lf<'a>(
    canonical: &Path,
    bundled: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    include_patch: bool,
) -> Result<(FileChanges, Option<String>)> {
    let source = if canonical.is_dir() {
        inventory(canonical, |path| {
            let bytes = fs::read(path).map_err(|err| Error::io(path, err))?;
            Ok(hash_lf(&bytes))
        })?
    } else {
        BTreeMap::new()
    };
    let dest = bundled
        .into_iter()
        .map(|(name, bytes)| {
            (
                name.to_owned(),
                FileEntry {
                    source: FileSource::Bundled(bytes),
                    hash: hash_lf(bytes),
                },
            )
        })
        .collect();
    compare_inventories(&source, &dest, include_patch, true)
}

fn hash_lf(bytes: &[u8]) -> String {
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

fn compare_inventories(
    source: &BTreeMap<String, FileEntry<'_>>,
    dest: &BTreeMap<String, FileEntry<'_>>,
    include_patch: bool,
    normalize_lf: bool,
) -> Result<(FileChanges, Option<String>)> {
    let mut changes = FileChanges::default();
    for (name, entry) in source {
        match dest.get(name) {
            None => changes.removed.push(name.clone()),
            Some(other) if entry.hash != other.hash => changes.modified.push(name.clone()),
            Some(_) => {}
        }
    }
    changes.added.extend(
        dest.keys()
            .filter(|name| !source.contains_key(*name))
            .cloned(),
    );

    let patch = if include_patch && !changes.is_empty() {
        let mut patch = String::new();
        for name in changes
            .added
            .iter()
            .chain(&changes.removed)
            .chain(&changes.modified)
        {
            append_patch(
                &mut patch,
                name,
                source.get(name),
                dest.get(name),
                normalize_lf,
            )?;
        }
        Some(patch)
    } else {
        None
    };
    Ok((changes, patch))
}

/// Apply the planner's record-based checks when the recorded destination
/// differs from the path used by plan::status_of.
pub(crate) fn recorded_status(
    canonical: &Path,
    installed: &Path,
    kind: EntryKind,
    record: &InstallRecord,
) -> Result<Status> {
    Ok(match (record.mode, kind) {
        (_, EntryKind::Missing) => Status::Missing,
        (InstallMode::Link, EntryKind::Link(_)) if link::is_managed_link(installed, canonical) => {
            if canonical.is_dir() {
                Status::Fresh
            } else {
                Status::Broken
            }
        }
        (InstallMode::Copy, EntryKind::Dir) => {
            let installed_changed = hash_directory(installed)? != record.installed_hash;
            let canonical_changed =
                !canonical.is_dir() || hash_directory(canonical)? != record.source_hash;
            match (installed_changed, canonical_changed) {
                (true, true) => Status::Conflict,
                (true, false) => Status::Drifted,
                (false, true) => Status::Stale,
                (false, false) => Status::Fresh,
            }
        }
        _ => Status::Drifted,
    })
}

fn inventory(
    root: &Path,
    file_hash: impl Fn(&Path) -> Result<String>,
) -> Result<BTreeMap<String, FileEntry<'static>>> {
    // As in hash_directory, ignore a named directory's entire subtree, but
    // keep walking a real directory named after an ignored file.
    let entries = WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .follow_root_links(false)
        .into_iter()
        .filter_entry(|entry| !IGNORED_DIRS.iter().any(|name| entry.file_name() == *name));

    let mut files = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            let path = error.path().unwrap_or(root).to_path_buf();
            Error::io(path, io::Error::from(error))
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .expect("entry is under the root");
        if is_ignored(relative) {
            continue;
        }
        let name = relative.to_str().ok_or_else(|| {
            Error::io(
                entry.path(),
                io::Error::new(io::ErrorKind::InvalidData, "file path is not valid UTF-8"),
            )
        })?;
        let name = name.replace(MAIN_SEPARATOR, "/");
        let path = entry.into_path();
        let hash = file_hash(&path)?;
        files.insert(
            name,
            FileEntry {
                source: FileSource::Disk(path),
                hash,
            },
        );
    }
    Ok(files)
}

enum PatchContents {
    Text(String),
    Binary,
    Large,
}

impl PatchContents {
    fn read(file: Option<&FileEntry<'_>>, normalize_lf: bool) -> Result<Self> {
        let Some(file) = file else {
            return Ok(Self::Text(String::new()));
        };
        let bytes = match &file.source {
            FileSource::Disk(path) => {
                let mut bytes = Vec::new();
                File::open(path)
                    .and_then(|file| file.take(MAX_PATCH_BYTES + 1).read_to_end(&mut bytes))
                    .map_err(|error| Error::io(path, error))?;
                bytes
            }
            FileSource::Bundled(bytes) if bytes.len() as u64 > MAX_PATCH_BYTES => {
                return Ok(Self::Large);
            }
            FileSource::Bundled(bytes) => bytes.to_vec(),
        };
        Ok(if bytes.len() as u64 > MAX_PATCH_BYTES {
            Self::Large
        } else if bytes.contains(&0) {
            Self::Binary
        } else {
            match String::from_utf8(bytes) {
                Ok(text) if normalize_lf => Self::Text(text.replace("\r\n", "\n")),
                Ok(text) => Self::Text(text),
                Err(_) => Self::Binary,
            }
        })
    }
}

fn append_patch(
    patch: &mut String,
    name: &str,
    source: Option<&FileEntry<'_>>,
    dest: Option<&FileEntry<'_>>,
    normalize_lf: bool,
) -> Result<()> {
    let before = PatchContents::read(source, normalize_lf)?;
    let after = PatchContents::read(dest, normalize_lf)?;
    let note = match (before, after) {
        (PatchContents::Large, _) | (_, PatchContents::Large) => "file exceeds 1 MiB",
        (PatchContents::Binary, _) | (_, PatchContents::Binary) => "binary file",
        (PatchContents::Text(before), PatchContents::Text(after)) => {
            if before.is_empty() && after.is_empty() {
                if source.is_none() {
                    "empty file added"
                } else {
                    "empty file removed"
                }
            } else {
                let old_name = patch_filename("a", name, source.is_some());
                let new_name = patch_filename("b", name, dest.is_some());
                let diff = TextDiff::from_lines(&before, &after);
                write!(
                    patch,
                    "{}",
                    diff.unified_diff().header(&old_name, &new_name)
                )
                .expect("writing to a String cannot fail");
                return Ok(());
            }
        }
    };
    writeln!(patch, "# {name}: {note}").expect("writing to a String cannot fail");
    Ok(())
}

fn patch_filename(prefix: &str, name: &str, exists: bool) -> String {
    if !exists {
        return "/dev/null".to_owned();
    }
    let path = format!("{prefix}/{name}");
    if path.chars().any(char::is_control) {
        format!("{path:?}")
    } else {
        path
    }
}
