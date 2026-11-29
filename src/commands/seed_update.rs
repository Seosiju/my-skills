//! Safe built-in seed update (`my-skills seed update`).
//!
//! Plans every selected seed first and writes only when no seed is blocked
//! (all-or-nothing). A real run holds `EditLock` then `StateLock`, re-plans
//! under the locks, stages the bundled seeds outside `skills/`, swaps each
//! seed directory through a backup, commits `my-skills.toml`, and only then
//! deletes the backups. Any failure rolls every swap back in reverse; if a
//! rollback step itself fails, every backup is kept and reported.
//!
//! Untracked-entry boundary: nested `.git`, links, non-benign ignored
//! directories (`.omc`, ...), special files, and unexpected empty directories
//! block an update (`--force` overrides all but `.git`). Benign OS/runtime
//! caches (`.DS_Store` and regular `*.pyc`/`*.pyo` files directly inside
//! `__pycache__`) are dropped with the old seed directory because they hold no
//! user-authored content.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::Serialize;
use serde_json::{Value, json};

use crate::cli::SeedUpdateArgs;
use crate::commands::connect::{self, ImmediateSyncSummary, NextAction};
use crate::drive::apply::remove_real_dir;
use crate::drive::hash;
use crate::drive::link::{EntryKind, entry_kind};
use crate::drive::state::{StateLock, default_state_path};
use crate::platform::paths::display_path;
use crate::registry::edit::{self, EditLock, SeedMetadataUpdate};
use crate::registry::import;
use crate::registry::manifest::{self, CliOverrides, LOCAL_MANIFEST_FILE, MANIFEST_FILE, Manifest};
use crate::registry::root::{self, RegistryMeta, RootResolution};
use crate::registry::seeds::{self, KEEP_LOCAL_MARKER, SeedFreshness};
use crate::{Error, Result};

/// Prefix for temporary staging/backup workspaces created by `seed update`.
/// Shared with `validate` so a same-volume fallback or retained backup inside
/// `skills/` is never enumerated as a skill directory.
pub(crate) const SEED_UPDATE_TEMP_PREFIX: &str = ".my-skills-seed-update-";

pub fn run(args: &SeedUpdateArgs) -> ExitCode {
    match execute(args) {
        Ok(code) => code,
        Err(err) => super::config_error(err),
    }
}

// ---------------------------------------------------------------- planning

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Update,
    Restore,
    MetadataUpdate,
    KeepLocal,
    SkipCustomized,
    Unchanged,
    BlockCustomized,
    BlockUnverified,
    BlockUntracked,
    BlockMissing,
    BlockNestedGit,
    BlockSymlink,
    BlockNotDir,
    BlockError,
    BlockLocalOverride,
    BlockManifestUneditable,
    BlockHostOverlap,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Update => "update",
            Kind::Restore => "restore",
            Kind::MetadataUpdate => "metadata_update",
            Kind::KeepLocal => "keep_local",
            Kind::SkipCustomized => "skip_customized",
            Kind::Unchanged => "unchanged",
            Kind::BlockCustomized => "block_seed_customized",
            Kind::BlockUnverified => "block_seed_unverified",
            Kind::BlockUntracked => "block_seed_untracked_entries",
            Kind::BlockMissing => "block_seed_missing",
            Kind::BlockNestedGit => "block_seed_nested_git",
            Kind::BlockSymlink => "block_seed_symlink",
            Kind::BlockNotDir => "block_seed_not_dir",
            Kind::BlockError => "block_seed_error",
            Kind::BlockLocalOverride => "block_seed_local_override",
            Kind::BlockManifestUneditable => "block_seed_manifest_uneditable",
            Kind::BlockHostOverlap => "block_seed_host_overlap",
        }
    }

    fn is_block(self) -> bool {
        matches!(
            self,
            Kind::BlockCustomized
                | Kind::BlockUnverified
                | Kind::BlockUntracked
                | Kind::BlockMissing
                | Kind::BlockNestedGit
                | Kind::BlockSymlink
                | Kind::BlockNotDir
                | Kind::BlockError
                | Kind::BlockLocalOverride
                | Kind::BlockManifestUneditable
                | Kind::BlockHostOverlap
        )
    }

    fn writes_files(self) -> bool {
        matches!(self, Kind::Update | Kind::Restore)
    }

    fn writes_metadata(self) -> bool {
        matches!(
            self,
            Kind::Update | Kind::Restore | Kind::MetadataUpdate | Kind::KeepLocal
        )
    }
}

#[derive(Clone, Debug)]
struct Planned {
    skill: String,
    kind: Kind,
    forced: bool,
    from_revision: Option<String>,
    from_hash: Option<String>,
    to_hash: String,
    /// When `Some`, overrides `to_hash` as the `source_hash` written to
    /// `my-skills.toml` (for preserving an existing `keep-local` marker).
    metadata_source_hash: Option<String>,
    /// Resolved target directory path and canonicalized parent at plan time.
    target_dir: PathBuf,
    target_parent_canonical: Option<PathBuf>,
    reason: Option<String>,
    next_actions: Vec<NextAction>,
    /// Untracked entries the update replaces (only non-empty with `--force`).
    untracked: Vec<String>,
}

impl Planned {
    fn set(mut self, kind: Kind) -> Self {
        self.kind = kind;
        self
    }

    fn block(mut self, kind: Kind, reason: String) -> Self {
        self.kind = kind;
        self.forced = false;
        self.reason = Some(reason);
        self
    }

    fn with_review_actions(mut self) -> Self {
        self.next_actions = review_actions(&self.skill);
        self
    }

    /// The `source_hash` a metadata write records.
    fn new_source_hash(&self) -> &str {
        if let Some(hash) = self.metadata_source_hash.as_deref() {
            hash
        } else if self.kind == Kind::KeepLocal {
            KEEP_LOCAL_MARKER
        } else {
            &self.to_hash
        }
    }

    fn metadata_update(&self) -> SeedMetadataUpdate<'_> {
        SeedMetadataUpdate {
            skill: &self.skill,
            revision: seeds::bundled_revision(),
            source_hash: Some(self.new_source_hash()),
        }
    }
}

fn review_actions(skill: &str) -> Vec<NextAction> {
    vec![
        NextAction {
            intent: "inspect_diff",
            command: format!("my-skills seed diff {skill} --patch"),
            summary: "Review how the registry seed differs from the bundled copy",
        },
        NextAction {
            intent: "overwrite_seed",
            command: format!("my-skills seed update {skill} --force"),
            summary: "Replace the registry seed with the bundled copy",
        },
        NextAction {
            intent: "keep_local",
            command: format!("my-skills seed update {skill} --keep-local"),
            summary: "Keep the local seed files and mark them reviewed for this version",
        },
    ]
}

fn restore_action(skill: &str) -> Vec<NextAction> {
    vec![NextAction {
        intent: "restore",
        command: format!("my-skills seed update {skill}"),
        summary: "Restore missing built-in seed directory",
    }]
}

/// Explicit names (deduplicated, in order) or every registered built-in seed.
fn select(manifest: &Manifest, args: &SeedUpdateArgs) -> Result<Vec<String>> {
    if args.skills.is_empty() {
        return Ok(manifest
            .skills
            .values()
            .filter(|skill| seeds::is_registered_builtin_seed(skill))
            .map(|skill| skill.name.clone())
            .collect());
    }
    let mut names: Vec<String> = Vec::new();
    for name in &args.skills {
        if names.contains(name) {
            continue;
        }
        let Some(skill) = manifest.skills.get(name) else {
            return Err(Error::Manifest(format!("unknown skill: {name}")));
        };
        if !seeds::is_registered_builtin_seed(skill) {
            return Err(Error::Manifest(format!(
                "skill '{name}' is not a registered built-in seed"
            )));
        }
        names.push(name.clone());
    }
    Ok(names)
}

fn plan(
    manifest: &Manifest,
    manifest_path: &Path,
    names: &[String],
    args: &SeedUpdateArgs,
) -> Vec<Planned> {
    let mut actions: Vec<Planned> = names
        .iter()
        .filter_map(|name| manifest.skills.get(name))
        .map(|skill| plan_skill(manifest, skill, args))
        .collect();
    let skills_dir = manifest.skills_dir();
    // Every directory write (`Update` and `Restore`) must stay outside host dirs.
    for action in actions.iter_mut().filter(|a| a.kind.writes_files()) {
        if let Err(err) = check_outside_hosts(manifest, &skills_dir, &action.target_dir) {
            action.next_actions.clear();
            action.untracked.clear();
            *action = action
                .clone()
                .block(Kind::BlockHostOverlap, err.to_string());
        }
    }
    // P1-8: a metadata write must be possible before anything is promised.
    for action in actions.iter_mut().filter(|a| a.kind.writes_metadata()) {
        let result = edit::prepare_seed_metadata_locked(manifest_path, &[action.metadata_update()]);
        if let Err(err) = result {
            let reason = format!(
                "cannot record seed metadata for {} in {MANIFEST_FILE} ({err}); define \
                 [skills.{}] with a plain header in {MANIFEST_FILE}",
                action.skill, action.skill
            );
            action.next_actions.clear();
            action.untracked.clear();
            *action = action.clone().block(Kind::BlockManifestUneditable, reason);
        }
    }
    actions
}

fn canonical_parent(path: &Path) -> Option<PathBuf> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty())?;
    let absolute = std::path::absolute(parent).ok()?;
    let mut missing = Vec::new();
    for ancestor in absolute.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        match fs::canonicalize(ancestor) {
            Ok(existing) => {
                let full = missing
                    .iter()
                    .rev()
                    .fold(existing, |resolved, name| resolved.join(name));
                return Some(full);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Some(name) = ancestor.file_name() {
                    missing.push(name);
                }
            }
            Err(_) => return None,
        }
    }
    None
}

fn plan_skill(manifest: &Manifest, skill: &manifest::Skill, args: &SeedUpdateArgs) -> Planned {
    let name = skill.name.as_str();
    let bundled_rev = seeds::bundled_revision();
    let skill_dir = manifest.skill_dir(name);
    let base = Planned {
        skill: skill.name.clone(),
        kind: Kind::Unchanged,
        forced: false,
        from_revision: (!skill.main_source_revision.is_empty())
            .then(|| skill.main_source_revision.clone()),
        from_hash: None,
        to_hash: seeds::embedded_seed_hash(name).unwrap_or_default(),
        metadata_source_hash: None,
        target_parent_canonical: canonical_parent(&skill_dir),
        target_dir: skill_dir.clone(),
        reason: None,
        next_actions: Vec::new(),
        untracked: Vec::new(),
    };
    if skill.has_local_seed_override {
        return base.block(
            Kind::BlockLocalOverride,
            format!(
                "{LOCAL_MANIFEST_FILE} sets source_type, source_revision, or source_hash for \
                 {name}; remove those keys from {LOCAL_MANIFEST_FILE} so seed metadata lives \
                 only in {MANIFEST_FILE}"
            ),
        );
    }
    let entry = match entry_kind(&skill_dir) {
        Ok(EntryKind::File) => {
            return base.block(
                Kind::BlockNotDir,
                format!(
                    "{} is a file, not a seed directory; move it aside first",
                    display_path(&skill_dir)
                ),
            );
        }
        Ok(entry) => entry,
        Err(err) => return base.block(Kind::BlockError, err.to_string()),
    };
    let Some(status) = seeds::inspect_seed(manifest, skill) else {
        return base.block(
            Kind::BlockError,
            format!("{name} has no bundled seed in this CLI"),
        );
    };
    let mut base = base;
    base.from_hash = status.installed_hash.clone();
    let already_keep_local = seeds::is_keep_local(&skill.main_source_hash);
    let plan_current = |mut planned: Planned| -> Planned {
        if already_keep_local && !args.force {
            // Preserve an existing `keep-local` marker across both bare
            // `seed update` and `seed update --keep-local`.
            planned.metadata_source_hash = Some(skill.main_source_hash.clone());
            if skill.main_source_revision == bundled_rev {
                planned.set(Kind::Unchanged)
            } else {
                planned.set(Kind::MetadataUpdate)
            }
        } else if already_keep_local && args.force {
            // Explicit `--force` resets `keep-local` back to the bundled hash.
            let mut planned = planned.set(Kind::MetadataUpdate);
            planned.forced = true;
            planned
        } else if skill.main_source_revision == bundled_rev
            && skill.main_source_hash == planned.to_hash
        {
            planned.set(Kind::Unchanged)
        } else {
            planned.set(Kind::MetadataUpdate)
        }
    };

    if matches!(entry, EntryKind::Link(_)) && !args.keep_local {
        if status.status == SeedFreshness::Current {
            return plan_current(base);
        }
        return base.block(
            Kind::BlockSymlink,
            format!(
                "{} is a link; seed update only replaces real directories. Replace the link \
                 with a real directory, or update the linked files yourself",
                display_path(&skill_dir)
            ),
        );
    }
    if status.status == SeedFreshness::Error {
        return base.block(Kind::BlockError, status.error.unwrap_or_default());
    }

    if args.keep_local {
        return match status.status {
            SeedFreshness::Missing => missing_block(base, &skill_dir),
            SeedFreshness::Current => plan_current(base),
            SeedFreshness::Outdated | SeedFreshness::Customized => {
                if skill.main_source_revision == bundled_rev && already_keep_local {
                    base.set(Kind::Unchanged)
                } else {
                    if already_keep_local {
                        base.metadata_source_hash = Some(skill.main_source_hash.clone());
                    }
                    base.set(Kind::KeepLocal)
                }
            }
            SeedFreshness::Error => unreachable!("handled above"),
        };
    }

    let mut planned = match status.status {
        SeedFreshness::Missing => {
            return if entry == EntryKind::Missing && !args.skills.is_empty() {
                base.set(Kind::Restore)
            } else {
                missing_block(base, &skill_dir)
            };
        }
        SeedFreshness::Current => return plan_current(base),
        SeedFreshness::Outdated => {
            if status.locally_modified == Some(false) {
                base.set(Kind::Update)
            } else if args.force {
                let mut planned = base.set(Kind::Update);
                planned.forced = true;
                planned
            } else if status.locally_modified == Some(true) {
                return base
                    .block(
                        Kind::BlockCustomized,
                        format!(
                            "{name} was edited locally since it was seeded; review the diff, \
                             then overwrite it or keep it"
                        ),
                    )
                    .with_review_actions();
            } else {
                return base
                    .block(
                        Kind::BlockUnverified,
                        format!(
                            "{name} has no recorded seed hash and does not match a known clean \
                             seed; review the diff, then overwrite it or keep it"
                        ),
                    )
                    .with_review_actions();
            }
        }
        SeedFreshness::Customized => {
            if args.force {
                let mut planned = base.set(Kind::Update);
                planned.forced = true;
                planned
            } else {
                let mut planned = base.set(Kind::SkipCustomized).with_review_actions();
                planned.reason = Some(format!(
                    "{name} matches this CLI's seed revision but was edited locally; left as is"
                ));
                return planned;
            }
        }
        SeedFreshness::Error => unreachable!("handled above"),
    };

    // The directory will be replaced: refuse to drop anything the hash misses.
    let untracked = match seeds::find_untracked_entries(&skill_dir, name) {
        Ok(untracked) => untracked,
        Err(err) => return planned.block(Kind::BlockError, err.to_string()),
    };
    if untracked.has_nested_git {
        return planned.block(
            Kind::BlockNestedGit,
            format!(
                "{} contains a nested Git repository (.git); seed update never replaces it. \
                 Move .git out of the seed directory first",
                display_path(&skill_dir)
            ),
        );
    }
    if !untracked.paths.is_empty() {
        if !args.force {
            let paths = untracked.paths.join(", ");
            let mut blocked = planned
                .block(
                    Kind::BlockUntracked,
                    format!(
                        "{} holds entries an update would remove: {paths}; move them out or \
                         overwrite with --force",
                        display_path(&skill_dir)
                    ),
                )
                .with_review_actions();
            blocked.untracked = untracked.paths;
            return blocked;
        }
        planned.forced = true;
        planned.untracked = untracked.paths;
    } else if !planned.forced && !status.can_update_cleanly {
        return planned
            .block(
                Kind::BlockUnverified,
                format!("{name} cannot be verified as an unmodified seed"),
            )
            .with_review_actions();
    }
    planned
}

fn missing_block(base: Planned, skill_dir: &Path) -> Planned {
    let skill = base.skill.clone();
    let mut blocked = base.block(
        Kind::BlockMissing,
        format!(
            "{} is missing; name the seed explicitly to restore it",
            display_path(skill_dir)
        ),
    );
    blocked.next_actions = restore_action(&skill);
    blocked
}

fn same_plan(before: &[Planned], after: &[Planned]) -> bool {
    before.len() == after.len()
        && before.iter().zip(after).all(|(a, b)| {
            a.skill == b.skill
                && a.kind == b.kind
                && a.from_hash == b.from_hash
                && a.new_source_hash() == b.new_source_hash()
                && a.forced == b.forced
                && a.untracked == b.untracked
                && a.target_dir == b.target_dir
                && a.target_parent_canonical == b.target_parent_canonical
        })
}

// ---------------------------------------------------------------- command

fn execute(args: &SeedUpdateArgs) -> Result<ExitCode> {
    let resolution = root::resolve_root(None, false)?;
    let refusal = resolution.write_refusal();
    if !args.dry_run
        && let Some(message) = refusal
    {
        return Err(Error::Manifest(message));
    }
    let manifest = manifest::load_manifest(&resolution.root, &CliOverrides::default())?;
    let names = select(&manifest, args)?;
    let manifest_path = resolution.root.join(MANIFEST_FILE);
    let actions = plan(&manifest, &manifest_path, &names, args);
    let mut block_reasons: Vec<Value> = actions
        .iter()
        .filter(|a| a.kind.is_block())
        .map(|a| {
            block_reason(
                Some(&a.skill),
                a.kind.label(),
                a.reason.as_deref().unwrap_or_default(),
                &a.next_actions,
            )
        })
        .collect();

    if args.dry_run {
        if let Some(message) = &refusal {
            if let Some(active) = &resolution.cached {
                eprintln!(
                    "note: using ./{MANIFEST_FILE} for this command; active registry is {}. \
                     Run 'my-skills set-root' here to switch.",
                    display_path(active)
                );
            }
            block_reasons.insert(0, block_reason(None, "inactive_registry", message, &[]));
        } else if let Err(err) = EditLock::check_available(&manifest_path) {
            block_reasons.push(block_reason(
                None,
                "edit_busy",
                &format!("another my-skills command is editing {MANIFEST_FILE}: {err}"),
                &[],
            ));
        }
        let report = Report {
            resolution: &resolution,
            dry_run: true,
            actions: &actions,
            block_reasons: &block_reasons,
            outcome: None,
        };
        report.emit(args.json);
        return Ok(ExitCode::SUCCESS);
    }

    if !block_reasons.is_empty() {
        let outcome = Outcome::not_applied(None);
        Report {
            resolution: &resolution,
            dry_run: false,
            actions: &actions,
            block_reasons: &block_reasons,
            outcome: Some(&outcome),
        }
        .emit(args.json);
        return Ok(ExitCode::from(1));
    }
    if !actions.iter().any(|a| a.kind.writes_metadata()) {
        let outcome = Outcome::applied(Vec::new());
        Report {
            resolution: &resolution,
            dry_run: false,
            actions: &actions,
            block_reasons: &block_reasons,
            outcome: Some(&outcome),
        }
        .emit(args.json);
        return Ok(ExitCode::SUCCESS);
    }

    let edit_lock = EditLock::acquire(&manifest_path)?;
    let state_lock = StateLock::acquire(&default_state_path())?;
    resolution.recheck_write()?;
    let reloaded = manifest::load_manifest(&resolution.root, &CliOverrides::default())?;
    let replanned = select(&reloaded, args)
        .map(|names| plan(&reloaded, &manifest_path, &names, args))
        .ok();
    if !replanned.is_some_and(|after| same_plan(&actions, &after)) {
        drop(state_lock);
        drop(edit_lock);
        return Ok(plan_changed(
            &resolution,
            &actions,
            args.json,
            "the registry seeds or my-skills.toml changed while planning; re-run the command"
                .into(),
        ));
    }

    let outcome = match apply_changes(&reloaded, &manifest_path, &actions) {
        Ok(cleanup_warnings) => Outcome::applied(cleanup_warnings),
        Err(failure) if failure.plan_changed => {
            drop(state_lock);
            drop(edit_lock);
            return Ok(plan_changed(
                &resolution,
                &actions,
                args.json,
                failure.message,
            ));
        }
        Err(failure) => {
            drop(state_lock);
            drop(edit_lock);
            let outcome = Outcome::not_applied(Some(failure));
            Report {
                resolution: &resolution,
                dry_run: false,
                actions: &actions,
                block_reasons: &block_reasons,
                outcome: Some(&outcome),
            }
            .emit(args.json);
            return Ok(ExitCode::from(1));
        }
    };
    // P1-9: cache a first cwd discovery only once a real write succeeded.
    resolution.remember();
    // Lock order: release both before the immediate sync takes StateLock again.
    drop(state_lock);
    drop(edit_lock);

    let mut outcome = outcome;
    if !args.no_sync && !args.keep_local {
        for action in actions.iter().filter(|a| a.kind.writes_files()) {
            let reloaded = manifest::load_manifest(&resolution.root, &CliOverrides::default());
            if let Ok(reloaded) = &reloaded
                && !reloaded
                    .skills
                    .get(&action.skill)
                    .is_some_and(|skill| skill.enabled)
            {
                continue;
            }
            outcome.synced.insert(
                action.skill.clone(),
                connect::sync_registered_skill(&resolution, &action.skill),
            );
        }
    }
    outcome.review_git = crate::git::hooks::Git::discover(&resolution.root).is_ok();
    let sync_ok = outcome
        .synced
        .values()
        .all(|summary| summary.ok && !summary.blocked);
    Report {
        resolution: &resolution,
        dry_run: false,
        actions: &actions,
        block_reasons: &block_reasons,
        outcome: Some(&outcome),
    }
    .emit(args.json);
    Ok(if sync_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn plan_changed(
    resolution: &RootResolution,
    actions: &[Planned],
    json: bool,
    message: String,
) -> ExitCode {
    let reasons = [block_reason(None, "plan_changed", &message, &[])];
    let outcome = Outcome::not_applied(None);
    Report {
        resolution,
        dry_run: false,
        actions,
        block_reasons: &reasons,
        outcome: Some(&outcome),
    }
    .emit(json);
    ExitCode::from(1)
}

fn block_reason(
    skill: Option<&str>,
    kind: &str,
    message: &str,
    next_actions: &[NextAction],
) -> Value {
    json!({"skill": skill, "kind": kind, "message": message, "next_actions": next_actions})
}

// ---------------------------------------------------------------- apply

struct SwapOp {
    target: PathBuf,
    stage: PathBuf,
    /// `Some` for an update (the old directory moves here); `None` for a restore.
    backup: Option<PathBuf>,
    /// Where a concurrently modified `target` is preserved during rollback.
    recovery: PathBuf,
    expected_hash: Option<String>,
    expected_untracked: Vec<String>,
    /// Expected hash of the newly installed bundled seed (verified before
    /// discarding `target` during rollback).
    installed_hash: String,
    /// Expected per-file permission snapshot of the newly installed seed
    /// (verified before discarding `target` during rollback so concurrent
    /// chmod edits are preserved).
    installed_modes: BTreeMap<String, u32>,
    skill: String,
}

#[derive(Debug)]
struct SwapFailure {
    message: String,
    /// True when nothing was left changed and the cause was a concurrent edit.
    plan_changed: bool,
    /// True when a rollback step failed; the work directory is then kept.
    rollback_failed: bool,
    /// Preserved backup directories or concurrent-edit recovery paths kept on disk.
    recovery_paths: Vec<PathBuf>,
}

impl SwapFailure {
    fn simple(message: String) -> Self {
        Self {
            message,
            plan_changed: false,
            rollback_failed: false,
            recovery_paths: Vec::new(),
        }
    }
}

fn check_outside_hosts(manifest: &Manifest, skills_dir: &Path, target: &Path) -> Result<()> {
    let hosts: Vec<PathBuf> = import::target_paths(manifest).collect();
    import::ensure_outside_hosts(skills_dir, hosts.iter().cloned())?;
    import::ensure_outside_hosts(target, hosts.iter().cloned())?;
    for host in &hosts {
        import::ensure_outside_hosts(host, std::iter::once(target.to_path_buf()))?;
    }
    let work_parent = planned_work_parent(skills_dir, &hosts);
    import::ensure_outside_hosts(&work_parent, hosts)?;
    Ok(())
}

fn planned_work_parent(skills_dir: &Path, hosts: &[PathBuf]) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(skills_dir) {
        if let Some(parent) = canonical.parent().filter(|p| !p.as_os_str().is_empty())
            && parent.is_dir()
            && same_device(parent, &canonical)
            && import::ensure_outside_hosts(parent, hosts.iter().cloned()).is_ok()
        {
            return parent.to_path_buf();
        }
        return canonical;
    }
    if let Some(parent) = skills_dir.parent().filter(|p| !p.as_os_str().is_empty())
        && import::ensure_outside_hosts(parent, hosts.iter().cloned()).is_ok()
    {
        return parent.to_path_buf();
    }
    skills_dir.to_path_buf()
}

/// Apply every planned write; returns cleanup warnings on success.
fn apply_changes(
    manifest: &Manifest,
    manifest_path: &Path,
    actions: &[Planned],
) -> std::result::Result<Vec<String>, SwapFailure> {
    let fail = |err: Error| SwapFailure::simple(err.to_string());
    let updates: Vec<SeedMetadataUpdate<'_>> = actions
        .iter()
        .filter(|a| a.kind.writes_metadata())
        .map(Planned::metadata_update)
        .collect();
    let manifest_edit =
        edit::prepare_seed_metadata_locked(manifest_path, &updates).map_err(fail)?;
    let file_actions: Vec<&Planned> = actions.iter().filter(|a| a.kind.writes_files()).collect();
    if file_actions.is_empty() {
        manifest_edit.commit().map_err(fail)?;
        return Ok(Vec::new());
    }

    let skills_dir = manifest.skills_dir();
    for action in &file_actions {
        let target = manifest.skill_dir(&action.skill);
        check_outside_hosts(manifest, &skills_dir, &target).map_err(fail)?;
    }
    if file_actions.iter().any(|a| a.kind == Kind::Restore) {
        fs::create_dir_all(&skills_dir).map_err(|err| fail(Error::io(&skills_dir, err)))?;
    }
    // Pin the validated physical skills directory so repointing a skills_root
    // symlink after staging begins cannot redirect swaps or rollback into a host.
    let pinned_skills_dir =
        fs::canonicalize(&skills_dir).map_err(|err| fail(Error::io(&skills_dir, err)))?;
    check_outside_hosts(manifest, &pinned_skills_dir, &pinned_skills_dir).map_err(fail)?;
    let work = work_dir(&pinned_skills_dir, manifest).map_err(fail)?;
    import::ensure_outside_hosts(work.path(), import::target_paths(manifest)).map_err(fail)?;

    let mut ops = Vec::with_capacity(file_actions.len());
    for action in &file_actions {
        let target = pinned_skills_dir.join(&action.skill);
        check_outside_hosts(manifest, &pinned_skills_dir, &target).map_err(fail)?;
        let stage = work.path().join(format!("stage-{}", action.skill));
        seeds::write_seed_to_dir(&action.skill, &stage).map_err(fail)?;
        if action.kind == Kind::Update {
            preserve_exec_bits(&target, &stage, &action.skill).map_err(fail)?;
        }
        let staged = hash::hash_directory(&stage).map_err(fail)?;
        if staged != action.to_hash {
            return Err(SwapFailure::simple(format!(
                "staged {} seed hash {staged} does not match the bundled {}",
                action.skill, action.to_hash
            )));
        }
        let installed_modes = snapshot_file_modes(&stage).map_err(fail)?;
        ops.push(SwapOp {
            backup: (action.kind == Kind::Update)
                .then(|| work.path().join(format!("backup-{}", action.skill))),
            recovery: work.path().join(format!("recovered-{}", action.skill)),
            target,
            stage,
            expected_hash: action.from_hash.clone(),
            expected_untracked: action.untracked.clone(),
            installed_hash: action.to_hash.clone(),
            installed_modes,
            skill: action.skill.clone(),
        });
    }

    let result = run_swaps(
        &ops,
        &mut |from, to| fs::rename(from, to),
        &mut verify_target,
        &mut || manifest_edit.commit(),
    );
    if let Err(mut failure) = result {
        if failure.rollback_failed || !failure.recovery_paths.is_empty() {
            // Never delete backups or preserved concurrent edits.
            let kept = work.keep();
            failure.message = format!(
                "{} (work directory kept at {})",
                failure.message,
                display_path(&kept)
            );
        }
        return Err(failure);
    }

    let mut warnings = Vec::new();
    for backup in ops.iter().filter_map(|op| op.backup.as_ref()) {
        if let Err(err) = remove_real_dir(backup) {
            warnings.push(format!(
                "could not remove backup {}: {err}",
                display_path(backup)
            ));
        }
    }
    if warnings.is_empty() {
        drop(work);
    } else {
        let _ = work.keep();
    }
    Ok(warnings)
}

/// Temp work directory outside `skills/` when possible (P2-8) so `validate`
/// and `git add skills` never see staging or backup directories.
fn work_dir(skills_dir: &Path, manifest: &Manifest) -> Result<tempfile::TempDir> {
    let builder = || {
        let mut builder = tempfile::Builder::new();
        builder.prefix(SEED_UPDATE_TEMP_PREFIX);
        builder
    };
    let hosts: Vec<PathBuf> = import::target_paths(manifest).collect();
    let canonical = fs::canonicalize(skills_dir).unwrap_or_else(|_| skills_dir.to_path_buf());
    if let Some(parent) = canonical.parent().filter(|p| !p.as_os_str().is_empty())
        && parent.is_dir()
        && same_device(parent, &canonical)
        && import::ensure_outside_hosts(parent, hosts.iter().cloned()).is_ok()
        && let Ok(dir) = builder().tempdir_in(parent)
    {
        return Ok(dir);
    }
    import::ensure_outside_hosts(&canonical, hosts)?;
    builder()
        .tempdir_in(&canonical)
        .map_err(|err| Error::io(&canonical, err))
}

#[cfg(unix)]
fn same_device(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_device(_: &Path, _: &Path) -> bool {
    true
}

/// Keep executable bits a user set on seed files (P2-10).
#[cfg(unix)]
fn preserve_exec_bits(existing: &Path, stage: &Path, skill: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for (relative, _) in seeds::bundled_entries(skill) {
        let old = existing.join(relative);
        let Ok(meta) = fs::symlink_metadata(&old) else {
            continue;
        };
        let exec = meta.permissions().mode() & 0o111;
        if !meta.file_type().is_file() || exec == 0 {
            continue;
        }
        let new = stage.join(relative);
        let mut permissions = fs::metadata(&new)
            .map_err(|err| Error::io(&new, err))?
            .permissions();
        permissions.set_mode(permissions.mode() | exec);
        fs::set_permissions(&new, permissions).map_err(|err| Error::io(&new, err))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn preserve_exec_bits(_: &Path, _: &Path, _: &str) -> Result<()> {
    Ok(())
}

/// Re-check a target right before its swap (P1-5).
fn verify_target(op: &SwapOp) -> std::result::Result<(), String> {
    let changed = || {
        format!(
            "{} changed after planning; nothing was updated. Re-run the command",
            display_path(&op.target)
        )
    };
    if op.backup.is_none() {
        return match entry_kind(&op.target) {
            Ok(EntryKind::Missing) => Ok(()),
            _ => Err(changed()),
        };
    }
    if !matches!(entry_kind(&op.target), Ok(EntryKind::Dir)) {
        return Err(changed());
    }
    let hash = hash::hash_directory(&op.target).map_err(|_| changed())?;
    if op.expected_hash.as_deref() != Some(hash.as_str()) {
        return Err(changed());
    }
    let untracked = seeds::find_untracked_entries(&op.target, &op.skill).map_err(|_| changed())?;
    if untracked.has_nested_git || untracked.paths != op.expected_untracked {
        return Err(changed());
    }
    Ok(())
}

type Rename<'a> = dyn FnMut(&Path, &Path) -> io::Result<()> + 'a;

/// Swap staged seeds into place, then commit the manifest. On any failure
/// every completed swap is undone in reverse; backups are never deleted here.
fn run_swaps(
    ops: &[SwapOp],
    rename: &mut Rename<'_>,
    verify: &mut dyn FnMut(&SwapOp) -> std::result::Result<(), String>,
    commit: &mut dyn FnMut() -> Result<()>,
) -> std::result::Result<(), SwapFailure> {
    let mut done: Vec<&SwapOp> = Vec::new();
    for op in ops {
        if let Err(message) = verify(op) {
            return Err(rollback(&done, rename, message, true));
        }
        if let Some(backup) = &op.backup {
            if let Err(err) = rename(&op.target, backup) {
                let message = format!("could not move {} aside: {err}", display_path(&op.target));
                return Err(rollback(&done, rename, message, false));
            }
            if let Err(err) = rename(&op.stage, &op.target) {
                let message = format!(
                    "could not move the bundled {} seed into place: {err}",
                    op.skill
                );
                if let Err(restore) = rename(backup, &op.target) {
                    let mut failure = rollback(&done, rename, message, false);
                    failure.rollback_failed = true;
                    failure.plan_changed = false;
                    failure.recovery_paths.insert(0, backup.clone());
                    failure.message = format!(
                        "{}; could not restore {}: {restore}; original seed files kept at {}",
                        failure.message,
                        display_path(&op.target),
                        display_path(backup)
                    );
                    return Err(failure);
                }
                return Err(rollback(&done, rename, message, false));
            }
        } else if let Err(err) = rename(&op.stage, &op.target) {
            let message = format!("could not restore the {} seed: {err}", op.skill);
            return Err(rollback(&done, rename, message, false));
        }
        done.push(op);
    }
    if let Err(err) = commit() {
        let message = format!("could not update {MANIFEST_FILE}: {err}");
        return Err(rollback(&done, rename, message, false));
    }
    Ok(())
}

fn snapshot_file_modes(root: &Path) -> Result<BTreeMap<String, u32>> {
    use crate::drive::ignore::{IGNORED_DIRS, is_ignored};
    use std::path::MAIN_SEPARATOR;
    use walkdir::WalkDir;

    let mut modes = BTreeMap::new();
    let entries = WalkDir::new(root)
        .min_depth(0)
        .follow_links(false)
        .follow_root_links(false)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0 || !IGNORED_DIRS.iter().any(|name| entry.file_name() == *name)
        });
    for entry in entries {
        let entry = entry.map_err(|err| {
            let path = err.path().unwrap_or(root).to_path_buf();
            let source = err
                .into_io_error()
                .unwrap_or_else(|| io::Error::other("filesystem loop while walking directory"));
            Error::io(path, source)
        })?;
        let file_type = entry.file_type();
        if !file_type.is_file() && !file_type.is_dir() {
            continue;
        }
        let name = if entry.depth() == 0 {
            ".".to_owned()
        } else {
            let rel = entry
                .path()
                .strip_prefix(root)
                .expect("entry is under root");
            if is_ignored(rel) {
                continue;
            }
            rel.to_str()
                .ok_or_else(|| {
                    Error::io(
                        entry.path(),
                        io::Error::new(io::ErrorKind::InvalidData, "file path is not valid UTF-8"),
                    )
                })?
                .replace(MAIN_SEPARATOR, "/")
        };
        let meta =
            fs::symlink_metadata(entry.path()).map_err(|err| Error::io(entry.path(), err))?;
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o7777
        };
        #[cfg(not(unix))]
        let mode = u32::from(meta.permissions().readonly());
        modes.insert(name, mode);
    }
    Ok(modes)
}

fn dir_matches_installed(dir: &Path, op: &SwapOp) -> bool {
    if !matches!(entry_kind(dir), Ok(EntryKind::Dir)) {
        return false;
    }
    if hash::hash_directory(dir).ok().as_deref() != Some(op.installed_hash.as_str()) {
        return false;
    }
    if !seeds::find_untracked_entries(dir, &op.skill).is_ok_and(|untracked| untracked.is_empty()) {
        return false;
    }
    snapshot_file_modes(dir).ok().as_ref() == Some(&op.installed_modes)
}

fn rollback(
    done: &[&SwapOp],
    rename: &mut Rename<'_>,
    mut message: String,
    plan_changed: bool,
) -> SwapFailure {
    let mut errors = Vec::new();
    let mut retained_backups = Vec::new();
    let mut preserved_edits = Vec::new();
    for op in done.iter().rev() {
        // Move the live target into the private work directory BEFORE verifying
        // it so a concurrent chmod or edit right before rename cannot be lost.
        if let Err(err) = rename(&op.target, &op.stage) {
            errors.push(format!("{}: {err}", display_path(&op.target)));
            retained_backups.extend(op.backup.clone());
            continue;
        }
        if !dir_matches_installed(&op.stage, op) {
            match fs::rename(&op.stage, &op.recovery) {
                Ok(()) => preserved_edits.push(op.recovery.clone()),
                Err(_) => preserved_edits.push(op.stage.clone()),
            }
        }
        if let Some(backup) = &op.backup
            && let Err(err) = rename(backup, &op.target)
        {
            errors.push(format!("{}: {err}", display_path(&op.target)));
            retained_backups.push(backup.clone());
        }
    }
    if !preserved_edits.is_empty() {
        let kept = preserved_edits
            .iter()
            .map(|path| display_path(path))
            .collect::<Vec<_>>()
            .join(", ");
        message =
            format!("{message}; concurrent edits in a rolled-back seed were preserved at: {kept}");
    }
    if !errors.is_empty() {
        let kept = retained_backups
            .iter()
            .map(|path| display_path(path))
            .collect::<Vec<_>>()
            .join(", ");
        if kept.is_empty() {
            message = format!("{message}; rollback failed ({})", errors.join("; "));
        } else {
            message = format!(
                "{message}; rollback failed ({}); original seed files kept at: {kept}",
                errors.join("; ")
            );
        }
    }
    let mut recovery_paths = retained_backups;
    recovery_paths.extend(preserved_edits);
    let rollback_failed = !errors.is_empty();
    SwapFailure {
        message,
        plan_changed: plan_changed && !rollback_failed && recovery_paths.is_empty(),
        rollback_failed,
        recovery_paths,
    }
}

// ---------------------------------------------------------------- report

struct Outcome {
    applied: bool,
    failure: Option<SwapFailure>,
    cleanup_warnings: Vec<String>,
    synced: BTreeMap<String, ImmediateSyncSummary>,
    review_git: bool,
}

impl Outcome {
    fn applied(cleanup_warnings: Vec<String>) -> Self {
        Self {
            applied: true,
            failure: None,
            cleanup_warnings,
            synced: BTreeMap::new(),
            review_git: false,
        }
    }

    fn not_applied(failure: Option<SwapFailure>) -> Self {
        Self {
            applied: false,
            failure,
            cleanup_warnings: Vec::new(),
            synced: BTreeMap::new(),
            review_git: false,
        }
    }

    fn wrote(&self, actions: &[Planned]) -> bool {
        self.applied && actions.iter().any(|a| a.kind.writes_metadata())
    }
}

struct Report<'a> {
    resolution: &'a RootResolution,
    dry_run: bool,
    actions: &'a [Planned],
    block_reasons: &'a [Value],
    outcome: Option<&'a Outcome>,
}

#[derive(Serialize)]
struct JsonReport<'a> {
    registry: RegistryMeta,
    dry_run: bool,
    applicable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    applied: Option<bool>,
    blocked: bool,
    actions: Vec<Value>,
    block_reasons: &'a [Value],
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_message: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recovery_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cleanup_warnings: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    synced: Option<&'a BTreeMap<String, ImmediateSyncSummary>>,
    next_actions: Vec<NextAction>,
}

impl Report<'_> {
    fn blocked(&self) -> bool {
        !self.block_reasons.is_empty()
    }

    fn has_writes(&self) -> bool {
        self.actions.iter().any(|a| a.kind.writes_metadata())
    }

    fn result(&self, action: &Planned) -> &'static str {
        let outcome = self.outcome.expect("results exist only for real runs");
        if action.kind.is_block() {
            return "blocked";
        }
        match action.kind {
            Kind::Unchanged => return "unchanged",
            Kind::SkipCustomized => return "skipped",
            _ => {}
        }
        if outcome.failure.is_some() {
            return "failed";
        }
        if !outcome.applied {
            return "not_applied";
        }
        match action.kind {
            Kind::Update => "updated",
            Kind::Restore => "restored",
            Kind::MetadataUpdate => "metadata_updated",
            Kind::KeepLocal => "kept_local",
            _ => unreachable!("handled above"),
        }
    }

    fn top_next_actions(&self) -> Vec<NextAction> {
        match self.outcome {
            Some(outcome) if outcome.review_git && outcome.wrote(self.actions) => {
                vec![NextAction {
                    intent: "review_git",
                    command: "git diff".into(),
                    summary: "Review updated seed files before committing and pushing your registry",
                }]
            }
            _ => Vec::new(),
        }
    }

    fn json(&self) -> Value {
        let actions: Vec<Value> = self
            .actions
            .iter()
            .map(|action| {
                let mut row = json!({
                    "skill": action.skill,
                    "action": action.kind.label(),
                    "forced": action.forced,
                    "from_revision": action.from_revision,
                    "to_revision": seeds::bundled_revision(),
                    "from_hash": action.from_hash,
                    "to_hash": action.to_hash,
                });
                if self.outcome.is_some() {
                    row["result"] = json!(self.result(action));
                }
                row["reason"] = json!(action.reason);
                if !action.untracked.is_empty() {
                    row["untracked"] = json!(action.untracked);
                }
                row["next_actions"] = json!(action.next_actions);
                row
            })
            .collect();
        let blocked = self.blocked();
        let (applied, summary, failure_message, recovery_paths, cleanup_warnings, synced) =
            if let Some(outcome) = self.outcome {
                let count = |result: &str| {
                    self.actions
                        .iter()
                        .filter(|a| self.result(a) == result)
                        .count()
                };
                let summary = json!({
                    "updated": count("updated"),
                    "restored": count("restored"),
                    "metadata_updated": count("metadata_updated"),
                    "kept_local": count("kept_local"),
                    "skipped_customized": count("skipped"),
                    "unchanged": count("unchanged"),
                    "blocked": count("blocked"),
                    "failed": count("failed"),
                });
                let (failure_message, recovery_paths) = match &outcome.failure {
                    Some(failure) => (
                        Some(failure.message.as_str()),
                        failure
                            .recovery_paths
                            .iter()
                            .map(|path| display_path(path))
                            .collect(),
                    ),
                    None => (None, Vec::new()),
                };
                (
                    Some(outcome.applied),
                    Some(summary),
                    failure_message,
                    recovery_paths,
                    Some(outcome.cleanup_warnings.as_slice()),
                    Some(&outcome.synced),
                )
            } else {
                (None, None, None, Vec::new(), None, None)
            };
        serde_json::to_value(JsonReport {
            registry: self.resolution.meta(),
            dry_run: self.dry_run,
            applicable: !blocked,
            applied,
            blocked,
            actions,
            block_reasons: self.block_reasons,
            summary,
            failure_message,
            recovery_paths,
            cleanup_warnings,
            synced,
            next_actions: self.top_next_actions(),
        })
        .expect("JsonReport always serializes")
    }

    fn emit(&self, json: bool) {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&self.json()).expect("JSON values always serialize")
            );
        } else {
            self.print_text();
        }
    }

    fn verb(&self, action: &Planned) -> &'static str {
        if action.kind.is_block() {
            return "BLOCKED";
        }
        if self.dry_run {
            return match action.kind {
                Kind::Update => "would update",
                Kind::Restore => "would restore",
                Kind::MetadataUpdate => "would update metadata",
                Kind::KeepLocal => "would keep local",
                Kind::SkipCustomized => "skipped (customized)",
                _ => "unchanged",
            };
        }
        match self.result(action) {
            "updated" => "updated",
            "restored" => "restored",
            "metadata_updated" => "metadata updated",
            "kept_local" => "kept local",
            "skipped" => "skipped (customized)",
            "unchanged" => "unchanged",
            "failed" => "FAILED",
            _ => "not applied",
        }
    }

    fn print_text(&self) {
        let bundled = seeds::bundled_revision();
        if self.dry_run {
            println!("Dry run — nothing written");
        }
        if self.actions.is_empty() {
            println!("No registered built-in seed skills found.");
        } else {
            println!("Seeds (bundled {bundled}):");
        }
        for action in self.actions {
            let revision = match (&action.from_revision, action.kind) {
                (_, Kind::Unchanged) => String::new(),
                (Some(from), _) if from != bundled => format!(" ({from} -> {bundled})"),
                (None, _) => format!(" (-> {bundled})"),
                _ => String::new(),
            };
            let forced = if action.forced { " [--force]" } else { "" };
            let label = if action.kind.is_block() {
                format!(" {}", action.kind.label())
            } else {
                String::new()
            };
            println!(
                "  {}:{label} {}{revision}{forced}",
                self.verb(action),
                action.skill
            );
            if let Some(reason) = &action.reason {
                println!("    {reason}");
            }
            for next in &action.next_actions {
                println!("    hint: {}  # {}", next.command, next.summary);
            }
        }
        for reason in self.block_reasons.iter().filter(|r| r["skill"].is_null()) {
            println!(
                "BLOCKED: {}",
                reason["message"].as_str().unwrap_or_default()
            );
        }
        let Some(outcome) = self.outcome else {
            if !self.blocked() && self.has_writes() {
                super::print_would_cache_root(self.resolution);
            }
            return;
        };
        if let Some(failure) = &outcome.failure {
            println!("FAILED: {}", failure.message);
            for path in &failure.recovery_paths {
                println!("  recovery: {}", display_path(path));
            }
        } else if !outcome.applied {
            println!("Nothing written; resolve the blocked seed(s) above and re-run.");
        }
        for (skill, summary) in &outcome.synced {
            summary.print_text(skill);
        }
        for warning in &outcome.cleanup_warnings {
            println!("  warn: {warning}");
        }
        if outcome.review_git && outcome.wrote(self.actions) {
            println!("Next: review changes with 'git diff', then commit and push your registry.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_dir(dir: &Path, text: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("SKILL.md"), text).unwrap();
    }

    fn read(dir: &Path) -> String {
        fs::read_to_string(dir.join("SKILL.md")).unwrap()
    }

    struct Setup {
        _temp: tempfile::TempDir,
        ops: Vec<SwapOp>,
    }

    /// Two seeds `a` and `b` with "old-*" in place and "new-*" staged.
    fn setup() -> Setup {
        let temp = tempfile::tempdir().unwrap();
        let skills = temp.path().join("skills");
        let work = temp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let ops = ["a", "b"]
            .into_iter()
            .map(|name| {
                let target = skills.join(name);
                let stage = work.join(format!("stage-{name}"));
                write_dir(&target, &format!("old-{name}"));
                write_dir(&stage, &format!("new-{name}"));
                let installed_hash = hash::hash_directory(&stage).unwrap();
                let installed_modes = snapshot_file_modes(&stage).unwrap();
                SwapOp {
                    target,
                    stage,
                    backup: Some(work.join(format!("backup-{name}"))),
                    recovery: work.join(format!("recovered-{name}")),
                    expected_hash: None,
                    expected_untracked: Vec::new(),
                    installed_hash,
                    installed_modes,
                    skill: name.into(),
                }
            })
            .collect();
        Setup { _temp: temp, ops }
    }

    /// A rename that fails on the listed 1-based calls.
    fn failing_rename(fail_on: &'static [usize]) -> impl FnMut(&Path, &Path) -> io::Result<()> {
        let mut calls = 0;
        move |from, to| {
            calls += 1;
            if fail_on.contains(&calls) {
                Err(io::Error::other(format!("injected failure #{calls}")))
            } else {
                fs::rename(from, to)
            }
        }
    }

    #[test]
    fn swaps_and_commits_when_nothing_fails() {
        let setup = setup();
        let mut committed = false;
        run_swaps(
            &setup.ops,
            &mut |from, to| fs::rename(from, to),
            &mut |_| Ok(()),
            &mut || {
                committed = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(committed);
        for (op, name) in setup.ops.iter().zip(["a", "b"]) {
            assert_eq!(read(&op.target), format!("new-{name}"));
            assert_eq!(read(op.backup.as_ref().unwrap()), format!("old-{name}"));
        }
    }

    #[test]
    fn failed_second_swap_restores_everything() {
        let setup = setup();
        // Calls: a target->backup (1), a stage->target (2), b target->backup (3),
        // b stage->target (4, fails), then the rollback renames.
        let mut rename = failing_rename(&[4]);
        let failure = run_swaps(&setup.ops, &mut rename, &mut |_| Ok(()), &mut || {
            panic!("commit must not run after a failed swap")
        })
        .unwrap_err();
        assert!(!failure.rollback_failed, "{failure:?}");
        assert!(!failure.plan_changed);
        assert!(failure.recovery_paths.is_empty());
        for (op, name) in setup.ops.iter().zip(["a", "b"]) {
            assert_eq!(read(&op.target), format!("old-{name}"));
            assert!(!op.backup.as_ref().unwrap().exists());
        }
    }

    #[test]
    fn failed_commit_rolls_back_every_swap() {
        let setup = setup();
        let failure = run_swaps(
            &setup.ops,
            &mut |from, to| fs::rename(from, to),
            &mut |_| Ok(()),
            &mut || Err(Error::Manifest("injected commit failure".into())),
        )
        .unwrap_err();
        assert!(failure.message.contains("injected commit failure"));
        assert!(!failure.rollback_failed);
        for (op, name) in setup.ops.iter().zip(["a", "b"]) {
            assert_eq!(read(&op.target), format!("old-{name}"));
            assert_eq!(read(&op.stage), format!("new-{name}"));
        }
    }

    #[test]
    fn failed_rollback_keeps_backups_and_reports_them() {
        let setup = setup();
        // Swaps take calls 1-4; the commit fails; rollback of b is calls 5-6,
        // rollback of a is calls 7 (target->stage) and 8 (backup->target, fails).
        let mut rename = failing_rename(&[8]);
        let failure = run_swaps(&setup.ops, &mut rename, &mut |_| Ok(()), &mut || {
            Err(Error::Manifest("injected commit failure".into()))
        })
        .unwrap_err();
        assert!(failure.rollback_failed);
        assert!(!failure.plan_changed);
        let backup_a = setup.ops[0].backup.clone().unwrap();
        assert_eq!(failure.recovery_paths, vec![backup_a.clone()]);
        assert_eq!(read(&backup_a), "old-a");
        assert!(failure.message.contains(&display_path(&backup_a)));
        assert_eq!(read(&setup.ops[1].target), "old-b");
    }

    #[test]
    fn failed_restore_of_failing_swap_keeps_its_backup() {
        let setup = setup();
        // a swaps (1, 2); b: target->backup (3), stage->target (4, fails),
        // backup->target (5, fails); then a rolls back (6, 7).
        let mut rename = failing_rename(&[4, 5]);
        let failure =
            run_swaps(&setup.ops, &mut rename, &mut |_| Ok(()), &mut || Ok(())).unwrap_err();
        assert!(failure.rollback_failed);
        let backup_b = setup.ops[1].backup.clone().unwrap();
        assert_eq!(failure.recovery_paths, vec![backup_b.clone()]);
        assert_eq!(read(&backup_b), "old-b");
        assert_eq!(read(&setup.ops[0].target), "old-a");
    }

    #[test]
    fn changed_target_aborts_as_plan_changed_after_rollback() {
        let setup = setup();
        let mut verified = 0;
        let failure = run_swaps(
            &setup.ops,
            &mut |from, to| fs::rename(from, to),
            &mut |_| {
                verified += 1;
                if verified == 2 {
                    Err("changed".into())
                } else {
                    Ok(())
                }
            },
            &mut || panic!("commit must not run"),
        )
        .unwrap_err();
        assert!(failure.plan_changed);
        assert_eq!(read(&setup.ops[0].target), "old-a");
        assert_eq!(read(&setup.ops[1].target), "old-b");
    }

    #[test]
    fn rollback_preserves_concurrent_edit_instead_of_deleting_it() {
        let setup = setup();
        let mut verified = 0;
        let first_target = setup.ops[0].target.clone();
        let failure = run_swaps(
            &setup.ops,
            &mut |from, to| fs::rename(from, to),
            &mut |_| {
                verified += 1;
                if verified == 2 {
                    // Simulate a concurrent edit to the first already-swapped seed
                    // right before the second seed fails verification.
                    fs::write(first_target.join("concurrent.txt"), "keep-me").unwrap();
                    Err("second seed changed".into())
                } else {
                    Ok(())
                }
            },
            &mut || panic!("commit must not run"),
        )
        .unwrap_err();
        assert!(!failure.rollback_failed);
        assert!(
            !failure.plan_changed,
            "concurrent-edit preservation must surface recovery_paths rather than silent plan_changed"
        );
        assert_eq!(failure.recovery_paths, vec![setup.ops[0].recovery.clone()]);
        assert_eq!(read(&setup.ops[0].target), "old-a");
        assert!(!setup.ops[0].target.join("concurrent.txt").exists());
        assert_eq!(
            fs::read_to_string(setup.ops[0].recovery.join("concurrent.txt")).unwrap(),
            "keep-me"
        );
        assert!(
            failure
                .message
                .contains(&display_path(&setup.ops[0].recovery))
        );
    }

    #[test]
    fn rollback_of_restore_preserves_concurrent_edit_and_untracks_target() {
        let temp = tempfile::tempdir().unwrap();
        let skills = temp.path().join("skills");
        let work = temp.path().join("work");
        fs::create_dir_all(&skills).unwrap();
        fs::create_dir_all(&work).unwrap();
        let target = skills.join("a");
        let stage = work.join("stage-a");
        write_dir(&stage, "new-a");
        let installed_hash = hash::hash_directory(&stage).unwrap();
        let installed_modes = snapshot_file_modes(&stage).unwrap();
        let recovery = work.join("recovered-a");
        let op = SwapOp {
            target: target.clone(),
            stage,
            backup: None,
            recovery: recovery.clone(),
            expected_hash: None,
            expected_untracked: Vec::new(),
            installed_hash,
            installed_modes,
            skill: "a".into(),
        };
        let failure = run_swaps(
            &[op],
            &mut |from, to| fs::rename(from, to),
            &mut |_| Ok(()),
            &mut || {
                // Concurrent untracked edit in the newly restored seed before commit fails.
                fs::create_dir_all(target.join(".omc")).unwrap();
                fs::write(target.join(".omc/note.md"), "user-note").unwrap();
                Err(Error::Manifest("injected commit failure".into()))
            },
        )
        .unwrap_err();
        assert!(!failure.rollback_failed);
        assert!(!target.exists(), "restored target should be removed");
        assert_eq!(failure.recovery_paths, vec![recovery.clone()]);
        assert_eq!(
            fs::read_to_string(recovery.join(".omc/note.md")).unwrap(),
            "user-note"
        );
    }

    #[test]
    fn same_plan_detects_changed_skills_root_target_path() {
        let make = |dir: &str, parent: &str| Planned {
            skill: "my-skills".into(),
            kind: Kind::Update,
            forced: false,
            from_revision: Some("1.4.0".into()),
            from_hash: Some("sha256:old".into()),
            to_hash: "sha256:new".into(),
            metadata_source_hash: None,
            target_dir: PathBuf::from(dir),
            target_parent_canonical: Some(PathBuf::from(parent)),
            reason: None,
            next_actions: Vec::new(),
            untracked: Vec::new(),
        };
        let a = vec![make("/reg/skills/my-skills", "/reg/skills")];
        let b = vec![make("/reg/other-skills/my-skills", "/reg/other-skills")];
        let c = vec![make("/reg/skills/my-skills", "/external/repointed")];
        assert!(same_plan(&a, &a));
        assert!(!same_plan(&a, &b));
        assert!(!same_plan(&a, &c));
    }

    #[test]
    fn failure_report_uses_failure_message_and_recovery_paths_without_error_key() {
        let temp = tempfile::tempdir().unwrap();
        let manifest_path = temp.path().join(MANIFEST_FILE);
        fs::write(
            &manifest_path,
            "schema_version = 1\nskills_root = \"skills\"\n",
        )
        .unwrap();
        let resolution = root::resolve_root(Some(temp.path()), false).unwrap();
        let actions = vec![Planned {
            skill: "my-skills".into(),
            kind: Kind::Update,
            forced: false,
            from_revision: Some("1.4.0".into()),
            from_hash: Some("sha256:old".into()),
            to_hash: "sha256:new".into(),
            metadata_source_hash: None,
            target_dir: temp.path().join("skills/my-skills"),
            target_parent_canonical: None,
            reason: None,
            next_actions: Vec::new(),
            untracked: Vec::new(),
        }];

        // Failure with recovery paths.
        let recovery = temp.path().join("work/recovered-my-skills");
        let outcome = Outcome::not_applied(Some(SwapFailure {
            message: "rollback preserved concurrent edits".into(),
            plan_changed: false,
            rollback_failed: false,
            recovery_paths: vec![recovery.clone()],
        }));
        let payload = Report {
            resolution: &resolution,
            dry_run: false,
            actions: &actions,
            block_reasons: &[],
            outcome: Some(&outcome),
        }
        .json();
        assert!(payload.get("error").is_none(), "{payload:#}");
        assert!(payload.get("retained_backups").is_none(), "{payload:#}");
        assert_eq!(
            payload["failure_message"],
            "rollback preserved concurrent edits"
        );
        assert_eq!(payload["recovery_paths"], json!([display_path(&recovery)]));
        assert_eq!(payload["actions"][0]["result"], "failed");
        assert_eq!(payload["summary"]["failed"], 1);

        // Failure without recovery paths omits `recovery_paths`.
        let outcome = Outcome::not_applied(Some(SwapFailure::simple("commit failed".into())));
        let payload = Report {
            resolution: &resolution,
            dry_run: false,
            actions: &actions,
            block_reasons: &[],
            outcome: Some(&outcome),
        }
        .json();
        assert!(payload.get("error").is_none(), "{payload:#}");
        assert_eq!(payload["failure_message"], "commit failed");
        assert!(payload.get("recovery_paths").is_none(), "{payload:#}");
    }

    #[cfg(unix)]
    #[test]
    fn rollback_preserves_concurrent_permission_edit() {
        use std::os::unix::fs::PermissionsExt;

        let setup = setup();
        let mut verified = 0;
        let first_file = setup.ops[0].target.join("SKILL.md");
        let failure = run_swaps(
            &setup.ops,
            &mut |from, to| fs::rename(from, to),
            &mut |_| {
                verified += 1;
                if verified == 2 {
                    // Concurrent chmod on the first already-swapped seed before
                    // the second seed fails pre-swap verification.
                    let mut perms = fs::metadata(&first_file).unwrap().permissions();
                    perms.set_mode(0o755);
                    fs::set_permissions(&first_file, perms).unwrap();
                    Err("second seed changed".into())
                } else {
                    Ok(())
                }
            },
            &mut || panic!("commit must not run after failed second verify"),
        )
        .unwrap_err();
        assert!(!failure.rollback_failed);
        assert!(!failure.plan_changed);
        assert_eq!(failure.recovery_paths, vec![setup.ops[0].recovery.clone()]);
        assert_eq!(read(&setup.ops[0].target), "old-a");
        let recovered_mode = fs::metadata(setup.ops[0].recovery.join("SKILL.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(recovered_mode, 0o755);

        // Also verify a directory chmod on the installed seed root is preserved
        // even when it occurs immediately before the rollback rename.
        let setup_dir = tests::setup();
        let target_dir = setup_dir.ops[0].target.clone();
        let mut verified = 0;
        let failure = run_swaps(
            &setup_dir.ops,
            &mut |from, to| fs::rename(from, to),
            &mut |_| {
                verified += 1;
                if verified == 2 {
                    let mut perms = fs::metadata(&target_dir).unwrap().permissions();
                    perms.set_mode(0o700);
                    fs::set_permissions(&target_dir, perms).unwrap();
                    Err("second seed changed".into())
                } else {
                    Ok(())
                }
            },
            &mut || panic!("commit must not run after failed second verify"),
        )
        .unwrap_err();
        assert!(!failure.rollback_failed);
        assert_eq!(
            failure.recovery_paths,
            vec![setup_dir.ops[0].recovery.clone()]
        );
        let recovered_dir_mode = fs::metadata(&setup_dir.ops[0].recovery)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(recovered_dir_mode, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn pinned_physical_skills_dir_ignores_repointed_skills_root_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let real_skills = temp.path().join("real-skills");
        let host_dir = temp.path().join("host-claude");
        let skills_link = temp.path().join("skills-link");
        fs::create_dir_all(&real_skills).unwrap();
        fs::create_dir_all(&host_dir).unwrap();
        write_dir(&real_skills.join("a"), "old-a");
        write_dir(&host_dir.join("a"), "host-original");
        std::os::unix::fs::symlink(&real_skills, &skills_link).unwrap();

        // Pin the physical directory before any repointing occurs.
        let pinned = fs::canonicalize(&skills_link).unwrap();
        let work = temp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let stage = work.join("stage-a");
        write_dir(&stage, "new-a");
        let installed_hash = hash::hash_directory(&stage).unwrap();
        let installed_modes = snapshot_file_modes(&stage).unwrap();
        let op = SwapOp {
            target: pinned.join("a"),
            stage,
            backup: Some(work.join("backup-a")),
            recovery: work.join("recovered-a"),
            expected_hash: None,
            expected_untracked: Vec::new(),
            installed_hash,
            installed_modes,
            skill: "a".into(),
        };

        // Repoint skills_link to host_dir after staging begins.
        fs::remove_file(&skills_link).unwrap();
        std::os::unix::fs::symlink(&host_dir, &skills_link).unwrap();

        run_swaps(
            &[op],
            &mut |from, to| fs::rename(from, to),
            &mut |_| Ok(()),
            &mut || Ok(()),
        )
        .unwrap();

        assert_eq!(read(&real_skills.join("a")), "new-a");
        assert_eq!(read(&host_dir.join("a")), "host-original");
    }
}
