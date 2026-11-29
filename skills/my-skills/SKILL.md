---
name: my-skills
description: Manage a personal my-skills registry. Use to set up a registry, find or edit canonical skills, create or import skills, or manage connections to Claude Code, Codex, and Antigravity CLI (agy).
---

# My Skills Registry

Run `my-skills doctor --quick` and check `Registry:` before making changes.
A user's registry contains `my-skills.toml` and canonical files under
`skills/<name>/`. Never point the CLI at its own tool repo as your user registry.
Use `my-skills --root <path> <command>` for a one-command override or
`my-skills set-root <path>` when the user asks to switch.

Edit `skills/<name>/SKILL.md` and its supporting files in the registry. If you
need the path, read `canonical_path` from `my-skills skills <name> --json`.
Avoid editing host copies directly. A local edit makes a copy `DRIFTED`.
Keep account settings and secrets under `my-skills data-path <name>`.

## Everyday work

- List skills and host states with `my-skills skills [name...] --json`.
  Statuses are uppercase in JSON: `FRESH` (current), `STALE` (needs refresh), `DRIFTED` (locally edited), `CONFLICT` (both sides edited), `FOREIGN` (another registry), `MISSING` (not connected), and `UNSUPPORTED` (excluded; `-` in tables).
- Create a skill with `my-skills new <name> [--host <host>]`, or import one with
  `my-skills import <directory>` or `my-skills import --from <host> <name>`.
  New skills register as `enabled = true` and connect immediately on this
  machine. Use `--disable` to register disabled or `--no-sync` to skip syncing.
- Find host-local candidates with `my-skills import --from <host> --plan --json`,
  then preview an import with `--dry-run --json`.
- Use `my-skills enable <name>` or `my-skills disable <name>` to toggle the
  manifest, then sync or let Git hooks reconcile connections.
- Run `my-skills validate <name> --json` after editing. Report display warnings
  so the owner can decide whether to change the canonical content.
- Manage built-in seed skills (`cli-inventory`, `my-skills`) with
  `my-skills seed status` and `my-skills seed diff <name> --patch`, then apply
  updates safely with `my-skills seed update [--dry-run] [--force | --keep-local]`
  (customized seeds are never overwritten silently).

## Apply changes and resolve conflicts

Links show canonical edits immediately. Git commit and push back up changes and
sync other machines via hooks; local linking does not wait for a commit. For
manual reconciliation, `my-skills sync` applies directly (preview first with
`--dry-run --json` when needed):

```bash
my-skills sync <name> --dry-run --json
my-skills sync <name> --json
```

When `sync` (or immediate sync after `new`/`import`) reports `BLOCKED`:

1. Inspect `block_reasons[].next_actions` in JSON (or `hint:` lines in text).
2. Run `my-skills diff <name> --host <host> --patch` to inspect the actual change.
3. Propose the right option to the user before running a forced write:
   - `my-skills sync <name> --host <host> --force` to overwrite the host entry
     from canonical (for `DRIFTED`, `CONFLICT`, `UNMANAGED`; never overrides
     `FOREIGN`, `SHARED_DESTINATION`, or missing/overlapping canonical paths).
   - `my-skills import --from <host> <name> --force` to save host edits back
     into canonical (when the host entry is a real folder).

If skills are missing after delivery, restart Claude Code or open a new
Antigravity CLI session and use `/skills`. Codex usually detects changes
automatically and can reload them on restart.

- [Registry setup and Git hooks](references/setup.md)
- [Commands and JSON reference](references/commands.md)
- [Host modes and agy troubleshooting](references/hosts.md)
