---
name: cli-inventory
description: Scans CLI commands deliberately installed on this machine — service CLIs (gh→GitHub, gcloud→Google Cloud, aws→AWS, ...), user bin tools, and top-level Homebrew formulae — recording version, source, and path to a shared inventory. Use to find which command drives a service, confirm installs, or review your toolkit.
---

# CLI Inventory

Lists the CLI commands **deliberately installed** on this machine — not every
library shim on `PATH` — each with its version, source, and path. Output is
grouped so signal stays on top:

1. **Service CLIs** — labelled CLIs that drive a service (GitHub, cloud,
   container, or agent tools), resolved live by command name.
2. **Other user-installed commands** — binaries in user bin dirs
   (`~/.local/bin`, `~/bin`, `~/.cargo/bin`, active node bin).
3. **Homebrew tools** — top-level (leaf) formulae, one row per formula.

New installs appear automatically on the next scan. When reporting back to the
user, summarize in their conversation language while keeping command names,
versions, paths, and group meanings intact.

## When to use

- Learn which command drives a service here (e.g., GitHub, Google Cloud, AWS).
- Confirm a tool is installed and check its version/path without re-probing.
- Get a compact view of your toolkit (`inventory.json` holds the full raw scan).

## Customization

Edit three optional constants at the top of [scripts/scan_tools.py](scripts/scan_tools.py):

- **`SERVICE_LABELS`** — `command → service` annotations (e.g., `gh`→GitHub).
  Installed labelled commands move to **Service CLIs**; unlabelled tools still
  appear below.
- **`EXCLUDE`** — glob patterns for internal noise to omit (empty by default).
- **`EXPECTED`** — commonly needed tools checked as present or missing.

## Where the inventory lives

Stored at the shared **machine-local data root** (never committed), shared across
Claude Code, Codex, and Antigravity CLI:

1. Run `my-skills data-path cli-inventory` (add `--create` on first use).
2. Without the CLI, use `$XDG_DATA_HOME/my-skills/cli-inventory` or
   `~/.local/share/my-skills/cli-inventory`.

Two files live there: `inventory.md` (compact summary) and `inventory.json`
(complete record including `path_tools` and package lists).

## Reading the inventory (do this first)

Read `inventory.md` from the data root first for the three command tables,
expected-tool check, and package counts. Use `inventory.json` when you need full
package lists or every `PATH` executable. If neither file exists, run a scan.

## Refreshing the inventory

Run [scripts/scan_tools.py](scripts/scan_tools.py) to re-scan and rewrite both files:

```bash
python3 scripts/scan_tools.py
```

The script is read-only and stdlib-only; it never installs anything. It probes
`--version`, `version`, and `-v` with stdin closed (rejecting error/usage lines),
and reads Homebrew leaf versions from `brew list --versions`. Re-run after
installing or removing tools.

## Machine-local boundary

Only the scan method and optional labels belong in this skill. Resolved paths,
versions, hostnames, and package lists stay at the machine-local data root. See
[references/inventory-schema.md](references/inventory-schema.md) for the schema
and boundary details.
