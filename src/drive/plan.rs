//! Planning: what each (skill, host) pair needs. Integrator. Spec §6.2–§6.6,
//! decisions D3 (reconcile with prune) and I3/I5/I7.
//!
//! Planning reads the filesystem but never writes it. `apply::apply`
//! executes the plan.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::drive::hash::hash_directory;
use crate::drive::link::{self, EntryKind};
use crate::drive::state::{InstallRecord, State};
use crate::platform::paths::display_path;
use crate::registry::manifest::{InstallMode, Manifest, Skill};
use crate::{Error, Result};

/// Read-only state of one connection (spec §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Fresh,
    Stale,
    Drifted,
    Conflict,
    Broken,
    Missing,
    Unmanaged,
    Unsupported,
    Foreign,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Fresh => "FRESH",
            Status::Stale => "STALE",
            Status::Drifted => "DRIFTED",
            Status::Conflict => "CONFLICT",
            Status::Broken => "BROKEN",
            Status::Missing => "MISSING",
            Status::Unmanaged => "UNMANAGED",
            Status::Unsupported => "UNSUPPORTED",
            Status::Foreign => "FOREIGN",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Create,
    Update,
    Noop,
    Remove,
    Convert,
    BlockConflict,
    BlockDrift,
    BlockForeign,
    Conflict,
    /// An unselected connection shares this entry and would be invalidated.
    SharedDestination,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Create => "CREATE",
            Action::Update => "UPDATE",
            Action::Noop => "NOOP",
            Action::Remove => "REMOVE",
            Action::Convert => "CONVERT",
            Action::BlockConflict => "BLOCK_CONFLICT",
            Action::BlockDrift => "BLOCK_DRIFT",
            Action::BlockForeign => "BLOCK_FOREIGN",
            Action::Conflict => "CONFLICT",
            Action::SharedDestination => "SHARED_DESTINATION",
        }
    }

    pub fn is_block(self) -> bool {
        matches!(
            self,
            Action::BlockConflict
                | Action::BlockDrift
                | Action::BlockForeign
                | Action::Conflict
                | Action::SharedDestination
        )
    }

    pub fn writes(self) -> bool {
        matches!(
            self,
            Action::Create | Action::Update | Action::Remove | Action::Convert
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Unmanaged,
    CanonicalOverlap,
    DriftedCopy,
    DriftedLink,
    ConflictCopy,
    DriftedPrune,
    MissingCanonical,
    MismatchedDestination,
    Foreign,
    SharedDestination,
    SharedModeConflict,
    SharedIncompatible,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanItem {
    pub skill: String,
    pub host: String,
    /// Canonical skill directory.
    pub source: PathBuf,
    pub destination: PathBuf,
    pub action: Action,
    pub reason: String,
    /// Mode the connection has (or gets, for Create / Convert).
    pub mode: InstallMode,
    /// Canonical hash when planning computed it (copy paths only).
    pub source_hash: Option<String>,
    pub forced: bool,
    pub block_kind: Option<BlockKind>,
}

impl PlanItem {
    fn new(
        skill: &str,
        host: &str,
        source: PathBuf,
        destination: PathBuf,
        action: Action,
        reason: &str,
        mode: InstallMode,
    ) -> Self {
        PlanItem {
            skill: skill.to_string(),
            host: host.to_string(),
            source,
            destination,
            action,
            reason: reason.to_string(),
            mode,
            source_hash: None,
            forced: false,
            block_kind: None,
        }
    }

    fn with_hash(mut self, hash: Option<String>) -> Self {
        self.source_hash = hash;
        self
    }

    fn blocked(mut self, kind: BlockKind) -> Self {
        self.block_kind = Some(kind);
        self
    }

    fn set_shared_block(&mut self, action: Action, kind: BlockKind, reason: &str) {
        if matches!(
            self.block_kind,
            Some(BlockKind::CanonicalOverlap | BlockKind::Foreign)
        ) {
            return;
        }
        self.action = action;
        self.reason = reason.into();
        self.forced = false;
        self.block_kind = Some(kind);
    }

    fn block_foreign(source: PathBuf, record: &InstallRecord) -> Self {
        Self::new(
            &record.skill,
            &record.host,
            source,
            PathBuf::from(&record.destination),
            Action::BlockForeign,
            &record.foreign_reason(),
            record.mode,
        )
        .blocked(BlockKind::Foreign)
    }
}

const CANONICAL_OVERLAP: &str = "destination overlaps the canonical skill or skills directory";

/// `target.path / skill`.
pub fn destination(manifest: &Manifest, host: &str, skill: &str) -> Result<PathBuf> {
    manifest
        .targets
        .get(host)
        .map(|t| t.path.join(skill))
        .ok_or_else(|| Error::Manifest(format!("unknown host: {host}")))
}

fn host_supported(skill: &Skill, host: &str) -> bool {
    skill.hosts.is_empty() || skill.hosts.iter().any(|h| h == host)
}

/// The drive's desired state (D3): the skill is enabled, the target is
/// enabled, and the skill lists the host (or lists none).
pub fn wants(manifest: &Manifest, skill: &Skill, host: &str) -> bool {
    skill.enabled
        && manifest.targets.get(host).is_some_and(|t| t.enabled)
        && host_supported(skill, host)
}

/// Read-only status of one (skill, host) pair (spec §6.2).
pub fn status_of(manifest: &Manifest, skill: &Skill, host: &str, state: &State) -> Result<Status> {
    if !host_supported(skill, host) {
        return Ok(Status::Unsupported);
    }
    let record = state.get(&skill.name, host);
    if record.is_some_and(|record| !record.belongs_to(&manifest.skills_dir())) {
        return Ok(Status::Foreign);
    }
    let source = manifest.skill_dir(&skill.name);
    let dest = destination(manifest, host, &skill.name)?;
    connection_status(&dest, &source, record)
}

fn connection_status(dest: &Path, source: &Path, record: Option<&InstallRecord>) -> Result<Status> {
    let kind = link::entry_kind(dest)?;
    let Some(record) = record else {
        return Ok(if kind == EntryKind::Missing {
            Status::Missing
        } else {
            Status::Unmanaged
        });
    };
    match record.mode {
        InstallMode::Link => Ok(link_status(dest, source, kind)),
        InstallMode::Copy => copy_status(dest, source, kind, record),
    }
}

fn link_status(dest: &Path, source: &Path, kind: EntryKind) -> Status {
    match kind {
        EntryKind::Missing => Status::Missing,
        EntryKind::Link(_) if link::is_managed_link(dest, source) => {
            if source.is_dir() {
                Status::Fresh
            } else {
                Status::Broken
            }
        }
        _ => Status::Drifted,
    }
}

fn copy_source_hash(source: &Path) -> Result<String> {
    // Copying follows a linked skill root while refusing links inside the
    // tree. Hash the same root for freshness checks.
    if matches!(link::entry_kind(source)?, EntryKind::Link(_)) {
        let resolved = fs::canonicalize(source).map_err(|err| Error::io(source, err))?;
        return hash_directory(&resolved);
    }
    hash_directory(source)
}

fn copy_status(
    dest: &Path,
    source: &Path,
    kind: EntryKind,
    record: &InstallRecord,
) -> Result<Status> {
    match kind {
        EntryKind::Missing => return Ok(Status::Missing),
        // A copy replaced by a link or a file was changed outside my-skills.
        EntryKind::Link(_) | EntryKind::File => return Ok(Status::Drifted),
        EntryKind::Dir => {}
    }
    let install_modified = hash_directory(dest)? != record.installed_hash;
    let source_changed = !source.is_dir() || copy_source_hash(source)? != record.source_hash;
    Ok(match (install_modified, source_changed) {
        (true, true) => Status::Conflict,
        (true, false) => Status::Drifted,
        (false, true) => Status::Stale,
        (false, false) => Status::Fresh,
    })
}

/// Locate the host entry without following the final link. Different live
/// connections may point to the same source and still have distinct entries.
pub(crate) fn physical_destination(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path).map_err(|err| Error::io(path, err))?;
    if let Some((parent, name)) = absolute.parent().zip(absolute.file_name()) {
        return Ok(physical_path(parent)?.join(normalized_path(Path::new(name))));
    }
    physical_path(&absolute)
}

fn normalized_path(path: &Path) -> PathBuf {
    if cfg!(any(windows, target_os = "macos")) {
        PathBuf::from(display_path(path).to_lowercase())
    } else {
        path.to_path_buf()
    }
}

// Resolve existing prefixes like import's containment checks, preserving
// any missing suffix for comparisons against paths that are not present yet.
fn physical_path(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path).map_err(|err| Error::io(path, err))?;
    let mut missing = Vec::new();
    for ancestor in absolute.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(real) => {
                return Ok(missing
                    .iter()
                    .rev()
                    .fold(normalized_path(&real), |resolved, name| resolved.join(name)));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(name) = ancestor.file_name() {
                    missing.push(normalized_path(Path::new(name)));
                }
            }
            Err(err) => return Err(Error::io(ancestor, err)),
        }
    }
    Err(Error::Manifest(format!(
        "no existing parent for {}",
        path.display()
    )))
}

fn overlaps_canonical(dest: &Path, source: &Path, skills_dir: &Path) -> Result<bool> {
    // Writes and prunes act on the directory entry itself. Resolve its parent
    // links, keeping the final entry separate from any target it points to.
    let dest = if matches!(link::entry_kind(dest)?, EntryKind::Link(_)) {
        physical_destination(dest)?
    } else {
        physical_path(dest)?
    };
    let source = physical_path(source)?;
    let skills_dir = physical_path(skills_dir)?;
    Ok([source, skills_dir]
        .iter()
        .any(|protected| dest.starts_with(protected) || protected.starts_with(&dest)))
}

#[derive(Default)]
pub(crate) struct SharedDestinations {
    pub(crate) groups: BTreeMap<usize, Vec<usize>>,
    pub(crate) incompatible: bool,
}

pub(crate) fn group_destinations(
    manifest: &Manifest,
    state: &State,
    items: &mut [PlanItem],
) -> Result<SharedDestinations> {
    let mut indices: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        indices
            .entry(physical_destination(&item.destination)?)
            .or_default()
            .push(index);
    }
    let mut result = SharedDestinations::default();
    for group in indices.into_values().filter(|group| group.len() > 1) {
        let first = &items[group[0]];
        let same_source = group.iter().all(|&idx| {
            let item = &items[idx];
            item.skill == first.skill && item.source == first.source
        });
        let same_mode = group.iter().all(|&idx| items[idx].mode == first.mode);
        let mut kept_modes = group
            .iter()
            .map(|&idx| &items[idx])
            .filter(|item| item.action != Action::Remove)
            .map(|item| item.mode);
        if same_source
            && kept_modes
                .next()
                .is_some_and(|mode| kept_modes.any(|other| other != mode))
            && group
                .iter()
                .all(|&idx| items[idx].action != Action::BlockForeign)
        {
            let reason = format!(
                "hosts sharing {} want different install modes",
                display_path(&first.destination)
            );
            for idx in group {
                items[idx].set_shared_block(
                    Action::BlockDrift,
                    BlockKind::SharedModeConflict,
                    &reason,
                );
            }
            continue;
        }
        let same_items = same_source && same_mode;
        let same_action = group.iter().all(|&idx| items[idx].action == first.action);
        if same_action && first.action == Action::Remove {
            continue;
        }
        // One peer is pruned while the others keep (or refresh) the shared
        // entry: apply drops only the pruned peer's record.
        let keeps = |item: &PlanItem| matches!(item.action, Action::Noop | Action::Update);
        if same_items
            && group.iter().any(|&idx| items[idx].action == Action::Remove)
            && group.iter().any(|&idx| keeps(&items[idx]))
            && group
                .iter()
                .all(|&idx| items[idx].action == Action::Remove || keeps(&items[idx]))
        {
            continue;
        }
        if same_items
            && same_action
            && matches!(
                first.action,
                Action::Create | Action::Update | Action::Convert
            )
        {
            // On a second planning pass, a reconciled alias has the same
            // Update action as the managed peer. Keep the peer whose record
            // supplies the installed digest for the swap.
            let primary = if first.action == Action::Update {
                group
                    .iter()
                    .copied()
                    .find(|&idx| {
                        let item = &items[idx];
                        state.get(&item.skill, &item.host).is_some()
                    })
                    .unwrap_or(group[0])
            } else {
                group[0]
            };
            result.groups.insert(
                primary,
                group.into_iter().filter(|&idx| idx != primary).collect(),
            );
            continue;
        }
        // A managed peer proves ownership and the clean installed digest for
        // an alias left unrecorded by a previous partial install.
        let managed_copy = group
            .iter()
            .copied()
            .find(|&idx| matches!(items[idx].action, Action::Update | Action::Noop));
        let unrecorded = |item: &PlanItem| item.block_kind == Some(BlockKind::Unmanaged);
        if same_items
            && first.mode == InstallMode::Copy
            && let Some(primary) = managed_copy
            && group.iter().all(|&idx| {
                matches!(items[idx].action, Action::Update | Action::Noop)
                    || unrecorded(&items[idx])
            })
        {
            if !same_action {
                for &idx in &group {
                    items[idx].action = Action::Update;
                    items[idx].reason = "reconcile shared copy destination".into();
                    items[idx].block_kind = None;
                }
                result.groups.insert(
                    primary,
                    group
                        .iter()
                        .copied()
                        .filter(|&idx| idx != primary)
                        .collect(),
                );
            }
            continue;
        }
        if !same_items || group.iter().any(|&idx| items[idx].action.writes()) {
            result.incompatible = true;
            for idx in group {
                items[idx].set_shared_block(
                    Action::Conflict,
                    BlockKind::SharedIncompatible,
                    "shared destination has incompatible planned connections",
                );
            }
        }
    }
    guard_unselected_peers(manifest, state, items, &mut result)?;
    Ok(result)
}

/// A connection recorded in state but absent from this plan may share a
/// destination with a planned write. Removing, converting, or refreshing that
/// entry would leave the peer's record describing something that is gone, so
/// block those writes before anything changes.
fn guard_unselected_peers(
    manifest: &Manifest,
    state: &State,
    items: &mut [PlanItem],
    result: &mut SharedDestinations,
) -> Result<()> {
    let skills_dir = manifest.skills_dir();
    let peers: Vec<(&InstallRecord, PathBuf)> = state
        .records()
        .filter(|record| {
            !items
                .iter()
                .any(|item| item.skill == record.skill && item.host == record.host)
        })
        .filter_map(|record| {
            let physical = physical_destination(Path::new(&record.destination)).ok()?;
            Some((record, physical))
        })
        .collect();
    if peers.is_empty() {
        return Ok(());
    }
    for item in items.iter_mut() {
        let overwrites = matches!(
            item.action,
            Action::Remove | Action::Update | Action::Convert
        ) || (item.action == Action::Create
            && item.forced
            && link::entry_kind(&item.destination)? != EntryKind::Missing);
        if !overwrites {
            continue;
        }
        // Nothing to invalidate when the entry is already gone.
        if item.action == Action::Remove
            && link::entry_kind(&item.destination)? == EntryKind::Missing
        {
            continue;
        }
        let Ok(physical) = physical_destination(&item.destination) else {
            continue;
        };
        let Some((peer, _)) = peers.iter().find(|(record, other)| {
            *other == physical && (item.forced || record.belongs_to(&skills_dir))
        }) else {
            continue;
        };
        let remedy = if manifest.targets.get(&peer.host).is_some_and(|t| t.enabled) {
            "select every host that shares it (omit --host) or handle that host first"
        } else {
            "enable that host and include both hosts"
        };
        let reason = format!(
            "destination is shared with {} -> {}, which this command does not include; {remedy}",
            peer.skill, peer.host
        );
        item.set_shared_block(
            Action::SharedDestination,
            BlockKind::SharedDestination,
            &reason,
        );
        result.incompatible = true;
    }
    Ok(())
}

pub(crate) fn apply_force(
    manifest: &Manifest,
    state: &State,
    items: &mut [PlanItem],
    requested_mode: Option<InstallMode>,
) -> Result<SharedDestinations> {
    let skills_dir = manifest.skills_dir();
    for item in items.iter_mut() {
        let Some(
            kind @ (BlockKind::Unmanaged
            | BlockKind::DriftedCopy
            | BlockKind::DriftedLink
            | BlockKind::ConflictCopy
            | BlockKind::DriftedPrune),
        ) = item.block_kind
        else {
            continue;
        };
        if overlaps_canonical(&item.destination, &item.source, &skills_dir)? {
            item.action = Action::BlockConflict;
            item.reason = CANONICAL_OVERLAP.into();
            item.block_kind = Some(BlockKind::CanonicalOverlap);
            continue;
        }
        if kind != BlockKind::DriftedPrune && !item.source.is_dir() {
            item.reason = "canonical skill directory is missing".into();
            item.block_kind = Some(BlockKind::MissingCanonical);
            continue;
        }
        let record = state.get(&item.skill, &item.host);
        if let Some(record) = record.filter(|_| kind != BlockKind::DriftedPrune)
            && physical_destination(Path::new(&record.destination))?
                != physical_destination(&item.destination)?
        {
            item.action = Action::BlockDrift;
            item.reason = "recorded destination differs from the manifest target".into();
            item.block_kind = Some(BlockKind::MismatchedDestination);
            continue;
        }
        item.action = match kind {
            BlockKind::Unmanaged | BlockKind::DriftedLink => Action::Create,
            BlockKind::DriftedCopy | BlockKind::ConflictCopy => {
                let record = record.expect("a drifted or conflicted copy has an install record");
                let desired =
                    requested_mode.unwrap_or_else(|| manifest.effective_install_mode(&item.host));
                if should_convert(record, manifest, &item.host, requested_mode, desired) {
                    item.mode = desired;
                    Action::Convert
                } else {
                    item.source_hash = Some(copy_source_hash(&item.source)?);
                    Action::Update
                }
            }
            BlockKind::DriftedPrune => Action::Remove,
            _ => unreachable!("only eligible blocks can be forced"),
        };
        item.reason = if item.action == Action::Remove {
            "prune a locally changed connection"
        } else {
            "replace the host entry with the canonical skill"
        }
        .into();
        item.forced = true;
        item.block_kind = None;
    }
    group_destinations(manifest, state, items)
}

fn plan_wanted(
    manifest: &Manifest,
    skill: &Skill,
    host: &str,
    state: &State,
    requested_mode: Option<InstallMode>,
) -> Result<PlanItem> {
    let source = manifest.skill_dir(&skill.name);
    let dest = destination(manifest, host, &skill.name)?;
    let record = state.get(&skill.name, host);
    let desired = requested_mode.unwrap_or_else(|| manifest.effective_install_mode(host));
    let item = |action, reason: &str, mode| {
        PlanItem::new(
            &skill.name,
            host,
            source.clone(),
            dest.clone(),
            action,
            reason,
            mode,
        )
    };

    if let Some(record) = record.filter(|record| !record.belongs_to(&manifest.skills_dir())) {
        return Ok(PlanItem::block_foreign(source, record));
    }

    let kind = link::entry_kind(&dest)?;
    if overlaps_canonical(&dest, &source, &manifest.skills_dir())? {
        return Ok(item(Action::BlockConflict, CANONICAL_OVERLAP, desired)
            .blocked(BlockKind::CanonicalOverlap));
    }
    let Some(record) = record else {
        return Ok(if kind == EntryKind::Missing {
            item(Action::Create, "destination missing", desired)
        } else if !source.is_dir() {
            item(
                Action::BlockConflict,
                "canonical skill directory is missing",
                desired,
            )
            .blocked(BlockKind::MissingCanonical)
        } else {
            item(
                Action::BlockConflict,
                "destination exists and is not managed by my-skills",
                desired,
            )
            .blocked(BlockKind::Unmanaged)
        });
    };

    if should_convert(record, manifest, host, requested_mode, desired) {
        let recorded = Path::new(&record.destination);
        let same_destination = physical_destination(recorded)? == physical_destination(&dest)?;
        if kind == EntryKind::Missing
            && (same_destination || link::entry_kind(recorded)? == EntryKind::Missing)
        {
            return Ok(item(Action::Create, "destination missing", desired));
        }
        if !same_destination {
            return Ok(item(
                Action::BlockDrift,
                "recorded destination differs from the manifest target",
                desired,
            )
            .blocked(BlockKind::MismatchedDestination));
        }
        if !source.is_dir() {
            return Ok(item(
                Action::BlockDrift,
                "canonical skill directory is missing",
                desired,
            )
            .blocked(BlockKind::MissingCanonical));
        }
        let status = match record.mode {
            InstallMode::Link => link_status(&dest, &source, kind),
            InstallMode::Copy => copy_status(&dest, &source, kind, record)?,
        };
        let planned = match (desired, status) {
            (InstallMode::Copy, Status::Fresh) => {
                item(Action::Convert, "mode changed: link -> copy", desired)
            }
            (InstallMode::Link, Status::Fresh | Status::Stale) => {
                item(Action::Convert, "mode changed: copy -> link", desired)
            }
            (InstallMode::Link, Status::Conflict) => item(
                Action::Conflict,
                "canonical and installed copy both changed; resolve first",
                desired,
            )
            .blocked(BlockKind::ConflictCopy),
            (InstallMode::Link, Status::Drifted) => item(
                Action::BlockDrift,
                "installed copy was modified locally; not converted",
                desired,
            )
            .blocked(BlockKind::DriftedCopy),
            (InstallMode::Copy, Status::Drifted) => item(
                Action::BlockDrift,
                "cannot convert a DRIFTED connection",
                desired,
            )
            .blocked(BlockKind::DriftedLink),
            (_, other) => item(
                Action::BlockDrift,
                &format!("cannot convert a {} connection", other.label()),
                desired,
            )
            .blocked(BlockKind::MissingCanonical),
        };
        return Ok(planned);
    }

    if kind == EntryKind::Missing {
        let mode = if record.fallback_reason.is_some() {
            desired
        } else {
            record.mode
        };
        return Ok(item(Action::Create, "destination missing", mode));
    }

    match record.mode {
        InstallMode::Link => Ok(match link_status(&dest, &source, kind) {
            Status::Fresh => item(Action::Noop, "up to date (linked)", InstallMode::Link),
            Status::Broken => item(
                Action::BlockDrift,
                "canonical skill directory is missing (broken link)",
                InstallMode::Link,
            )
            .blocked(BlockKind::MissingCanonical),
            _ => item(
                Action::BlockDrift,
                "managed link was replaced locally",
                InstallMode::Link,
            )
            .blocked(if source.is_dir() {
                BlockKind::DriftedLink
            } else {
                BlockKind::MissingCanonical
            }),
        }),
        InstallMode::Copy => {
            let status = copy_status(&dest, &source, kind, record)?;
            let hash = if source.is_dir() {
                Some(copy_source_hash(&source)?)
            } else {
                None
            };
            let planned = match status {
                Status::Conflict => item(
                    Action::Conflict,
                    "canonical and installed copy both changed (no auto-merge)",
                    InstallMode::Copy,
                )
                .blocked(if hash.is_some() {
                    BlockKind::ConflictCopy
                } else {
                    BlockKind::MissingCanonical
                }),
                Status::Drifted => item(
                    Action::BlockDrift,
                    "installed copy was modified locally",
                    InstallMode::Copy,
                )
                .blocked(if hash.is_some() {
                    BlockKind::DriftedCopy
                } else {
                    BlockKind::MissingCanonical
                }),
                Status::Stale if hash.is_none() => item(
                    Action::BlockDrift,
                    "canonical skill directory is missing",
                    InstallMode::Copy,
                )
                .blocked(BlockKind::MissingCanonical),
                Status::Stale => item(Action::Update, "canonical changed", InstallMode::Copy),
                _ => item(Action::Noop, "up to date", InstallMode::Copy),
            };
            Ok(planned.with_hash(hash))
        }
    }
}

fn should_convert(
    record: &InstallRecord,
    manifest: &Manifest,
    host: &str,
    requested_mode: Option<InstallMode>,
    desired: InstallMode,
) -> bool {
    match (record.mode, desired) {
        // A copy desire already came from either the CLI or the effective manifest mode.
        (InstallMode::Link, InstallMode::Copy) => true,
        (InstallMode::Copy, InstallMode::Link) => {
            requested_mode == Some(InstallMode::Link)
                || (record.fallback_reason.is_none()
                    && manifest
                        .targets
                        .get(host)
                        .and_then(|target| target.install_mode)
                        == Some(InstallMode::Link))
        }
        _ => false,
    }
}

/// Prune a managed connection at its recorded destination.
fn plan_prune(
    manifest: &Manifest,
    record: &InstallRecord,
    reason: &str,
) -> Result<Option<PlanItem>> {
    if !record.belongs_to(&manifest.skills_dir()) {
        return Ok(None);
    }
    let source = manifest.skill_dir(&record.skill);
    let dest = PathBuf::from(&record.destination);
    let kind = link::entry_kind(&dest)?;
    let item = |action, reason: &str| {
        PlanItem::new(
            &record.skill,
            &record.host,
            source.clone(),
            dest.clone(),
            action,
            reason,
            record.mode,
        )
    };
    if kind != EntryKind::Missing && overlaps_canonical(&dest, &source, &manifest.skills_dir())? {
        return Ok(Some(
            item(Action::BlockConflict, CANONICAL_OVERLAP).blocked(BlockKind::CanonicalOverlap),
        ));
    }
    let mut planned = match record.mode {
        InstallMode::Link => match kind {
            EntryKind::Missing => item(Action::Remove, "managed link (already gone)"),
            EntryKind::Link(_) if link::is_managed_link(&dest, &source) => {
                item(Action::Remove, "managed link")
            }
            _ => item(Action::BlockDrift, "managed link was replaced locally")
                .blocked(BlockKind::DriftedPrune),
        },
        InstallMode::Copy => match kind {
            EntryKind::Missing => item(Action::Remove, "managed install (already gone)"),
            EntryKind::Dir if hash_directory(&dest)? == record.installed_hash => {
                item(Action::Remove, "managed install")
            }
            _ => item(Action::BlockDrift, "installed copy was modified locally")
                .blocked(BlockKind::DriftedPrune),
        },
    };
    if planned.action == Action::Remove {
        planned.reason = format!("{} ({reason})", planned.reason);
    }
    Ok(Some(planned))
}

/// What `sync` should look at.
pub struct SyncScope<'a> {
    pub skills: &'a [&'a Skill],
    pub hosts: &'a [String],
    /// Also prune records whose skill is no longer in the manifest. True when
    /// no skill was named on the command line.
    pub include_orphans: bool,
    /// D3 prune; false with `--no-prune`.
    pub prune: bool,
}

/// Reconcile (D3): connect what the manifest wants, prune managed
/// connections it no longer wants. Disabled targets are never touched (I7).
///
/// When `requested_mode` is `Some(mode)`, it overrides the manifest mode for
/// new connections and conversions; otherwise each host follows the manifest.
pub fn plan_sync(
    manifest: &Manifest,
    state: &State,
    scope: &SyncScope<'_>,
    requested_mode: Option<InstallMode>,
) -> Result<Vec<PlanItem>> {
    let mut items = Vec::new();
    for host in scope.hosts {
        let target_enabled = manifest.targets.get(host).is_some_and(|t| t.enabled);
        if !target_enabled {
            continue;
        }
        for skill in scope.skills {
            if wants(manifest, skill, host) {
                items.push(plan_wanted(manifest, skill, host, state, requested_mode)?);
            } else if scope.prune
                && let Some(record) = state.get(&skill.name, host)
            {
                items.extend(plan_prune(manifest, record, "no longer wanted")?);
            }
        }
        if scope.prune && scope.include_orphans {
            for record in state.records() {
                if &record.host == host && !manifest.skills.contains_key(&record.skill) {
                    items.extend(plan_prune(manifest, record, "skill no longer registered")?);
                }
            }
        }
    }
    Ok(items)
}
