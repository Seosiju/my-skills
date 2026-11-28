# Roadmap & Future Ideas

Ideas under consideration for future versions of `my-skills`. Items here are not committed schedules — they are recorded so design discussions and user feedback have a home.

## Opt-out by default — "Google Drive" mental model (v1.6 candidate)

- **Principle**: `my-skills` is a personal skill drive. Just like creating a document in Google Drive immediately puts it in the shared folder (even while still empty), creating (`my-skills new`) or importing (`my-skills import`) a skill should **enable and connect it by default** with no intermediate "draft/disabled" state.
- **Change**:
  - `my-skills new <name>` registers the skill as `enabled = true` (instead of disabled) and connects it on sync/hook.
  - `my-skills import <path>` registers the skill as `enabled = true` by default.
  - Users opt out explicitly with `my-skills disable <name>` only when they want to turn a skill off.
- **Safety boundary**: Keep existing overwrite/conflict protections (`drifted` copies are never overwritten without explicit action).

## Stale state cleanup (v1.6 candidate)

- **Problem**: `my-skills doctor` (since v1.4.2) surfaces stale records in `state.json` from removed hosts (e.g. legacy Hermes entries) or old registry paths under `Other registries or stale records`, but there is no CLI command to prune them — users currently have to edit `state.json` manually.
- **Idea**: Add a safe cleanup command (e.g. `my-skills doctor --prune-stale` or `my-skills state prune`) with `--dry-run` preview and backup.

## Multi-registry support (v2.0 candidate)

- **Problem**: Today `my-skills` connects one active registry per machine. That works cleanly for a personal registry or a single shared team/company org registry, but a user cannot attach both a company shared skill repo and a personal skill repo to the same machine at once.
- **Idea**: Allow mounting multiple registries (for example, an org/team registry alongside a personal registry) with clear precedence rules when skill names collide, isolated Git hooks per registry, and clear provenance in `my-skills skills` and `my-skills doctor`.
- **Status**: Deferred until real multi-registry demand arises; keep the single-registry v1.x UX simple in the meantime.
