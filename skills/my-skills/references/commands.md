# Commands and JSON Results

## Inspect and validate

- `my-skills skills [name...] --json` includes `canonical_path`, per-host
  `status`, and `connections` with `mode`, `link_kind`, and `fallback_reason`.
  Use `--brief` for compact rows without `connections`. Names intersect with
  `--group`, `--host`, and `--enabled` or `--disabled`.
- `my-skills validate [name...] --json` reports `ok` and per-skill `errors`
  and `warnings`. With no names it scans skill directories. Use `--host <host>`
  to check display for a specific service. Exit 1 means a failed check.
- `my-skills diff <name> --host <host> --patch --json` compares a connection
  to its canonical source. Exit 0 means a match and 1 means a difference
  or missing connection.
- `my-skills doctor --prune-stale [--dry-run] [--json]` removes stale records
  (`unsupported_host`, `missing_registry`, `missing_source_and_destination`)
  from `state.json` without touching files on disk. Always preview with
  `--dry-run` first (and mount removable/external registries first so they do
  not look like `missing_registry`); any pruned record whose host file still
  exists is reported in `leftover_paths`.
- Save SKILL.md in UTF-8 without a BOM. Use the directory name (lowercase
  letters, digits, single hyphens, up to 64 characters) for `name` and a
  description of up to 1,024 characters in YAML frontmatter.

## Reconcile with sync

```bash
my-skills sync [name...] --dry-run --json
my-skills sync [name...] --json
```

`sync` applies directly across enabled hosts without `--yes` (`--yes` remains a
hidden no-op for older scripts and hooks). Inspect `actions`, `validation`,
`blocked`, `applicable` (`!blocked`), and `block_reasons`. Dry-run can return 0
for a blocked plan. The applied response adds `applied`, `summary`,
`cleanup_warnings`, and per-action `result`. Reasons include `block_drift`,
`block_foreign`, `shared_destination`, `conflict`, and `inactive_registry`, and
each blocked entry includes `next_actions: [{intent, command, summary}]` (text
output prints `hint:` lines). A successful no-op has `applied: true`.

- Sync reconciles enabled skills and prunes obsolete managed connections.
  Use `--no-prune` to keep obsolete connections or `--all` to include disabled skills.
- `--mode link|copy` sets the mode for new connections and requests compatible
  transitions for this run. See [Host modes](hosts.md) for the automatic rules.
  Scope `--mode link` or `--mode copy` with `--host <host>` because it applies to every selected host, including Windows agy configured for copy.
- `my-skills sync --check` detects drift, including pending transitions and
  removals, with a nonzero exit. It runs without writes and cannot use `--json`.
- `my-skills sync <name...> --force` overwrites `DRIFTED`, `CONFLICT` (when the
  canonical folder exists), and `UNMANAGED` entries, or force-prunes a drifted
  connection, for explicitly named skills only (marks forced rows `"forced": true`
  in JSON and `[FORCE]` in dry-run text). Without `--host`, it applies to all
  enabled hosts for that named skill (`next_actions` always targets `--host <host>`).
  Bare `sync --force`, `--group` + `--force`, and `--force --check` exit 2
  (`usage`). `--force` never overrides `FOREIGN`, `SHARED_DESTINATION`,
  canonical-path overlap, missing canonical (`BROKEN`), or inactive registries.

## Create and import

`my-skills new <name> [--group <group>] [--host <host>] [--description <text>]`
registers the skill as `enabled = true` and immediately connects it to enabled
hosts on this machine. Use `--disable` to register disabled, `--no-sync` to skip
immediate sync, or `--dry-run --json` to preview. Copy-mode hosts (such as
Windows `agy`) receive the placeholder `SKILL.md` right away and refresh on the
next `sync` or commit. JSON includes `synced` when immediate sync runs.

`my-skills import <directory> [--dry-run --json]` copies an external skill
folder (containing real files, no symlinks) into `skills/`. New registrations
default to `enabled = true` and sync immediately (already-registered skills keep
their enabled state unless `--enable` or `--disable` is passed). Use `--disable`
or `--no-sync` to opt out.

```bash
my-skills import --from <host> --plan --json
my-skills import --from <host> <name> --dry-run --json
```

The first command lists candidates. With no name, `--dry-run` also lists them.
For a named skill, `--enable`/`--disable` is optional (new -> enabled, existing
-> unchanged unless specified), and `--no-sync` skips immediate sync. Review
warnings and conflicts before dropping `--dry-run`. Use `--force` only for an
explicitly approved canonical overwrite. Success JSON includes `canonical_path`,
`enabled`, `adopted_host`, and `synced` when immediate sync runs. Blocked
imports return exit 1 with a reason.

## Usage and configuration errors

Exit 2 with `--json` returns `error: {code, message, hint}` for usage and
configuration errors. Codes include `usage`, `inactive_registry`, `unknown_skill`,
`unknown_group`, `unknown_host`, `already_exists`, `invalid_name`, `state_busy`,
and `config`.
