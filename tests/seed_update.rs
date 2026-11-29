//! `my-skills seed update`: safe built-in seed refresh, keep-local,
//! all-or-nothing blocking, root caching, and immediate host sync.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use common::{Fixture, json_code, link_dir, stdout};
use my_skills::drive::hash::{hash_directory, hash_directory_lf};
use serde_json::Value;

const SEEDS: [&str; 2] = ["cli-inventory", "my-skills"];
const REV: &str = env!("CARGO_PKG_VERSION");
const V150_CLI_INVENTORY: &str =
    "sha256:ae5d0c4ad1e5dd3bca51a10e46523e8eb3e14052bc373b5151fd31caa9bd6662";

/// A registry fixture whose `skills/` holds the CLI's bundled seeds.
struct Env {
    fixture: Fixture,
    bundled: [String; 2],
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

fn section(name: &str, enabled: bool, revision: Option<&str>, hash: Option<&str>) -> String {
    let mut text =
        format!("\n[skills.{name}]\nenabled = {enabled}\nsource_type = \"builtin-seed\"\n");
    if let Some(revision) = revision {
        text.push_str(&format!("source_revision = \"{revision}\"\n"));
    }
    if let Some(hash) = hash {
        text.push_str(&format!("source_hash = \"{hash}\"\n"));
    }
    text
}

impl Env {
    fn new() -> Self {
        let fixture = Fixture::repo();
        let source = fixture.root.join("seed-src");
        fixture
            .command()
            .env_remove("MY_SKILLS_ROOT")
            .arg("init-registry")
            .arg(&source)
            .args(["--no-git", "--no-hooks"])
            .assert()
            .success();
        let _ = fs::remove_file(fixture.root_cache());
        let bundled = SEEDS.map(|name| {
            let dir = source.join("skills").join(name);
            copy_dir(&dir, &fixture.canonical(name));
            hash_directory(&dir).unwrap()
        });
        fs::remove_dir_all(&source).unwrap();
        let env = Self { fixture, bundled };
        env.manifest(&[env.current("cli-inventory"), env.current("my-skills")]);
        env
    }

    fn bundled(&self, name: &str) -> &str {
        &self.bundled[SEEDS.iter().position(|seed| *seed == name).unwrap()]
    }

    /// A section whose metadata already matches the bundled seed.
    fn current(&self, name: &str) -> String {
        section(name, true, Some(REV), Some(self.bundled(name)))
    }

    fn manifest(&self, sections: &[String]) {
        self.fixture.write_manifest(&sections.concat());
    }

    fn manifest_extra(&self, sections: &[String], extra: &str) {
        self.fixture
            .write_manifest(&format!("{extra}{}", sections.concat()));
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.fixture.canonical(name)
    }

    fn hash(&self, name: &str) -> String {
        hash_directory(&self.dir(name)).unwrap()
    }

    /// Change one seed file to stand for an older bundled version and return
    /// the resulting directory hash.
    fn age(&self, name: &str) -> String {
        let skill_md = self.dir(name).join("SKILL.md");
        let mut text = fs::read_to_string(&skill_md).unwrap();
        text.push_str("\nAn older seed line.\n");
        fs::write(&skill_md, text).unwrap();
        self.hash(name)
    }

    /// Replace `cli-inventory` with the byte-exact v1.5.0 seed.
    fn legacy_cli_inventory(&self) {
        let dir = self.dir("cli-inventory");
        fs::remove_dir_all(&dir).unwrap();
        for (relative, text) in legacy_v150::FILES {
            let path = dir.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        assert_eq!(self.hash("cli-inventory"), V150_CLI_INVENTORY);
    }

    fn manifest_text(&self) -> String {
        fs::read_to_string(self.fixture.manifest()).unwrap()
    }

    fn skill_config(&self, name: &str) -> toml::Table {
        self.fixture.config()["skills"][name]
            .as_table()
            .unwrap()
            .clone()
    }

    fn update(&self) -> Command {
        let mut command = self.fixture.command();
        command.args(["seed", "update"]);
        command
    }

    fn json(&self, args: &[&str], code: i32) -> Value {
        json_code(self.update().args(args).arg("--json"), code)
    }

    /// Run with the registry discovered from the current directory.
    fn update_from_cwd(&self) -> Command {
        let mut command = self.update();
        command.env_remove("MY_SKILLS_ROOT");
        command
    }

    fn work_dirs(&self) -> Vec<String> {
        [
            self.fixture.registry.clone(),
            self.fixture.registry.join("skills"),
        ]
        .iter()
        .flat_map(|dir| common::listing(dir))
        .filter(|name| name.starts_with(".my-skills-seed-update-"))
        .collect()
    }
}

fn action<'a>(report: &'a Value, skill: &str) -> &'a Value {
    report["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["skill"] == skill)
        .unwrap_or_else(|| panic!("no action for {skill}: {report:#}"))
}

fn commands(row: &Value) -> Vec<String> {
    row["next_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| action["command"].as_str().unwrap().to_owned())
        .collect()
}

fn review(skill: &str) -> Vec<String> {
    vec![
        format!("my-skills seed diff {skill} --patch"),
        format!("my-skills seed update {skill} --force"),
        format!("my-skills seed update {skill} --keep-local"),
    ]
}

fn kinds(report: &Value) -> Vec<String> {
    report["block_reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|reason| reason["kind"].as_str().unwrap().to_owned())
        .collect()
}

fn host_status(env: &Env, skill: &str, host: &str) -> String {
    let output = env
        .fixture
        .command()
        .args(["skills", "--json"])
        .output()
        .unwrap();
    let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
    rows["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == skill)
        .unwrap()["status"][host]
        .as_str()
        .unwrap()
        .to_owned()
}

mod clean_updates {
    use super::*;

    #[test]
    fn recorded_hash_lets_an_outdated_seed_update_without_force() {
        let env = Env::new();
        let old = env.age("my-skills");
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);

        let report = env.json(&[], 0);
        let row = action(&report, "my-skills");
        assert_eq!(row["action"], "update", "{report:#}");
        assert_eq!(row["forced"], false);
        assert_eq!(row["result"], "updated");
        assert_eq!(row["from_revision"], "1.4.0");
        assert_eq!(row["to_revision"], REV);
        assert_eq!(row["from_hash"], old.as_str());
        assert_eq!(row["to_hash"], env.bundled("my-skills"));
        assert_eq!(action(&report, "cli-inventory")["action"], "unchanged");
        assert_eq!(report["applied"], true);
        assert_eq!(report["summary"]["updated"], 1);
        assert_eq!(report["summary"]["unchanged"], 1);
        assert!(report["synced"]["my-skills"]["ok"].as_bool().unwrap());

        assert_eq!(env.hash("my-skills"), env.bundled("my-skills"));
        let config = env.skill_config("my-skills");
        assert_eq!(config["source_type"].as_str(), Some("builtin-seed"));
        assert_eq!(config["source_revision"].as_str(), Some(REV));
        assert_eq!(
            config["source_hash"].as_str(),
            Some(env.bundled("my-skills"))
        );
        assert!(env.work_dirs().is_empty(), "{:?}", env.work_dirs());
        assert_eq!(
            common::listing(&env.fixture.registry.join("skills")),
            ["cli-inventory", "my-skills"]
        );
        assert!(common::is_link(
            &env.fixture.host("claude").join("my-skills")
        ));

        // Idempotent: a second run writes nothing.
        let before = env.manifest_text();
        let again = env.json(&[], 0);
        assert!(
            again["actions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["action"] == "unchanged"),
            "{again:#}"
        );
        assert_eq!(env.manifest_text(), before);
    }

    #[test]
    fn known_clean_legacy_seed_updates_without_force() {
        let env = Env::new();
        env.legacy_cli_inventory();
        env.manifest(&[
            section("cli-inventory", true, Some("1.5.0"), None),
            env.current("my-skills"),
        ]);

        let plan = env.json(&["--dry-run"], 0);
        let row = action(&plan, "cli-inventory");
        assert_eq!(row["action"], "update", "{plan:#}");
        assert_eq!(row["forced"], false);
        assert_eq!(row["from_hash"], V150_CLI_INVENTORY);
        assert_eq!(plan["applicable"], true);
        assert_eq!(env.hash("cli-inventory"), V150_CLI_INVENTORY);

        let report = env.json(&["cli-inventory"], 0);
        assert_eq!(action(&report, "cli-inventory")["result"], "updated");
        assert_eq!(env.hash("cli-inventory"), env.bundled("cli-inventory"));
        assert_eq!(
            env.skill_config("cli-inventory")["source_hash"].as_str(),
            Some(env.bundled("cli-inventory"))
        );
    }

    #[test]
    fn benign_caches_do_not_block_and_are_dropped() {
        let env = Env::new();
        let old = env.age("cli-inventory");
        let dir = env.dir("cli-inventory");
        fs::write(dir.join(".DS_Store"), "finder").unwrap();
        fs::create_dir_all(dir.join("scripts/__pycache__")).unwrap();
        fs::write(
            dir.join("scripts/__pycache__/scan_tools.cpython-313.pyc"),
            "x",
        )
        .unwrap();
        env.manifest(&[
            section("cli-inventory", true, Some("1.4.0"), Some(&old)),
            env.current("my-skills"),
        ]);

        let report = env.json(&[], 0);
        let row = action(&report, "cli-inventory");
        assert_eq!(row["action"], "update", "{report:#}");
        assert_eq!(row["forced"], false);
        assert!(!dir.join(".DS_Store").exists());
        assert!(!dir.join("scripts/__pycache__").exists());
        assert_eq!(env.hash("cli-inventory"), env.bundled("cli-inventory"));
    }

    #[cfg(unix)]
    #[test]
    fn update_keeps_executable_bits() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new();
        let old = env.age("cli-inventory");
        let script = env.dir("cli-inventory").join("scripts/scan_tools.py");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        env.manifest(&[
            section("cli-inventory", true, Some("1.4.0"), Some(&old)),
            env.current("my-skills"),
        ]);
        env.update().assert().success();
        let mode = fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "{mode:o}");
    }

    #[test]
    fn crlf_checkout_is_current_and_not_rewritten() {
        let env = Env::new();
        for name in SEEDS {
            for entry in walkdir::WalkDir::new(env.dir(name)) {
                let entry = entry.unwrap();
                if entry.file_type().is_file() {
                    let text = fs::read_to_string(entry.path()).unwrap();
                    fs::write(entry.path(), text.replace('\n', "\r\n")).unwrap();
                }
            }
            assert_ne!(env.hash(name), env.bundled(name));
            assert_eq!(
                hash_directory_lf(&env.dir(name)).unwrap(),
                env.bundled(name)
            );
        }
        let crlf = env.hash("my-skills");

        let report = env.json(&[], 0);
        for name in SEEDS {
            assert_eq!(action(&report, name)["action"], "unchanged", "{report:#}");
        }

        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), None),
        ]);
        let report = env.json(&[], 0);
        assert_eq!(action(&report, "my-skills")["action"], "metadata_update");
        assert_eq!(action(&report, "my-skills")["result"], "metadata_updated");
        assert_eq!(env.hash("my-skills"), crlf, "files must not be rewritten");
        assert_eq!(
            env.skill_config("my-skills")["source_hash"].as_str(),
            Some(env.bundled("my-skills"))
        );
    }
}

mod blocking {
    use super::*;

    #[test]
    fn customized_and_unverified_seeds_block_with_review_actions() {
        let env = Env::new();
        let wrong = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
        env.age("my-skills");
        env.age("cli-inventory");
        env.manifest(&[
            section("cli-inventory", true, Some("1.4.0"), None),
            section("my-skills", true, Some("1.4.0"), Some(wrong)),
        ]);
        let before = (
            env.manifest_text(),
            env.hash("cli-inventory"),
            env.hash("my-skills"),
        );

        let plan = env.json(&["--dry-run"], 0);
        assert_eq!(plan["applicable"], false);
        assert_eq!(plan["blocked"], true);
        assert!(plan.get("applied").is_none());

        let report = env.json(&[], 1);
        assert_eq!(report["applied"], false);
        assert_eq!(report["blocked"], true);
        let custom = action(&report, "my-skills");
        assert_eq!(custom["action"], "block_seed_customized");
        assert_eq!(custom["result"], "blocked");
        assert_eq!(commands(custom), review("my-skills"));
        let unverified = action(&report, "cli-inventory");
        assert_eq!(unverified["action"], "block_seed_unverified");
        assert_eq!(commands(unverified), review("cli-inventory"));
        assert_eq!(
            kinds(&report),
            ["block_seed_unverified", "block_seed_customized"]
        );
        assert_eq!(
            report["block_reasons"][1]["next_actions"][1]["command"],
            "my-skills seed update my-skills --force"
        );
        assert_eq!(report["summary"]["blocked"], 2);
        assert_eq!(
            (
                env.manifest_text(),
                env.hash("cli-inventory"),
                env.hash("my-skills")
            ),
            before
        );
    }

    #[test]
    fn one_blocked_seed_stops_every_write() {
        let env = Env::new();
        let old = env.age("my-skills");
        env.age("cli-inventory");
        env.manifest(&[
            section("cli-inventory", true, Some("1.4.0"), None),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        let manifest = env.manifest_text();

        let report = env.json(&[], 1);
        assert_eq!(action(&report, "my-skills")["action"], "update");
        assert_eq!(action(&report, "my-skills")["result"], "not_applied");
        assert_eq!(
            action(&report, "cli-inventory")["action"],
            "block_seed_unverified"
        );
        assert_eq!(report["summary"]["updated"], 0);
        assert_eq!(env.hash("my-skills"), old);
        assert_eq!(env.manifest_text(), manifest);
        assert!(!env.fixture.host("claude").join("my-skills").exists());

        let text = env.update().assert().code(1);
        assert!(
            stdout(&text).contains("Nothing written"),
            "{}",
            stdout(&text)
        );
    }

    #[test]
    fn customized_seed_at_bundled_revision_is_skipped() {
        let env = Env::new();
        env.age("my-skills");
        let manifest = env.manifest_text();
        let edited = env.hash("my-skills");

        let report = env.json(&[], 0);
        let row = action(&report, "my-skills");
        assert_eq!(row["action"], "skip_customized", "{report:#}");
        assert_eq!(row["result"], "skipped");
        assert_eq!(commands(row), review("my-skills"));
        assert_eq!(report["blocked"], false);
        assert_eq!(report["applied"], true);
        assert_eq!(report["summary"]["skipped_customized"], 1);
        assert_eq!(env.hash("my-skills"), edited);
        assert_eq!(env.manifest_text(), manifest);
    }

    #[test]
    fn untracked_entries_block_until_forced() {
        let env = Env::new();
        let old = env.age("my-skills");
        let dir = env.dir("my-skills");
        fs::create_dir_all(dir.join(".omc")).unwrap();
        fs::write(dir.join(".omc/notes.md"), "notes").unwrap();
        fs::create_dir_all(dir.join("empty")).unwrap();
        #[cfg(unix)]
        let expected = {
            fs::write(env.fixture.root.join("outside/notes.md"), "outside").unwrap();
            std::os::unix::fs::symlink(
                env.fixture.root.join("outside/notes.md"),
                dir.join("link.md"),
            )
            .unwrap();
            vec![".omc", "empty", "link.md"]
        };
        #[cfg(not(unix))]
        let expected = vec![".omc", "empty"];
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);

        let report = env.json(&[], 1);
        let row = action(&report, "my-skills");
        assert_eq!(row["action"], "block_seed_untracked_entries", "{report:#}");
        assert_eq!(row["untracked"], serde_json::json!(expected));
        assert_eq!(commands(row), review("my-skills"));
        for path in &expected {
            assert!(row["reason"].as_str().unwrap().contains(path));
        }
        assert_eq!(env.hash("my-skills"), old);

        let report = env.json(&["--force"], 0);
        let row = action(&report, "my-skills");
        assert_eq!(row["action"], "update");
        assert_eq!(row["forced"], true);
        assert_eq!(env.hash("my-skills"), env.bundled("my-skills"));
        assert!(!dir.join(".omc").exists());
        assert!(!dir.join("empty").exists());
        assert!(fs::symlink_metadata(dir.join("link.md")).is_err());
        #[cfg(unix)]
        assert!(env.fixture.root.join("outside/notes.md").exists());
    }

    #[test]
    fn missing_seed_blocks_bare_run_and_restores_when_named() {
        let env = Env::new();
        fs::remove_dir_all(env.dir("cli-inventory")).unwrap();
        env.manifest(&[
            section("cli-inventory", false, Some("1.4.0"), None),
            env.current("my-skills"),
        ]);

        let report = env.json(&[], 1);
        let row = action(&report, "cli-inventory");
        assert_eq!(row["action"], "block_seed_missing", "{report:#}");
        assert_eq!(row["next_actions"][0]["intent"], "restore");
        assert_eq!(commands(row), ["my-skills seed update cli-inventory"]);
        assert!(!env.dir("cli-inventory").exists());

        let report = env.json(&["cli-inventory"], 0);
        let row = action(&report, "cli-inventory");
        assert_eq!(row["action"], "restore");
        assert_eq!(row["result"], "restored");
        assert_eq!(report["summary"]["restored"], 1);
        assert_eq!(report["synced"], serde_json::json!({}));
        assert_eq!(env.hash("cli-inventory"), env.bundled("cli-inventory"));
        let config = env.skill_config("cli-inventory");
        assert_eq!(config["enabled"].as_bool(), Some(false));
        assert_eq!(config["source_revision"].as_str(), Some(REV));
        assert!(!env.fixture.host("claude").join("cli-inventory").exists());
    }

    #[test]
    fn local_seed_metadata_override_blocks_even_with_force() {
        let env = Env::new();
        env.age("my-skills");
        for key in ["source_hash", "source_revision", "source_type"] {
            fs::write(
                env.fixture.registry.join("my-skills.local.toml"),
                format!("[skills.my-skills]\n{key} = \"builtin-seed\"\n"),
            )
            .unwrap();
            let report = env.json(&["my-skills", "--force"], 1);
            let row = action(&report, "my-skills");
            assert_eq!(
                row["action"], "block_seed_local_override",
                "{key}: {report:#}"
            );
            assert!(
                row["reason"]
                    .as_str()
                    .unwrap()
                    .contains("my-skills.local.toml")
            );
        }
    }

    #[test]
    fn local_disable_skips_immediate_sync() {
        let env = Env::new();
        let old = env.age("my-skills");
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        fs::write(
            env.fixture.registry.join("my-skills.local.toml"),
            "[skills.my-skills]\nenabled = false\n",
        )
        .unwrap();

        let report = env.json(&[], 0);
        assert_eq!(action(&report, "my-skills")["result"], "updated");
        assert_eq!(report["synced"], serde_json::json!({}));
        assert!(!env.fixture.host("claude").join("my-skills").exists());
        assert_eq!(
            env.skill_config("my-skills")["enabled"].as_bool(),
            Some(true)
        );
    }

    #[test]
    fn force_never_overrides_hard_blocks() {
        // Symlinked seed directory.
        let env = Env::new();
        env.age("my-skills");
        let outside = env.fixture.root.join("outside/my-skills");
        fs::rename(env.dir("my-skills"), &outside).unwrap();
        link_dir(&outside, &env.dir("my-skills"));
        let report = env.json(&["my-skills", "--force"], 1);
        assert_eq!(action(&report, "my-skills")["action"], "block_seed_symlink");
        assert!(common::is_link(&env.dir("my-skills")) || cfg!(windows));

        // A file where the seed directory belongs.
        let env = Env::new();
        fs::remove_dir_all(env.dir("my-skills")).unwrap();
        fs::write(env.dir("my-skills"), "not a dir").unwrap();
        let report = env.json(&["my-skills", "--force"], 1);
        assert_eq!(action(&report, "my-skills")["action"], "block_seed_not_dir");
        assert_eq!(
            fs::read_to_string(env.dir("my-skills")).unwrap(),
            "not a dir"
        );

        // Nested Git repository inside a clean outdated seed.
        let env = Env::new();
        let old = env.age("my-skills");
        fs::create_dir_all(env.dir("my-skills/.git")).unwrap();
        fs::write(env.dir("my-skills/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        let report = env.json(&["--force"], 1);
        assert_eq!(
            action(&report, "my-skills")["action"],
            "block_seed_nested_git"
        );
        assert!(env.dir("my-skills/.git/HEAD").exists());
        assert_eq!(env.hash("my-skills"), old);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_seed_is_an_error_block_even_with_force() {
        use std::os::unix::fs::PermissionsExt;
        let env = Env::new();
        let references = env.dir("my-skills").join("references");
        fs::set_permissions(&references, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&references).is_ok() {
            // Running as root: permissions cannot make the directory unreadable.
            fs::set_permissions(&references, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let report = env.json(&["my-skills", "--force"], 1);
        fs::set_permissions(&references, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            action(&report, "my-skills")["action"],
            "block_seed_error",
            "{report:#}"
        );
    }

    #[test]
    fn uneditable_manifest_section_blocks_in_dry_run_and_real_run() {
        // Section only in my-skills.local.toml.
        let env = Env::new();
        let old = env.age("my-skills");
        env.manifest(&[env.current("cli-inventory")]);
        fs::write(
            env.fixture.registry.join("my-skills.local.toml"),
            "[skills.my-skills]\nenabled = true\n",
        )
        .unwrap();
        let plan = env.json(&["--dry-run", "--force"], 0);
        assert_eq!(plan["applicable"], false);
        let row = action(&plan, "my-skills");
        assert_eq!(row["action"], "block_seed_manifest_uneditable", "{plan:#}");
        assert!(row.get("result").is_none());
        let manifest = env.manifest_text();
        let report = env.json(&["--force"], 1);
        assert_eq!(
            action(&report, "my-skills")["action"],
            "block_seed_manifest_uneditable"
        );
        assert_eq!(env.manifest_text(), manifest);
        assert_eq!(env.hash("my-skills"), old);

        // Quoted section header that the line editor cannot target.
        let env = Env::new();
        let old = env.age("my-skills");
        let quoted = section("my-skills", true, Some("1.4.0"), Some(&old))
            .replace("[skills.my-skills]", "[skills.\"my-skills\"]");
        env.manifest(&[env.current("cli-inventory"), quoted]);
        let plan = env.json(&["--dry-run"], 0);
        assert_eq!(
            action(&plan, "my-skills")["action"],
            "block_seed_manifest_uneditable",
            "{plan:#}"
        );
        let report = env.json(&["--force"], 1);
        assert_eq!(
            action(&report, "my-skills")["action"],
            "block_seed_manifest_uneditable"
        );
        assert_eq!(env.hash("my-skills"), old);
    }
}

mod force_and_keep_local {
    use super::*;

    fn customized_both(env: &Env) -> (String, String) {
        let wrong = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
        let cli = env.age("cli-inventory");
        let skills = env.age("my-skills");
        env.manifest(&[
            section("cli-inventory", true, Some("1.4.0"), Some(wrong)),
            section("my-skills", true, Some("1.4.0"), Some(wrong)),
        ]);
        (cli, skills)
    }

    #[test]
    fn named_force_only_touches_the_named_seed() {
        let env = Env::new();
        let (cli, _) = customized_both(&env);
        let cli_section = env.skill_config("cli-inventory");

        let report = env.json(&["my-skills", "--force"], 0);
        assert_eq!(report["actions"].as_array().unwrap().len(), 1);
        let row = action(&report, "my-skills");
        assert_eq!(row["action"], "update");
        assert_eq!(row["forced"], true);
        assert_eq!(env.hash("my-skills"), env.bundled("my-skills"));
        assert_eq!(env.hash("cli-inventory"), cli);
        assert_eq!(env.skill_config("cli-inventory"), cli_section);
    }

    #[test]
    fn bare_force_updates_every_registered_seed() {
        let env = Env::new();
        customized_both(&env);
        let report = env.json(&["--force"], 0);
        for name in SEEDS {
            let row = action(&report, name);
            assert_eq!(row["action"], "update", "{report:#}");
            assert_eq!(row["forced"], true);
            assert_eq!(env.hash(name), env.bundled(name));
        }
        assert_eq!(report["summary"]["updated"], 2);
    }

    #[test]
    fn keep_local_is_sticky_across_versions() {
        let env = Env::new();
        env.legacy_cli_inventory();
        env.manifest(&[
            section("cli-inventory", true, Some("1.5.0"), None),
            section("my-skills", true, Some("1.4.0"), None),
        ]);

        let report = env.json(&["--keep-local"], 0);
        let row = action(&report, "cli-inventory");
        assert_eq!(row["action"], "keep_local", "{report:#}");
        assert_eq!(row["result"], "kept_local");
        assert_eq!(report["summary"]["kept_local"], 1);
        // A current seed is never marked keep-local.
        assert_eq!(action(&report, "my-skills")["action"], "metadata_update");
        assert_eq!(
            env.skill_config("my-skills")["source_hash"].as_str(),
            Some(env.bundled("my-skills"))
        );
        assert_eq!(env.hash("cli-inventory"), V150_CLI_INVENTORY);
        let config = env.skill_config("cli-inventory");
        assert_eq!(config["source_hash"].as_str(), Some("keep-local"));
        assert_eq!(config["source_revision"].as_str(), Some(REV));
        assert!(report["synced"].is_object());

        // Re-running is a no-op.
        let report = env.json(&["cli-inventory", "--keep-local"], 0);
        assert_eq!(action(&report, "cli-inventory")["action"], "unchanged");

        // A later CLI version: the kept seed still matches a known clean hash
        // but is never overwritten without review.
        env.manifest(&[
            section("cli-inventory", true, Some("1.5.0"), Some("keep-local")),
            env.current("my-skills"),
        ]);
        let report = env.json(&[], 1);
        let row = action(&report, "cli-inventory");
        assert_eq!(row["action"], "block_seed_customized", "{report:#}");
        assert_eq!(commands(row), review("cli-inventory"));
        assert_eq!(env.hash("cli-inventory"), V150_CLI_INVENTORY);

        let report = env.json(&["cli-inventory", "--keep-local"], 0);
        assert_eq!(action(&report, "cli-inventory")["action"], "keep_local");
        assert_eq!(env.hash("cli-inventory"), V150_CLI_INVENTORY);
    }

    #[test]
    fn keep_local_on_missing_seed_points_at_restore() {
        let env = Env::new();
        fs::remove_dir_all(env.dir("my-skills")).unwrap();
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), None),
        ]);
        let report = env.json(&["my-skills", "--keep-local"], 1);
        let row = action(&report, "my-skills");
        assert_eq!(row["action"], "block_seed_missing");
        assert_eq!(commands(row), ["my-skills seed update my-skills"]);
    }
}

mod registry_root {
    use super::*;

    #[test]
    fn only_a_successful_write_caches_the_cwd_registry() {
        let env = Env::new();
        let cache = env.fixture.root_cache();
        let wrong = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

        // All unchanged: no write, no cache.
        let unchanged = env.update_from_cwd().arg("--json").assert().success();
        let report: Value = serde_json::from_slice(&unchanged.get_output().stdout).unwrap();
        assert_eq!(report["summary"]["unchanged"], 2, "{report:#}");
        assert!(!cache.exists());
        let old = env.age("my-skills");

        // Blocked run.
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(wrong)),
        ]);
        env.update_from_cwd().assert().code(1);
        assert!(!cache.exists());

        // Dry run of a writing plan previews the cache but writes nothing.
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        let preview = env.update_from_cwd().arg("--dry-run").assert().success();
        assert!(
            stdout(&preview).contains("would remember"),
            "{}",
            stdout(&preview)
        );
        assert!(!cache.exists());
        assert_eq!(env.hash("my-skills"), old);

        // A real write caches the registry.
        env.update_from_cwd().assert().success();
        let cached = fs::read_to_string(&cache).unwrap();
        assert_eq!(Path::new(cached.trim()), env.fixture.registry);
    }

    #[test]
    fn inactive_cwd_registry_is_refused() {
        let env = Env::new();
        let old = env.age("my-skills");
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        let other = env.fixture.root.join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("my-skills.toml"), common::MANIFEST).unwrap();
        env.fixture.cache(&other);

        let error = json_code(env.update_from_cwd().arg("--json"), 2);
        assert_eq!(error["error"]["code"], "inactive_registry", "{error:#}");
        assert_eq!(env.hash("my-skills"), old);

        let assert = env
            .update_from_cwd()
            .args(["--dry-run", "--json"])
            .assert()
            .success();
        let plan: Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
        assert_eq!(plan["blocked"], true);
        assert_eq!(plan["applicable"], false);
        assert_eq!(kinds(&plan)[0], "inactive_registry");
        let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
        assert!(stderr.contains("note: using ./my-skills.toml"), "{stderr}");
        assert_eq!(env.hash("my-skills"), old);
    }

    #[test]
    fn busy_manifest_edit_lock_blocks() {
        let env = Env::new();
        let old = env.age("my-skills");
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        fs::write(env.fixture.registry.join("my-skills.toml.edit-lock"), "").unwrap();
        let plan = env.json(&["--dry-run"], 0);
        assert_eq!(kinds(&plan), ["edit_busy"]);
        assert_eq!(plan["applicable"], false);
        env.update().assert().code(2);
        assert_eq!(env.hash("my-skills"), old);
    }
}

mod hosts_and_output {
    use super::*;

    fn copy_env() -> (Env, String) {
        let env = Env::new();
        let old = env.age("my-skills");
        env.manifest_extra(
            &[
                env.current("cli-inventory"),
                section("my-skills", true, Some("1.4.0"), Some(&old)),
            ],
            "\n[defaults]\ninstall_mode = \"copy\"\n",
        );
        env.fixture
            .command()
            .args(["sync", "my-skills"])
            .assert()
            .success();
        assert_eq!(host_status(&env, "my-skills", "claude"), "FRESH");
        (env, old)
    }

    #[test]
    fn copy_hosts_are_refreshed_immediately() {
        let (env, _) = copy_env();
        let report = env.json(&["my-skills"], 0);
        let synced = &report["synced"]["my-skills"];
        assert_eq!(synced["ok"], true, "{report:#}");
        assert_eq!(host_status(&env, "my-skills", "claude"), "FRESH");
        assert_eq!(host_status(&env, "my-skills", "codex"), "FRESH");
        assert_eq!(
            hash_directory(&env.fixture.host("claude").join("my-skills")).unwrap(),
            env.bundled("my-skills")
        );
    }

    #[test]
    fn no_sync_leaves_copy_hosts_stale() {
        let (env, old) = copy_env();
        let report = env.json(&["my-skills", "--no-sync"], 0);
        assert_eq!(report["synced"], serde_json::json!({}));
        assert_eq!(host_status(&env, "my-skills", "claude"), "STALE");
        assert_eq!(
            hash_directory(&env.fixture.host("claude").join("my-skills")).unwrap(),
            old
        );
    }

    #[test]
    fn json_schema_for_real_and_dry_runs() {
        let env = Env::new();
        let old = env.age("my-skills");
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);

        let plan = env.json(&["--dry-run"], 0);
        for key in [
            "registry",
            "dry_run",
            "applicable",
            "blocked",
            "actions",
            "block_reasons",
            "next_actions",
        ] {
            assert!(plan.get(key).is_some(), "{key}: {plan:#}");
        }
        for key in ["applied", "summary", "cleanup_warnings", "synced"] {
            assert!(plan.get(key).is_none(), "{key}: {plan:#}");
        }
        assert_eq!(plan["dry_run"], true);
        assert_eq!(plan["registry"]["source"], "env");
        let row = action(&plan, "my-skills");
        assert!(row.get("result").is_none());
        for key in [
            "skill",
            "action",
            "forced",
            "from_revision",
            "to_revision",
            "from_hash",
            "to_hash",
            "reason",
            "next_actions",
        ] {
            assert!(row.get(key).is_some(), "{key}: {row:#}");
        }
        assert_eq!(env.hash("my-skills"), old);

        let report = env.json(&[], 0);
        assert_eq!(report["dry_run"], false);
        assert_eq!(report["applicable"], true);
        assert_eq!(report["applied"], true);
        assert_eq!(report["blocked"], false);
        assert_eq!(report["block_reasons"], serde_json::json!([]));
        assert_eq!(report["cleanup_warnings"], serde_json::json!([]));
        let summary = report["summary"].as_object().unwrap();
        let mut keys: Vec<&str> = summary.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "blocked",
                "failed",
                "kept_local",
                "metadata_updated",
                "restored",
                "skipped_customized",
                "unchanged",
                "updated"
            ]
        );
        // Not a Git worktree: no review hint.
        assert_eq!(report["next_actions"], serde_json::json!([]));
    }

    #[test]
    fn git_registry_gets_a_review_hint() {
        let env = Env::new();
        let old = env.age("my-skills");
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        env.fixture.init();
        let text = env.update().arg("--no-sync").assert().success();
        assert!(
            stdout(&text).contains("updated: my-skills (1.4.0 -> "),
            "{}",
            stdout(&text)
        );
        assert!(
            stdout(&text).contains(
                "Next: review changes with 'git diff', then commit and push your registry."
            )
        );

        env.age("cli-inventory");
        env.manifest(&[
            section(
                "cli-inventory",
                true,
                Some("1.4.0"),
                Some(&env.hash("cli-inventory")),
            ),
            env.current("my-skills"),
        ]);
        let report = env.json(&["--no-sync"], 0);
        assert_eq!(report["next_actions"][0]["intent"], "review_git");
        assert_eq!(report["next_actions"][0]["command"], "git diff");
    }

    #[test]
    fn usage_errors_exit_two_with_json_codes() {
        let env = Env::new();
        env.manifest(&[
            env.current("cli-inventory"),
            env.current("my-skills"),
            "\n[skills.other]\nenabled = true\n".into(),
        ]);
        let error = env.json(&["nope"], 2);
        assert_eq!(error["error"]["code"], "unknown_skill");
        let error = env.json(&["other"], 2);
        assert_eq!(error["error"]["code"], "usage");
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("is not a registered built-in seed")
        );

        // A seed that the registry marks as its own canonical skill.
        env.manifest(&[
            env.current("cli-inventory"),
            "\n[skills.my-skills]\nenabled = true\nsource_type = \"canonical\"\n".into(),
        ]);
        let error = env.json(&["my-skills"], 2);
        assert_eq!(error["error"]["code"], "usage");
        let report = env.json(&[], 0);
        assert_eq!(report["actions"].as_array().unwrap().len(), 1);

        let missing = env.fixture.root.join("missing");
        let mut command = env.fixture.command();
        command
            .arg("--root")
            .arg(&missing)
            .args(["seed", "update", "--json"]);
        let error = json_code(&mut command, 2);
        assert_eq!(error["error"]["code"], "usage", "{error:#}");
    }
}

mod blind_review_regressions {
    use std::fs::OpenOptions;
    use std::process::Stdio;
    use std::thread;
    use std::time::{Duration, Instant};

    use fs4::FileExt;
    use predicates::prelude::predicate;

    use super::*;

    #[test]
    fn nested_git_inside_omc_pycache_and_uppercase_blocks_even_with_force() {
        // `.omc/.git` must hard-block even with `--force`.
        let env = Env::new();
        let old = env.age("my-skills");
        let omc_git = env.dir("my-skills").join(".omc/.git");
        fs::create_dir_all(&omc_git).unwrap();
        fs::write(omc_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        let report = env.json(&["--force"], 1);
        assert_eq!(
            action(&report, "my-skills")["action"],
            "block_seed_nested_git",
            "{report:#}"
        );
        assert!(omc_git.join("HEAD").exists());
        assert_eq!(env.hash("my-skills"), old);

        // `__pycache__/.git` must hard-block both without and with `--force`.
        let env = Env::new();
        let old = env.age("cli-inventory");
        let pycache_git = env.dir("cli-inventory").join("scripts/__pycache__/.git");
        fs::create_dir_all(&pycache_git).unwrap();
        fs::write(pycache_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        env.manifest(&[
            section("cli-inventory", true, Some("1.4.0"), Some(&old)),
            env.current("my-skills"),
        ]);
        for args in [&[][..], &["--force"][..]] {
            let report = env.json(args, 1);
            assert_eq!(
                action(&report, "cli-inventory")["action"],
                "block_seed_nested_git",
                "{args:?}: {report:#}"
            );
            assert!(pycache_git.join("HEAD").exists());
            assert_eq!(env.hash("cli-inventory"), old);
        }

        // Case-insensitive `.GIT` must hard-block even with `--force`.
        let env = Env::new();
        let old = env.age("my-skills");
        let upper_git = env.dir("my-skills").join(".GIT");
        fs::create_dir_all(&upper_git).unwrap();
        fs::write(upper_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        let report = env.json(&["--force"], 1);
        assert_eq!(
            action(&report, "my-skills")["action"],
            "block_seed_nested_git",
            "{report:#}"
        );
        assert!(upper_git.join("HEAD").exists());
    }

    #[test]
    fn pycache_and_benign_cache_boundaries_match_hashing() {
        // Non-bytecode file inside `__pycache__` triggers `block_seed_untracked_entries`.
        let env = Env::new();
        let old = env.age("cli-inventory");
        let pycache = env.dir("cli-inventory").join("scripts/__pycache__");
        fs::create_dir_all(&pycache).unwrap();
        fs::write(pycache.join("notes.txt"), "keep me").unwrap();
        env.manifest(&[
            section("cli-inventory", true, Some("1.4.0"), Some(&old)),
            env.current("my-skills"),
        ]);
        let report = env.json(&[], 1);
        let row = action(&report, "cli-inventory");
        assert_eq!(row["action"], "block_seed_untracked_entries", "{report:#}");
        assert_eq!(
            row["untracked"],
            serde_json::json!(["scripts/__pycache__/notes.txt"])
        );
        assert!(pycache.join("notes.txt").exists());

        // Symlink inside `__pycache__` triggers `block_seed_untracked_entries`.
        #[cfg(unix)]
        {
            let env = Env::new();
            let old = env.age("cli-inventory");
            let pycache = env.dir("cli-inventory").join("scripts/__pycache__");
            fs::create_dir_all(&pycache).unwrap();
            let outside = env.fixture.root.join("outside/target.pyc");
            fs::write(&outside, "target").unwrap();
            std::os::unix::fs::symlink(&outside, pycache.join("link.pyc")).unwrap();
            env.manifest(&[
                section("cli-inventory", true, Some("1.4.0"), Some(&old)),
                env.current("my-skills"),
            ]);
            let report = env.json(&[], 1);
            let row = action(&report, "cli-inventory");
            assert_eq!(row["action"], "block_seed_untracked_entries", "{report:#}");
            assert_eq!(
                row["untracked"],
                serde_json::json!(["scripts/__pycache__/link.pyc"])
            );
        }

        // `.DS_Store`, `__pycache__/*.pyc`, and `__pycache__/*.pyo` remain benign.
        let env = Env::new();
        let old = env.age("cli-inventory");
        let dir = env.dir("cli-inventory");
        fs::write(dir.join(".DS_Store"), "finder").unwrap();
        fs::create_dir_all(dir.join("scripts/__pycache__")).unwrap();
        fs::write(dir.join("scripts/__pycache__/scan.pyc"), "pyc").unwrap();
        fs::write(dir.join("scripts/__pycache__/scan.pyo"), "pyo").unwrap();
        env.manifest(&[
            section("cli-inventory", true, Some("1.4.0"), Some(&old)),
            env.current("my-skills"),
        ]);
        let report = env.json(&["--no-sync"], 0);
        assert_eq!(action(&report, "cli-inventory")["action"], "update");
        assert_eq!(action(&report, "cli-inventory")["forced"], false);
        assert_eq!(env.hash("cli-inventory"), env.bundled("cli-inventory"));

        // `Thumbs.db` and standalone `*.pyc` are hashed by `hash_directory`, so
        // they are not treated as ignored benign caches.
        for filename in ["Thumbs.db", "stray.pyc"] {
            let env = Env::new();
            let old = env.age("cli-inventory");
            fs::write(env.dir("cli-inventory").join(filename), "extra").unwrap();
            env.manifest(&[
                section("cli-inventory", true, Some("1.4.0"), Some(&old)),
                env.current("my-skills"),
            ]);
            let plan = env.json(&["--dry-run"], 0);
            assert_eq!(
                action(&plan, "cli-inventory")["action"],
                "block_seed_customized",
                "{filename}: {plan:#}"
            );
        }
    }

    #[test]
    fn existing_keep_local_marker_is_preserved_when_bytes_match_bundled() {
        let env = Env::new();
        // Disk bytes match bundled, but manifest carries an older revision with `keep-local`.
        env.manifest(&[
            section("cli-inventory", true, Some("1.4.0"), Some("keep-local")),
            section("my-skills", true, Some("1.4.0"), None),
        ]);

        // Bare `seed update` updates revision while preserving `keep-local`.
        let report = env.json(&["--no-sync"], 0);
        assert_eq!(
            action(&report, "cli-inventory")["action"],
            "metadata_update",
            "{report:#}"
        );
        assert_eq!(
            env.skill_config("cli-inventory")["source_hash"].as_str(),
            Some("keep-local")
        );
        assert_eq!(
            env.skill_config("cli-inventory")["source_revision"].as_str(),
            Some(REV)
        );
        // Unmarked Current seed receives bundled hash as usual.
        assert_eq!(
            env.skill_config("my-skills")["source_hash"].as_str(),
            Some(env.bundled("my-skills"))
        );

        // Once at current revision, bare `seed update` and `--keep-local` both keep `keep-local`.
        let report = env.json(&["cli-inventory"], 0);
        assert_eq!(action(&report, "cli-inventory")["action"], "unchanged");
        assert_eq!(
            env.skill_config("cli-inventory")["source_hash"].as_str(),
            Some("keep-local")
        );

        let report = env.json(&["cli-inventory", "--keep-local"], 0);
        assert_eq!(action(&report, "cli-inventory")["action"], "unchanged");
        assert_eq!(
            env.skill_config("cli-inventory")["source_hash"].as_str(),
            Some("keep-local")
        );

        // Older revision + `--keep-local` also preserves `keep-local` on Current bytes.
        env.manifest(&[
            section("cli-inventory", true, Some("1.4.0"), Some("keep-local")),
            section("my-skills", true, Some("1.4.0"), None),
        ]);
        let report = env.json(&["--keep-local"], 0);
        assert_eq!(
            action(&report, "cli-inventory")["action"],
            "metadata_update"
        );
        assert_eq!(
            env.skill_config("cli-inventory")["source_hash"].as_str(),
            Some("keep-local")
        );
        // Unmarked Current seed is still NEVER marked `keep-local` by `--keep-local`.
        assert_eq!(
            env.skill_config("my-skills")["source_hash"].as_str(),
            Some(env.bundled("my-skills"))
        );

        // Explicit `--force` resets `keep-local` back to the bundled hash.
        let report = env.json(&["cli-inventory", "--force", "--no-sync"], 0);
        let row = action(&report, "cli-inventory");
        assert_eq!(row["action"], "metadata_update", "{report:#}");
        assert_eq!(row["forced"], true);
        assert_eq!(
            env.skill_config("cli-inventory")["source_hash"].as_str(),
            Some(env.bundled("cli-inventory"))
        );
    }

    fn acquire_state_lock(env: &Env) -> fs::File {
        let lock_path = env.fixture.state().with_file_name("state.json.lock");
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        FileExt::try_lock(&file).unwrap();
        file
    }

    fn wait_for_edit_lock(env: &Env) {
        let edit_lock = env.fixture.registry.join("my-skills.toml.edit-lock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !edit_lock.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {} to appear",
                edit_lock.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn state_lock_wait_catches_concurrent_set_root_override_and_skills_root_change() {
        // 1. Concurrent `set-root` while `seed update` waits on `StateLock`.
        let env = Env::new();
        let old = env.age("my-skills");
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        let other = env.fixture.root.join("other-registry");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("my-skills.toml"), common::MANIFEST).unwrap();

        let state_lock = acquire_state_lock(&env);
        let mut proc = env
            .fixture
            .process(assert_cmd::cargo::cargo_bin!("my-skills"));
        proc.env_remove("MY_SKILLS_ROOT")
            .args(["seed", "update", "--json", "--no-sync"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = proc.spawn().unwrap();
        wait_for_edit_lock(&env);

        env.fixture
            .command()
            .env_remove("MY_SKILLS_ROOT")
            .arg("set-root")
            .arg(&other)
            .assert()
            .success();
        FileExt::unlock(&state_lock).unwrap();
        drop(state_lock);

        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["error"]["code"], "inactive_registry", "{report:#}");
        assert_eq!(env.hash("my-skills"), old);

        // 2. Concurrent `my-skills.local.toml` seed override while waiting on `StateLock`.
        let env = Env::new();
        let old = env.age("my-skills");
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        let state_lock = acquire_state_lock(&env);
        let mut proc = env
            .fixture
            .process(assert_cmd::cargo::cargo_bin!("my-skills"));
        proc.args(["seed", "update", "--json", "--no-sync"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = proc.spawn().unwrap();
        wait_for_edit_lock(&env);

        fs::write(
            env.fixture.registry.join("my-skills.local.toml"),
            "[skills.my-skills]\nsource_hash = \"keep-local\"\n",
        )
        .unwrap();
        FileExt::unlock(&state_lock).unwrap();
        drop(state_lock);

        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(kinds(&report), ["plan_changed"], "{report:#}");
        assert_eq!(env.hash("my-skills"), old);

        // 3. Concurrent `skills_root` change in `my-skills.local.toml` with identical
        //    seed bytes under the new root still triggers `plan_changed`.
        let env = Env::new();
        let old = env.age("my-skills");
        let alt_skills = env.fixture.registry.join("alt-skills");
        copy_dir(&env.fixture.registry.join("skills"), &alt_skills);
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        let state_lock = acquire_state_lock(&env);
        let mut proc = env
            .fixture
            .process(assert_cmd::cargo::cargo_bin!("my-skills"));
        proc.args(["seed", "update", "--json", "--no-sync"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = proc.spawn().unwrap();
        wait_for_edit_lock(&env);

        fs::write(
            env.fixture.registry.join("my-skills.local.toml"),
            "skills_root = \"alt-skills\"\n",
        )
        .unwrap();
        FileExt::unlock(&state_lock).unwrap();
        drop(state_lock);

        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(kinds(&report), ["plan_changed"], "{report:#}");
        assert_eq!(env.hash("my-skills"), old);
        assert_eq!(hash_directory(&alt_skills.join("my-skills")).unwrap(), old);
    }

    #[test]
    fn commented_next_table_and_symlinked_manifest_are_handled_safely() {
        // `[skills.my-skills]` followed by `[skills.another] # comment` writes only to `my-skills`.
        let env = Env::new();
        env.legacy_cli_inventory();
        env.manifest(&[
            "\n[skills.cli-inventory]\nenabled = true\n".into(),
            "\n[skills.another] # next table\nenabled = true\n".into(),
        ]);
        let report = env.json(&["cli-inventory", "--no-sync"], 0);
        assert_eq!(action(&report, "cli-inventory")["result"], "updated");
        let cli_cfg = env.skill_config("cli-inventory");
        assert_eq!(cli_cfg["source_type"].as_str(), Some("builtin-seed"));
        assert_eq!(cli_cfg["source_revision"].as_str(), Some(REV));
        assert_eq!(
            cli_cfg["source_hash"].as_str(),
            Some(env.bundled("cli-inventory"))
        );
        let another = env.skill_config("another");
        assert!(!another.contains_key("source_type"));
        assert!(!another.contains_key("source_revision"));
        assert!(!another.contains_key("source_hash"));

        // Symlinked `my-skills.toml` fails during dry-run preflight (`block_seed_manifest_uneditable`).
        #[cfg(unix)]
        {
            let env = Env::new();
            let old = env.age("my-skills");
            env.manifest(&[
                env.current("cli-inventory"),
                section("my-skills", true, Some("1.4.0"), Some(&old)),
            ]);
            let target = env.fixture.root.join("outside/real-manifest.toml");
            fs::rename(env.fixture.manifest(), &target).unwrap();
            std::os::unix::fs::symlink(&target, env.fixture.manifest()).unwrap();
            let before = fs::read_to_string(&target).unwrap();

            let plan = env.json(&["--dry-run"], 0);
            assert_eq!(plan["applicable"], false, "{plan:#}");
            assert_eq!(
                action(&plan, "my-skills")["action"],
                "block_seed_manifest_uneditable"
            );

            let report = env.json(&["--force", "--no-sync"], 1);
            assert_eq!(report["applied"], false);
            assert_eq!(
                action(&report, "my-skills")["action"],
                "block_seed_manifest_uneditable"
            );
            assert_eq!(env.hash("my-skills"), old);
            assert_eq!(fs::read_to_string(&target).unwrap(), before);
        }
    }

    #[test]
    fn host_overlap_blocks_update_force_and_restore() {
        // Direct `skills_root` pointing at the Claude host directory.
        let env = Env::new();
        let host_claude = env.fixture.host("claude");
        copy_dir(&env.fixture.registry.join("skills"), &host_claude);
        let host_seed = host_claude.join("my-skills");
        let skill_md = host_seed.join("SKILL.md");
        let mut text = fs::read_to_string(&skill_md).unwrap();
        text.push_str("\nhost copy edit\n");
        fs::write(&skill_md, text).unwrap();
        let host_hash = hash_directory(&host_seed).unwrap();

        let host_str = serde_json::to_string(&host_claude).unwrap();
        let manifest_text = format!(
            "schema_version = 1\nskills_root = {host_str}\n\n\
             [targets.claude]\nenabled = true\npath = {host_str}\n{}{}",
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&host_hash)),
        );
        fs::write(env.fixture.manifest(), manifest_text).unwrap();

        let plan = env.json(&["my-skills", "--force", "--dry-run"], 0);
        assert_eq!(plan["applicable"], false, "{plan:#}");
        assert_eq!(
            action(&plan, "my-skills")["action"],
            "block_seed_host_overlap"
        );

        let report = env.json(&["my-skills", "--force", "--no-sync"], 1);
        assert_eq!(report["applied"], false, "{report:#}");
        assert_eq!(
            action(&report, "my-skills")["action"],
            "block_seed_host_overlap"
        );
        assert_eq!(hash_directory(&host_seed).unwrap(), host_hash);

        // Restore into an overlapping host directory is also blocked in dry-run and real run.
        fs::remove_dir_all(&host_seed).unwrap();
        let report = env.json(&["my-skills", "--no-sync"], 1);
        assert_eq!(
            action(&report, "my-skills")["action"],
            "block_seed_host_overlap",
            "{report:#}"
        );
        assert!(!host_seed.exists());

        // Symlinked `skills/` pointing into the Claude host directory is also blocked.
        let env = Env::new();
        let host_claude = env.fixture.host("claude");
        fs::create_dir_all(host_claude.parent().unwrap()).unwrap();
        fs::rename(env.fixture.registry.join("skills"), &host_claude).unwrap();
        link_dir(&host_claude, &env.fixture.registry.join("skills"));
        let old = env.age("my-skills");
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);
        let report = env.json(&["my-skills", "--force", "--no-sync"], 1);
        assert_eq!(
            action(&report, "my-skills")["action"],
            "block_seed_host_overlap",
            "{report:#}"
        );
        assert_eq!(hash_directory(&host_claude.join("my-skills")).unwrap(), old);
    }

    #[test]
    fn symlinked_skills_root_and_temp_dir_do_not_leak_into_validate() {
        let env = Env::new();
        let external_parent = env.fixture.root.join("outside/linked-parent");
        let external_skills = external_parent.join("real-skills");
        fs::create_dir_all(&external_parent).unwrap();
        fs::rename(env.fixture.registry.join("skills"), &external_skills).unwrap();
        link_dir(&external_skills, &env.fixture.registry.join("skills"));
        let old = env.age("my-skills");
        env.manifest(&[
            env.current("cli-inventory"),
            section("my-skills", true, Some("1.4.0"), Some(&old)),
        ]);

        let report = env.json(&["--no-sync"], 0);
        assert_eq!(action(&report, "my-skills")["result"], "updated");
        assert!(
            common::listing(&external_skills)
                .iter()
                .all(|name| !name.starts_with(".my-skills-seed-update-")),
            "{:?}",
            common::listing(&external_skills)
        );
        assert!(
            common::listing(&external_parent)
                .iter()
                .all(|name| !name.starts_with(".my-skills-seed-update-")),
            "{:?}",
            common::listing(&external_parent)
        );

        // Even if a fallback or retained temp workspace lives inside `skills/`,
        // `my-skills validate --json` ignores it completely.
        fs::create_dir_all(
            external_skills.join(".my-skills-seed-update-retained/backup-my-skills"),
        )
        .unwrap();
        let validated = common::json(env.fixture.command().args(["validate", "--json"]));
        assert_eq!(validated["ok"], true, "{validated:#}");
        let names: Vec<&str> = validated["skills"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["skill"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["cli-inventory", "my-skills"]);
    }

    #[test]
    fn self_update_prints_post_update_seed_note_skipping_keep_local() {
        let fixture = common::update::UpdateFixture::new();
        fixture.next_release();
        let candidate = fixture.compile_next_binary();
        fixture.package(&candidate);

        fs::write(
            fixture.root.join("registry/my-skills.toml"),
            "schema_version = 1\nskills_root = \"skills\"\n\n\
             [skills.cli-inventory]\nenabled = true\nsource_type = \"builtin-seed\"\n\
             source_revision = \"1.5.3\"\nsource_hash = \"sha256:abc\"\n\n\
             [skills.my-skills]\nenabled = true\nsource_type = \"builtin-seed\"\n\
             source_revision = \"1.4.0\"\nsource_hash = \"keep-local\"\n",
        )
        .unwrap();

        let assert = fixture
            .run(&["update"])
            .success()
            .stdout(predicate::str::contains(format!(
                "Updated: my-skills {}",
                common::update::NEXT
            )))
            .stdout(predicate::str::contains(
                "Note: registry seed skill(s) (cli-inventory) are from an older version.",
            ))
            .stdout(predicate::str::contains(
                "Run 'my-skills seed update --dry-run' to inspect updates.",
            ))
            .stderr("");
        let out = stdout(&assert);
        assert!(
            !out.contains("(cli-inventory, my-skills)") && !out.contains("(my-skills"),
            "keep-local seed must not appear in post-update seed note:\n{out}"
        );
    }
}

// ------------------------------------------------------------- fixtures

/// `cli-inventory` exactly as shipped in v1.4.0..=v1.5.0 (a known clean hash).
mod legacy_v150 {
    pub const SKILL_MD: &str = r####"---
name: cli-inventory
description: Scans the CLI commands you deliberately installed on this machine — your service CLIs (gh→GitHub, twg→Atlassian, gcloud→Google Cloud, ...), the individual tools in your user bin dirs, and your top-level Homebrew formulae — with each one's version, source, and path, recorded to a shared inventory you read back quickly. Skips the thousands of library/script executables so the summary stays small. Use to learn which command drives a service, confirm a tool is installed, or get a compact picture of your toolkit before a workflow.
---

# CLI Inventory

Lists the CLI commands you **deliberately installed** on this machine — not the
thousands of library shims and system scripts on `PATH`, just the things you
actually invoke — each with its version, source, and path. The result is a few
dozen rows you read once instead of re-probing tools, so you can find which
command drives a service and use it without errors, cheaply.

The output is grouped so signal stays on top:

1. **Service CLIs** — the labelled CLIs that drive a service (GitHub, Jira, a
   cloud, an MCP/agent tool), resolved live by command name.
2. **Other user-installed commands** — individual binaries in your user bin
   directories (`~/.local/bin`, `~/bin`, `~/.cargo/bin`, the active node bin).
3. **Homebrew tools** — your top-level (leaf) formulae, one row each.

A newly installed command lands in one of these places, so it shows up on the
next scan automatically — there is no hand-curated whitelist that hides what you
forgot to add. The canonical skill holds only the scan *method* and two small
edit points (`SERVICE_LABELS`, `EXCLUDE`); everything machine-specific — the
resolved paths, versions, the full raw scan — is machine-local data at the
shared data root and is never committed.

When you report the inventory back to the user, write your summary in the
user's conversation language (e.g. Korean if they are writing in Korean). Keep
command names, versions, paths, and the group headings' meaning intact — only
the surrounding prose is localized.

## When to use

- When you need to know which command drives a service here ("what do I call to
  work with GitHub / Jira / Google Cloud?").
- Before driving a tool, to confirm it is installed and read its version and
  path without probing the tool yourself.
- When you want a compact picture of your deliberately-installed toolkit. (The
  raw, full scan — every PATH executable, every package — still lives in
  `inventory.json`.)

## What is listed (and the two edit points)

The scan derives the list from where deliberate installs land, so you do not
maintain a catalog of what exists. Two optional knobs at the top of
[the scan script](scripts/scan_tools.py) shape the output:

- **`SERVICE_LABELS`** — `command → service` annotations (`gh`→GitHub,
  `twg`→Atlassian). A labelled command that is installed is lifted into the
  **Service CLIs** table; everything else still appears below, so a missing
  label never hides a tool. Add a line to call a command out.
- **`EXCLUDE`** — glob patterns for internal noise to drop entirely
  (default `omo-*`, oh-my-claudecode's hook scripts).

Columns: `name` (the command, or formula name for Homebrew leaves), `service`
(Service CLIs only), `version`, `source` (`brew` / `npm` / `local` / `cargo` /
`PATH` / …), and `path`. Homebrew leaves are listed one row per *formula*, not
per shipped binary, so a multi-binary formula like `coreutils` counts once.

## Where the inventory lives

The inventory is stored at the **shared data root**, not inside this skill
directory. It is the same machine-local location every host shares, so Claude
Code, Codex, and Antigravity CLI all read the one inventory:

1. If the `my-skills` CLI is available, run `my-skills data-path cli-inventory`
   (add `--create` to make it on first use). Use the path it prints.
2. Otherwise follow the rule directly: `$XDG_DATA_HOME/my-skills/cli-inventory`
   if `XDG_DATA_HOME` is set, else `~/.local/share/my-skills/cli-inventory`.

Two files live there: `inventory.md` (a readable summary) and `inventory.json`
(the complete record). Both are machine-local and never committed.

## Reading the inventory (do this first)

For a quick lookup, read `inventory.md` from the data root. It leads with the
three command groups (Service CLIs, other user commands, Homebrew leaves), then
an "expected tools" present/missing check and per-manager package *counts*. The
full package lists and the complete PATH executable map (`path_tools`) stay in
`inventory.json` so the readable summary stays cheap to read.

If neither file exists yet, the machine has not been scanned — run the scan
below, then read the result.

## Refreshing the inventory (scan the machine)

Run [the scan script](scripts/scan_tools.py) to re-discover what is installed
and rewrite both files at the data root:

```bash
python3 scripts/scan_tools.py
```

It resolves the labelled service CLIs, lists the binaries in your user bin
directories and your Homebrew leaf formulae, also captures the full raw PATH and
package-manager scan (for `inventory.json`), then writes `inventory.md` and
`inventory.json` and prints a short summary. It never installs anything — it only
reads the machine. To read a version it probes `--version`, then `version`, then
`-v`, takes the first real version line, and rejects error/usage output; closing
stdin so a tool cannot hang the scan. Homebrew leaf versions come from
`brew list --versions`, so those are not probed. Re-run it whenever you install
or remove tools and want the inventory current.

## Expected tools

Separately, the script checks a small set of commonly needed tools (for example
`git`, `python3`, `uv`, `gh`, `rg`, `jq`) and reports any that are missing,
exposed as the `expected` block in both output files. To change that set, edit
the `EXPECTED` tuple at the top of `scripts/scan_tools.py`.

## Machine-local boundary

The canonical skill defines *how* to scan and *what* to highlight. Everything
machine-specific — the resolved tool paths, versions, hostnames, and the full
inventory — stays at the data root and is never committed. So the same skill on
a different machine produces a different inventory: the same scan method, that
computer's answers. See [the inventory schema](references/inventory-schema.md)
for the output format and this boundary in detail.
"####;

    pub const INVENTORY_SCHEMA_MD: &str = r####"# CLI inventory schema

This describes what `scripts/scan_tools.py` discovers and the files it writes to
the shared data root (see the skill body for how to resolve that root). Nothing
here is machine-specific — it is the format and the scan policy only.

## Output layout

```text
<data-root>/cli-inventory/
├── inventory.md     # readable summary: 3 command groups + expected + counts
└── inventory.json   # complete record (groups + full raw PATH/package scan)
```

Both files are machine-local and are **never committed**.

## inventory.json fields

```json
{
  "generated": "<UTC ISO-8601 timestamp>",
  "host": "<hostname>",
  "platform": "<platform string>",
  "service_clis": [
    {
      "name": "<command>",
      "service": "<service it drives>",
      "version": "<reported version line or null>",
      "source": "<brew | npm | local | cargo | conda/pip | PATH>",
      "path": "<resolved path>"
    }
  ],
  "user_commands": [
    {
      "name": "<command>",
      "version": "<reported version line or null>",
      "source": "<source label>",
      "path": "<resolved path>"
    }
  ],
  "brew_leaves": [
    { "name": "<formula>", "version": "<version or null>" }
  ],
  "expected": { "<tool>": "<path or null if missing>" },
  "path_tools": { "<executable name>": "<resolved path>" },
  "managers": { "<manager>": ["<package line>", "..."] }
}
```

- `service_clis` — labelled CLIs (from `SERVICE_LABELS`) that resolve on this
  machine, by command name. A label that is not installed is omitted.
- `user_commands` — individual executables in the user bin directories
  (`~/.local/bin`, `~/bin`, `~/.cargo/bin`, the active node bin), excluding the
  labelled services above and any `EXCLUDE` glob match.
- `brew_leaves` — top-level (leaf) Homebrew formulae, one entry per formula
  (not per shipped binary); versions read from `brew list --versions`.
- `expected` — the small set of commonly needed tools, each resolved to its path
  or `null`. Driven by the `EXPECTED` tuple in `scripts/scan_tools.py`.
- `path_tools` — every executable found on `PATH`, name → path, first PATH
  directory winning on collisions (so the path reflects what actually runs).
- `managers` — for each package manager present on `PATH`, the raw list of
  packages it reports. Absent managers are omitted.

## What is scanned

1. **Service CLIs** — each name in `SERVICE_LABELS` is resolved via `which`;
   installed ones get version + source + path.
2. **User commands** — executables in the user bin directories, minus
   `SERVICE_LABELS` and `EXCLUDE`.
3. **Homebrew leaves** — `brew leaves` (top-level formulae), versioned from
   `brew list --versions`.
4. **PATH** — every directory on `PATH` is walked for executable files (raw).
5. **Package managers** — each of `brew`, `npm` (global), `pipx`, `cargo`,
   `gem`, and `pip` is queried only if it resolves on `PATH`; missing managers
   are skipped silently (raw).

Version detection probes `--version`, then `version`, then `-v`, takes the first
real version line (stdout preferred), and rejects error/usage messages so an
unsupported flag is not recorded as a version. Each probe closes stdin and is
bounded by a short timeout; Homebrew leaf versions are read from the manager
output rather than probed.

To shape the output, edit `SERVICE_LABELS` (labels), `EXCLUDE` (noise globs), or
`EXPECTED` (basics check) at the top of `scripts/scan_tools.py`.

## Machine-local data boundary

The scan policy above is the only thing committed. Everything the scan produces
is machine-specific and stays out of version control:

- resolved executable paths and versions for this machine
- hostname and platform
- which package managers exist and what they installed

Those live only at the data root (`<data-root>/cli-inventory/`), which is
machine-local and never committed. The canonical skill defines *what* to scan
and *how*; the data root holds *the answers for this computer*.
"####;

    pub const SCAN_TOOLS_PY: &str = r####"#!/usr/bin/env python3
"""Discover the CLI commands you deliberately installed on this machine.

Host-neutral and stdlib-only. Rather than dump every one of the thousands of
executables on ``PATH`` (mostly libraries, language shims, and system scripts),
this scans the directories where *deliberate* installs land — your user bin
directories (``~/.local/bin``, ``~/bin``, ``~/.cargo/bin``, the active node bin)
and top-level (leaf) Homebrew formulae — and lists what it finds with each
command's version, source, and path. That set is a few dozen entries, not
thousands, so the readable summary stays cheap to read and nothing you installed
is hidden behind a hand-curated list.

A new install lands in one of these directories, so it shows up automatically on
the next scan — no catalog to maintain. Commands matching ``EXCLUDE`` (internal
hook scripts) are left out, and ``SERVICE_LABELS`` optionally sorts the ones you
care about into a "Service CLIs" highlight; both are easy to edit.

Two files are written to ``<data-root>/cli-inventory/``:

  - ``inventory.json`` — the complete record: the resolved command list plus the
    full raw scan (every PATH executable + manager package lists), for
    programmatic use.
  - ``inventory.md`` — a readable summary: the command tables, an "expected
    tools" check, and per-manager package counts.

The data root is machine-local and is **never committed**. This script only
reads the machine and writes the inventory there; it installs nothing.

Resolve the data root host-neutrally, matching the ``my-skills`` rule:
``$XDG_DATA_HOME/my-skills/cli-inventory`` if ``XDG_DATA_HOME`` is set, else
``~/.local/share/my-skills/cli-inventory``.

See ``references/inventory-schema.md`` for the output format and the
machine-local boundary.
"""

from __future__ import annotations

import fnmatch
import json
import os
import platform
import shutil
import socket
import subprocess
from datetime import datetime, timezone
from pathlib import Path

# A small set of tools many workflows expect. The scan reports each as present
# or missing so a caller can act on a gap. Edit this set as your workflows
# change; it only drives the "expected tools" highlight, not the command scan.
EXPECTED = ("git", "python3", "uv", "node", "npm", "gh", "rg", "jq")

# Optional annotation: command name -> the service it drives. Purely cosmetic —
# a command is listed whether or not it appears here; a label just sorts it into
# the "Service CLIs" highlight instead of "Other installed commands". Add a line
# when you want a command called out. Nothing is hidden by leaving one out.
SERVICE_LABELS: dict[str, str] = {
    "gh": "GitHub",
    "twg": "Atlassian (Teamwork Graph)",
    "claude": "Anthropic Claude Code",
    "codex": "OpenAI Codex",
    "gemini": "Google Gemini",
    "gcloud": "Google Cloud",
    "kubectl": "Kubernetes",
    "gws": "Google Workspace",
    "supabase": "Supabase",
    "codegraph": "CodeGraph (local code intel)",
    "my-skills": "my-skills registry (local)",
    "hermes": "Hermes (local agent)",
    "graphify": "graphify (local)",
}

# Commands matching any of these glob patterns are treated as internal noise and
# left out of the listing (e.g. oh-my-claudecode's omo-* hook scripts). Edit to
# taste; a pattern is matched against the command name only.
EXCLUDE = ("omo-*",)

# Tried in order to read a tool's version; the first that prints a non-error
# line wins. Tools disagree on the flag, so we probe rather than assume.
VERSION_FLAGS = ("--version", "version", "-v")

# First word of a line that signals an error/usage message rather than a
# version, so an unsupported flag does not get recorded as the version.
_ERROR_PREFIXES = ("error", "usage", "unknown", "invalid", "no ", "command ")


def data_root() -> Path:
    """Resolve the shared machine-local data root for this skill."""
    xdg = os.environ.get("XDG_DATA_HOME")
    base = Path(xdg) if xdg else Path.home() / ".local" / "share"
    return base / "my-skills" / "cli-inventory"


def _run(argv: list[str], timeout: int = 4) -> subprocess.CompletedProcess | None:
    """Run a command capturing output; None on failure/timeout. stdin is closed
    so a tool that waits on input gets EOF instead of hanging the scan."""
    try:
        return subprocess.run(
            argv,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=timeout,
            stdin=subprocess.DEVNULL,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None


def _is_version_line(line: str) -> bool:
    """True if a line looks like a real version, not an error/usage message."""
    low = line.lower()
    if not line or low.startswith(_ERROR_PREFIXES):
        return False
    return "unknown flag" not in low and "unrecognized" not in low


def detect_version(name: str) -> str | None:
    """Return a tool's reported version line, or None if it gives nothing.

    Each flag in ``VERSION_FLAGS`` is tried in order; stdout is preferred over
    stderr, and any line that looks like an error or usage message is rejected
    so an unsupported flag is not mistaken for a version.
    """
    for flag in VERSION_FLAGS:
        proc = _run([name, flag])
        if proc is None:
            continue
        for stream in (proc.stdout, proc.stderr):
            for raw in stream.splitlines():
                line = raw.strip()
                if line:
                    if _is_version_line(line):
                        return line
                    break  # first non-empty line decides this stream
    return None


def classify_source(path: str) -> str:
    """Coarsely label where a resolved executable comes from, for evidence."""
    p = path.lower()
    if "/homebrew/" in p or p.startswith("/usr/local/cellar"):
        return "brew"
    if "/.nvm/" in p or "/node_modules/" in p:
        return "npm"
    if "/anaconda" in p or "/miniconda" in p or "/site-packages/" in p:
        return "conda/pip"
    if "/.local/bin/" in p:
        return "local"
    if "/.cargo/" in p:
        return "cargo"
    return "PATH"


def scan_path() -> dict[str, str]:
    """Map each executable name on PATH to its resolved location (first wins)."""
    found: dict[str, str] = {}
    seen_dirs: set[str] = set()
    for raw in os.environ.get("PATH", "").split(os.pathsep):
        if not raw or raw in seen_dirs:
            continue
        seen_dirs.add(raw)
        directory = Path(raw)
        if not directory.is_dir():
            continue
        try:
            entries = list(directory.iterdir())
        except OSError:
            continue
        for entry in entries:
            name = entry.name
            if name in found:  # earlier PATH dir takes precedence
                continue
            if os.access(entry, os.X_OK) and entry.is_file():
                found[name] = str(entry)
    return dict(sorted(found.items()))


def install_dirs() -> list[Path]:
    """Directories where deliberate user installs land."""
    home = Path.home()
    dirs = [home / ".local" / "bin", home / "bin", home / ".cargo" / "bin"]
    node = shutil.which("node")
    if node:  # the active node/nvm bin holds globally-installed JS CLIs
        dirs.append(Path(node).resolve().parent)
    return dirs


def scan_install_dirs() -> dict[str, str]:
    """List executables found in the deliberate-install directories."""
    found: dict[str, str] = {}
    for directory in install_dirs():
        if not directory.is_dir():
            continue
        try:
            entries = list(directory.iterdir())
        except OSError:
            continue
        for entry in entries:
            if entry.name in found:
                continue
            if os.access(entry, os.X_OK) and entry.is_file():
                found[entry.name] = str(entry)
    return found


def _excluded(name: str) -> bool:
    """True if a command name matches any EXCLUDE glob pattern."""
    return any(fnmatch.fnmatch(name, pat) for pat in EXCLUDE)


def resolve_service_clis() -> list[dict]:
    """Resolve the labelled service CLIs that are actually installed.

    Driven by ``SERVICE_LABELS`` and resolved via ``which`` so the command name
    is what you invoke (``gws``), independent of the package that ships it.
    """
    rows: list[dict] = []
    for name, service in SERVICE_LABELS.items():
        path = shutil.which(name)
        if not path:
            continue  # labelled but not installed here — just an annotation
        rows.append(
            {
                "name": name,
                "service": service,
                "version": detect_version(name),
                "source": classify_source(path),
                "path": path,
            }
        )
    return sorted(rows, key=lambda r: r["name"])


def resolve_user_commands(labelled: set[str]) -> list[dict]:
    """Individually-installed binaries in the user bin directories.

    These are atomic installs (one file = one tool: ``twg``, ``mise``, ``node``),
    unlike package-manager formulae which can ship dozens of binaries. Labelled
    service CLIs and EXCLUDE matches are left out (services are listed
    separately; EXCLUDE drops internal hook scripts).
    """
    found = scan_install_dirs()
    rows: list[dict] = []
    for name in sorted(found):
        if _excluded(name) or name in labelled:
            continue
        path = shutil.which(name) or found[name]
        rows.append(
            {
                "name": name,
                "version": detect_version(name),
                "source": classify_source(path),
                "path": path,
            }
        )
    return rows


def brew_leaf_tools(brew_lines: list[str]) -> list[dict]:
    """Top-level (leaf) Homebrew formulae as one row each — name + version.

    The *formula* is the deliberate install unit, so coreutils is one row, not
    its ~100 binaries. Versions come from ``brew list --versions`` output that
    the manager scan already collected, so nothing is probed here.
    """
    if shutil.which("brew") is None:
        return []
    leaves_proc = _run(["brew", "leaves"], timeout=15)
    if leaves_proc is None:
        return []
    leaves = {line.strip() for line in leaves_proc.stdout.splitlines() if line.strip()}
    if not leaves:
        return []
    versions: dict[str, str] = {}
    for line in brew_lines:  # "coreutils 9.11" (from `brew list --versions`)
        parts = line.split()
        if parts:
            versions[parts[0]] = parts[1] if len(parts) > 1 else None
    return [
        {"name": name, "version": versions.get(name)} for name in sorted(leaves)
    ]


def query_manager(name: str, argv: list[str]) -> list[str] | None:
    """Return a manager's package lines, or None if the manager is unavailable."""
    if shutil.which(argv[0]) is None:
        return None
    try:
        proc = subprocess.run(
            argv,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=60,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return []
    lines = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
    return lines


# Package managers to query for the raw record, mapped to the argv that lists
# installed packages. A manager that is not on PATH is skipped silently.
MANAGERS: dict[str, list[str]] = {
    "brew": ["brew", "list", "--versions"],
    "npm": ["npm", "-g", "ls", "--depth=0"],
    "pipx": ["pipx", "list", "--short"],
    "cargo": ["cargo", "install", "--list"],
    "gem": ["gem", "list", "--local"],
    "pip": ["pip", "list", "--format=freeze"],
}


def scan_managers() -> dict[str, list[str]]:
    """Query every present package manager for its installed packages."""
    result: dict[str, list[str]] = {}
    for name, argv in MANAGERS.items():
        lines = query_manager(name, argv)
        if lines is not None:
            result[name] = lines
    return result


def build_inventory() -> dict:
    """Assemble the full inventory record."""
    path_tools = scan_path()
    managers = scan_managers()
    expected = {tool: path_tools.get(tool) or shutil.which(tool) for tool in EXPECTED}
    service_clis = resolve_service_clis()
    labelled = {r["name"] for r in service_clis}
    return {
        "generated": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "host": socket.gethostname(),
        "platform": platform.platform(),
        "service_clis": service_clis,
        "user_commands": resolve_user_commands(labelled),
        "brew_leaves": brew_leaf_tools(managers.get("brew", [])),
        "expected": expected,
        "path_tools": path_tools,
        "managers": managers,
    }


def _command_row(cols: list[str]) -> str:
    return "| " + " | ".join(cols) + " |"


def render_markdown(inv: dict) -> str:
    """Render the readable summary written to inventory.md."""
    lines: list[str] = ["# CLI inventory", ""]
    lines.append(f"- Generated: {inv['generated']}")
    lines.append(f"- Host: {inv['host']}")
    lines.append(f"- Platform: {inv['platform']}")
    lines.append(f"- Executables on PATH: {len(inv['path_tools'])}")
    lines.append("")

    services = inv.get("service_clis", [])
    user_cmds = inv.get("user_commands", [])
    brew_leaves = inv.get("brew_leaves", [])

    lines.append(f"## Service CLIs ({len(services)})")
    lines.append("")
    lines.append("| name | service | version | source | path |")
    lines.append("| --- | --- | --- | --- | --- |")
    for c in services:
        lines.append(
            _command_row(
                [c["name"], c["service"], c["version"] or "—", c["source"], c["path"]]
            )
        )
    lines.append("")
    lines.append(
        "_Labelled in `SERVICE_LABELS` and resolved live; a label that is not "
        "installed here is simply omitted. Nothing else is hidden — unlabelled "
        "tools appear below._"
    )
    lines.append("")

    lines.append(f"## Other user-installed commands ({len(user_cmds)})")
    lines.append("")
    lines.append("| name | version | source | path |")
    lines.append("| --- | --- | --- | --- |")
    for c in user_cmds:
        lines.append(
            _command_row([c["name"], c["version"] or "—", c["source"], c["path"]])
        )
    lines.append("")
    lines.append(
        "_Individual binaries in your user bin dirs (`~/.local/bin`, `~/bin`, "
        "`~/.cargo/bin`, the active node bin), minus `EXCLUDE` and the labelled "
        "services above._"
    )
    lines.append("")

    lines.append(f"## Homebrew tools — leaf formulae ({len(brew_leaves)})")
    lines.append("")
    lines.append("| name | version |")
    lines.append("| --- | --- |")
    for c in brew_leaves:
        lines.append(_command_row([c["name"], c["version"] or "—"]))
    lines.append("")
    lines.append(
        "_Top-level formulae you installed (dependencies excluded). One row per "
        "formula, not per shipped binary, so a multi-binary formula like "
        "`coreutils` counts once. Their commands live on PATH; see "
        "`inventory.json` `path_tools` for the full map._"
    )
    lines.append("")

    lines.append("## Expected tools")
    lines.append("")
    for tool, location in inv["expected"].items():
        mark = location if location else "MISSING"
        lines.append(f"- {tool}: {mark}")
    lines.append("")

    lines.append("## Installed packages (counts)")
    lines.append("")
    if not inv["managers"]:
        lines.append("_No supported package manager found on PATH._")
    else:
        for manager, packages in inv["managers"].items():
            lines.append(f"- {manager}: {len(packages)}")
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    root = data_root()
    root.mkdir(parents=True, exist_ok=True)

    inv = build_inventory()
    (root / "inventory.json").write_text(
        json.dumps(inv, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    (root / "inventory.md").write_text(render_markdown(inv), encoding="utf-8")

    missing = [t for t, loc in inv["expected"].items() if not loc]
    print(f"Scanned {len(inv['path_tools'])} executables on PATH.")
    print(
        f"Service CLIs: {len(inv['service_clis'])} · "
        f"other user commands: {len(inv['user_commands'])} · "
        f"Homebrew leaves: {len(inv['brew_leaves'])}."
    )
    print(f"Package managers queried: {', '.join(inv['managers']) or 'none'}.")
    if missing:
        print(f"Expected tools missing: {', '.join(missing)}.")
    else:
        print("All expected tools are present.")
    print(f"Inventory written to {root}/inventory.md and inventory.json")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
"####;

    pub const FILES: [(&str, &str); 3] = [
        ("SKILL.md", SKILL_MD),
        ("references/inventory-schema.md", INVENTORY_SCHEMA_MD),
        ("scripts/scan_tools.py", SCAN_TOOLS_PY),
    ];
}
