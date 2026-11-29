# Roadmap & Future Ideas

Ideas under consideration for future versions of `my-skills`. Items here are not committed schedules — they are recorded so design discussions and user feedback have a home.

## Shipped in v1.5.x (`v1.5.1` → `v1.5.4`)

Detailed specifications, contracts, and release plans live in [2026-11-29-v1.5.1-to-v1.5.3-plan.md](releases/v1.5/2026-11-29-v1.5.1-to-v1.5.3-plan.md) and [2026-11-29-v1.5.4-seed-update-plan.md](releases/v1.5/2026-11-29-v1.5.4-seed-update-plan.md).

- **`v1.5.1` (shipped) — Public seed cleanup & seed freshness**: Removed personal `my-jira` from public seeds, refined `cli-inventory` into a clean public starter alongside `my-skills`, and reported embedded-seed hash freshness in `my-skills doctor`.
- **`v1.5.2` (shipped) — "Google Drive" & agent-first UX**: Enabled and immediately connected skills on `new` and `import` (`--disable` / `--no-sync` opt-outs), removed multi-host `--yes` friction on ordinary `sync`, added structured `next_actions` guidance on `BLOCK`, and added explicit per-skill `my-skills sync <skill> --force` (keeping `FOREIGN` and shared-destination protections strict).
- **`v1.5.3` (shipped) — Stale `state.json` cleanup**: Kept `state.json` as the internal copy-drift/prune ledger and added `my-skills doctor --prune-stale` (`--dry-run`, `--json`) to safely clear unsupported-host or dead-registry records without touching live registries or host files.
- **`v1.5.4` (shipped) — Safe built-in seed management (`my-skills seed status|diff|update`)**: Added `my-skills seed status`, `seed diff`, and atomic all-or-nothing `seed update` with `source_hash` tracking, sticky `--keep-local`, `v1.4.0`–`v1.5.3` clean upgrade recognition, immediate copy-host sync, and a post-`my-skills update` seed tip — see [2026-11-29-v1.5.4-seed-update-plan.md](releases/v1.5/2026-11-29-v1.5.4-seed-update-plan.md).

## Multi-registry support (`v2.0` — deferred)

- **Problem**: Today `my-skills` connects one active registry per machine. That works cleanly for a personal registry or a single shared team/company org registry, but a user cannot attach both a company shared skill repo and a personal skill repo to the same machine at once.
- **Idea**: Allow mounting multiple registries (for example, an org/team registry alongside a personal registry) with clear precedence rules when skill names collide, isolated Git hooks per registry, and clear provenance in `my-skills skills` and `my-skills doctor`.
- **Status**: Deferred until real multi-registry demand arises; keep the single-registry v1.x UX simple in the meantime.
