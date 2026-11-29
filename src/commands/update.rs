//! `update`. Stream I. Spec §6.9.

use std::cmp::Ordering;
use std::process::ExitCode;

use crate::cli::{Channel, UpdateArgs};
use crate::platform::paths;
use crate::registry::manifest::{self, CliOverrides, Manifest};
use crate::registry::{root, seeds};
use crate::update::{CURRENT_VERSION, UpdateDownload, latest_release};

pub fn run(args: &UpdateArgs) -> ExitCode {
    let channel = match args.channel {
        Channel::Stable => "stable",
        Channel::Main => "main",
    };
    println!("Current: my-skills {CURRENT_VERSION}");
    println!("Channel: {channel}");

    let (comparison, release) = match latest_release(args.channel)
        .and_then(|release| Ok((release.compare_current()?, release)))
    {
        Ok(target) => target,
        Err(error) if args.check => {
            eprintln!("Update status unknown: {error:#}");
            return ExitCode::from(2);
        }
        Err(error) => {
            return super::config_error(format_args!(
                "could not resolve update target ({error:#})"
            ));
        }
    };

    println!("Latest:  {}", release.tag);
    match comparison {
        Ordering::Equal => {
            println!("Already up to date");
            return ExitCode::SUCCESS;
        }
        Ordering::Greater => {
            println!("Installed version is ahead of the latest {channel} release");
            return ExitCode::SUCCESS;
        }
        Ordering::Less if args.check => {
            println!("Update available");
            return ExitCode::from(1);
        }
        Ordering::Less => {}
    }

    let release_tag = release.tag.clone();
    let download = match UpdateDownload::new(release) {
        Ok(download) => download,
        Err(error) => return super::config_error(error),
    };
    if args.dry_run {
        println!("Would download: {}", download.checksums_url);
        println!("Would download: {}", download.archive_url);
        println!(
            "Would replace:  {}",
            paths::display_path(&download.executable)
        );
        return ExitCode::SUCCESS;
    }

    println!("Downloading: {}", download.archive_url);
    match download.install() {
        Ok(version) => {
            let suffix = if args.channel == Channel::Main {
                " from main"
            } else {
                ""
            };
            println!("Updated: {version}{suffix}");
            print_post_update_seed_note(&release_tag);
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(1)
        }
    }
}

/// Read-only tip after a successful binary update: registry seeds recorded
/// at an older version may have bundled updates. Any error skips it silently.
fn print_post_update_seed_note(release_tag: &str) {
    if let Some(note) = format_post_update_seed_note(release_tag) {
        print!("{note}");
    }
}

fn format_post_update_seed_note(release_tag: &str) -> Option<String> {
    let resolution = root::resolve_root(None, false).ok()?;
    let manifest = manifest::load_manifest(&resolution.root, &CliOverrides::default()).ok()?;
    format_seed_note_for_manifest(&manifest, release_tag)
}

fn format_seed_note_for_manifest(manifest: &Manifest, release_tag: &str) -> Option<String> {
    let names = seeds_older_than(manifest, release_tag);
    if names.is_empty() {
        return None;
    }
    Some(format!(
        "Note: registry seed skill(s) ({}) are from an older version.\n      Run 'my-skills seed update --dry-run' to inspect updates.\n",
        names.join(", ")
    ))
}

/// Registered built-in seeds whose recorded revision is missing, not semver,
/// or older than `release_tag`. Seeds kept with `--keep-local` are skipped.
fn seeds_older_than(manifest: &Manifest, release_tag: &str) -> Vec<String> {
    let Ok(new_version) = semver::Version::parse(release_tag.trim_start_matches('v')) else {
        return Vec::new();
    };
    manifest
        .skills
        .values()
        .filter(|skill| seeds::is_registered_builtin_seed(skill))
        .filter(|skill| !seeds::is_keep_local(&skill.main_source_hash))
        .filter(|skill| {
            skill.main_source_revision.is_empty()
                || semver::Version::parse(&skill.main_source_revision).map_or(true, |old| {
                    old.cmp_precedence(&new_version) == Ordering::Less
                })
        })
        .map(|skill| skill.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn manifest(seeds: &str) -> Manifest {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join(manifest::MANIFEST_FILE),
            format!("schema_version = 1\nskills_root = \"skills\"\n{seeds}"),
        )
        .unwrap();
        manifest::load_manifest(temp.path(), &CliOverrides::default()).unwrap()
    }

    const BOTH: &str = r#"
[skills.cli-inventory]
enabled = true
source_type = "builtin-seed"
source_revision = "1.5.3"
source_hash = "sha256:abc"

[skills.my-skills]
enabled = true
source_type = "builtin-seed"
source_revision = "1.5.2"
"#;

    #[test]
    fn reports_seeds_recorded_at_an_older_version() {
        let manifest = manifest(BOTH);
        assert_eq!(
            seeds_older_than(&manifest, "v1.5.4"),
            ["cli-inventory", "my-skills"]
        );
        assert_eq!(seeds_older_than(&manifest, "v1.5.3"), ["my-skills"]);
    }

    #[test]
    fn skips_seeds_at_or_ahead_of_the_release() {
        let manifest = manifest(BOTH);
        assert!(seeds_older_than(&manifest, "v1.5.2").is_empty());
        assert!(seeds_older_than(&manifest, "v1.0.0").is_empty());
    }

    #[test]
    fn skips_non_semver_release_tags() {
        let manifest = manifest(BOTH);
        assert!(seeds_older_than(&manifest, "main").is_empty());
        assert!(seeds_older_than(&manifest, "v1.invalid").is_empty());
    }

    #[test]
    fn skips_keep_local_and_non_seed_skills() {
        let manifest = manifest(
            r#"
[skills.cli-inventory]
enabled = true
source_revision = "1.4.0"
source_hash = "keep-local"

[skills.my-skills]
enabled = true
source_type = "canonical"
source_revision = "1.4.0"

[skills.other]
enabled = true
source_revision = "1.4.0"
"#,
        );
        assert!(seeds_older_than(&manifest, "v1.5.4").is_empty());
    }

    #[test]
    fn reports_seeds_without_a_semver_revision() {
        let manifest = manifest(
            r#"
[skills.cli-inventory]
enabled = true

[skills.my-skills]
enabled = true
source_revision = "abc123"
"#,
        );
        assert_eq!(
            seeds_older_than(&manifest, "v1.5.4"),
            ["cli-inventory", "my-skills"]
        );
    }

    #[test]
    fn compares_semver_precedence_ignoring_build_metadata() {
        let manifest = manifest(
            r#"
[skills.cli-inventory]
enabled = true
source_type = "builtin-seed"
source_revision = "1.5.4"
source_hash = "sha256:abc"
"#,
        );
        assert!(
            seeds_older_than(&manifest, "v1.5.4+build.1").is_empty(),
            "build metadata must not make 1.5.4 appear older than 1.5.4+build.1"
        );
        assert_eq!(
            seeds_older_than(&manifest, "v1.5.5+build.1"),
            ["cli-inventory"]
        );
    }

    #[test]
    fn formats_post_update_seed_note_skipping_keep_local() {
        let manifest = manifest(
            r#"
[skills.cli-inventory]
enabled = true
source_type = "builtin-seed"
source_revision = "1.5.3"
source_hash = "sha256:abc"

[skills.my-skills]
enabled = true
source_type = "builtin-seed"
source_revision = "1.4.0"
source_hash = "keep-local"
"#,
        );
        let note = format_seed_note_for_manifest(&manifest, "v1.5.4").unwrap();
        let first_line = note.lines().next().unwrap();
        assert_eq!(
            first_line,
            "Note: registry seed skill(s) (cli-inventory) are from an older version."
        );
        assert!(
            note.contains("Run 'my-skills seed update --dry-run' to inspect updates."),
            "{note}"
        );
        assert!(!first_line.contains("my-skills"), "{note}");
    }
}
