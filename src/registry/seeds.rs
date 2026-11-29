//! Build-time seed files and the v0.4.1 registry scaffold. Stream H.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::process::{Command, Stdio};

use include_dir::File;
use serde::Serialize;
use tempfile::NamedTempFile;
use walkdir::WalkDir;

use crate::drive::hash;
use crate::drive::ignore::{IGNORED_DIRS, is_ignored};
use crate::drive::link::{EntryKind, entry_kind};
use crate::registry::catalog::display_path;
use crate::registry::edit::native_text;
use crate::registry::manifest::{MANIFEST_FILE, Manifest, Skill};
use crate::{
    Error, Result, drive::hosts, platform::paths, registry::import, registry::manifest,
    registry::root,
};

const SEED_SKILLS: [(&str, bool); 2] = [("cli-inventory", true), ("my-skills", true)];
const SEED_HOSTS: &str = r#"["claude", "codex", "agy"]"#;
// Record the package version that supplied the embedded seeds.
const SEED_REVISION: &str = env!("CARGO_PKG_VERSION");

/// Explicit `source_hash` marker written by `my-skills seed update --keep-local`
/// so future upgrades never silently overwrite a deliberately kept seed even if
/// its bytes match a historical clean seed hash.
pub(crate) const KEEP_LOCAL_MARKER: &str = "keep-local";

/// Verified LF-normalized hashes of unmodified built-in seeds shipped in
/// v1.4.0..=v1.5.3 (prior to `source_hash` tracking in v1.5.4). Registries
/// seeded by the Python v0.4.x line are deliberately treated as unverified.
const KNOWN_CLEAN_SEED_HASHES: &[(&str, &str)] = &[
    // v1.4.0, v1.4.1, v1.4.2, v1.5.0
    (
        "cli-inventory",
        "sha256:ae5d0c4ad1e5dd3bca51a10e46523e8eb3e14052bc373b5151fd31caa9bd6662",
    ),
    // v1.4.0
    (
        "my-skills",
        "sha256:283f4825b0367aa7e37d9299f005444f731935cb42e0f37fad2f7c5b3a52df4e",
    ),
    // v1.4.1, v1.4.2
    (
        "my-skills",
        "sha256:032f22fd9e51b80339458cfbf1bd72b3b52e36bca082a32e897242adf4091ad3",
    ),
    // v1.5.0, v1.5.1
    (
        "my-skills",
        "sha256:b79647368e10c4e5cc5d4afcacb8d59928d925b24179eb7652c841a0ba934e17",
    ),
    // v1.5.1, v1.5.2, v1.5.3
    (
        "cli-inventory",
        "sha256:8f95a66c3bc3e35d755431082fb7692ce6e555100b9e106f2e47bb5038b5c250",
    ),
    // v1.5.2
    (
        "my-skills",
        "sha256:ab0200e0d2e869caa8bbde3445282daf20c9f882f652831bcc129a60e34931f7",
    ),
    // v1.5.3
    (
        "my-skills",
        "sha256:e6f91bbfee317e96900cdb477c496f295c76bd72006fb79f601ee4311561db35",
    ),
];

macro_rules! seed_file {
    ($path:literal) => {
        File::new(
            $path,
            include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/skills/", $path)),
        )
    };
}

// Match the Python 0.4.x wheel's force-include list. Embedding the entire skills/ tree
// would put untracked machine-local files into the binary.
const SEED_FILES: [File<'static>; 7] = [
    seed_file!("cli-inventory/SKILL.md"),
    seed_file!("cli-inventory/references/inventory-schema.md"),
    seed_file!("cli-inventory/scripts/scan_tools.py"),
    seed_file!("my-skills/SKILL.md"),
    seed_file!("my-skills/references/commands.md"),
    seed_file!("my-skills/references/hosts.md"),
    seed_file!("my-skills/references/setup.md"),
];

pub(crate) fn is_builtin_seed(name: &str) -> bool {
    SEED_SKILLS.iter().any(|(seed, _)| *seed == name)
}

pub(crate) fn is_registered_builtin_seed(skill: &Skill) -> bool {
    is_builtin_seed(&skill.name)
        && (skill.main_source_type.is_empty() || skill.main_source_type == "builtin-seed")
}

pub(crate) fn is_keep_local(source_hash: &str) -> bool {
    source_hash == KEEP_LOCAL_MARKER
        || source_hash
            .strip_prefix(KEEP_LOCAL_MARKER)
            .is_some_and(|rest| rest.starts_with(':'))
}

pub(crate) fn is_known_clean_hash(name: &str, hash: &str) -> bool {
    KNOWN_CLEAN_SEED_HASHES
        .iter()
        .any(|(seed, known)| *seed == name && *known == hash)
}

pub(crate) fn bundled_revision() -> &'static str {
    SEED_REVISION
}

pub(crate) fn bundled_entries(name: &str) -> Vec<(&'static str, &'static [u8])> {
    if !is_builtin_seed(name) {
        return Vec::new();
    }
    let prefix = format!("{name}/");
    SEED_FILES
        .iter()
        .filter_map(|file| {
            let path = file.path().to_str().expect("embedded seed path is UTF-8");
            path.strip_prefix(&prefix)
                .map(|relative| (relative, file.contents()))
        })
        .collect()
}

pub(crate) fn embedded_seed_hash(name: &str) -> Option<String> {
    if !is_builtin_seed(name) {
        return None;
    }
    Some(hash::hash_entries(bundled_entries(name)))
}

pub(crate) fn write_seed_to_dir(name: &str, dir: &Path) -> Result<()> {
    for (relative, contents) in bundled_entries(name) {
        let path = dir.join(relative);
        let parent = path.parent().expect("seed files have a parent");
        fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
        fs::write(&path, contents).map_err(|err| Error::io(&path, err))?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SeedFreshness {
    Current,
    Outdated,
    Customized,
    Missing,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SeedStatus {
    pub skill: String,
    pub status: SeedFreshness,
    pub installed_revision: Option<String>,
    pub bundled_revision: &'static str,
    pub installed_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_hash_lf: Option<String>,
    pub bundled_hash: String,
    pub locally_modified: Option<bool>,
    pub can_update_cleanly: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Entries inside a seed directory that `hash_directory` does not cover
/// (symlinks, nested `.git`, non-benign ignored dirs like `.omc`, non-regular
/// files, or unexpected empty directories). Benign OS/runtime caches
/// (`.DS_Store` and regular `*.pyc`/`*.pyo` files directly inside `__pycache__`)
/// are excluded.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct UntrackedEntries {
    pub has_nested_git: bool,
    pub paths: Vec<String>,
}

impl UntrackedEntries {
    pub(crate) fn is_empty(&self) -> bool {
        !self.has_nested_git && self.paths.is_empty()
    }
}

fn is_git_entry_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|n| n.eq_ignore_ascii_case(".git"))
}

fn is_non_benign_ignored_dir_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| {
        n != "__pycache__" && !n.eq_ignore_ascii_case(".git") && IGNORED_DIRS.contains(&n)
    })
}

fn has_non_benign_ignored_ancestor(rel: &Path) -> bool {
    rel.parent().is_some_and(|parent| {
        parent.components().any(|component| match component {
            std::path::Component::Normal(part) => is_non_benign_ignored_dir_name(part),
            _ => false,
        })
    })
}

fn has_pycache_ancestor(rel: &Path) -> bool {
    rel.parent().is_some_and(|parent| {
        parent.components().any(|component| match component {
            std::path::Component::Normal(part) => part == "__pycache__",
            _ => false,
        })
    })
}

fn is_benign_cache_file(rel: &Path) -> bool {
    let Some(name) = rel.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if name == ".DS_Store" {
        return true;
    }
    let directly_in_pycache = rel
        .parent()
        .and_then(|parent| parent.file_name())
        .is_some_and(|dir| dir == "__pycache__");
    directly_in_pycache && (name.ends_with(".pyc") || name.ends_with(".pyo"))
}

pub(crate) fn find_untracked_entries(root: &Path, skill_name: &str) -> Result<UntrackedEntries> {
    let mut allowed_dirs = BTreeSet::new();
    for (relative, _) in bundled_entries(skill_name) {
        let mut cursor = Path::new(relative).parent();
        while let Some(dir) = cursor.filter(|d| !d.as_os_str().is_empty()) {
            allowed_dirs.insert(dir.to_string_lossy().replace('\\', "/"));
            cursor = dir.parent();
        }
    }

    let mut result = UntrackedEntries::default();
    let mut iter = WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .follow_root_links(false)
        .into_iter();
    while let Some(entry) = iter.next() {
        let entry = entry.map_err(|err| {
            let path = err.path().unwrap_or(root).to_path_buf();
            let source = err
                .into_io_error()
                .unwrap_or_else(|| io::Error::other("filesystem loop while walking directory"));
            Error::io(path, source)
        })?;
        let rel = entry
            .path()
            .strip_prefix(root)
            .expect("walkdir entry is under root");
        let rel_str = rel
            .to_str()
            .map(|text| {
                if MAIN_SEPARATOR == '/' {
                    text.to_owned()
                } else {
                    text.replace(MAIN_SEPARATOR, "/")
                }
            })
            .unwrap_or_else(|| rel.to_string_lossy().into_owned());
        let file_type = entry.file_type();
        let name = entry.file_name();

        if is_git_entry_name(name) {
            result.has_nested_git = true;
            result.paths.push(rel_str);
            if file_type.is_dir() {
                iter.skip_current_dir();
            }
            continue;
        }
        // Inside an already-recorded non-benign ignored dir (e.g. `.omc`), keep
        // descending only to catch nested `.git` metadata above.
        if has_non_benign_ignored_ancestor(rel) {
            continue;
        }
        if file_type.is_symlink() {
            result.paths.push(rel_str);
            continue;
        }
        if file_type.is_dir() {
            if name == "__pycache__" {
                if has_pycache_ancestor(rel) {
                    result.paths.push(rel_str);
                }
                // Always descend into `__pycache__` to inspect for `.git`,
                // symlinks, or non-bytecode files.
                continue;
            }
            if is_non_benign_ignored_dir_name(name) {
                result.paths.push(rel_str);
                // Do not prune: scan inside for nested `.git`.
                continue;
            }
            if has_pycache_ancestor(rel) {
                result.paths.push(rel_str);
                continue;
            }
            // Empty directories not expected by the bundled seed layout are untracked.
            if !allowed_dirs.contains(&rel_str)
                && fs::read_dir(entry.path())
                    .map_err(|err| Error::io(entry.path(), err))?
                    .next()
                    .is_none()
            {
                result.paths.push(rel_str);
            }
            continue;
        }
        if !file_type.is_file() {
            result.paths.push(rel_str);
            continue;
        }
        if is_ignored(rel) && !is_benign_cache_file(rel) {
            result.paths.push(rel_str);
        }
    }
    result.paths.sort();
    result.paths.dedup();
    Ok(result)
}

pub(crate) fn inspect_seeds(manifest: &Manifest) -> Vec<SeedStatus> {
    manifest
        .skills
        .values()
        .filter(|skill| is_registered_builtin_seed(skill))
        .filter_map(|skill| inspect_seed(manifest, skill))
        .collect()
}

pub(crate) fn inspect_seed(manifest: &Manifest, skill: &Skill) -> Option<SeedStatus> {
    let bundled_hash = embedded_seed_hash(&skill.name)?;
    let installed_revision =
        (!skill.main_source_revision.is_empty()).then(|| skill.main_source_revision.clone());
    let bundled_revision = bundled_revision();
    let mut report = SeedStatus {
        skill: skill.name.clone(),
        status: SeedFreshness::Missing,
        installed_revision,
        bundled_revision,
        installed_hash: None,
        installed_hash_lf: None,
        bundled_hash,
        locally_modified: None,
        can_update_cleanly: false,
        error: None,
    };
    let skill_dir = manifest.skill_dir(&skill.name);
    let (resolved, is_symlink) = match entry_kind(&skill_dir) {
        Ok(EntryKind::Missing | EntryKind::File) => return Some(report),
        Ok(EntryKind::Dir) => (skill_dir, false),
        Ok(EntryKind::Link(_)) => match fs::canonicalize(&skill_dir) {
            Ok(resolved) if resolved.is_dir() => (resolved, true),
            _ => return Some(report),
        },
        Err(err) => return Some(report.with_error(&err)),
    };
    let raw_hash = match hash::hash_directory(&resolved) {
        Ok(raw_hash) => raw_hash,
        Err(err) => return Some(report.with_error(&err)),
    };
    let lf_hash = if raw_hash == report.bundled_hash {
        raw_hash.clone()
    } else {
        match hash::hash_directory_lf(&resolved) {
            Ok(lf_hash) => lf_hash,
            Err(err) => return Some(report.with_error(&err)),
        }
    };
    let lf_differs = lf_hash != raw_hash;
    if raw_hash == report.bundled_hash || lf_hash == report.bundled_hash {
        report.status = SeedFreshness::Current;
        report.installed_hash = Some(lf_hash.clone());
        report.installed_hash_lf = lf_differs.then_some(lf_hash);
        report.locally_modified = Some(false);
        return Some(report);
    }

    report.installed_hash = Some(raw_hash.clone());
    report.installed_hash_lf = lf_differs.then(|| lf_hash.clone());

    if is_keep_local(&skill.main_source_hash) {
        report.locally_modified = Some(true);
        report.status = if report.installed_revision.as_deref() == Some(bundled_revision) {
            SeedFreshness::Customized
        } else {
            SeedFreshness::Outdated
        };
        return Some(report);
    }

    let recorded = (!skill.main_source_hash.is_empty()).then_some(skill.main_source_hash.as_str());
    let matches_recorded = recorded.is_some_and(|h| h == raw_hash || h == lf_hash);
    let matches_known_clean =
        is_known_clean_hash(&skill.name, &raw_hash) || is_known_clean_hash(&skill.name, &lf_hash);
    if matches_recorded || matches_known_clean {
        let untracked = match find_untracked_entries(&resolved, &skill.name) {
            Ok(untracked) => untracked,
            Err(err) => return Some(report.with_error(&err)),
        };
        report.status = SeedFreshness::Outdated;
        report.locally_modified = Some(false);
        report.can_update_cleanly =
            !is_symlink && untracked.is_empty() && !skill.has_local_seed_override;
        return Some(report);
    }

    if report.installed_revision.as_deref() == Some(bundled_revision) {
        report.status = SeedFreshness::Customized;
        report.locally_modified = Some(true);
    } else {
        report.status = SeedFreshness::Outdated;
        report.locally_modified = recorded.map(|_| true);
    }
    Some(report)
}

impl SeedStatus {
    fn with_error(mut self, err: &Error) -> Self {
        self.status = SeedFreshness::Error;
        self.error = Some(err.to_string());
        self
    }

    pub(crate) fn print_line(&self) {
        let bundled = self.bundled_revision;
        let status = match self.status {
            SeedFreshness::Current => format!("current ({bundled})"),
            SeedFreshness::Outdated => match &self.installed_revision {
                Some(rev) => {
                    format!("outdated (installed at {rev}; differs from bundled {bundled})")
                }
                None => format!("outdated (differs from bundled {bundled})"),
            },
            SeedFreshness::Customized => format!("customized ({bundled}; edited locally)"),
            SeedFreshness::Missing => "missing (expected directory under skills/)".into(),
            SeedFreshness::Error => {
                format!("error ({})", self.error.as_deref().unwrap_or_default())
            }
        };
        println!("  {:13}  {status}", self.skill);
    }
}

pub(crate) fn print_seed_section(seeds: &[SeedStatus], leading_blank: bool, include_hint: bool) {
    if leading_blank {
        println!("\nSeeds:");
    } else {
        println!("Seeds:");
    }
    for seed in seeds {
        seed.print_line();
    }
    if include_hint
        && seeds.iter().any(|seed| {
            matches!(
                seed.status,
                SeedFreshness::Outdated | SeedFreshness::Missing
            )
        })
    {
        println!(
            "  hint: run 'my-skills seed diff <skill> --patch' or 'my-skills seed update --dry-run'"
        );
    }
}

const DEFAULT_REGISTRY: &str = "~/my-agent-skills";
const README_TITLE: &str = "Private Agent Skill Registry";
const INITIAL_COMMIT_PATHS: [&str; 3] = [".gitignore", "README.md", MANIFEST_FILE];

const MANIFEST: &str = r#"schema_version = 1
skills_root = "skills"

[defaults]
install_mode = "link"
collision = "error"
verify_after_install = true

[targets.claude]
enabled = true
scope = "user"
path = "~/.claude/skills"

[targets.codex]
enabled = true
scope = "user"
path = "~/.agents/skills"

[targets.agy]
enabled = false
scope = "user"
path = "~/.gemini/config/skills"
"#;

const GITIGNORE: &str =
    "my-skills.local.toml\nlocal/\n.omc/\n.omo/\n.omx/\n.DS_Store\n__pycache__/\n*.pyc\n";

const README_BODY: &str = r#"This repository is your canonical source for private Agent Skills.

Install the public Rust `my-skills` CLI using the release installer for your
platform. See the [tool repo README](https://github.com/Seosiju/my-skills/tree/main#install-the-cli).
Run `my-skills --version` to check the installation.

Return to this registry. Create a skill with `my-skills new <name>` (it enables
and connects the skill right away) or edit canonical skills under
`skills/<name>/SKILL.md` (run `my-skills skills <name> --json` to read its
`canonical_path`). Preview changes with `--dry-run` (or `--dry-run --json` for
agents) and reconcile with `my-skills sync`.

```bash
my-skills skills
my-skills new my-skill    # creates, enables, and connects immediately
my-skills sync --dry-run  # preview changes before applying
my-skills sync
my-skills hooks status    # init-registry installed the hooks: check on commit, sync after
```

After adding or changing skills, start a new host session if needed (Claude Code
picks up skills on restart; Codex detects changes automatically or on restart;
Antigravity CLI needs a new session and `/skills`).

Keep secrets, account data, personal memory, and machine-specific overrides out
of git. Store local data with:

```bash
my-skills data-path <skill> --create
```

Use `my-skills.local.toml` for machine-specific manifest overrides.
Antigravity CLI (`agy`) is opt-in: set `[targets.agy] enabled = true`
and include agy in each desired skill's hosts list before using --host all.
"#;

pub(crate) fn registry_target(path: Option<&str>) -> Result<PathBuf> {
    if let Some(path) = path.filter(|path| !path.is_empty()) {
        return Ok(expand_user(path));
    }
    if !io::stdin().is_terminal() {
        return Ok(expand_user(DEFAULT_REGISTRY));
    }
    choose_target(
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
        &expand_user(DEFAULT_REGISTRY),
    )
}

fn choose_target(
    input: &mut impl io::BufRead,
    output: &mut impl Write,
    default: &Path,
) -> Result<PathBuf> {
    loop {
        write!(output, "Registry location [{DEFAULT_REGISTRY}]: ")
            .and_then(|()| output.flush())
            .map_err(|err| Error::io("stdout", err))?;
        let mut line = String::new();
        let count = input
            .read_line(&mut line)
            .map_err(|err| Error::io("stdin", err))?;
        if count == 0 {
            return Err(Error::Manifest("no registry location was entered".into()));
        }
        let path = line.trim();
        let target = if path.is_empty() {
            default.to_owned()
        } else {
            expand_user(path)
        };
        if !target.join(MANIFEST_FILE).exists() {
            return Ok(target);
        }
        writeln!(
            output,
            "{} already contains a my-skills registry. Enter a different path or use the existing registry.",
            display_path(&target)
        )
        .map_err(|err| Error::io("stdout", err))?;
    }
}

/// Like pathlib, preserve relative spelling and do not interpolate variables.
/// Collecting components also removes a trailing slash before checking a link.
pub(crate) fn expand_user(text: &str) -> PathBuf {
    let normalized: PathBuf = Path::new(text).components().collect();
    if let Ok(rest) = normalized.strip_prefix("~") {
        paths::home_dir().join(rest)
    } else if normalized.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

pub(crate) struct Scaffold {
    readme: String,
    previous_readme: Option<String>,
}

impl Scaffold {
    pub(crate) fn check(target: &Path) -> Result<Self> {
        let mut overlaps = Vec::new();
        for name in [MANIFEST_FILE, "skills", ".gitignore"] {
            if entry_kind(&target.join(name))? != EntryKind::Missing {
                overlaps.push(name);
            }
        }
        let readme_path = target.join("README.md");
        let mut title = README_TITLE.to_owned();
        let previous_readme = if entry_kind(&readme_path)? == EntryKind::Missing {
            None
        } else {
            let existing = if entry_kind(&readme_path)? == EntryKind::File {
                fs::read_to_string(&readme_path).ok()
            } else {
                None
            };
            match existing.as_deref().and_then(starter_title) {
                Some(starter) => title = starter.to_owned(),
                None => overlaps.push("README.md"),
            }
            existing
        };
        if !overlaps.is_empty() {
            // The command treats scaffold overlaps as a blocked write.
            return Err(Error::Refused(format!(
                "registry scaffold already exists: {}",
                overlaps.join(", ")
            )));
        }
        let subtitle = if title == README_TITLE {
            String::new()
        } else {
            format!("{README_TITLE}.\n\n")
        };
        Ok(Self {
            readme: format!("# {title}\n\n{subtitle}{README_BODY}"),
            previous_readme,
        })
    }

    pub(crate) fn create(&self, target: &Path, with_defaults: bool) -> Result<()> {
        let host_paths = || {
            hosts::ALL
                .iter()
                .map(|host| manifest::expand_path(host.default_user_path))
        };
        let skills = target.join("skills");
        import::ensure_outside_hosts(target, host_paths())?;
        import::ensure_outside_hosts(&skills, host_paths())?;
        import::ensure_outside_hosts(&root::root_cache_path(), host_paths())?;
        fs::create_dir_all(target).map_err(|err| Error::io(target, err))?;
        fs::create_dir(&skills).map_err(|err| Error::io(&skills, err))?;
        let mut created = Vec::new();
        let result = (|| {
            if with_defaults {
                write_seeds(&skills)?;
            }
            let manifest = scaffold_manifest(with_defaults);
            for (name, text) in [
                (MANIFEST_FILE, manifest.as_str()),
                (".gitignore", GITIGNORE),
            ] {
                let path = target.join(name);
                write_new(&path, text)?;
                created.push(path);
            }
            let readme = target.join("README.md");
            match &self.previous_readme {
                Some(previous) => replace_starter(&readme, previous, &self.readme)?,
                None => write_new(&readme, &self.readme)?,
            }
            Ok(())
        })();
        if result.is_err() {
            for path in created {
                let _ = fs::remove_file(path);
            }
            // The crate's single recursive delete refuses anything but a
            // real directory (spec §4 I2).
            let _ = crate::drive::apply::remove_real_dir(&skills);
        }
        result
    }
}

fn starter_title(text: &str) -> Option<&str> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(heading) = lines.next() else {
        return Some(README_TITLE);
    };
    if lines.next().is_some() {
        return None;
    }
    let title = heading.strip_prefix("# ")?.trim();
    Some(if title.is_empty() {
        README_TITLE
    } else {
        title
    })
}

fn scaffold_manifest(with_defaults: bool) -> String {
    use std::fmt::Write as _;

    let mut text = MANIFEST.to_owned();
    if with_defaults {
        for (name, enabled) in SEED_SKILLS {
            let source_hash = embedded_seed_hash(name).expect("built-in seed has an embedded hash");
            write!(
                text,
                "\n[skills.{name}]\nenabled = {enabled}\nhosts = {SEED_HOSTS}\nsource_type = \"builtin-seed\"\nsource_revision = \"{SEED_REVISION}\"\nsource_hash = \"{source_hash}\"\n"
            )
            .unwrap();
        }
    }
    text
}

fn write_seeds(skills: &Path) -> Result<()> {
    for seed in &SEED_FILES {
        let path = skills.join(seed.path());
        let parent = path.parent().expect("seed files have a parent");
        fs::create_dir_all(parent).map_err(|err| Error::io(parent, err))?;
        fs::write(&path, seed.contents()).map_err(|err| Error::io(&path, err))?;
    }
    Ok(())
}

fn write_new(path: &Path, text: &str) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| Error::io(path, err))?;
    if let Err(err) = file.write_all(native_text(text).as_bytes()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(Error::io(path, err));
    }
    Ok(())
}

fn replace_starter(path: &Path, previous: &str, text: &str) -> Result<()> {
    let parent = path.parent().expect("README has a parent");
    let mut temp = NamedTempFile::new_in(parent).map_err(|err| Error::io(path, err))?;
    temp.write_all(native_text(text).as_bytes())
        .map_err(|err| Error::io(path, err))?;
    let permissions = fs::metadata(path)
        .map_err(|err| Error::io(path, err))?
        .permissions();
    temp.as_file()
        .set_permissions(permissions)
        .map_err(|err| Error::io(path, err))?;
    if entry_kind(path)? != EntryKind::File
        || fs::read_to_string(path).map_err(|err| Error::io(path, err))? != previous
    {
        return Err(Error::Manifest(format!(
            "{} changed during initialization",
            display_path(path)
        )));
    }
    temp.persist(path)
        .map_err(|err| Error::io(path, err.error))?;
    Ok(())
}

pub(crate) fn init_git(target: &Path, with_defaults: bool) {
    // Test for an executable before handling an existing .git directory.
    if let Err(err) = git(target, &["--version"]) {
        if err.kind() == io::ErrorKind::NotFound {
            println!("git command not found; skipped git init");
            return;
        }
    }
    if target.join(".git").exists() {
        println!("git repository already exists; skipped git init");
    } else if !matches!(git(target, &["init"]), Ok(true)) {
        println!("git init failed; skipped initial commit");
        return;
    }

    let mut paths = INITIAL_COMMIT_PATHS.to_vec();
    if with_defaults {
        paths.push("skills");
    }
    let mut add = vec!["add", "--"];
    add.extend(&paths);
    let _ = git(target, &add);
    let commit = ["commit", "-m", "chore: initialize my-skills registry"];
    if matches!(git(target, &commit), Ok(true)) {
        println!("Created initial registry commit");
    } else {
        println!("Initial git commit skipped; configure git user to commit");
    }
}

fn git(target: &Path, args: &[&str]) -> io::Result<bool> {
    Command::new("git")
        .args(args)
        .current_dir(target)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_seed_hashes_match_written_seeds() {
        let dir = tempfile::tempdir().unwrap();
        write_seeds(dir.path()).unwrap();
        for (name, _) in SEED_SKILLS {
            assert_eq!(
                hash::hash_directory(&dir.path().join(name)).unwrap(),
                embedded_seed_hash(name).unwrap(),
                "{name}"
            );
        }
    }

    #[test]
    fn known_clean_seed_hashes_are_well_formed() {
        assert!(!KNOWN_CLEAN_SEED_HASHES.is_empty());
        for (name, digest) in KNOWN_CLEAN_SEED_HASHES {
            assert!(is_builtin_seed(name), "unknown seed in table: {name}");
            let hex = digest
                .strip_prefix("sha256:")
                .expect("known clean hash must start with sha256:");
            assert_eq!(hex.len(), 64, "digest length for {name}: {digest}");
            assert!(
                hex.bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
                "digest must be lowercase hex for {name}: {digest}"
            );
        }
    }

    #[test]
    fn init_registry_prompt_accepts_empty_default() {
        let temp = tempfile::tempdir().unwrap();
        let default = temp.path().join("my-agent-skills");
        let mut messages = Vec::new();
        let target = choose_target(&mut &b"\n"[..], &mut messages, &default).unwrap();
        assert_eq!(target, default);
        assert_eq!(messages, b"Registry location [~/my-agent-skills]: ");
    }

    #[test]
    fn init_registry_prompt_reasks_for_existing_registry() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(MANIFEST_FILE), "schema_version = 1").unwrap();
        let alternate = temp.path().join("alternate");
        let answers = format!("{}\n{}\n", temp.path().display(), alternate.display());
        let mut messages = Vec::new();
        let default = temp.path().join("my-agent-skills");
        let target = choose_target(&mut answers.as_bytes(), &mut messages, &default).unwrap();
        assert_eq!(target, alternate);
        assert!(
            String::from_utf8(messages)
                .unwrap()
                .contains("already contains a my-skills registry")
        );
    }
}
