//! Read-only comparisons between registry seeds and their bundled files.

mod common;

use std::fs;

use common::{Fixture, json_code, link_dir, stdout, stdout_json};
use my_skills::drive::diff::compare_entries_lf;
use my_skills::platform::paths::display_path;
use predicates::str::contains;
use serde_json::{Value, json};

const SEED: &str = "cli-inventory";
const REVISION: &str = env!("CARGO_PKG_VERSION");

fn seeded_registry() -> Fixture {
    let fixture = Fixture::new();
    fixture
        .command()
        .arg("init-registry")
        .arg(&fixture.registry)
        .arg("--no-git")
        .assert()
        .success();
    fixture
}

#[test]
fn seed_diff_identical_is_read_only() {
    let fixture = seeded_registry();
    let manifest_before = fs::read(fixture.manifest()).unwrap();
    let cache_before = fs::read(fixture.root_cache()).unwrap();
    let hash = fixture.config()["skills"][SEED]["source_hash"]
        .as_str()
        .unwrap()
        .to_owned();
    let report = common::json(
        fixture
            .command()
            .args(["seed", "diff", SEED, "--patch", "--json"]),
    );
    assert_eq!(
        report,
        json!({
            "registry": {"path": display_path(&fixture.registry), "source": "env"},
            "skill": SEED,
            "status": "current",
            "installed_revision": REVISION,
            "bundled_revision": REVISION,
            "installed_hash": hash,
            "bundled_hash": hash,
            "locally_modified": false,
            "can_update_cleanly": false,
            "different": false,
            "files": {"added": [], "removed": [], "modified": []},
            "patch": null,
        })
    );
    fixture
        .command()
        .args(["seed", "diff", SEED])
        .assert()
        .success()
        .stdout(contains(format!(
            "Up to date with bundled seed {REVISION}."
        )));
    assert_eq!(fs::read(fixture.manifest()).unwrap(), manifest_before);
    assert_eq!(fs::read(fixture.root_cache()).unwrap(), cache_before);
    assert!(!fixture.state().exists());
}

#[test]
fn seed_diff_treats_crlf_checkout_as_identical() {
    let fixture = seeded_registry();
    let file = fixture.canonical(SEED).join("SKILL.md");
    let lf = fs::read_to_string(&file).unwrap().replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    fs::write(&file, &crlf).unwrap();

    let report = common::json(
        fixture
            .command()
            .args(["seed", "diff", SEED, "--patch", "--json"]),
    );
    assert_eq!(report["status"], "current");
    assert_eq!(report["different"], false);
    assert_eq!(
        report["files"],
        json!({"added": [], "removed": [], "modified": []})
    );
    assert_eq!(report["patch"], Value::Null);
    assert_eq!(report["installed_hash_lf"], report["bundled_hash"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), crlf);
}

#[test]
fn seed_diff_reports_update_direction_in_files_patch_and_text() {
    let fixture = seeded_registry();
    let canonical = fixture.canonical(SEED);
    let skill = canonical.join("SKILL.md");
    let bundled = fs::read_to_string(&skill).unwrap().replace("\r\n", "\n");
    let local = format!("{}\r\nLocal seed edit\r\n", bundled.replace('\n', "\r\n"));
    fs::write(&skill, &local).unwrap();
    fs::remove_file(canonical.join("references/inventory-schema.md")).unwrap();
    fixture.write("skills/cli-inventory/local.md", "Local notes\r\n");
    fixture.write("skills/cli-inventory/.git/HEAD", "ignored\n");
    fixture.write("skills/cli-inventory/.DS_Store", "ignored\n");

    let report = json_code(
        fixture
            .command()
            .args(["seed", "diff", SEED, "--patch", "--json"]),
        1,
    );
    assert_eq!(report["status"], "customized");
    assert_eq!(report["locally_modified"], true);
    assert_eq!(report["can_update_cleanly"], false);
    assert_eq!(report["different"], true);
    assert_eq!(
        report["files"],
        json!({
            "added": ["references/inventory-schema.md"],
            "removed": ["local.md"],
            "modified": ["SKILL.md"],
        })
    );
    let patch = report["patch"].as_str().unwrap();
    for part in [
        "--- /dev/null\n+++ b/references/inventory-schema.md\n",
        "--- a/local.md\n+++ /dev/null\n",
        "-Local notes\n",
        "--- a/SKILL.md\n+++ b/SKILL.md\n",
        "-Local seed edit\n",
    ] {
        assert!(patch.contains(part), "{part:?} missing from {patch}");
    }
    assert!(!patch.contains('\r'));

    let result = fixture
        .command()
        .args(["seed", "diff", SEED, "--patch"])
        .assert()
        .code(1)
        .stderr("");
    let text = stdout(&result);
    assert!(text.starts_with(&format!(
        "{SEED} vs bundled seed {REVISION} (customized; comparing registry (a/) -> bundled (b/))\n"
    )));
    assert!(text.contains("added (update would add): references/inventory-schema.md"));
    assert!(text.contains("removed (update would remove): local.md"));
    assert!(text.contains("modified: SKILL.md"));
    assert!(text.ends_with(patch));
    assert_eq!(fs::read_to_string(skill).unwrap(), local);
}

#[test]
fn seed_diff_missing_directory_would_add_every_bundled_file() {
    let fixture = seeded_registry();
    let canonical = fixture.canonical(SEED);
    fs::remove_dir_all(&canonical).unwrap();

    let report = json_code(fixture.command().args(["seed", "diff", SEED, "--json"]), 1);
    assert_eq!(report["status"], "missing");
    assert_eq!(report["different"], true);
    assert_eq!(report["installed_hash"], Value::Null);
    assert_eq!(report["locally_modified"], Value::Null);
    assert_eq!(report["can_update_cleanly"], false);
    assert_eq!(
        report["files"],
        json!({
            "added": ["SKILL.md", "references/inventory-schema.md", "scripts/scan_tools.py"],
            "removed": [],
            "modified": [],
        })
    );
    assert_eq!(report["patch"], Value::Null);
    assert!(!canonical.exists());
}

#[test]
fn seed_diff_follows_canonical_directory_link() {
    let fixture = seeded_registry();
    let canonical = fixture.canonical(SEED);
    let target = fixture.root.join("linked-seed");
    fs::rename(&canonical, &target).unwrap();
    link_dir(&target, &canonical);

    let report = common::json(fixture.command().args(["seed", "diff", SEED, "--json"]));
    assert_eq!(report["status"], "current");
    assert_eq!(report["different"], false);

    fs::write(target.join("local.md"), "From linked seed\n").unwrap();
    let report = json_code(fixture.command().args(["seed", "diff", SEED, "--json"]), 1);
    assert_eq!(report["files"]["removed"], json!(["local.md"]));
    assert!(canonical.join("local.md").is_file());

    fs::rename(target, fixture.root.join("moved-seed")).unwrap();
    let report = json_code(fixture.command().args(["seed", "diff", SEED, "--json"]), 1);
    assert_eq!(report["status"], "missing");
    assert_eq!(report["files"]["added"].as_array().unwrap().len(), 3);
}

#[test]
fn seed_diff_refuses_a_regular_file_at_the_canonical_path() {
    let fixture = seeded_registry();
    let canonical = fixture.canonical(SEED);
    fs::remove_dir_all(&canonical).unwrap();
    fs::write(&canonical, "local file").unwrap();

    let result = fixture
        .command()
        .args(["seed", "diff", SEED, "--json"])
        .assert()
        .code(2)
        .stderr(contains(
            "canonical skill path is a regular file, not a directory",
        ));
    assert_eq!(
        stdout_json(&result)["error"]["message"],
        format!(
            "refused: canonical skill path is a regular file, not a directory: {}",
            display_path(&canonical)
        )
    );
    assert_eq!(fs::read_to_string(canonical).unwrap(), "local file");
}

#[test]
fn seed_diff_requires_a_registered_builtin_name() {
    let fixture = Fixture::repo();
    fixture.write_manifest("\n[skills.example]\nsource_type = 'builtin-seed'\n");

    let unknown = json_code(fixture.command().args(["seed", "diff", SEED, "--json"]), 2);
    assert_eq!(unknown["error"]["code"], "unknown_skill");
    let non_seed = json_code(
        fixture
            .command()
            .args(["seed", "diff", "example", "--json"]),
        2,
    );
    assert_eq!(non_seed["error"]["code"], "usage");
    assert_eq!(
        non_seed["error"]["message"],
        "skill 'example' is not a built-in seed"
    );
}

#[test]
fn seed_diff_accepts_a_builtin_name_with_a_canonical_source() {
    let fixture = seeded_registry();
    fixture.write_manifest("\n[skills.cli-inventory]\nsource_type = 'canonical'\n");
    let report = common::json(fixture.command().args(["seed", "diff", SEED, "--json"]));
    assert_eq!(report["status"], "current");
    assert_eq!(report["different"], false);
}

#[test]
fn seed_diff_json_reports_invalid_root_without_using_the_env_registry() {
    let fixture = seeded_registry();
    let invalid = fixture.root.join("elsewhere");
    let report = json_code(
        fixture
            .command()
            .arg("--root")
            .arg(&invalid)
            .args(["seed", "diff", SEED, "--json"]),
        2,
    );
    assert_eq!(
        report,
        json!({"error": {
            "code": "usage",
            "message": format!("--root {} does not contain my-skills.toml", display_path(&invalid)),
            "hint": "Pass --root a registry folder that contains my-skills.toml.",
        }})
    );
}

#[test]
fn seed_diff_omits_binary_and_oversized_patch_contents() {
    let canonical = tempfile::tempdir().unwrap();
    fs::write(canonical.path().join("binary.dat"), b"\0local").unwrap();
    fs::write(
        canonical.path().join("large.txt"),
        vec![b'x'; 1024 * 1024 + 1],
    )
    .unwrap();
    let bundled_large = vec![b'x'; 1024 * 1024 + 1];
    let bundled = [
        ("invalid-utf8.dat", b"\xff".as_slice()),
        ("bundled-large.txt", bundled_large.as_slice()),
    ];

    let (files, patch) = compare_entries_lf(canonical.path(), bundled, true).unwrap();
    assert_eq!(files.added, ["bundled-large.txt", "invalid-utf8.dat"]);
    assert_eq!(files.removed, ["binary.dat", "large.txt"]);
    assert_eq!(
        patch.as_deref(),
        Some(concat!(
            "# bundled-large.txt: file exceeds 1 MiB\n",
            "# invalid-utf8.dat: binary file\n",
            "# binary.dat: binary file\n",
            "# large.txt: file exceeds 1 MiB\n",
        ))
    );
}
