//! sync and bootstrap command handlers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;

use serde::Serialize;
use serde_json::{Value, json};

use super::config_error;
use crate::Error;
use crate::check::validate::{ValidationResult, validate_skill, validate_skill_for_host};
use crate::cli::*;
use crate::drive::apply::{self, Connection, CopySnapshot, Outcome, PreparedConnection};
use crate::drive::hosts::get_host;
use crate::drive::link::{EntryKind, LinkKind, entry_kind};
use crate::drive::plan::{self, Action, BlockKind, PlanItem, SharedDestinations, SyncScope};
use crate::drive::state::{State, StateLock, default_state_path};
use crate::platform::paths::display_path;
use crate::registry::manifest::{
    CliOverrides, InstallMode, Manifest, Skill, load_manifest, select_names, selected_skills,
};
use crate::registry::root::{self, resolve_hosts};

// ---------------------------------------------------------------- sync

pub fn sync(args: &SyncArgs) -> ExitCode {
    if let Some(message) = sync_usage_error(args) {
        return config_error(message);
    }
    let ConnectManifest {
        manifest,
        resolution,
        _state_lock,
        refusal,
    } = match load_connect_manifest(!args.dry_run && !args.check, args.json) {
        Ok(loaded) => loaded,
        Err(e) => return config_error(e),
    };
    sync_manifest_with_resolution(&manifest, args, Some(&resolution), refusal.as_deref())
}

/// Sync against an already loaded manifest.
pub fn sync_manifest(manifest: &Manifest, args: &SyncArgs) -> ExitCode {
    if let Some(message) = sync_usage_error(args) {
        return config_error(message);
    }
    let _state_lock = match lock_state(!args.dry_run && !args.check) {
        Ok(lock) => lock,
        Err(e) => return config_error(e),
    };
    sync_manifest_with_resolution(manifest, args, None, None)
}

fn sync_usage_error(args: &SyncArgs) -> Option<&'static str> {
    if args.force {
        if args.check {
            return Some("sync --force cannot be combined with --check");
        }
        if !args.groups.is_empty() {
            return Some(
                "sync --force cannot be combined with --group; name the specific skill(s)",
            );
        }
        if args.skills.is_empty() {
            return Some("sync --force requires one or more explicit skill names");
        }
    }
    if args.json && args.check {
        return Some("sync --json is not supported with --check; use --dry-run --json");
    }
    None
}

/// Sync for a caller that already holds the state lock (the post-commit hook).
pub fn sync_locked(
    manifest: &Manifest,
    args: &SyncArgs,
    resolution: &root::RootResolution,
) -> ExitCode {
    sync_manifest_with_resolution(manifest, args, Some(resolution), None)
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct NextAction {
    pub intent: &'static str,
    pub command: String,
    pub summary: &'static str,
}

impl NextAction {
    fn new(intent: &'static str, command: String, summary: &'static str) -> Self {
        Self {
            intent,
            command,
            summary,
        }
    }
}

fn next_actions_for(item: &PlanItem) -> Vec<NextAction> {
    let skill = &item.skill;
    let host = &item.host;
    let inspect_diff = || {
        NextAction::new(
            "inspect_diff",
            format!("my-skills diff {skill} --host {host} --patch"),
            "Review changes in the host entry",
        )
    };
    let sync_command = || format!("my-skills sync {skill} --host {host} --force");
    match item.block_kind {
        Some(
            kind @ (BlockKind::DriftedCopy
            | BlockKind::ConflictCopy
            | BlockKind::DriftedLink
            | BlockKind::Unmanaged),
        ) => {
            let mut actions = Vec::new();
            if kind != BlockKind::Unmanaged {
                actions.push(inspect_diff());
            }
            actions.push(NextAction::new(
                "overwrite_host",
                sync_command(),
                "Replace the host entry with the canonical skill",
            ));
            if matches!(entry_kind(&item.destination), Ok(EntryKind::Dir)) {
                actions.push(NextAction::new(
                    "adopt_host",
                    format!("my-skills import --from {host} {skill} --force"),
                    "Import the host directory as the canonical skill",
                ));
            }
            actions
        }
        Some(BlockKind::DriftedPrune) => vec![
            inspect_diff(),
            NextAction::new(
                "force_prune",
                sync_command(),
                "Remove the locally changed host entry",
            ),
        ],
        Some(BlockKind::Foreign) => vec![NextAction::new(
            "inspect_owner",
            "my-skills doctor --quick".into(),
            "Check which registry is active",
        )],
        Some(
            BlockKind::SharedDestination
            | BlockKind::SharedModeConflict
            | BlockKind::SharedIncompatible,
        ) => vec![NextAction::new(
            "inspect_manifest",
            format!("my-skills skills {skill} --json"),
            "Review the skill's host configuration",
        )],
        Some(
            BlockKind::CanonicalOverlap
            | BlockKind::MissingCanonical
            | BlockKind::MismatchedDestination,
        )
        | None => Vec::new(),
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SyncedHostResult {
    pub host: String,
    pub action: String,
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next_actions: Vec<NextAction>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ImmediateSyncSummary {
    pub ok: bool,
    pub blocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub hosts: Vec<SyncedHostResult>,
}

#[allow(dead_code)]
impl ImmediateSyncSummary {
    fn failed(skill: &str, err: impl std::fmt::Display) -> Self {
        Self {
            ok: false,
            blocked: true,
            error: Some(format!("{err}; retry with 'my-skills sync {skill}'")),
            hosts: Vec::new(),
        }
    }

    pub(crate) fn exit_code(&self) -> ExitCode {
        if self.ok && !self.blocked {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        }
    }

    pub(crate) fn print_text(&self, skill: &str) {
        if let Some(error) = &self.error {
            println!("  sync deferred: {error}");
        }
        for host in &self.hosts {
            let pair = format!("{skill} -> {}", host.host);
            match host.result.as_str() {
                "created" | "updated" | "unchanged" => {
                    let mode_suffix = host
                        .mode
                        .as_deref()
                        .map(|m| format!(" ({m})"))
                        .unwrap_or_default();
                    println!("  {}: {pair}{mode_suffix}", host.result);
                }
                "blocked" => {
                    println!("  BLOCKED: {pair}");
                    if let Some(reason) = &host.reason {
                        println!("    {reason}");
                    }
                    print_next_actions(&host.next_actions);
                }
                _ => {
                    let reason = host.reason.as_deref().unwrap_or("failed");
                    println!("  FAILED: {pair} ({reason})");
                }
            }
        }
    }
}

/// Immediately connect a newly created or imported skill across all enabled
/// hosts after `EditLock` (and any prior `StateLock`) has been released.
///
/// Never writes to stdout so `new --json` and `import --json` always emit a
/// single valid JSON document. Any post-registration error is captured inside
/// `ImmediateSyncSummary` so the already-committed registration stays intact.
#[allow(dead_code)]
pub(crate) fn sync_registered_skill(
    resolution: &root::RootResolution,
    skill_name: &str,
) -> ImmediateSyncSummary {
    let _state_lock = match StateLock::acquire(&default_state_path()) {
        Ok(lock) => lock,
        Err(err) => return ImmediateSyncSummary::failed(skill_name, err),
    };
    if let Err(err) = resolution.recheck_write() {
        return ImmediateSyncSummary::failed(skill_name, err);
    }
    let manifest = match load_manifest(&resolution.root, &CliOverrides::default()) {
        Ok(manifest) => manifest,
        Err(err) => return ImmediateSyncSummary::failed(skill_name, err),
    };
    let Some(skill) = manifest.skills.get(skill_name).filter(|s| s.enabled) else {
        return ImmediateSyncSummary {
            ok: true,
            blocked: false,
            error: None,
            hosts: Vec::new(),
        };
    };
    let hosts = match resolve_hosts(&manifest, None) {
        Ok(hosts) => hosts,
        Err(err) => return ImmediateSyncSummary::failed(skill_name, err),
    };
    let mut state = match State::load(None) {
        Ok(state) => state,
        Err(err) => return ImmediateSyncSummary::failed(skill_name, err),
    };
    let skills = [skill];
    let scope = SyncScope {
        skills: &skills,
        hosts: &hosts,
        include_orphans: false,
        prune: false,
    };
    let mut items = match plan::plan_sync(&manifest, &state, &scope, None) {
        Ok(items) => items,
        Err(err) => return ImmediateSyncSummary::failed(skill_name, err),
    };
    let shared = match plan::group_destinations(&manifest, &state, &mut items) {
        Ok(shared) => shared,
        Err(err) => return ImmediateSyncSummary::failed(skill_name, err),
    };
    if shared.incompatible {
        return ImmediateSyncSummary {
            ok: false,
            blocked: true,
            error: None,
            hosts: items
                .iter()
                .map(|item| SyncedHostResult {
                    host: item.host.clone(),
                    action: item.action.label().to_ascii_lowercase(),
                    result: "blocked".into(),
                    mode: None,
                    reason: Some(item.reason.clone()),
                    next_actions: next_actions_for(item),
                })
                .collect(),
        };
    }
    let mut prepared = PreparedPlan::new(&items).with_groups(shared.groups);
    let checks = check_targets(&manifest, &skills, &hosts, &prepared, CheckScope::Wanted);
    let validation = validate_selected(&checks, Some(&prepared));
    if let Some(failed) = validation.iter().find(|check| !check.ok) {
        return ImmediateSyncSummary::failed(skill_name, failed.errors.join("; "));
    }
    let fallback_checks = prepared.prepare_links();
    let fallback_validation = validate_selected(&fallback_checks, None);
    if let Some(failed) = fallback_validation.iter().find(|check| !check.ok) {
        return ImmediateSyncSummary::failed(skill_name, failed.errors.join("; "));
    }
    remember_write_root(Some(resolution), &items);
    let batch = apply_plan(prepared, &mut state, true, true);
    let mut host_results = Vec::with_capacity(items.len());
    for (item, res) in items.iter().zip(&batch.results) {
        let status = match res.status {
            ApplyStatus::Created => "created",
            ApplyStatus::Updated => "updated",
            ApplyStatus::Removed => "removed",
            ApplyStatus::Unchanged => "unchanged",
            ApplyStatus::Blocked => "blocked",
            ApplyStatus::Failed => "failed",
            ApplyStatus::Skipped => "skipped",
        };
        host_results.push(SyncedHostResult {
            host: item.host.clone(),
            action: item.action.label().to_ascii_lowercase(),
            result: status.into(),
            mode: res.mode.map(|m| mode_label(m).to_owned()),
            reason: res
                .error
                .clone()
                .or_else(|| item.action.is_block().then(|| item.reason.clone())),
            next_actions: next_actions_for(item),
        });
    }
    let blocked = batch
        .results
        .iter()
        .any(|res| res.status == ApplyStatus::Blocked);
    let ok = batch.succeeded();
    ImmediateSyncSummary {
        ok,
        blocked,
        error: None,
        hosts: host_results,
    }
}

fn sync_manifest_with_resolution(
    manifest: &Manifest,
    args: &SyncArgs,
    resolution: Option<&root::RootResolution>,
    refusal: Option<&str>,
) -> ExitCode {
    let hosts = match resolve_hosts(manifest, args.host.as_deref()) {
        Ok(h) => h,
        Err(e) => return config_error(e),
    };
    // By default, sync looks at every registered skill so prune sees disabled
    // skills too. `--all` connects disabled skills within the selected scope.
    let requested = match select_names(manifest, &args.skills, &args.groups) {
        Ok(requested) => requested,
        Err(e) => return config_error(e),
    };
    let scoped = match selected_skills(manifest, &requested, true) {
        Ok(skills) => skills,
        Err(e) => return config_error(e),
    };
    let scoped: Vec<Skill> = scoped
        .into_iter()
        .filter(|skill| !args.exclude.contains(&skill.name))
        .cloned()
        .map(|mut s| {
            if args.all {
                s.enabled = true;
            }
            s
        })
        .collect();
    let skills: Vec<&Skill> = scoped.iter().collect();
    let state = match State::load(None) {
        Ok(s) => s,
        Err(e) => return config_error(e),
    };

    let scope = SyncScope {
        skills: &skills,
        hosts: &hosts,
        include_orphans: requested.is_empty(),
        prune: !args.no_prune,
    };
    let requested_mode = args.mode.map(Into::into);
    let mut items = match plan::plan_sync(manifest, &state, &scope, requested_mode) {
        Ok(items) => items,
        Err(e) => return config_error(e),
    };
    // Excluded skills are untouched, including by the orphan prune.
    items.retain(|item| !args.exclude.contains(&item.skill));
    let shared = match plan::group_destinations(manifest, &state, &mut items) {
        Ok(shared) => shared,
        Err(err) => return config_error(err),
    };
    let shared = if args.force
        && refusal.is_none()
        && resolution
            .and_then(root::RootResolution::write_refusal)
            .is_none()
    {
        let pass2 = match plan::apply_force(manifest, &state, &mut items, requested_mode) {
            Ok(shared) => shared,
            Err(err) => return config_error(err),
        };
        SharedDestinations {
            groups: pass2.groups,
            incompatible: shared.incompatible || pass2.incompatible,
        }
    } else {
        shared
    };

    if args.check {
        // Status of every wanted pair (v0.4.1 output), plus what a real sync
        // would prune (D3). Any planned write or block is drift (spec §6.4).
        let mut drift = items
            .iter()
            .any(|i| i.action.writes() || i.action.is_block());
        let by_pair: BTreeMap<_, _> = items
            .iter()
            .map(|item| ((item.skill.as_str(), item.host.as_str()), item))
            .collect();
        for skill in &skills {
            if !skill.enabled {
                continue;
            }
            println!("{}", skill.name);
            for host in &hosts {
                match plan::status_of(manifest, skill, host, &state) {
                    Ok(status) => {
                        let item = by_pair.get(&(skill.name.as_str(), host.as_str()));
                        if let Some(item) = item.filter(|item| item.action == Action::Convert) {
                            let from = state
                                .get(&skill.name, host)
                                .expect("conversion requires an existing record")
                                .mode;
                            println!(
                                "  {host:8} CONVERT ({} -> {})",
                                mode_label(from),
                                mode_label(item.mode)
                            );
                        } else if let Some(item) = item.filter(|item| item.action.is_block())
                            && matches!(status, plan::Status::Fresh | plan::Status::Stale)
                        {
                            println!("  {host:8} BLOCKED ({})", item.reason);
                        } else {
                            println!("  {host:8} {}", status.label());
                            drift |=
                                !matches!(status, plan::Status::Fresh | plan::Status::Unsupported);
                        }
                    }
                    Err(e) => return config_error(e),
                }
            }
        }
        for item in items.iter().filter(|i| i.action == Action::Remove) {
            println!("{}", item.skill);
            println!("  {:8} PRUNE ({})", item.host, item.reason);
        }
        return exit(drift);
    }

    let writes = items.iter().any(|i| i.action.writes());
    let explicit = !requested.is_empty();
    let mut report = PlanReport::unchecked(&items, resolution);
    if let Some(refusal) = refusal {
        return report.stop(BatchStop::Inactive(refusal), args.json);
    }
    if shared.incompatible && !args.dry_run {
        if !args.json {
            print_plan_results_noop(&items);
        }
        return report.stop(BatchStop::Blocked, args.json);
    }
    let mut state = state;
    if !args.dry_run && !writes && !explicit {
        if args.json {
            let batch = apply_plan(PreparedPlan::new(&items), &mut state, args.quiet, true);
            report.print_applied(&batch, None);
        } else if !args.quiet {
            print_plan_results_noop(&items);
        }
        return exit(items.iter().any(|i| i.action.is_block()));
    }

    let prepared = PreparedPlan::new(&items).with_groups(shared.groups);
    let checked: Vec<&Skill> = skills
        .iter()
        .copied()
        .filter(|s| {
            explicit
                || items.iter().any(|i| {
                    i.skill == s.name
                        && matches!(i.action, Action::Create | Action::Update | Action::Convert)
                })
        })
        .collect();
    let scope = if explicit {
        CheckScope::Wanted
    } else {
        CheckScope::AllHosts
    };
    let checks = check_targets(manifest, &checked, &hosts, &prepared, scope);
    let validation = validate_selected(&checks, Some(&prepared));
    report.validation = &validation;
    let invalid = validation.iter().any(|check| !check.ok);
    if !args.dry_run {
        print_validation(&validation, args.json);
        if invalid {
            return report.stop(BatchStop::Blocked, args.json);
        }
    }
    if args.dry_run {
        report.print_preview(args.json);
        if !args.json {
            println!("Dry run — planned actions (nothing written):");
            print_plan(&items);
            if let Some(resolution) = resolution {
                super::print_would_cache_root(resolution);
            }
        }
        return exit(invalid);
    }

    apply_connections(
        prepared,
        &mut state,
        report,
        ApplyOptions {
            json: args.json,
            quiet: args.quiet,
        },
    )
}

fn print_plan_results_noop(items: &[PlanItem]) {
    for item in items {
        print_result_line(item, None);
    }
}

// ---------------------------------------------------------------- bootstrap

pub fn bootstrap(args: &BootstrapArgs) -> ExitCode {
    let writes = !args.dry_run && (!args.skip_skill_install || !args.no_hooks);
    let resolution = match if writes {
        resolve_write_root()
    } else {
        root::resolve_root(None, false)
    } {
        Ok(resolution) => resolution,
        Err(e) => return config_error(e),
    };
    let mut preview = vec!["my-skills".to_string(), "sync".into()];
    if let Some(host) = &args.host {
        preview.extend(["--host".into(), host.clone()]);
    }
    if args.all {
        preview.push("--all".into());
    }
    if let Some(mode) = args.mode {
        preview.extend(["--mode".into(), mode_label(mode.into()).into()]);
    }
    if args.dry_run {
        println!("Dry run - bootstrap actions (nothing installed):");
        if !args.skip_skill_install {
            preview.push("--dry-run".into());
            println!("  would run: {}", preview.join(" "));
        }
        if !args.no_hooks {
            super::hooks::preview_setup(&resolution.root);
        }
        return ExitCode::SUCCESS;
    }
    if !args.skip_skill_install {
        println!("Connecting enabled skills into agent hosts...");
        let _state_lock = match StateLock::acquire(&default_state_path()) {
            Ok(lock) => lock,
            Err(e) => return config_error(e),
        };
        if let Err(err) = resolution.recheck_write() {
            return config_error(err);
        }
        let manifest = match load_manifest(&resolution.root, &CliOverrides::default()) {
            Ok(m) => m,
            Err(e) => return config_error(e),
        };
        let sync_args = SyncArgs {
            host: args.host.clone(),
            all: args.all,
            mode: args.mode,
            ..SyncArgs::default()
        };
        let code = sync_manifest_with_resolution(&manifest, &sync_args, Some(&resolution), None);
        if code != ExitCode::SUCCESS {
            return code;
        }
    }
    if !args.no_hooks {
        if let Err(error) = resolution.recheck_write() {
            return config_error(error);
        }
        match crate::git::hooks::Git::discover(&resolution.root) {
            Ok(git) => {
                // Installing hooks is a write, so a first-run cwd registry is
                // saved as active unless sync already saved it.
                if super::hooks::fill_for_setup(&git) && !resolution.is_saved() {
                    resolution.remember();
                }
            }
            Err(_) => println!(
                "Git hooks: skipped ({})",
                super::hooks::NOT_A_GIT_REPOSITORY
            ),
        }
    }
    println!("Bootstrap complete. Run `my-skills doctor` to inspect registry configuration.");
    ExitCode::SUCCESS
}

// ---------------------------------------------------------------- shared

struct ConnectManifest {
    manifest: Manifest,
    resolution: root::RootResolution,
    _state_lock: Option<StateLock>,
    refusal: Option<String>,
}

fn load_connect_manifest(writes: bool, report_refusal: bool) -> crate::Result<ConnectManifest> {
    let cli = CliOverrides::default();
    if !writes {
        let (manifest, resolution) = root::load_manifest_resolved(&cli, false)?;
        return Ok(ConnectManifest {
            manifest,
            resolution,
            _state_lock: None,
            refusal: None,
        });
    }
    let resolution = root::resolve_root(None, false)?;
    let mut refusal = resolution.write_refusal();
    if !report_refusal && let Some(message) = refusal.take() {
        return Err(Error::Manifest(message));
    }
    // An inactive cwd is only inspected for its refusal report.
    let state_lock = lock_state(refusal.is_none())?;
    if state_lock.is_some()
        && let Err(error) = resolution.recheck_write()
    {
        if !report_refusal {
            return Err(error);
        }
        refusal = Some(error.to_string());
    }
    let manifest = load_manifest(&resolution.root, &cli)?;
    Ok(ConnectManifest {
        manifest,
        resolution,
        _state_lock: state_lock,
        refusal,
    })
}

fn lock_state(writes: bool) -> crate::Result<Option<StateLock>> {
    writes
        .then(|| StateLock::acquire(&default_state_path()))
        .transpose()
}

fn resolve_write_root() -> crate::Result<root::RootResolution> {
    let resolution = root::resolve_root(None, false)?;
    if let Some(message) = resolution.write_refusal() {
        return Err(Error::Manifest(message));
    }
    Ok(resolution)
}

// After all checks pass, remember the registry only for a plan that will write.
fn remember_write_root(resolution: Option<&root::RootResolution>, items: &[PlanItem]) {
    if let Some(resolution) = resolution
        && items.iter().any(|item| item.action.writes())
    {
        resolution.remember();
    }
}

#[derive(Clone, Serialize)]
struct ValidationCheck<'a> {
    skill: &'a str,
    host: Option<&'a str>,
    ok: bool,
    errors: Vec<String>,
    warnings: Vec<String>,
}

impl<'a> ValidationCheck<'a> {
    fn new(skill: &'a str, host: Option<&'a str>, result: ValidationResult) -> Self {
        Self {
            skill,
            host,
            ok: result.ok(),
            errors: result.errors,
            warnings: result.warnings,
        }
    }
}

type Preparation = crate::Result<Option<PreparedConnection>>;

struct PreparedPlan<'a> {
    items: &'a [PlanItem],
    connections: BTreeMap<(&'a str, &'a str), Preparation>,
    snapshots: BTreeMap<String, Rc<CopySnapshot>>,
    groups: BTreeMap<usize, Vec<usize>>,
}

impl<'a> PreparedPlan<'a> {
    fn new(items: &'a [PlanItem]) -> Self {
        let mut snapshots = BTreeMap::new();
        let connections = items
            .iter()
            .filter(|item| item.action.writes())
            .map(|item| {
                let connection = if writes_link(item) {
                    Ok(None)
                } else {
                    apply::prepare(item, &mut snapshots)
                };
                ((item.skill.as_str(), item.host.as_str()), connection)
            })
            .collect();
        Self {
            items,
            connections,
            snapshots,
            groups: BTreeMap::new(),
        }
    }

    fn with_groups(mut self, groups: BTreeMap<usize, Vec<usize>>) -> Self {
        self.groups = groups;
        self
    }

    fn prepare_links(&mut self) -> Vec<CheckTarget<'a>> {
        let mut fallbacks = BTreeMap::new();
        // Check the live canonical targets before creating even temporary
        // links. The old gate covers canonical, then any fallback has its
        // own checks on the bytes that will be installed.
        for item in self.items.iter().filter(|item| writes_link(item)) {
            let prepared = apply::prepare(item, &mut self.snapshots);
            let skill = item.skill.as_str();
            let host = item.host.as_str();
            if let Ok(Some(connection)) = &prepared
                && let Some(path) = connection.check_snapshot()
            {
                fallbacks
                    .entry(skill)
                    .or_insert_with(|| CheckTarget {
                        skill,
                        dir: path.to_owned(),
                        hosts: Vec::new(),
                    })
                    .hosts
                    .push(host);
            }
            self.connections.insert((skill, host), prepared);
        }
        fallbacks.into_values().collect()
    }

    fn snapshot<'b>(&'b self, skill: &'b str, host: &'b str) -> Option<&'b std::path::Path> {
        self.connections
            .get(&(skill, host))?
            .as_ref()
            .ok()?
            .as_ref()?
            .check_snapshot()
    }
}

fn writes_link(item: &PlanItem) -> bool {
    matches!(item.action, Action::Create | Action::Convert) && item.mode == InstallMode::Link
}

#[derive(Clone, Copy)]
enum CheckScope {
    AllHosts,
    Wanted,
}

struct CheckTarget<'a> {
    skill: &'a str,
    dir: PathBuf,
    hosts: Vec<&'a str>,
}

fn check_targets<'a>(
    manifest: &Manifest,
    skills: &[&'a Skill],
    hosts: &'a [String],
    prepared: &PreparedPlan<'_>,
    scope: CheckScope,
) -> Vec<CheckTarget<'a>> {
    let mut checks = Vec::new();
    for skill in skills {
        let mut canonical_hosts = Vec::new();
        let mut copy_hosts = Vec::new();
        let mut snapshot = None;
        for host in hosts {
            let eligible = match scope {
                CheckScope::AllHosts => skill.hosts.is_empty() || skill.hosts.contains(host),
                CheckScope::Wanted => plan::wants(manifest, skill, host),
            };
            if !eligible {
                continue;
            }
            if let Some(path) = prepared.snapshot(&skill.name, host) {
                snapshot = Some(path);
                copy_hosts.push(host.as_str());
            } else {
                canonical_hosts.push(host.as_str());
            }
        }
        if !canonical_hosts.is_empty()
            || (snapshot.is_none() && matches!(scope, CheckScope::AllHosts))
        {
            checks.push(CheckTarget {
                skill: &skill.name,
                dir: manifest.skill_dir(&skill.name),
                hosts: canonical_hosts,
            });
        }
        if let Some(path) = snapshot {
            checks.push(CheckTarget {
                skill: &skill.name,
                dir: path.to_owned(),
                hosts: copy_hosts,
            });
        }
    }
    checks
}

fn validate_selected<'a>(
    targets: &[CheckTarget<'a>],
    prepared: Option<&PreparedPlan<'a>>,
) -> Vec<ValidationCheck<'a>> {
    let mut checks = Vec::new();
    for target in targets {
        checks.push(ValidationCheck::new(
            target.skill,
            None,
            validate_skill(&target.dir),
        ));
        for host in target.hosts.iter().filter_map(|host| get_host(host)) {
            checks.push(ValidationCheck::new(
                target.skill,
                Some(host.name),
                validate_skill_for_host(&target.dir, host),
            ));
        }
    }
    if let Some(prepared) = prepared {
        for (&(skill, host), connection) in &prepared.connections {
            if let Err(error) = connection {
                checks.push(ValidationCheck {
                    skill,
                    host: Some(host),
                    ok: false,
                    errors: vec![format!("could not stage a copy: {error}")],
                    warnings: Vec::new(),
                });
            }
        }
    }
    drop_repeated_host_rows(unique_validation(checks))
}

/// A host row that only repeats the skill-level errors and warnings adds
/// nothing; keep it when it says something different, or when it was clean.
fn drop_repeated_host_rows(rows: Vec<ValidationCheck<'_>>) -> Vec<ValidationCheck<'_>> {
    let skill_level: Vec<_> = rows
        .iter()
        .filter(|row| row.host.is_none())
        .map(|row| (row.skill, row.errors.clone(), row.warnings.clone()))
        .collect();
    rows.into_iter()
        .filter_map(|mut row| {
            if row.host.is_some()
                && let Some((_, errors, warnings)) =
                    skill_level.iter().find(|(skill, ..)| *skill == row.skill)
            {
                let said_something = !row.errors.is_empty() || !row.warnings.is_empty();
                row.errors.retain(|error| !errors.contains(error));
                row.warnings.retain(|warning| !warnings.contains(warning));
                if said_something && row.errors.is_empty() && row.warnings.is_empty() {
                    return None;
                }
            }
            Some(row)
        })
        .collect()
}

fn unique_validation<'a>(
    checks: impl IntoIterator<Item = ValidationCheck<'a>>,
) -> Vec<ValidationCheck<'a>> {
    let mut unique: Vec<ValidationCheck<'_>> = Vec::new();
    for check in checks {
        if let Some(existing) = unique
            .iter_mut()
            .find(|row| row.skill == check.skill && row.host == check.host)
        {
            existing.ok &= check.ok;
            for error in check.errors {
                if !existing.errors.contains(&error) {
                    existing.errors.push(error);
                }
            }
            for warning in check.warnings {
                if !existing.warnings.contains(&warning) {
                    existing.warnings.push(warning);
                }
            }
        } else {
            unique.push(check);
        }
    }
    unique
}

fn print_validation(checks: &[ValidationCheck<'_>], json: bool) {
    let print = |line: &str| {
        if json {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    };
    let mut invalid = false;
    let mut printed = BTreeSet::new();
    for check in checks {
        if !check.ok {
            invalid = true;
            let errors: Vec<_> = check
                .errors
                .iter()
                .filter(|error| printed.insert((check.skill, *error)))
                .collect();
            if !errors.is_empty() {
                let host = check.host.map_or(String::new(), |host| format!("{host} "));
                print(&format!(
                    "[BLOCKED] {}: {host}validation failed",
                    check.skill
                ));
                for error in errors {
                    print(&format!("  error: {error}"));
                }
            }
        }
        // With --json the warnings are already in `validation[].warnings`.
        if !json {
            for warning in &check.warnings {
                if printed.insert((check.skill, warning)) {
                    print(&format!("  warn: {}: {warning}", check.skill));
                }
            }
        }
    }
    if invalid {
        eprintln!("\nNo files were changed (fix validation errors first).");
    }
}

struct ApplyOptions {
    json: bool,
    quiet: bool,
}

fn apply_connections<'a>(
    mut prepared: PreparedPlan<'a>,
    state: &mut State,
    report: PlanReport<'a>,
    output: ApplyOptions,
) -> ExitCode {
    let checks = prepared.prepare_links();
    let fallback_validation = validate_selected(&checks, None);
    print_validation(&fallback_validation, output.json);
    let invalid = fallback_validation.iter().any(|check| !check.ok);
    let validation;
    let report = if output.json && !checks.is_empty() {
        validation =
            unique_validation(report.validation.iter().cloned().chain(fallback_validation));
        PlanReport {
            validation: &validation,
            ..report
        }
    } else {
        report
    };
    if invalid {
        return report.stop(BatchStop::Blocked, output.json);
    }

    remember_write_root(report.resolution, report.items);
    let batch = apply_plan(prepared, state, output.quiet, output.json);
    if output.json {
        report.print_applied(&batch, None);
    }
    exit(!batch.succeeded())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ApplyStatus {
    Created,
    Updated,
    Removed,
    Unchanged,
    Blocked,
    Failed,
    Skipped,
}

#[derive(Clone)]
struct ItemResult {
    status: ApplyStatus,
    mode: Option<InstallMode>,
    fallback_reason: Option<String>,
    error: Option<String>,
}

impl ItemResult {
    fn new(status: ApplyStatus, mode: Option<InstallMode>, error: Option<String>) -> Self {
        Self {
            status,
            mode,
            error,
            fallback_reason: None,
        }
    }

    fn applied(item: &PlanItem, outcome: &Outcome) -> Self {
        let status = match outcome {
            Outcome::Created(_) => ApplyStatus::Created,
            Outcome::Updated | Outcome::Converted(_) => ApplyStatus::Updated,
            Outcome::Removed => ApplyStatus::Removed,
            Outcome::KeptCopyFallback { .. } | Outcome::Unchanged => ApplyStatus::Unchanged,
        };
        let mut result = Self::new(status, Some(item.mode), None);
        if let Outcome::Created(Connection::CopyFallback { reason })
        | Outcome::KeptCopyFallback { reason } = outcome
        {
            result.mode = Some(InstallMode::Copy);
            result.fallback_reason = Some(reason.clone());
        }
        result
    }
}

#[derive(Default, Serialize)]
struct ApplySummary {
    created: usize,
    updated: usize,
    removed: usize,
    unchanged: usize,
    blocked: usize,
    failed: usize,
}

#[derive(Serialize)]
struct CleanupNotice<'a> {
    skill: &'a str,
    host: &'a str,
    path: String,
    message: String,
}

struct BatchResult<'a> {
    results: Vec<ItemResult>,
    cleanup_warnings: Vec<CleanupNotice<'a>>,
}

impl<'a> BatchResult<'a> {
    fn from_plan(items: &[PlanItem], stopped: bool) -> Self {
        let results = items
            .iter()
            .map(|item| {
                if item.action.is_block() {
                    ItemResult::new(ApplyStatus::Blocked, None, Some(item.reason.clone()))
                } else if stopped && item.action.writes() {
                    ItemResult::new(ApplyStatus::Blocked, None, None)
                } else if !stopped && item.action == Action::Noop {
                    ItemResult::new(ApplyStatus::Unchanged, Some(item.mode), None)
                } else {
                    ItemResult::new(ApplyStatus::Skipped, None, None)
                }
            })
            .collect();
        Self {
            results,
            cleanup_warnings: Vec::new(),
        }
    }

    fn succeeded(&self) -> bool {
        self.results
            .iter()
            .all(|result| !matches!(result.status, ApplyStatus::Blocked | ApplyStatus::Failed))
    }

    fn summary(&self) -> ApplySummary {
        let mut summary = ApplySummary::default();
        for result in &self.results {
            match result.status {
                ApplyStatus::Created => summary.created += 1,
                ApplyStatus::Updated => summary.updated += 1,
                ApplyStatus::Removed => summary.removed += 1,
                ApplyStatus::Unchanged => summary.unchanged += 1,
                ApplyStatus::Blocked => summary.blocked += 1,
                ApplyStatus::Failed => summary.failed += 1,
                ApplyStatus::Skipped => {}
            }
        }
        summary
    }
}

/// Apply once per physical destination. The same results drive the text
/// lines and the machine-readable batch report.
fn apply_plan<'a>(
    mut plan: PreparedPlan<'a>,
    state: &mut State,
    quiet: bool,
    json: bool,
) -> BatchResult<'a> {
    let mut batch = BatchResult::from_plan(plan.items, false);
    let aliases: BTreeSet<_> = plan.groups.values().flatten().copied().collect();
    for (index, item) in plan.items.iter().enumerate() {
        if aliases.contains(&index) {
            continue;
        }
        if !item.action.writes() {
            if item.action == Action::Noop {
                batch.results[index].fallback_reason = state
                    .get(&item.skill, &item.host)
                    .and_then(|record| record.fallback_reason.clone());
            }
            if !json && (item.action.is_block() || !quiet) {
                print_result_line(item, None);
            }
            continue;
        }
        let peers = plan.groups.remove(&index).unwrap_or_default();
        let peer_items: Vec<_> = peers.iter().map(|&idx| &plan.items[idx]).collect();
        let prepared = plan
            .connections
            .remove(&(item.skill.as_str(), item.host.as_str()))
            .expect("every write has a preparation result");
        let result = prepared.and_then(|connection| {
            apply::apply_prepared_group(item, &peer_items, state, connection.as_ref())
        });
        let row = match result {
            Ok(applied) => {
                if !json {
                    for applied_item in std::iter::once(item).chain(peer_items) {
                        print_result_line(applied_item, Some(&applied.outcome));
                    }
                }
                applied.print_cleanup_warnings();
                batch
                    .cleanup_warnings
                    .extend(
                        applied
                            .cleanup_warnings
                            .iter()
                            .map(|warning| CleanupNotice {
                                skill: &item.skill,
                                host: &item.host,
                                path: display_path(&warning.path),
                                message: warning.to_string(),
                            }),
                    );
                ItemResult::applied(item, &applied.outcome)
            }
            Err(error) => {
                let status = if matches!(error, Error::CopyConflict(_)) {
                    ApplyStatus::Blocked
                } else {
                    ApplyStatus::Failed
                };
                if !json {
                    match &error {
                        Error::CopyConflict(path) => println!(
                            "  CONFLICT: {} -> {} ({path} changed locally after planning)",
                            item.skill, item.host
                        ),
                        Error::StateSave(e) => {
                            println!("  FAILED: {} -> {} (state: {e})", item.skill, item.host)
                        }
                        _ => println!("  FAILED: {} -> {} ({error})", item.skill, item.host),
                    }
                }
                ItemResult::new(status, None, Some(error.to_string()))
            }
        };
        for target in std::iter::once(index).chain(peers) {
            batch.results[target] = row.clone();
            if item.action == Action::Update && row.status == ApplyStatus::Updated {
                let target_item = &plan.items[target];
                batch.results[target].fallback_reason = state
                    .get(&target_item.skill, &target_item.host)
                    .and_then(|record| record.fallback_reason.clone());
            }
        }
    }
    batch
}

fn connection_suffix(connection: &Connection) -> String {
    match connection {
        Connection::Link(kind) => format!(" (link: {})", link_kind_label(*kind)),
        Connection::Copy => String::new(),
        Connection::CopyFallback { reason } => format!(" [copy fallback: {reason}]"),
    }
}

fn link_kind_label(kind: LinkKind) -> &'static str {
    match kind {
        LinkKind::Symlink => "symlink",
        LinkKind::Junction => "junction",
    }
}

fn print_result_line(item: &PlanItem, outcome: Option<&Outcome>) {
    let pair = format!("{} -> {}", item.skill, item.host);
    match (item.action, outcome) {
        (_, Some(Outcome::Created(c))) => println!("  created: {pair}{}", connection_suffix(c)),
        (_, Some(Outcome::Updated)) => println!("  updated: {pair}"),
        (_, Some(Outcome::Removed)) => println!("  removed: {pair} ({})", item.reason),
        (_, Some(Outcome::Converted(c))) => {
            println!("  converted: {pair}{}", connection_suffix(c))
        }
        (_, Some(Outcome::KeptCopyFallback { reason })) => {
            println!("  unchanged: {pair} [copy fallback: {reason}]")
        }
        (Action::Noop, _) => println!("  unchanged: {pair}"),
        (action, _) if action.is_block() => {
            println!("  BLOCKED: {pair}");
            println!("    {}:", item.reason);
            println!("    {}", display_path(&item.destination));
            print_next_actions(&next_actions_for(item));
        }
        _ => {}
    }
}

fn print_next_actions(actions: &[NextAction]) {
    for action in actions {
        println!("    hint: {}  # {}", action.command, action.summary);
    }
}

fn mode_label(mode: InstallMode) -> &'static str {
    match mode {
        InstallMode::Link => "link",
        InstallMode::Copy => "copy",
    }
}

fn print_plan(items: &[PlanItem]) {
    for item in items {
        let tag = if item.mode == InstallMode::Link {
            " [link]"
        } else {
            ""
        };
        if item.action.is_block() {
            println!(
                "  BLOCKED: {} -> {}{tag}  ({}: {})",
                item.skill,
                item.host,
                item.action.label(),
                item.reason
            );
            print_next_actions(&next_actions_for(item));
        } else {
            let forced = if item.forced { " [FORCE]" } else { "" };
            println!(
                "  {:16} {} -> {}{tag}  ({}){forced}",
                item.action.label(),
                item.skill,
                item.host,
                item.reason
            );
        }
    }
}

fn print_write_refusal(message: Option<&str>) {
    if let Some(message) = message {
        println!("BLOCKED: {message}");
    }
}

struct PlanReport<'a> {
    items: &'a [PlanItem],
    validation: &'a [ValidationCheck<'a>],
    resolution: Option<&'a root::RootResolution>,
}

impl<'a> PlanReport<'a> {
    fn unchecked(items: &'a [PlanItem], resolution: Option<&'a root::RootResolution>) -> Self {
        Self {
            items,
            validation: &[],
            resolution,
        }
    }

    fn print_preview(&self, json: bool) {
        let refusal = self
            .resolution
            .and_then(root::RootResolution::write_refusal);
        if json {
            print_json(&self.json_payload(refusal.as_deref()));
        } else {
            print_write_refusal(refusal.as_deref());
            let validation = self.validation.iter().filter(|check| !check.ok).count();
            let plan = self
                .items
                .iter()
                .filter(|item| item.action.is_block())
                .count();
            let count = validation + plan;
            if count != 0 {
                println!(
                    "BLOCKED: {count} item(s) would be refused (validation {validation}, plan {plan})"
                );
            }
        }
        print_validation(self.validation, json);
    }

    fn json_payload(&self, refusal: Option<&str>) -> Value {
        let mut reasons = Vec::new();
        if let Some(message) = refusal {
            reasons.push(block_reason(None, None, "inactive_registry", message, &[]));
        }
        reasons.extend(
            self.validation
                .iter()
                .filter(|check| !check.ok)
                .map(|check| {
                    block_reason(
                        Some(check.skill),
                        check.host,
                        "validation",
                        &check.errors.join("\n"),
                        &[],
                    )
                }),
        );
        reasons.extend(
            self.items
                .iter()
                .filter(|item| item.action.is_block())
                .map(|item| {
                    block_reason(
                        Some(&item.skill),
                        Some(&item.host),
                        &item.action.label().to_ascii_lowercase(),
                        &item.reason,
                        &next_actions_for(item),
                    )
                }),
        );
        let blocked = !reasons.is_empty();
        json!({
            "actions": self.items.iter().map(plan_row).collect::<Vec<_>>(),
            "registry": self.resolution.map(root::RootResolution::meta),
            "dry_run": true,
            "blocked": blocked,
            "applicable": !blocked,
            "block_reasons": reasons,
            "validation": self.validation,
        })
    }

    fn stop(&self, reason: BatchStop<'_>, json: bool) -> ExitCode {
        let code = match reason {
            BatchStop::Blocked => ExitCode::from(1),
            BatchStop::Inactive(message) => {
                eprintln!("error: {message}");
                ExitCode::from(2)
            }
        };
        if json {
            let batch = BatchResult::from_plan(self.items, true);
            self.print_applied(&batch, Some(reason));
        }
        code
    }

    fn print_applied(&self, batch: &BatchResult, stop: Option<BatchStop<'_>>) {
        let refusal = stop.and_then(|stop| match stop {
            BatchStop::Inactive(message) => Some(message),
            _ => None,
        });
        let mut payload = self.json_payload(refusal);
        let rows = payload["actions"]
            .as_array_mut()
            .expect("actions are an array");
        let mut late_conflicts = Vec::new();
        for ((row, item), result) in rows.iter_mut().zip(self.items).zip(&batch.results) {
            row["requested_mode"] = json!(mode_label(item.mode));
            row["mode"] = json!(result.mode.map(mode_label));
            row["result"] = json!(result.status);
            row["error"] = json!(result.error);
            row["fallback_reason"] = json!(result.fallback_reason);
            if stop.is_none()
                && result.status == ApplyStatus::Blocked
                && !item.action.is_block()
                && let Some(error) = &result.error
            {
                late_conflicts.push(block_reason(
                    Some(&item.skill),
                    Some(&item.host),
                    "conflict",
                    error,
                    &next_actions_for(item),
                ));
            }
        }
        if !late_conflicts.is_empty() {
            payload["blocked"] = json!(true);
            payload["applicable"] = json!(false);
            payload["block_reasons"]
                .as_array_mut()
                .expect("block reasons are an array")
                .extend(late_conflicts);
        }
        payload["dry_run"] = json!(false);
        payload["applied"] = json!(stop.is_none() && batch.succeeded());
        payload["summary"] = json!(batch.summary());
        payload["cleanup_warnings"] = json!(batch.cleanup_warnings);
        print_json(&payload);
    }
}

#[derive(Clone, Copy)]
enum BatchStop<'a> {
    Blocked,
    Inactive(&'a str),
}

fn block_reason(
    skill: Option<&str>,
    host: Option<&str>,
    kind: &str,
    message: &str,
    next_actions: &[NextAction],
) -> Value {
    json!({"skill": skill, "host": host, "kind": kind, "message": message, "next_actions": next_actions})
}

fn plan_row(item: &PlanItem) -> Value {
    let mut row = json!({
        "skill": item.skill,
        "host": item.host,
        "action": item.action.label(),
        "reason": item.reason,
        "mode": mode_label(item.mode),
        "source": display_path(&item.source),
        "destination": display_path(&item.destination),
    });
    if item.forced {
        row["forced"] = json!(true);
    }
    row
}

fn print_json(payload: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(payload).expect("JSON values always serialize")
    );
}

fn exit(blocked: bool) -> ExitCode {
    if blocked {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::drive::link::{self, EntryKind};

    #[test]
    fn conversion_persists_state_without_a_caller_save() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state.json");
        let mut state = State::load(Some(&state_path)).unwrap();
        let source = temp.path().join("registry").join("alpha");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("SKILL.md"), "canonical").unwrap();

        let mut item = PlanItem {
            skill: "alpha".into(),
            host: "claude".into(),
            source,
            destination: temp.path().join("host").join("alpha"),
            action: Action::Create,
            reason: String::new(),
            mode: InstallMode::Copy,
            source_hash: None,
            forced: false,
            block_kind: None,
        };
        let items = std::slice::from_ref(&item);
        let applied = apply_plan(PreparedPlan::new(items), &mut state, false, false);
        assert!(applied.succeeded());
        assert_eq!(applied.summary().created, 1);
        assert_eq!(State::load(Some(&state_path)).unwrap(), state);

        item.action = Action::Convert;
        for mode in [InstallMode::Link, InstallMode::Copy] {
            item.mode = mode;
            let items = std::slice::from_ref(&item);
            let mut prepared = PreparedPlan::new(items);
            assert!(prepared.prepare_links().is_empty());
            let applied = apply_plan(prepared, &mut state, false, false);
            assert!(applied.succeeded());
            assert_eq!(applied.summary().updated, 1);
            let persisted = State::load(Some(&state_path)).unwrap();
            assert_eq!(persisted, state);
            assert_eq!(persisted.get("alpha", "claude").unwrap().mode, mode);
            assert_eq!(
                matches!(
                    link::entry_kind(&item.destination).unwrap(),
                    EntryKind::Link(_)
                ),
                mode == InstallMode::Link
            );
        }
    }
}
