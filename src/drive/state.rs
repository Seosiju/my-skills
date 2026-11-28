//! Machine-local install state. Stream B. Spec §8.3, decision D6.
//!
//! Reads every `state.json` written by v0.4.1 (schema 1). New fields are
//! optional; when they are missing, callers infer them from the filesystem.
//! Field order matches v0.4.1 `asdict` so diffs between versions stay small.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::drive::hosts;
use crate::drive::link::{self, EntryKind, LinkKind};
use crate::platform::paths;
use crate::registry::manifest::{self, CliOverrides, InstallMode, MANIFEST_FILE, Manifest};
use crate::{Error, Result};

#[path = "lock.rs"]
mod lock;

pub(crate) use lock::StateLock;

pub const SCHEMA_VERSION: i64 = 1;

const REQUIRED_RECORD_FIELDS: &[&str] = &[
    "destination",
    "host",
    "installed_at",
    "installed_hash",
    "mode",
    "skill",
    "source",
    "source_hash",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRecord {
    pub skill: String,
    pub host: String,
    pub mode: InstallMode,
    pub source: String,
    pub destination: String,
    pub source_hash: String,
    pub installed_hash: String,
    pub installed_at: String,
    #[serde(default = "default_source_type")]
    pub source_type: String,
    #[serde(default)]
    pub source_url: String,
    #[serde(default)]
    pub source_revision: String,
    /// New in v1. Absent for v0.4.1 records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_kind: Option<LinkKind>,
    /// New in v1. Why a link install fell back to copy (spec §4 I4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

fn default_source_type() -> String {
    "canonical".into()
}

impl InstallRecord {
    pub fn key(&self) -> (String, String) {
        (self.skill.clone(), self.host.clone())
    }

    pub(crate) fn belongs_to(&self, skills_root: &Path) -> bool {
        source_is_within(Path::new(&self.source), skills_root)
    }

    pub(crate) fn foreign_reason(&self) -> String {
        format!(
            "connection belongs to another registry ({})",
            paths::display_path(Path::new(&self.source))
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleReason {
    UnsupportedHost,
    MissingRegistry,
    MissingSourceAndDestination,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleCandidate {
    pub record: InstallRecord,
    pub reason: StaleReason,
    pub destination_exists: bool,
}

pub fn classify_stale(
    record: &InstallRecord,
    active_manifest: Option<&Manifest>,
) -> Option<StaleReason> {
    if let Some(active) = active_manifest.filter(|active| record.belongs_to(&active.skills_dir())) {
        return classify_owned(record, active);
    }

    let source = Path::new(&record.source);
    if let Some(parent) = source.parent() {
        for ancestor in parent.ancestors() {
            let candidate = ancestor.join(MANIFEST_FILE);
            match fs::metadata(&candidate) {
                Ok(meta) if meta.is_file() => {
                    match manifest::load_manifest(ancestor, &CliOverrides::default()) {
                        Err(_) => return None,
                        Ok(owner) if record.belongs_to(&owner.skills_dir()) => {
                            return classify_owned(record, &owner);
                        }
                        Ok(_) => {}
                    }
                }
                Ok(_) => {}
                Err(err)
                    if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(_) => return None,
            }
        }
    }

    // Existing sources may belong to a registry whose skills root sits elsewhere.
    match link::entry_kind(source) {
        Ok(EntryKind::Missing) if !hosts::is_known_host(&record.host) => {
            Some(StaleReason::UnsupportedHost)
        }
        Ok(EntryKind::Missing) => Some(StaleReason::MissingRegistry),
        Ok(_) | Err(_) => None,
    }
}

fn classify_owned(record: &InstallRecord, owner: &Manifest) -> Option<StaleReason> {
    if !hosts::is_known_host(&record.host) && !owner.targets.contains_key(&record.host) {
        return Some(StaleReason::UnsupportedHost);
    }
    if owner.skills.contains_key(&record.skill) {
        return None;
    }
    if matches!(
        link::entry_kind(Path::new(&record.source)),
        Ok(EntryKind::Missing)
    ) && matches!(
        link::entry_kind(Path::new(&record.destination)),
        Ok(EntryKind::Missing)
    ) {
        return Some(StaleReason::MissingSourceAndDestination);
    }
    None
}

/// A record's source is always `<skills root>/<name>`. Compare its parent,
/// not the source itself, so a skill directory that is a symlink into a
/// checkout elsewhere still belongs to the registry that lists it.
fn source_is_within(source: &Path, skills_root: &Path) -> bool {
    let Some(parent) = lexical_path(source).parent().map(Path::to_path_buf) else {
        return false;
    };
    ownership_path(&parent) == ownership_path(skills_root)
}

fn ownership_path(path: &Path) -> PathBuf {
    // A missing skill can still have a symlinked registry or skills root.
    // Resolve its existing ancestors before folding the missing suffix.
    let canonical = path.ancestors().find_map(|ancestor| {
        let canonical = fs::canonicalize(ancestor).ok()?;
        let suffix = path.strip_prefix(ancestor).ok()?;
        Some(canonical.join(suffix))
    });
    lexical_path(canonical.as_deref().unwrap_or(path))
}

fn lexical_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    let text = paths::display_path(path).to_lowercase();
    #[cfg(windows)]
    let path = Path::new(&text);

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) =>
            {
                normalized.pop();
            }
            Component::ParentDir if normalized.has_root() => {}
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub path: PathBuf,
    pub installs: BTreeMap<(String, String), InstallRecord>,
}

#[derive(Serialize)]
struct StateFile<'a> {
    schema_version: i64,
    installs: Vec<&'a InstallRecord>,
}

/// `paths::state_home()/my-skills/state.json`.
pub fn default_state_path() -> PathBuf {
    paths::state_home().join("my-skills").join("state.json")
}

impl State {
    /// Missing file -> empty state. Errors (as `Error::State`) mirror v0.4.1:
    /// newer schema, non-object record, missing required fields. Unknown
    /// record fields are ignored.
    pub fn load(path: Option<&Path>) -> Result<State> {
        let path = path.map_or_else(default_state_path, Path::to_owned);
        let mut state = Self {
            path,
            installs: BTreeMap::new(),
        };
        let path = &state.path;
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Ok(state),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(state),
            Err(error) => return Err(Error::io(path, error)),
        }

        let contents = fs::read(path).map_err(|error| Error::io(path, error))?;
        let data: Value = serde_json::from_slice(&contents)
            .map_err(|error| state_error(path, format_args!("contains invalid JSON: {error}")))?;
        let data = data
            .as_object()
            .ok_or_else(|| state_error(path, "must contain a JSON object"))?;
        if let Some(version) = data.get("schema_version") {
            let newer = match version {
                Value::Number(number) => number
                    .as_f64()
                    .map(|value| value.trunc() > SCHEMA_VERSION as f64),
                Value::String(value) => value
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .map(|value| value > SCHEMA_VERSION),
                Value::Bool(value) => Some(i64::from(*value) > SCHEMA_VERSION),
                _ => None,
            }
            .ok_or_else(|| {
                state_error(
                    path,
                    format_args!("has an invalid schema_version: {version}"),
                )
            })?;
            if newer {
                return Err(state_error(path, "was written by a newer my-skills"));
            }
        }

        let Some(installs) = data.get("installs") else {
            return Ok(state);
        };
        let installs = installs
            .as_array()
            .ok_or_else(|| state_error(path, "must contain an installs array"))?;
        for (index, raw) in installs.iter().enumerate() {
            let fields = raw.as_object().ok_or_else(|| {
                state_error(
                    path,
                    format_args!("contains a malformed install record at index {index}"),
                )
            })?;
            let missing: Vec<_> = REQUIRED_RECORD_FIELDS
                .iter()
                .copied()
                .filter(|field| !fields.contains_key(*field))
                .collect();
            if !missing.is_empty() {
                return Err(state_error(
                    path,
                    format_args!(
                        "install record at index {index} is missing required field(s): {}",
                        missing.join(", ")
                    ),
                ));
            }
            let record: InstallRecord = InstallRecord::deserialize(raw).map_err(|error| {
                state_error(
                    path,
                    format_args!("contains a malformed install record at index {index} ({error})"),
                )
            })?;
            state.installs.insert(record.key(), record);
        }
        Ok(state)
    }

    /// Atomic write: temp file in the same directory, then rename.
    /// Records sorted by (skill, host); JSON indented by 2 with a trailing
    /// newline, as v0.4.1 writes it.
    pub fn save(&self) -> Result<()> {
        let payload = StateFile {
            schema_version: SCHEMA_VERSION,
            installs: self.records().collect(),
        };
        let json = serde_json::to_string_pretty(&payload).map_err(|error| {
            Error::State(format!(
                "could not serialize state file {}: {error}",
                self.path.display()
            ))
        })?;
        let contents = python_json_bytes(&json);

        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|error| Error::io(parent, error))?;
        }
        let mut temp_path = self.path.as_os_str().to_owned();
        temp_path.push(".tmp");
        let temp_path = PathBuf::from(temp_path);

        // Reserve the sibling before writing so another writer's staging file is protected.
        let mut temp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|error| Error::io(&temp_path, error))?;
        let written = temp
            .write_all(contents.as_bytes())
            .and_then(|()| temp.sync_all());
        drop(temp);
        let result = written
            .map_err(|error| Error::io(&temp_path, error))
            .and_then(|()| {
                fs::rename(&temp_path, &self.path).map_err(|error| Error::io(&self.path, error))
            });
        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        result
    }

    pub fn get(&self, skill: &str, host: &str) -> Option<&InstallRecord> {
        self.installs.get(&(skill.to_string(), host.to_string()))
    }

    pub fn put(&mut self, record: InstallRecord) {
        self.installs.insert(record.key(), record);
    }

    pub fn remove(&mut self, skill: &str, host: &str) {
        self.installs.remove(&(skill.to_string(), host.to_string()));
    }

    pub fn records(&self) -> impl Iterator<Item = &InstallRecord> {
        self.installs.values()
    }
}

fn state_error(path: &Path, detail: impl std::fmt::Display) -> Error {
    let path = path.display();
    Error::State(format!(
        "state file {path} {detail}; upgrade the CLI, or move {path} aside and re-run install"
    ))
}

fn python_json_bytes(json: &str) -> String {
    // v0.4.1 uses json.dumps with ensure_ascii=True, including surrogate pairs.
    let mut escaped = String::with_capacity(json.len() + 1);
    for ch in json.chars() {
        if ch < '\u{7f}' {
            escaped.push(ch);
        } else {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                write!(escaped, "\\u{unit:04x}").expect("writing to a String cannot fail");
            }
        }
    }
    escaped.push('\n');
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ownership_includes_missing_skills_but_excludes_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let skills = temp.path().join("skills");
        fs::create_dir(&skills).unwrap();
        let missing = skills.join("unused/../alpha");

        assert!(source_is_within(&missing, &skills));
        assert!(!source_is_within(&skills, &skills));
        assert!(!source_is_within(
            &temp.path().join("skills-old/alpha"),
            &skills,
        ));
        assert!(!source_is_within(&skills.join("../alpha"), &skills));
    }

    #[cfg(windows)]
    #[test]
    fn ownership_matches_verbatim_windows_paths_case_insensitively() {
        let temp = tempfile::tempdir().unwrap();
        let skills = temp.path().join("skills");
        fs::create_dir(&skills).unwrap();
        let canonical = skills.canonicalize().unwrap();
        let source = canonical.join("ALPHA");
        let plain = paths::display_path(&canonical).to_uppercase();

        assert!(source.to_string_lossy().starts_with(r"\\?\"));
        assert!(!source.exists());
        assert!(source_is_within(&source, Path::new(&plain)));
        assert_eq!(
            lexical_path(Path::new(r"\\?\UNC\SERVER\SHARE\Skills\Alpha")),
            lexical_path(Path::new(r"\\server\share\skills\alpha")),
        );
    }

    #[cfg(unix)]
    #[test]
    fn ownership_resolves_symlinks_in_existing_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        let skills = temp.path().join("skills");
        let outside = temp.path().join("outside");
        let alias = temp.path().join("alias");
        fs::create_dir(&skills).unwrap();
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&skills, &alias).unwrap();
        std::os::unix::fs::symlink(&outside, skills.join("escape")).unwrap();

        assert!(source_is_within(&alias.join("missing"), &skills));
        assert!(!source_is_within(&skills.join("escape/missing"), &skills));
    }

    #[cfg(unix)]
    #[test]
    fn ownership_keeps_a_symlinked_skill_dir_in_its_registry() {
        let temp = tempfile::tempdir().unwrap();
        let skills = temp.path().join("skills");
        let checkout = temp.path().join("checkout");
        fs::create_dir(&skills).unwrap();
        fs::create_dir(&checkout).unwrap();
        std::os::unix::fs::symlink(&checkout, skills.join("alpha")).unwrap();

        assert!(source_is_within(&skills.join("alpha"), &skills));
    }

    #[cfg(windows)]
    #[test]
    fn ownership_keeps_a_junctioned_skill_dir_in_its_registry() {
        let temp = tempfile::tempdir().unwrap();
        let skills = temp.path().join("skills");
        let checkout = temp.path().join("checkout");
        fs::create_dir(&skills).unwrap();
        fs::create_dir(&checkout).unwrap();
        junction::create(&checkout, skills.join("alpha")).unwrap();

        assert!(source_is_within(&skills.join("alpha"), &skills));
    }
}
