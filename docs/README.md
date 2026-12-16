# Minutes Documentation Structure

Documentation is organized by purpose under `docs/`. This index describes each folder and how to contribute new docs.

## Folder Organization

### `docs/architecture/`
Technical subsystem documentation: transcription engines, audio capture, config reference, schema definitions.
- When to add: New technical subsystem, design of a component, configuration reference
- Examples: `parakeet.md`, `config.md`, `apple-speech.md`, `audio-devices.md`

### `docs/checklists/`
Pre-flight checklists and regression tests for critical processes.
- When to add: Verification checklist, regression guard, quality gate
- Examples: `pre-commit.md`, `compatibility-checklist.md`, `call-capture-regression-checklist.md`

### `docs/development/`
Developer guides, HOWTOs, build status, and productivity documentation.
- When to add: Development workflow, debugging guide, setup instructions, progress tracking
- Examples: `desktop-development.md`, `debug-dictation-hotkey.md`, `todos.md`, `build-status.md`

### `docs/investigations/`
One-off investigations, evaluation results, handoff notes, and research documents.
- When to add: Single-use debugging session, evaluation of an approach, handoff to another contributor
- Examples: `call-capture-handoff-2026-04-08.md`, `auto-update-evaluation.md`, `cristy-blank-transcript-investigation.md`

### `docs/release/`
Release process, platform-specific release guidance, version channels, and release notes history.
- When to add: Release procedures, platform-specific instructions, version history, release tooling
- Subfolders:
  - `docs/release/notes/` — Versioned release notes (one file per version)
- Examples: `procedure.md`, `platform-macos.md`, `platform-windows.md`, `channels.md`

### `docs/integration/`
Agent integration guides and agent-specific documentation.
- When to add: Integration with a new agent system, agent capability documentation
- Examples: `agent-integrations.md`, `pi-agent.md`, `post-dictation-hook.md`

### `docs/specs/`
Versioned open specifications and machine-readable JSON Schemas for Minutes' external contracts.
- When to add: Normative protocol/file-format specs and versioned schemas (`docs/specs/schemas/v1/`)
- Examples: [`workspace-v1.md`](specs/workspace-v1.md) (RFC 0009 Harness-First Workspace specification)

### `docs/plans/`, `docs/designs/`, `docs/rfcs/`, `docs/eval/`
Already organized by type — keep as-is. Plans are forward-looking implementation plans, designs are spike results and benchmarks, RFCs are design proposals, and eval contains evaluation results.

## Root-Level Docs (do NOT move these)

- [Who Minutes is for](personas.md) — the two personas and how to triage against them
- [Feature UX, UI & Intuitiveness Matrix](design/feature-intuitiveness-matrix.md) — living UX/intuitiveness scorecard, naming rules, and Pre-Ship UX Gate for desktop & CLI features

- **`docs/coach.md`** — Product guide for the live Coach copilot, controls, privacy, and graceful degradation
- **`docs/live-assistance.md`** — User-facing guide to Coach, Terminal Sidekick, and the planned session-aware Native Recall surface
- **`PLAN.md`** — Master project plan (architecture, vision, competitive landscape). Referenced as the "read this first" doc in CLAUDE.md.
- **`README.md`** — Project landing page
- **`CLAUDE.md`** — Developer guide (tool setup, build commands, architecture decisions, ecosystem integration)
- **`AGENTS.md`** — Agent-specific instructions
- **`CONTRIBUTING.md`** — Contributing guidelines

## Live Assistance Design and Implementation Truth

- [Live assistance surfaces](live-assistance.md) explains what users can choose
  today and what remains staged or planned.
- [Coach](coach.md) documents the existing first-party HUD.
- [RFC 0006](rfcs/0006-live-sidekick-session-and-eval.md) defines the target
  cross-surface session and public-fixture contract.
- [RFC 0008](rfcs/0008-live-meeting-doc-and-workspace-hosts.md) (superseded in
  part by RFC 0009) proposed a sectioned JSON live meeting doc and host
  adapters for Recall, herdr and Rex.
- [RFC 0009](rfcs/0009-harness-first-workspace.md) defines the Harness-First
  Workspace contract (declarative `live/` files, Tauri ↔ terminal two-way sync,
  universal BYO-harness launch, and Trusted Local vs Scoped Room trust
  boundaries).
- [Live assistance implementation plan](plans/live-assistance-orchestration-2026-07-15.md)
  records the implemented/deferred boundary and required verification gates.
- [Minutes in Rex](integration/rex.md) covers the status reports Minutes
  sends to Rex today (RFC 0008 phase 1).
- [Developing Coach and live assistance](development/copilot.md) documents
  subsystem ownership and runnable checks.

Do not infer feature completion from an accepted RFC or a committed fixture.
The implementation snapshot in the plan is the current source of truth.

## Naming Conventions

- Filenames: lowercase with hyphens (`desktop-development.md`, not `Desktop-Development.md`)
- Internal links in docs use relative paths when moving between docs (`../release/channels.md` from `development/`)
- Cross-repo links use full GitHub URLs (`https://github.com/silverstein/minutes/blob/main/docs/architecture/parakeet.md`)

## Adding a New Doc

1. Determine its purpose and find the appropriate folder
2. Name it descriptively in lowercase with hyphens
3. If it references other docs, use relative paths (`../folder/doc.md`)
4. Update any docs that link to it, or add a reference in the appropriate section's README
5. If it's referenced in CLAUDE.md or README.md, update those links
6. Do NOT commit until all cross-references are verified to be correct
