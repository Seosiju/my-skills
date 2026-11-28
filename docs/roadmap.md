# Roadmap & Future Ideas

Ideas under consideration for future versions of `my-skills`. Items here are not committed schedules — they are recorded so design discussions and user feedback have a home.

## Planned v1.5.x series (`v1.5.1` → `v1.5.3`)

Detailed specifications, contracts, and multi-model orchestration assignments live in [2026-11-29-v1.5.1-to-v1.5.3-plan.md](releases/v1.5/2026-11-29-v1.5.1-to-v1.5.3-plan.md).

- **`v1.5.1` — Public seed cleanup & seed freshness**: Remove personal `my-jira` from public seeds, refine `cli-inventory` into a clean public starter alongside `my-skills`, and report embedded-seed hash freshness in `my-skills doctor`.
- **`v1.5.2` — "Google Drive" & agent-first UX**: Enable and immediately connect skills on `new` and `import` (`--disable` / `--no-sync` opt-outs), remove multi-host `--yes` friction on ordinary `sync`, add structured `next_actions` guidance on `BLOCK`, and add explicit per-skill `my-skills sync <skill> --force` (keeping `FOREIGN` and shared-destination protections strict).
- **`v1.5.3` — Stale `state.json` cleanup**: Keep `state.json` as the internal copy-drift/prune ledger and add `my-skills doctor --prune-stale` (`--dry-run`, `--json`) to safely clear unsupported-host or dead-registry records without touching live registries or host files.

## Multi-registry support (`v2.0` — deferred)

- **Problem**: Today `my-skills` connects one active registry per machine. That works cleanly for a personal registry or a single shared team/company org registry, but a user cannot attach both a company shared skill repo and a personal skill repo to the same machine at once.
- **Idea**: Allow mounting multiple registries (for example, an org/team registry alongside a personal registry) with clear precedence rules when skill names collide, isolated Git hooks per registry, and clear provenance in `my-skills skills` and `my-skills doctor`.
- **Status**: Deferred until real multi-registry demand arises; keep the single-registry v1.x UX simple in the meantime.
