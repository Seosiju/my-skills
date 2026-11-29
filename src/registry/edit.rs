//! Comment-preserving manifest edits (v0.4.1 manifest_edit.py). Stream H.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::check::frontmatter::python_whitespace;
use crate::check::validate::validate_name;
use crate::drive::link::{EntryKind, entry_kind};
use crate::{Error, Result};

pub fn set_skill_enabled(path: &Path, name: &str, enabled: bool) -> Result<()> {
    prepare_enabled(path, &[name], enabled)?.commit()
}

pub fn register_skill(path: &Path, name: &str, enabled: bool, hosts: &[String]) -> Result<()> {
    prepare_registration(path, name, Some(enabled), hosts)?.commit()
}

/// Prepared edits retain the old bytes so a failed share can restore the
/// manifest as well as the canonical skill.
pub(crate) struct ManifestEdit {
    path: PathBuf,
    before: String,
    after: String,
    _lock: Option<EditLock>,
}

// Hold the lock through the canonical swap and state save so two registry
// writers cannot publish conflicting edits or roll back each other's work.
pub(crate) struct EditLock(PathBuf);

impl EditLock {
    fn path(manifest: &Path) -> PathBuf {
        manifest.with_extension("toml.edit-lock")
    }

    pub(crate) fn check_available(manifest: &Path) -> Result<()> {
        let path = Self::path(manifest);
        match fs::symlink_metadata(&path) {
            Ok(_) => Err(Error::io(path, io::ErrorKind::AlreadyExists.into())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(Error::io(path, err)),
        }
    }

    pub(crate) fn acquire(manifest: &Path) -> Result<Self> {
        let path = Self::path(manifest);
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| Error::io(&path, err))?;
        Ok(Self(path))
    }
}

impl Drop for EditLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl ManifestEdit {
    pub(crate) fn commit(&self) -> Result<()> {
        self.replace(&self.before, &self.after)
    }

    pub(crate) fn rollback(&self) -> Result<()> {
        self.replace(&self.after, &self.before)
    }

    fn replace(&self, before: &str, after: &str) -> Result<()> {
        if before == after {
            return Ok(());
        }
        if entry_kind(&self.path)? != EntryKind::File {
            return Err(Error::Refused(format!(
                "manifest is not a regular file: {}",
                self.path.display()
            )));
        }
        let parent = self.path.parent().filter(|p| !p.as_os_str().is_empty());
        let mut temp = NamedTempFile::new_in(parent.unwrap_or(Path::new(".")))
            .map_err(|err| Error::io(&self.path, err))?;
        let io_error = |err| Error::io(&self.path, err);
        let permissions = fs::metadata(&self.path).map_err(io_error)?.permissions();
        temp.write_all(after.as_bytes()).map_err(io_error)?;
        temp.as_file()
            .set_permissions(permissions)
            .map_err(io_error)?;
        temp.as_file().sync_all().map_err(io_error)?;
        if read(&self.path)? != before {
            return Err(Error::Manifest(format!(
                "{} changed during the edit; re-run the command",
                self.path.display()
            )));
        }
        temp.persist(&self.path)
            .map_err(|err| io_error(err.error))?;
        Ok(())
    }
}

pub(crate) fn prepare_enabled(
    path: &Path,
    names: &[impl AsRef<str>],
    enabled: bool,
) -> Result<ManifestEdit> {
    prepare(path, |lines| {
        for name in names {
            let name = name.as_ref();
            let (start, end) = skill_section(lines, name)
                .ok_or_else(|| Error::Manifest(format!("unknown skill: {name}")))?;
            set_key(
                lines,
                start + 1,
                end,
                "enabled",
                format!("enabled = {enabled}"),
            );
        }
        Ok(true)
    })
}

/// Return the chosen enabled state. A local overlay can affect the displayed
/// state but isn't written back into the main manifest.
///
/// `enable`:
/// - `Some(true)` / `Some(false)`: explicitly set `enabled` for new or existing skills.
/// - `None`: register a new skill as `enabled = true`, or keep an existing section's
///   `enabled` value unchanged (`current`).
pub(crate) fn prepare_import(
    path: &Path,
    name: &str,
    enable: Option<bool>,
    current: bool,
    hosts: &[String],
    dry_run: bool,
) -> Result<(ManifestEdit, bool)> {
    let lock = if dry_run {
        // Report an edit already in progress without creating a lock or waiting.
        EditLock::check_available(path)?;
        None
    } else {
        Some(EditLock::acquire(path)?)
    };
    let mut enabled = enable.unwrap_or(true);
    let edit = prepare_locked(path, lock, |lines| {
        if let Some((start, end)) = skill_section(lines, name) {
            let Some(requested) = enable else {
                enabled = current;
                return Ok(false);
            };
            enabled = requested;
            set_key(
                lines,
                start + 1,
                end,
                "enabled",
                format!("enabled = {requested}"),
            );
        } else {
            let new_enabled = enable.unwrap_or(true);
            enabled = new_enabled;
            register(lines, name, Some(new_enabled), hosts)?;
        }
        Ok(true)
    })?;
    Ok((edit, enabled))
}

pub(crate) fn prepare_registration(
    path: &Path,
    name: &str,
    enabled: Option<bool>,
    hosts: &[String],
) -> Result<ManifestEdit> {
    let lock = EditLock::acquire(path)?;
    prepare_registration_locked(path, name, enabled, hosts, lock)
}

pub(crate) fn prepare_registration_locked(
    path: &Path,
    name: &str,
    enabled: Option<bool>,
    hosts: &[String],
    lock: EditLock,
) -> Result<ManifestEdit> {
    prepare_locked(path, Some(lock), |lines| {
        register(lines, name, enabled, hosts)?;
        Ok(true)
    })
}

/// Register a brand-new skill. Unlike `register`, `group` and
/// `hosts` are written only when given, and an existing section is refused.
pub(crate) fn prepare_new_skill(
    path: &Path,
    name: &str,
    group: Option<&str>,
    hosts: &[String],
    enabled: bool,
) -> Result<ManifestEdit> {
    // The caller holds the `EditLock` across the canonical write and any rollback.
    prepare_locked(path, None, |lines| {
        if let Some(error) = validate_name(name).first() {
            return Err(Error::Manifest(format!(
                "invalid skill name '{name}': {error}"
            )));
        }
        if skill_section(lines, name).is_some() {
            return Err(Error::Manifest(format!(
                "skill already exists: {name} is already registered"
            )));
        }
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(String::new());
        }
        lines.push(format!("[skills.{name}]"));
        lines.push(format!("enabled = {enabled}"));
        if let Some(group) = group {
            lines.push(format!("group = {}", toml_string(group)));
        }
        if !hosts.is_empty() {
            let hosts = hosts
                .iter()
                .map(|host| toml_string(host))
                .collect::<Vec<_>>();
            lines.push(format!("hosts = [{}]", hosts.join(", ")));
        }
        Ok(true)
    })
}

#[allow(dead_code)]
pub(crate) struct SeedMetadataUpdate<'a> {
    pub skill: &'a str,
    pub revision: &'a str,
    /// `Some(hash)` sets `source_hash = "<hash>"`; `None` removes any existing `source_hash` key.
    pub source_hash: Option<&'a str>,
}

/// Prepare a comment-preserving update of `source_type`, `source_revision`, and
/// `source_hash` for one or more skills in `my-skills.toml`. Pure (takes no lock):
/// callers acquire `EditLock` for real writes and may also invoke this unlocked
/// during `--dry-run` / planning to verify the manifest sections are editable.
#[allow(dead_code)]
pub(crate) fn prepare_seed_metadata_locked(
    path: &Path,
    updates: &[SeedMetadataUpdate<'_>],
) -> Result<ManifestEdit> {
    if entry_kind(path)? != EntryKind::File {
        return Err(Error::Refused(format!(
            "manifest is not a regular file: {}",
            path.display()
        )));
    }
    let edit = prepare_locked(path, None, |lines| {
        if updates.is_empty() {
            return Ok(false);
        }
        for update in updates {
            let (start, end) = skill_section(lines, update.skill).ok_or_else(|| {
                Error::Manifest(format!(
                    "manifest section [skills.{}] could not be edited in {}",
                    update.skill,
                    path.display()
                ))
            })?;
            set_key_in_section(
                lines,
                start + 1,
                end,
                "source_type",
                format!("source_type = {}", toml_string("builtin-seed")),
            );
            let (start, end) =
                skill_section(lines, update.skill).expect("skill section still exists");
            set_key_in_section(
                lines,
                start + 1,
                end,
                "source_revision",
                format!("source_revision = {}", toml_string(update.revision)),
            );
            let (start, end) =
                skill_section(lines, update.skill).expect("skill section still exists");
            match update.source_hash {
                Some(hash) => set_key_in_section(
                    lines,
                    start + 1,
                    end,
                    "source_hash",
                    format!("source_hash = {}", toml_string(hash)),
                ),
                None => remove_key(lines, start + 1, end, "source_hash"),
            }
        }
        Ok(true)
    })?;
    if !updates.is_empty() {
        verify_seed_metadata_edit(path, &edit.before, &edit.after, updates)?;
    }
    Ok(edit)
}

fn verify_seed_metadata_edit(
    path: &Path,
    before: &str,
    after: &str,
    updates: &[SeedMetadataUpdate<'_>],
) -> Result<()> {
    let before_table: toml::Table = toml::from_str(before)
        .map_err(|err| Error::Manifest(format!("invalid manifest {}: {err}", path.display())))?;
    let after_table: toml::Table = toml::from_str(after)
        .map_err(|err| Error::Manifest(format!("invalid edit to {}: {err}", path.display())))?;
    let before_skills = before_table.get("skills").and_then(toml::Value::as_table);
    let after_skills = after_table
        .get("skills")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| {
            Error::Manifest(format!(
                "edited manifest {} is missing [skills]",
                path.display()
            ))
        })?;
    for update in updates {
        let before_skill = before_skills
            .and_then(|skills| skills.get(update.skill))
            .and_then(toml::Value::as_table)
            .ok_or_else(|| {
                Error::Manifest(format!(
                    "manifest section [skills.{}] missing before edit in {}",
                    update.skill,
                    path.display()
                ))
            })?;
        let skill = after_skills
            .get(update.skill)
            .and_then(toml::Value::as_table)
            .ok_or_else(|| {
                Error::Manifest(format!(
                    "manifest section [skills.{}] missing after edit in {}",
                    update.skill,
                    path.display()
                ))
            })?;
        let hash_ok = match update.source_hash {
            Some(expected) => {
                skill.get("source_hash").and_then(toml::Value::as_str) == Some(expected)
            }
            None => !skill.contains_key("source_hash"),
        };
        if skill.get("source_type").and_then(toml::Value::as_str) != Some("builtin-seed")
            || skill.get("source_revision").and_then(toml::Value::as_str) != Some(update.revision)
            || !hash_ok
        {
            return Err(Error::Manifest(format!(
                "manifest section [skills.{}] did not receive expected seed metadata in {}",
                update.skill,
                path.display()
            )));
        }
        let is_seed_meta =
            |key: &str| matches!(key, "source_type" | "source_revision" | "source_hash");
        for (key, value) in before_skill {
            if !is_seed_meta(key)
                && !skill
                    .get(key)
                    .is_some_and(|after_value| toml_values_equal(value, after_value))
            {
                return Err(Error::Manifest(format!(
                    "unexpected manifest edit to [skills.{}].{key} in {}",
                    update.skill,
                    path.display()
                )));
            }
        }
        for (key, value) in skill {
            if !is_seed_meta(key)
                && !before_skill
                    .get(key)
                    .is_some_and(|before_value| toml_values_equal(before_value, value))
            {
                return Err(Error::Manifest(format!(
                    "unexpected manifest edit to [skills.{}].{key} in {}",
                    update.skill,
                    path.display()
                )));
            }
        }
    }
    if before_table.len() != after_table.len() {
        return Err(Error::Manifest(format!(
            "unexpected top-level manifest change in {}",
            path.display()
        )));
    }
    for (key, value) in &after_table {
        if key != "skills"
            && !before_table
                .get(key)
                .is_some_and(|before_value| toml_values_equal(before_value, value))
        {
            return Err(Error::Manifest(format!(
                "unexpected manifest edit to [{key}] in {}",
                path.display()
            )));
        }
    }
    if before_skills.map(toml::Table::len) != Some(after_skills.len()) {
        return Err(Error::Manifest(format!(
            "unexpected change to [skills] tables in {}",
            path.display()
        )));
    }
    for (name, value) in after_skills {
        if !updates.iter().any(|update| update.skill == name)
            && !before_skills
                .and_then(|skills| skills.get(name))
                .is_some_and(|before_value| toml_values_equal(before_value, value))
        {
            return Err(Error::Manifest(format!(
                "unexpected manifest edit to [skills.{name}] in {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn toml_values_equal(left: &toml::Value, right: &toml::Value) -> bool {
    match (left, right) {
        (toml::Value::Float(a), toml::Value::Float(b)) => a.to_bits() == b.to_bits(),
        (toml::Value::Array(a), toml::Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| toml_values_equal(x, y))
        }
        (toml::Value::Table(a), toml::Value::Table(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|bv| toml_values_equal(v, bv)))
        }
        _ => left == right,
    }
}

fn register(
    lines: &mut Vec<String>,
    name: &str,
    enabled: Option<bool>,
    hosts: &[String],
) -> Result<()> {
    if let Some(error) = validate_name(name).first() {
        return Err(Error::Manifest(format!(
            "invalid skill name '{name}': {error}"
        )));
    }
    let hosts = hosts
        .iter()
        .map(|host| toml_string(host))
        .collect::<Vec<_>>();
    let hosts = format!("hosts = [{}]", hosts.join(", "));
    if let Some((start, end)) = skill_section(lines, name) {
        if let Some(enabled) = enabled {
            set_key(
                lines,
                start + 1,
                end,
                "enabled",
                format!("enabled = {enabled}"),
            );
        }
        // v0.4.1 reuses the original end, even when adding both keys.
        set_key(lines, start + 1, end, "hosts", hosts);
    } else {
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(String::new());
        }
        let enabled = format!("enabled = {}", enabled.unwrap_or(true));
        lines.extend([format!("[skills.{name}]"), enabled, hosts]);
    }
    Ok(())
}

fn prep_lines(text: &str) -> Vec<String> {
    text.replace("\r\n", "\n")
        .split_terminator(|c| {
            matches!(
                c,
                '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}'
                    ..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
            )
        })
        .map(str::to_owned)
        .collect()
}

fn prepare(
    path: &Path,
    edit: impl FnOnce(&mut Vec<String>) -> Result<bool>,
) -> Result<ManifestEdit> {
    prepare_locked(path, Some(EditLock::acquire(path)?), edit)
}

fn prepare_locked(
    path: &Path,
    lock: Option<EditLock>,
    edit: impl FnOnce(&mut Vec<String>) -> Result<bool>,
) -> Result<ManifestEdit> {
    let before = read(path)?;
    let mut lines = prep_lines(&before);
    let after = if edit(&mut lines)? {
        let joined = lines.join("\n");
        let normalized = format!("{}\n", joined.trim_end_matches(python_whitespace));
        // A section syntax that the legacy line matcher cannot edit must
        // never leave the caller with an invalid registry configuration.
        toml::from_str::<toml::Table>(&normalized)
            .map_err(|err| Error::Manifest(format!("invalid edit to {}: {err}", path.display())))?;
        native_text(&normalized)
    } else {
        before.clone()
    };
    Ok(ManifestEdit {
        path: path.into(),
        before,
        after,
        _lock: lock,
    })
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(|err| Error::io(path, err))
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_basic = false;
    let mut in_literal = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_basic {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_basic = false;
            }
        } else if in_literal {
            if ch == '\'' {
                in_literal = false;
            }
        } else {
            match ch {
                '"' => in_basic = true,
                '\'' => in_literal = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

/// Returns a boolean per line indicating whether the line begins outside any
/// TOML multiline string (`"""..."""` or `'''...'''`).
fn lines_outside_multiline(lines: &[String]) -> Vec<bool> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Multiline {
        Basic,
        Literal,
    }
    let mut state: Option<Multiline> = None;
    let mut outside = Vec::with_capacity(lines.len());
    for line in lines {
        outside.push(state.is_none());
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut in_single_basic = false;
        let mut in_single_literal = false;
        while i < bytes.len() {
            match state {
                Some(Multiline::Basic) => {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i..].starts_with(b"\"\"\"") {
                        // In TOML, up to two extra quotes can immediately precede the closing """.
                        let mut q = i;
                        while q < bytes.len() && bytes[q] == b'"' {
                            q += 1;
                        }
                        state = None;
                        i = q;
                    } else {
                        i += 1;
                    }
                }
                Some(Multiline::Literal) => {
                    if bytes[i..].starts_with(b"'''") {
                        let mut q = i;
                        while q < bytes.len() && bytes[q] == b'\'' {
                            q += 1;
                        }
                        state = None;
                        i = q;
                    } else {
                        i += 1;
                    }
                }
                None if in_single_basic => {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        in_single_basic = false;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                None if in_single_literal => {
                    if bytes[i] == b'\'' {
                        in_single_literal = false;
                    }
                    i += 1;
                }
                None => {
                    if bytes[i] == b'#' {
                        break;
                    } else if bytes[i..].starts_with(b"\"\"\"") {
                        state = Some(Multiline::Basic);
                        i += 3;
                    } else if bytes[i..].starts_with(b"'''") {
                        state = Some(Multiline::Literal);
                        i += 3;
                    } else if bytes[i] == b'"' {
                        in_single_basic = true;
                        i += 1;
                    } else if bytes[i] == b'\'' {
                        in_single_literal = true;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
            }
        }
    }
    outside
}

fn skill_section(lines: &[String], name: &str) -> Option<(usize, usize)> {
    let target = format!("skills.{name}");
    let outside = lines_outside_multiline(lines);
    let mut headers = lines.iter().enumerate().filter_map(|(index, line)| {
        if !outside[index] {
            return None;
        }
        let inner = strip_toml_comment(line)
            .trim_matches(python_whitespace)
            .strip_prefix('[')?
            .strip_suffix(']')?;
        (!inner.is_empty() && !inner.contains(']')).then_some((index, inner))
    });
    let (start, _) = headers.find(|(_, header)| *header == target)?;
    Some((start, headers.next().map_or(lines.len(), |(end, _)| end)))
}

fn set_key(lines: &mut Vec<String>, start: usize, end: usize, key: &str, value: String) {
    let outside = lines_outside_multiline(lines);
    let is_key = |index: usize, line: &String| {
        outside[index]
            && line
                .trim_start_matches(python_whitespace)
                .strip_prefix(key)
                .is_some_and(|rest| rest.trim_start_matches(python_whitespace).starts_with('='))
    };
    if let Some(index) = (start..end).find(|&index| is_key(index, &lines[index])) {
        lines[index] = value;
    } else {
        lines.insert(end, value);
    }
}

/// Like `set_key`, but when adding a new key, inserts it immediately after the
/// last non-blank, non-comment line of the section (never inside a multiline
/// value) so trailing blank lines and comments belonging to the next section
/// stay untouched.
#[allow(dead_code)]
fn set_key_in_section(lines: &mut Vec<String>, start: usize, end: usize, key: &str, value: String) {
    let outside = lines_outside_multiline(lines);
    let is_key = |index: usize, line: &String| {
        outside[index]
            && line
                .trim_start_matches(python_whitespace)
                .strip_prefix(key)
                .is_some_and(|rest| rest.trim_start_matches(python_whitespace).starts_with('='))
    };
    if let Some(index) = (start..end).find(|&index| is_key(index, &lines[index])) {
        lines[index] = value;
        return;
    }
    let insert_at = (start..end)
        .rfind(|&index| {
            if !outside[index] {
                return true;
            }
            let trimmed = lines[index].trim_matches(python_whitespace);
            !trimmed.is_empty() && !trimmed.starts_with('#')
        })
        .map_or(start, |index| index + 1);
    lines.insert(insert_at, value);
}

#[allow(dead_code)]
fn remove_key(lines: &mut Vec<String>, start: usize, end: usize, key: &str) {
    let outside = lines_outside_multiline(lines);
    let is_key = |index: usize, line: &String| {
        outside[index]
            && line
                .trim_start_matches(python_whitespace)
                .strip_prefix(key)
                .is_some_and(|rest| rest.trim_start_matches(python_whitespace).starts_with('='))
    };
    if let Some(index) = (start..end).find(|&index| is_key(index, &lines[index])) {
        lines.remove(index);
    }
}

fn toml_string(value: &str) -> String {
    // TOML uses Unicode escapes rather than JSON's short escapes for these
    // characters, and accepts Unicode scalars directly (including non-BMP).
    let json = serde_json::to_string(value).expect("a string is serializable");
    let mut escaped = String::new();
    for ch in json.chars() {
        match u32::from(ch) {
            0..=0x7e => escaped.push(ch),
            code @ 0x7f..=0xffff => write!(escaped, "\\u{code:04x}").unwrap(),
            code => write!(escaped, "\\U{code:08x}").unwrap(),
        }
    }
    escaped
}

pub(crate) fn native_text(text: &str) -> String {
    if cfg!(windows) {
        text.replace('\n', "\r\n")
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_metadata_edit_respects_commented_next_section_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("my-skills.toml");
        fs::write(
            &path,
            "schema_version = 1\nskills_root = \"skills\"\n\n\
             [skills.my-skills]\nenabled = true\n\n\
             [skills.another] # next table\nenabled = true\n",
        )
        .unwrap();

        let edit = prepare_seed_metadata_locked(
            &path,
            &[SeedMetadataUpdate {
                skill: "my-skills",
                revision: "1.5.4",
                source_hash: Some("sha256:abc"),
            }],
        )
        .unwrap();
        edit.commit().unwrap();

        let table: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let skills = table["skills"].as_table().unwrap();
        let my_skills = skills["my-skills"].as_table().unwrap();
        assert_eq!(my_skills["source_type"].as_str(), Some("builtin-seed"));
        assert_eq!(my_skills["source_revision"].as_str(), Some("1.5.4"));
        assert_eq!(my_skills["source_hash"].as_str(), Some("sha256:abc"));
        let another = skills["another"].as_table().unwrap();
        assert!(!another.contains_key("source_type"));
        assert!(!another.contains_key("source_revision"));
        assert!(!another.contains_key("source_hash"));
    }

    #[test]
    fn seed_metadata_and_enabled_edits_ignore_multiline_string_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("my-skills.toml");
        fs::write(
            &path,
            "schema_version = 1\nskills_root = \"skills\"\n\n\
             [skills.my-skills]\n\
             note = \"\"\"\n\
             [skills.fake] # example\n\
             source_type = \"keep-this-user-text\"\n\
             \"\"\"\n\
             enabled = true\n\
             source_type = \"builtin-seed\"\n",
        )
        .unwrap();

        // Both seed metadata edits and enable/disable must ignore lines inside
        // multiline strings and preserve the user's note untouched.
        let edit = prepare_seed_metadata_locked(
            &path,
            &[SeedMetadataUpdate {
                skill: "my-skills",
                revision: "1.5.4",
                source_hash: Some("sha256:abc"),
            }],
        )
        .unwrap();
        edit.commit().unwrap();
        set_skill_enabled(&path, "my-skills", false).unwrap();

        let table: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let my_skills = table["skills"]["my-skills"].as_table().unwrap();
        assert_eq!(my_skills["enabled"].as_bool(), Some(false));
        assert_eq!(
            my_skills["note"].as_str(),
            Some("[skills.fake] # example\nsource_type = \"keep-this-user-text\"\n")
        );
        assert_eq!(my_skills["source_type"].as_str(), Some("builtin-seed"));
        assert_eq!(my_skills["source_revision"].as_str(), Some("1.5.4"));
        assert_eq!(my_skills["source_hash"].as_str(), Some("sha256:abc"));
    }

    #[cfg(unix)]
    #[test]
    fn seed_metadata_preflight_rejects_symlinked_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.toml");
        let link = dir.path().join("my-skills.toml");
        fs::write(
            &real,
            "schema_version = 1\nskills_root = \"skills\"\n\n[skills.my-skills]\nenabled = true\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let err = prepare_seed_metadata_locked(
            &link,
            &[SeedMetadataUpdate {
                skill: "my-skills",
                revision: "1.5.4",
                source_hash: Some("sha256:abc"),
            }],
        )
        .err()
        .expect("symlinked manifest must fail preflight");
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }
}
