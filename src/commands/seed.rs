//! Built-in seed inspection, diff, and update dispatch (`my-skills seed`).

use std::{fs, process::ExitCode};

use serde::Serialize;

use super::config_error;
use crate::cli::{SeedAction, SeedArgs, SeedDiffArgs, SeedStatusArgs};
use crate::drive::diff::{FileChanges, compare_entries_lf};
use crate::drive::link::{self, EntryKind};
use crate::platform::paths::display_path;
use crate::registry::manifest::{CliOverrides, Manifest, select_names};
use crate::registry::root::{self, RegistryMeta};
use crate::registry::seeds::{self, SeedFreshness, SeedStatus};
use crate::{Error, Result};

pub fn run(args: &SeedArgs) -> ExitCode {
    match &args.action {
        SeedAction::Status(status) => run_status(status),
        SeedAction::Diff(diff) => run_diff(diff),
        SeedAction::Update(update) => super::seed_update::run(update),
    }
}

fn run_status(args: &SeedStatusArgs) -> ExitCode {
    let (manifest, resolution) = match root::load_manifest_resolved(&CliOverrides::default(), false)
    {
        Ok(loaded) => loaded,
        Err(err) => return config_error(err),
    };
    let seeds = seeds::inspect_seeds(&manifest);
    if args.json {
        println!(
            "{}",
            serde_json::json!({"registry": resolution.meta(), "seeds": seeds})
        );
    } else if seeds.is_empty() {
        println!("No registered built-in seed skills found.");
    } else {
        seeds::print_seed_section(&seeds, false, true);
    }
    ExitCode::SUCCESS
}

#[derive(Serialize)]
struct DiffReport {
    registry: RegistryMeta,
    #[serde(flatten)]
    seed: SeedStatus,
    different: bool,
    files: FileChanges,
    patch: Option<String>,
}

fn run_diff(args: &SeedDiffArgs) -> ExitCode {
    let (manifest, resolution) = match root::load_manifest_resolved(&CliOverrides::default(), false)
    {
        Ok(loaded) => loaded,
        Err(err) => return config_error(err),
    };
    let report = match compare(&manifest, resolution.meta(), args) {
        Ok(report) => report,
        Err(err) => return config_error(err),
    };
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("seed diff report is serializable")
        );
    } else {
        report.print();
    }
    if report.seed.status == SeedFreshness::Error {
        ExitCode::from(2)
    } else {
        ExitCode::from(u8::from(report.different))
    }
}

fn compare(manifest: &Manifest, registry: RegistryMeta, args: &SeedDiffArgs) -> Result<DiffReport> {
    let names = select_names(manifest, std::slice::from_ref(&args.skill), &[])?;
    let skill = &manifest.skills[&names[0]];
    if !seeds::is_builtin_seed(&skill.name) {
        return Err(Error::Manifest(format!(
            "skill '{}' is not a built-in seed",
            skill.name
        )));
    }
    let seed = seeds::inspect_seed(manifest, skill).expect("built-in seed has freshness metadata");
    let skill_dir = manifest.skill_dir(&skill.name);
    let canonical = match link::entry_kind(&skill_dir)? {
        EntryKind::Dir | EntryKind::Missing => skill_dir,
        EntryKind::Link(_) => fs::canonicalize(&skill_dir)
            .ok()
            .filter(|path| path.is_dir())
            .unwrap_or(skill_dir),
        EntryKind::File => {
            return Err(Error::Refused(format!(
                "canonical skill path is a regular file, not a directory: {}",
                display_path(&skill_dir)
            )));
        }
    };
    let (files, patch) =
        compare_entries_lf(&canonical, seeds::bundled_entries(&skill.name), args.patch)?;
    let different =
        !files.is_empty() || matches!(seed.status, SeedFreshness::Missing | SeedFreshness::Error);
    Ok(DiffReport {
        registry,
        seed,
        different,
        files,
        patch,
    })
}

impl DiffReport {
    fn print(&self) {
        let revision = self.seed.bundled_revision;
        let status = match self.seed.status {
            SeedFreshness::Current => "current",
            SeedFreshness::Outdated => "outdated",
            SeedFreshness::Customized => "customized",
            SeedFreshness::Missing => "missing",
            SeedFreshness::Error => "error",
        };
        println!(
            "{} vs bundled seed {revision} ({status}; comparing registry (a/) -> bundled (b/))",
            self.seed.skill
        );
        if !self.different {
            println!("Up to date with bundled seed {revision}.");
            return;
        }
        if let Some(error) = &self.seed.error {
            println!("  error: {error}");
        }
        for (label, names) in [
            ("added (update would add)", &self.files.added),
            ("removed (update would remove)", &self.files.removed),
            ("modified", &self.files.modified),
        ] {
            for name in names {
                println!("  {label}: {name}");
            }
        }
        if let Some(patch) = &self.patch {
            print!("{patch}");
        }
    }
}
