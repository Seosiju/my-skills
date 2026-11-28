//! Environment, registry, and connection diagnostics.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::Serialize;

use crate::cli::DoctorArgs;
use crate::commands::config_error;
use crate::drive::hash;
use crate::drive::link::{self, Created, EntryKind, LinkKind};
use crate::drive::state::{self, InstallRecord, StaleCandidate, StaleReason, State, StateLock};
use crate::git::hooks::{self, Git, HookStatus};
use crate::registry::catalog::{self, CatalogCost};
use crate::registry::manifest::{self, CliOverrides, InstallMode, Manifest, Skill};
use crate::registry::root::{self, RootSource};
use crate::registry::seeds;
use crate::{Error, check::validate, drive::hosts, drive::plan, platform::paths, update};

#[derive(Serialize)]
struct PruneStaleReport {
    state_path: String,
    dry_run: bool,
    pruned: Vec<PrunedRecord>,
    kept: usize,
    leftover_paths: Vec<String>,
}

#[derive(Serialize)]
struct PrunedRecord {
    skill: String,
    host: String,
    mode: InstallMode,
    source: String,
    destination: String,
    reason: StaleReason,
    destination_exists: bool,
}

impl From<StaleCandidate> for PrunedRecord {
    fn from(candidate: StaleCandidate) -> Self {
        let StaleCandidate {
            record,
            reason,
            destination_exists,
        } = candidate;
        Self {
            skill: record.skill,
            host: record.host,
            mode: record.mode,
            source: paths::display_path(Path::new(&record.source)),
            destination: paths::display_path(Path::new(&record.destination)),
            reason,
            destination_exists,
        }
    }
}

#[derive(Serialize)]
struct Report {
    version: &'static str,
    update: String,
    os: String,
    shell: String,
    registry: Registry,
    skills: Option<Skills>,
    state_path: String,
    data_root: String,
    hosts: Vec<HostStatus>,
    manifest: ManifestHealth,
    link_capability: LinkCapability,
    registry_git: Option<GitStatus>,
    hooks: Option<HookStatus>,
    hooks_error: Option<String>,
    connections: Connections,
    seeds: Option<Vec<SeedStatus>>,
    full_validation: Option<FullValidation>,
    #[serde(skip)]
    ignored_legacy_audit: bool,
}

#[derive(Default, Serialize)]
struct Registry {
    #[serde(serialize_with = "serialize_registry_path")]
    path: Option<PathBuf>,
    source: Option<&'static str>,
    error: Option<String>,
    warning: Option<String>,
}

fn serialize_registry_path<S: serde::Serializer>(
    path: &Option<PathBuf>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    path.as_deref()
        .map(paths::display_path)
        .serialize(serializer)
}

#[derive(Serialize)]
struct Skills {
    registered: usize,
    enabled: usize,
}

#[derive(Serialize)]
struct HostStatus {
    name: &'static str,
    display_name: &'static str,
    executable: Option<&'static str>,
    enabled: bool,
    writable: bool,
    path: String,
    configured_mode: Option<InstallMode>,
    connections: ConnectionCounts,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog: Option<CatalogCost>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ManifestHealth {
    Valid,
    NotChecked,
    Invalid { error: String },
}

#[derive(Serialize)]
struct LinkCapability {
    kind: &'static str,
    reason: Option<String>,
}

#[derive(Default, Serialize)]
struct GitStatus {
    branch: Option<String>,
    default_branch: Option<String>,
    rebase_in_progress: bool,
    merge_in_progress: bool,
    uncommitted: Option<usize>,
    conflicts: Option<usize>,
    upstream: Option<String>,
    ahead: Option<usize>,
    behind: Option<usize>,
    warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ConnectionScope {
    Registry,
    #[default]
    Machine,
}

#[derive(Default, Serialize)]
struct Connections {
    scope: ConnectionScope,
    #[serde(flatten)]
    counts: ConnectionCounts,
    other: Option<ConnectionCounts>,
    statuses: BTreeMap<&'static str, usize>,
    warnings: Vec<String>,
    #[serde(skip)]
    state_loaded: bool,
}

#[derive(Default, Serialize)]
struct ConnectionCounts {
    link: usize,
    copy: usize,
    fallback: usize,
}

impl ConnectionCounts {
    fn count(&mut self, record: &InstallRecord) {
        match record.mode {
            InstallMode::Link => self.link += 1,
            InstallMode::Copy => {
                self.copy += 1;
                self.fallback += usize::from(record.fallback_reason.is_some());
            }
        }
    }

    fn total(&self) -> usize {
        self.link + self.copy
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SeedFreshness {
    Current,
    Outdated,
    Customized,
    Missing,
    Error,
}

#[derive(Debug, Serialize)]
struct SeedStatus {
    skill: String,
    status: SeedFreshness,
    installed_revision: Option<String>,
    bundled_revision: &'static str,
    installed_hash: Option<String>,
    bundled_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct FullValidation {
    checked: usize,
    failures: Vec<SkillFailure>,
}

#[derive(Serialize)]
struct SkillFailure {
    skill: String,
    errors: Vec<String>,
}

pub fn run(args: &DoctorArgs) -> ExitCode {
    if args.dry_run && !args.prune_stale {
        return config_error("doctor --dry-run requires --prune-stale");
    }
    if args.prune_stale {
        return run_prune_stale(args);
    }
    let report = Report::collect(args);
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("doctor report is serializable")
        );
    } else {
        report.print();
    }
    if matches!(report.manifest, ManifestHealth::Invalid { .. }) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn run_prune_stale(args: &DoctorArgs) -> ExitCode {
    let active_manifest = match root::resolve_root(None, false) {
        Ok(resolution) => match manifest::load_manifest(&resolution.root, &CliOverrides::default())
        {
            Ok(manifest) => Some(manifest),
            Err(err) => return config_error(err),
        },
        Err(err) if root::is_unconfigured(&err) => None,
        Err(err) => return config_error(err),
    };
    let report = match PruneStaleReport::collect(args.dry_run, active_manifest.as_ref()) {
        Ok(report) => report,
        Err(err) => return config_error(err),
    };
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("stale prune report is serializable")
        );
    } else {
        report.print();
    }
    ExitCode::SUCCESS
}

impl PruneStaleReport {
    fn collect(dry_run: bool, active_manifest: Option<&Manifest>) -> crate::Result<Self> {
        let state_path = state::default_state_path();
        let mut report = Self {
            state_path: paths::display_path(&state_path),
            dry_run,
            pruned: Vec::new(),
            kept: 0,
            leftover_paths: Vec::new(),
        };
        match fs::metadata(&state_path) {
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(report),
            Err(err) => return Err(Error::io(&state_path, err)),
        }

        let _lock = (!dry_run)
            .then(|| StateLock::acquire(&state_path))
            .transpose()?;
        let mut state = State::load(None)?;
        report.pruned = state
            .records()
            .filter_map(|record| {
                let reason = state::classify_stale(record, active_manifest)?;
                let destination = Path::new(&record.destination);
                let destination_exists =
                    matches!(link::entry_kind(destination), Ok(kind) if kind != EntryKind::Missing);
                Some(StaleCandidate {
                    record: record.clone(),
                    reason,
                    destination_exists,
                })
            })
            .map(PrunedRecord::from)
            .collect();
        report.kept = state.records().count() - report.pruned.len();
        report.leftover_paths = report
            .pruned
            .iter()
            .filter(|record| record.destination_exists)
            .map(|record| record.destination.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        if !dry_run && !report.pruned.is_empty() {
            for record in &report.pruned {
                state.remove(&record.skill, &record.host);
            }
            state.save()?;
        }
        Ok(report)
    }

    fn print(&self) {
        let heading = match (self.dry_run, self.pruned.is_empty()) {
            (true, true) => "Dry run — no stale records found in",
            (false, true) => "No stale records found in",
            (true, false) => "Dry run — would prune",
            (false, false) => "Pruned",
        };
        if self.pruned.is_empty() {
            println!("{heading} {} (kept {}).", self.state_path, self.kept);
            return;
        }

        println!(
            "{heading} {} stale record(s) from {} (kept {}):",
            self.pruned.len(),
            self.state_path,
            self.kept,
        );
        for record in &self.pruned {
            let reason = match record.reason {
                StaleReason::UnsupportedHost => "unsupported_host",
                StaleReason::MissingRegistry => "missing_registry",
                StaleReason::MissingSourceAndDestination => "missing_source_and_destination",
            };
            println!("  - {} / {} ({reason})", record.host, record.skill);
        }
        if !self.leftover_paths.is_empty() {
            println!("Leftover host entries on disk (not deleted by --prune-stale):");
            for path in &self.leftover_paths {
                println!("  {path}");
            }
        }
        if self.dry_run {
            println!("Nothing written. Re-run without --dry-run to apply.");
        }
    }
}

impl Report {
    fn collect(args: &DoctorArgs) -> Self {
        let update = if args.quick {
            "not_checked".to_owned()
        } else if args.no_update_check
            || std::env::var_os("MY_SKILLS_NO_UPDATE_CHECK").is_some_and(|value| value == "1")
        {
            "skipped".to_owned()
        } else {
            update::update_status_line(false)
        };
        let (registry, manifest_health, manifest) = registry();
        let skills = manifest.as_ref().map(|manifest| Skills {
            registered: manifest.skills.len(),
            enabled: manifest
                .skills
                .values()
                .filter(|skill| skill.enabled)
                .count(),
        });
        let (registry_git, hook_status, hooks_error) = if args.quick {
            (None, None, None)
        } else {
            git_diagnostics(registry.path.as_deref())
        };
        let (connections, mut host_connections) = Connections::collect(manifest.as_ref());
        let mut catalog = manifest.as_ref().map_or_else(BTreeMap::new, |manifest| {
            catalog::costs(manifest, hosts::ALL.map(|host| host.name))
        });
        let hosts = hosts::ALL
            .map(|host| {
                let counts = host_connections.remove(host.name).unwrap_or_default();
                HostStatus::collect(host, manifest.as_ref(), counts, catalog.remove(host.name))
            })
            .into();
        Self {
            version: env!("CARGO_PKG_VERSION"),
            update,
            os: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            shell: std::env::var_os("SHELL").map_or_else(
                || "unknown".into(),
                |shell| shell.to_string_lossy().into_owned(),
            ),
            registry,
            skills,
            state_path: paths::display_path(&state::default_state_path()),
            data_root: paths::display_path(&paths::data_root()),
            hosts,
            manifest: manifest_health,
            link_capability: if args.quick {
                LinkCapability {
                    kind: "not_checked",
                    reason: None,
                }
            } else {
                LinkCapability::probe()
            },
            registry_git,
            hooks: hook_status,
            hooks_error,
            connections,
            seeds: manifest.as_ref().filter(|_| !args.quick).map(|manifest| {
                manifest
                    .skills
                    .values()
                    .filter(|skill| {
                        skill.source_type.is_empty() || skill.source_type == "builtin-seed"
                    })
                    .filter_map(|skill| {
                        let bundled_hash = seeds::embedded_seed_hash(&skill.name)?;
                        Some(SeedStatus::collect(manifest, skill, bundled_hash))
                    })
                    .collect()
            }),
            ignored_legacy_audit: manifest.as_ref().is_some_and(|m| m.ignored_legacy_audit),
            full_validation: manifest
                .as_ref()
                .filter(|_| !args.quick)
                .map(FullValidation::collect),
        }
    }

    fn print(&self) {
        println!("my-skills {}", self.version);
        println!("Update:  {}", self.update);
        println!("OS:     {}", self.os);
        println!("Shell:  {}", self.shell);
        println!();
        if let (Some(path), Some(source)) = (&self.registry.path, self.registry.source) {
            println!("Registry: {} (source: {source})", paths::display_path(path));
        } else if let Some(error) = &self.registry.error {
            println!("Registry: INVALID ({error})");
        } else {
            println!("Registry: not configured");
            println!("{}", crate::commands::first_run::NEXT_STEPS);
            println!(
                "Registry already on this machine? Run 'my-skills set-root <path>' or set MY_SKILLS_ROOT."
            );
        }
        if let Some(warning) = &self.registry.warning {
            println!("warning: {warning}");
        }
        if self.ignored_legacy_audit {
            println!("warning: legacy [audit] settings are ignored");
        }
        if let Some(skills) = &self.skills {
            println!(
                "Skills:   {} registered, {} enabled",
                skills.registered, skills.enabled
            );
            let catalog = self
                .hosts
                .iter()
                .filter_map(HostStatus::catalog_text)
                .collect::<Vec<_>>();
            if catalog.is_empty() {
                println!("Catalog: no enabled hosts");
            } else {
                println!("Catalog: {}", catalog.join(" · "));
            }
        }
        println!("State:    {}", self.state_path);
        println!("Data:     {}", self.data_root);
        println!("\nHosts:");
        for host in &self.hosts {
            let detected = host
                .executable
                .map_or_else(|| "not found".into(), |exe| format!("found ({exe})"));
            println!(
                "  {:12} exe={detected:18} enabled={:5} writable={:5} path={}",
                host.display_name,
                python_bool(host.enabled),
                python_bool(host.writable),
                host.path
            );
            println!(
                "    mode={} / connections: link {} / copy {} (fallback {})",
                match host.configured_mode {
                    Some(InstallMode::Link) => "link",
                    Some(InstallMode::Copy) => "copy",
                    None => "unknown",
                },
                host.connections.link,
                host.connections.copy,
                host.connections.fallback,
            );
        }
        match &self.manifest {
            ManifestHealth::Valid => println!("\nManifest: valid"),
            ManifestHealth::NotChecked => println!("\nManifest: not checked"),
            ManifestHealth::Invalid { error } => println!("\nManifest: INVALID ({error})"),
        }

        match &self.link_capability.reason {
            Some(reason) => println!("\nLink capability: {}: {reason}", self.link_capability.kind),
            None => println!("\nLink capability: {}", self.link_capability.kind),
        }
        if let Some(status) = &self.registry_git {
            status.print();
        } else {
            println!("\nRegistry git: not checked");
        }
        println!("\nHooks:");
        if let Some(hooks) = &self.hooks {
            hooks.print();
        } else if let Some(error) = &self.hooks_error {
            println!("  warning: {error}");
        } else {
            println!("  not checked");
        }
        self.connections.print();
        if let Some(seeds) = self.seeds.as_ref().filter(|seeds| !seeds.is_empty()) {
            println!("\nSeeds:");
            for seed in seeds {
                seed.print();
            }
        }
        if let Some(validation) = &self.full_validation {
            validation.print();
        } else {
            println!("\nFull validation: not checked");
        }
    }
}

fn registry() -> (Registry, ManifestHealth, Option<Manifest>) {
    let resolution = match root::resolve_root(None, false) {
        Ok(resolution) => resolution,
        Err(error) if root::is_unconfigured(&error) => {
            return (Registry::default(), ManifestHealth::NotChecked, None);
        }
        Err(error) => {
            let mut error = display_error(&error);
            if let Some(path) =
                std::env::var_os("MY_SKILLS_ROOT").filter(|_| error.starts_with("MY_SKILLS_ROOT="))
            {
                error = display_path_in_message(error, Path::new(&path));
            }
            return (
                Registry {
                    error: Some(error.clone()),
                    ..Default::default()
                },
                ManifestHealth::Invalid { error },
                None,
            );
        }
    };
    let warning = resolution
        .cached
        .filter(|active| resolution.source == RootSource::Cwd && *active != resolution.root)
        .map(|active| {
            format!(
                "this directory is not the active registry (active: {})",
                paths::display_path(&active)
            )
        });
    let manifest = manifest::load_manifest(&resolution.root, &Default::default())
        .map_err(|error| display_path_in_message(display_error(&error), &resolution.root));
    let registry = Registry {
        path: Some(resolution.root),
        source: Some(resolution.source.label()),
        warning,
        ..Default::default()
    };
    match manifest {
        Ok(manifest) => (registry, ManifestHealth::Valid, Some(manifest)),
        Err(error) => (registry, ManifestHealth::Invalid { error }, None),
    }
}

fn display_error(error: &crate::Error) -> String {
    match error {
        crate::Error::Io { path, source } => format!("{}: {source}", paths::display_path(path)),
        _ => error.to_string(),
    }
}

// Some diagnostics from manifest and state loading already embed the path.
fn display_path_in_message(message: String, path: &Path) -> String {
    let original = path.to_string_lossy();
    let display = paths::display_path(path);
    if original.is_empty() || original == display {
        message
    } else {
        message.replace(original.as_ref(), &display)
    }
}

impl HostStatus {
    fn collect(
        host: &hosts::HostConfig,
        manifest: Option<&Manifest>,
        connections: ConnectionCounts,
        catalog: Option<CatalogCost>,
    ) -> Self {
        let target = manifest.and_then(|manifest| manifest.targets.get(host.name));
        let path = target.map_or_else(
            || manifest::expand_path(host.default_user_path),
            |target| target.path.clone(),
        );
        Self {
            name: host.name,
            display_name: host.display_name,
            executable: host
                .detect_commands
                .iter()
                .copied()
                .find(|name| hooks::command_on_path(name)),
            enabled: target.map_or(host.default_enabled, |target| target.enabled),
            writable: writable(&path),
            path: paths::display_path(&path),
            configured_mode: manifest.map(|m| m.effective_install_mode(host.name)),
            connections,
            catalog,
        }
    }

    fn catalog_text(&self) -> Option<String> {
        let catalog = self.catalog.as_ref()?;
        let unit = if catalog.skills == 1 {
            "skill"
        } else {
            "skills"
        };
        let mut text = format!(
            "{} {} {unit} / {} chars",
            self.name, catalog.skills, catalog.description_chars,
        );
        if !catalog.longest.is_empty() {
            let longest = catalog
                .longest
                .iter()
                .map(|entry| format!("{} {}", entry.name, entry.chars))
                .collect::<Vec<_>>()
                .join(", ");
            write!(text, " (longest: {longest})").expect("writing to a String");
        }
        if catalog.without_description > 0 {
            write!(
                text,
                " ({} without a description)",
                catalog.without_description
            )
            .expect("writing to a String");
        }
        Some(text)
    }
}

fn python_bool(value: bool) -> &'static str {
    if value { "True" } else { "False" }
}

fn writable(path: &Path) -> bool {
    path.ancestors()
        .find(|ancestor| ancestor.exists())
        .is_some_and(|ancestor| {
            #[cfg(unix)]
            return hooks::unix_test("-w", ancestor);
            #[cfg(not(unix))]
            return fs::metadata(ancestor)
                .is_ok_and(|metadata| metadata.is_dir() || !metadata.permissions().readonly());
        })
}

impl LinkCapability {
    fn probe() -> Self {
        match probe_link() {
            Ok(Created::Link(LinkKind::Symlink)) => Self {
                kind: "symlink",
                reason: None,
            },
            Ok(Created::Link(LinkKind::Junction)) => Self {
                kind: "junction",
                reason: None,
            },
            Ok(Created::NeedsCopy { reason }) => Self {
                kind: "copy fallback",
                reason: Some(reason),
            },
            Err(error) => Self {
                kind: "copy fallback",
                reason: Some(
                    error
                        .downcast_ref::<crate::Error>()
                        .map_or_else(|| error.to_string(), display_error),
                ),
            },
        }
    }
}

fn probe_link() -> anyhow::Result<Created> {
    let tmp = tempfile::tempdir()?;
    let source = fs::canonicalize(tmp.path())?.join("source");
    let dest = tmp.path().join("link");
    fs::create_dir(&source)?;
    let created = link::create_link(&dest, &source)?;
    if matches!(created, Created::Link(_)) {
        link::remove_link(&dest)?;
    }
    Ok(created)
}

fn git_diagnostics(root: Option<&Path>) -> (Option<GitStatus>, Option<HookStatus>, Option<String>) {
    let Some(root) = root else {
        return (None, None, None);
    };
    let git = match Git::discover(root) {
        Ok(git) => git,
        Err(error) => {
            let status = GitStatus {
                warnings: vec![error.to_string()],
                ..Default::default()
            };
            return (Some(status), None, None);
        }
    };
    let status = GitStatus::collect(&git);
    match hooks::status(&git) {
        Ok(hooks) => (Some(status), Some(hooks), None),
        Err(error) => (Some(status), None, Some(error.to_string())),
    }
}

impl GitStatus {
    fn collect(git: &Git<'_>) -> Self {
        let default_branch = git
            .text(&["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])
            .ok()
            .and_then(|name| name.strip_prefix("refs/remotes/origin/").map(str::to_owned))
            .unwrap_or_else(|| "main".into());
        let branch = git
            .text(&["symbolic-ref", "--quiet", "HEAD"])
            .ok()
            .and_then(|name| name.strip_prefix("refs/heads/").map(str::to_owned));
        let mut status = Self {
            branch,
            default_branch: Some(default_branch.clone()),
            ..Default::default()
        };
        match &status.branch {
            None => status.warnings.push(format!(
                "HEAD is detached (default branch: {default_branch})"
            )),
            Some(branch) if *branch != default_branch => status.warnings.push(format!(
                "current branch {branch} differs from default branch {default_branch}"
            )),
            Some(_) => {}
        }
        let rebase_merge = status.marker_exists(git, "rebase-merge");
        let rebase_apply = status.marker_exists(git, "rebase-apply");
        status.rebase_in_progress = rebase_merge || rebase_apply;
        status.merge_in_progress = status.marker_exists(git, "MERGE_HEAD");
        if status.rebase_in_progress {
            status.warnings.push("rebase in progress".into());
        }
        if status.merge_in_progress {
            status.warnings.push("merge in progress".into());
        }

        match git.run(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
        ]) {
            Ok(output) => {
                let (changes, conflicts) = count_changes(&output);
                status.uncommitted = Some(changes);
                status.conflicts = Some(conflicts);
                if changes != 0 {
                    status
                        .warnings
                        .push(format!("{changes} uncommitted changes"));
                }
                if conflicts != 0 {
                    status
                        .warnings
                        .push(format!("{conflicts} unresolved conflicts"));
                }
            }
            Err(error) => status.warnings.push(error.to_string()),
        }

        status.upstream = git
            .text(&[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}",
            ])
            .ok();
        if let Some(upstream) = &status.upstream {
            match git
                .text(&["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
                .and_then(|counts| parse_counts(&counts))
            {
                Ok((ahead, behind)) => {
                    status.ahead = Some(ahead);
                    status.behind = Some(behind);
                    if ahead != 0 || behind != 0 {
                        status
                            .warnings
                            .push(format!("ahead {ahead} / behind {behind} ({upstream})"));
                    }
                }
                Err(error) => status.warnings.push(error.to_string()),
            }
        }
        status
    }

    fn marker_exists(&mut self, git: &Git<'_>, name: &str) -> bool {
        match git.path(name).and_then(|path| Ok(path.try_exists()?)) {
            Ok(present) => present,
            Err(error) => {
                self.warnings
                    .push(format!("could not check {name}: {error}"));
                false
            }
        }
    }

    fn print(&self) {
        println!("\nRegistry git:");
        if let Some(default) = &self.default_branch {
            println!(
                "  Branch: {} (default: {default})",
                self.branch.as_deref().unwrap_or("detached HEAD")
            );
            println!(
                "  Rebase: {} / Merge: {}",
                yes_no(self.rebase_in_progress),
                yes_no(self.merge_in_progress)
            );
            if let (Some(changes), Some(conflicts)) = (self.uncommitted, self.conflicts) {
                println!("  Uncommitted: {changes} (conflicts: {conflicts})");
            }
            match (&self.upstream, self.ahead, self.behind) {
                (Some(upstream), Some(ahead), Some(behind)) => {
                    println!("  Upstream: {upstream} (ahead {ahead} / behind {behind})");
                }
                (Some(upstream), _, _) => println!("  Upstream: {upstream} (counts unavailable)"),
                (None, _, _) => println!("  Upstream: not configured"),
            }
        }
        print_warnings(&self.warnings);
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn count_changes(status: &[u8]) -> (usize, usize) {
    let mut entries = status
        .split(|&byte| byte == 0)
        .filter(|part| !part.is_empty());
    let mut changes = 0;
    let mut conflicts = 0;
    while let Some(entry) = entries.next() {
        changes += 1;
        if let Some(code) = entry.get(..2) {
            if matches!(code, b"DD" | b"AU" | b"UD" | b"UA" | b"DU" | b"AA" | b"UU") {
                conflicts += 1;
            }
            // In NUL-delimited porcelain format a rename/copy consumes
            // a second field containing the original path.
            if code.contains(&b'R') || code.contains(&b'C') {
                entries.next();
            }
        }
    }
    (changes, conflicts)
}

fn parse_counts(counts: &str) -> anyhow::Result<(usize, usize)> {
    let mut fields = counts.split_whitespace();
    if let (Some(ahead), Some(behind), None) = (fields.next(), fields.next(), fields.next()) {
        Ok((ahead.parse()?, behind.parse()?))
    } else {
        anyhow::bail!("unexpected Git ahead/behind counts: {counts}");
    }
}

/// Return a Windows-only warning when Antigravity CLI (`agy`) is enabled with
/// effective install mode `link`, or when `state.json` still has recorded `agy`
/// link connections (even if `agy` is disabled or already configured as `copy`).
/// Takes `os` (for example `std::env::consts::OS`) so the decision logic is
/// testable on any platform.
pub fn agy_windows_link_warning(
    os: &str,
    manifest: Option<&Manifest>,
    state: Option<&State>,
) -> Option<String> {
    if os != "windows" {
        return None;
    }
    let agy_enabled =
        manifest.is_some_and(|manifest| manifest.targets.get("agy").is_some_and(|t| t.enabled));
    let effective_is_link = manifest
        .is_some_and(|manifest| manifest.effective_install_mode("agy") == InstallMode::Link);
    let has_link_connection = state.is_some_and(|state| {
        state
            .records()
            .any(|record| record.host == "agy" && record.mode == InstallMode::Link)
    });
    if !(has_link_connection || (agy_enabled && effective_is_link)) {
        return None;
    }
    let message = match (effective_is_link, has_link_connection) {
        (true, true) => {
            "Antigravity CLI (agy) on Windows may not discover junction-linked skills; \
             set `[targets.agy] install_mode = \"copy\"` in my-skills.local.toml \
             and run `my-skills sync --host agy`."
        }
        (true, false) => {
            "Antigravity CLI (agy) on Windows may not discover junction-linked skills; \
             set `[targets.agy] install_mode = \"copy\"` in my-skills.local.toml."
        }
        (false, true) if manifest.is_none() => {
            "Antigravity CLI (agy) on Windows may not discover junction-linked skills. \
             First check the Registry line and fix the registry or run `my-skills set-root <path>`, \
             set `[targets.agy] install_mode = \"copy\"` in my-skills.local.toml, \
             and run `my-skills sync --host agy`."
        }
        (false, true) => {
            "Antigravity CLI (agy) on Windows may not discover junction-linked skills; \
             run `my-skills sync --host agy`."
        }
        (false, false) => unreachable!(),
    };
    Some(message.to_owned())
}

impl Connections {
    fn collect(manifest: Option<&Manifest>) -> (Self, BTreeMap<String, ConnectionCounts>) {
        let scope = if manifest.is_some() {
            ConnectionScope::Registry
        } else {
            ConnectionScope::Machine
        };
        let mut report = Self {
            scope,
            ..Default::default()
        };
        let mut by_host = BTreeMap::<String, ConnectionCounts>::new();
        let skills_root = manifest.map(Manifest::skills_dir);
        let state = match State::load(None) {
            Ok(state) => Some(state),
            Err(error) => {
                report.warnings.push(display_path_in_message(
                    display_error(&error),
                    &state::default_state_path(),
                ));
                None
            }
        };
        if let Some(state) = &state {
            report.state_loaded = true;
            match skills_root.as_deref() {
                Some(root) => {
                    let mut other = ConnectionCounts::default();
                    for record in state.records() {
                        if record.belongs_to(root) && hosts::is_known_host(&record.host) {
                            report.counts.count(record);
                            by_host
                                .entry(record.host.clone())
                                .or_default()
                                .count(record);
                        } else {
                            other.count(record);
                        }
                    }
                    report.other = Some(other);
                }
                None => {
                    for record in state.records() {
                        report.counts.count(record);
                    }
                }
            }
            if let Some(manifest) = manifest {
                for skill in manifest.skills.values() {
                    for target in manifest.targets.values().filter(|target| target.enabled) {
                        // Count only pairs the drive wants or still has; a
                        // disabled skill with no connection is not MISSING.
                        if !plan::wants(manifest, skill, &target.name)
                            && state.get(&skill.name, &target.name).is_none()
                        {
                            continue;
                        }
                        match plan::status_of(manifest, skill, &target.name, state) {
                            Ok(status) => *report.statuses.entry(status.label()).or_default() += 1,
                            Err(error) => report.warnings.push(format!(
                                "{} / {}: {}",
                                skill.name,
                                target.name,
                                display_error(&error)
                            )),
                        }
                    }
                }
            }
        }
        if let Some(warning) =
            agy_windows_link_warning(std::env::consts::OS, manifest, state.as_ref())
        {
            report.warnings.push(warning);
        }
        (report, by_host)
    }

    fn print(&self) {
        if self.scope == ConnectionScope::Machine && self.state_loaded {
            println!(
                "\nConnections: link {} / copy {} (fallback {}) across all registries (no registry loaded)",
                self.counts.link, self.counts.copy, self.counts.fallback
            );
        } else {
            println!(
                "\nConnections: link {} / copy {} (fallback {})",
                self.counts.link, self.counts.copy, self.counts.fallback
            );
        }
        for (status, count) in &self.statuses {
            println!("  {status}: {count}");
        }
        if let Some(other) = self.other.as_ref().filter(|other| other.total() > 0) {
            println!(
                "  Other registries or stale records: link {} / copy {} (fallback {})",
                other.link, other.copy, other.fallback
            );
        }
        print_warnings(&self.warnings);
    }
}

impl SeedStatus {
    fn collect(manifest: &Manifest, skill: &Skill, bundled_hash: String) -> Self {
        let installed_revision =
            (!skill.source_revision.is_empty()).then(|| skill.source_revision.clone());
        let bundled_revision = seeds::bundled_revision();
        let mut report = Self {
            skill: skill.name.clone(),
            status: SeedFreshness::Missing,
            installed_revision,
            bundled_revision,
            installed_hash: None,
            bundled_hash,
            error: None,
        };
        let skill_dir = manifest.skill_dir(&skill.name);
        let resolved = match link::entry_kind(&skill_dir) {
            Ok(EntryKind::Missing | EntryKind::File) => return report,
            Ok(EntryKind::Dir) => skill_dir,
            Ok(EntryKind::Link(_)) => match fs::canonicalize(&skill_dir) {
                Ok(resolved) if resolved.is_dir() => resolved,
                _ => return report,
            },
            Err(err) => return report.with_error(&err),
        };
        let raw_hash = match hash::hash_directory(&resolved) {
            Ok(raw_hash) => raw_hash,
            Err(err) => return report.with_error(&err),
        };
        if raw_hash == report.bundled_hash {
            report.status = SeedFreshness::Current;
            report.installed_hash = Some(raw_hash);
            return report;
        }
        let lf_match = hash::hash_directory_lf(&resolved)
            .ok()
            .filter(|lf_hash| *lf_hash == report.bundled_hash);
        if let Some(lf_hash) = lf_match {
            report.status = SeedFreshness::Current;
            report.installed_hash = Some(lf_hash);
            return report;
        }
        report.status = if report.installed_revision.as_deref() == Some(bundled_revision) {
            SeedFreshness::Customized
        } else {
            SeedFreshness::Outdated
        };
        report.installed_hash = Some(raw_hash);
        report
    }

    fn with_error(mut self, err: &crate::Error) -> Self {
        self.status = SeedFreshness::Error;
        self.error = Some(display_error(err));
        self
    }

    fn print(&self) {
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

impl FullValidation {
    fn collect(manifest: &Manifest) -> Self {
        let mut report = Self {
            checked: 0,
            failures: Vec::new(),
        };
        for skill in manifest.skills.values().filter(|skill| skill.enabled) {
            report.checked += 1;
            let errors = validate::gate_errors(
                &manifest.skill_dir(&skill.name),
                &skill.name,
                Some(manifest),
            );
            if !errors.is_empty() {
                report.failures.push(SkillFailure {
                    skill: skill.name.clone(),
                    errors,
                });
            }
        }
        report
    }

    fn print(&self) {
        println!(
            "\nFull validation: {} checked, {} failed",
            self.checked,
            self.failures.len()
        );
        for failure in &self.failures {
            for error in &failure.errors {
                println!("  [FAIL] {}: {error}", failure.skill);
            }
        }
    }
}

fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        println!("  warning: {warning}");
    }
}
