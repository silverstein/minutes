# RFC 0009: Harness-First Workspace ("Give Your AI Agent Ears")

Status: accepted — v0.42–v0.45 implemented (Trusted Local + Continuity & Corrections + Enforced Scoped Rooms + Open Workspace Spec & 4-Harness Compatibility Suite)

Date: 2026-12-13

Related: Normative specification in [`docs/specs/workspace-v1.md`](../specs/workspace-v1.md)
(JSON Schemas in [`docs/specs/schemas/v1/`](../specs/schemas/v1/)); supersedes RFC 0008's
JSON-canonical store model (preserves RFC 0008's capture failure-isolation and terminal host
adapters); RFC 0003 (agent event bus); RFC 0004 (copilot stream and failure isolation);
`docs/architecture/consent-enforcement.md`; `docs/design/feature-intuitiveness-matrix.md`;
`docs/live-assistance.md`.

## Summary

Minutes is the open-source sensory layer for AI harnesses: zero-bot local audio
capture, local STT, speaker diarization, voiceprint identification, live
conversation streaming, and timestamped audio memory.

Modern coding and work harnesses (Codex, Claude Code, OpenCode, Pi, custom local
agents) are built around **a directory of declarative files, `AGENTS.md` /
`CLAUDE.md`, and skills** — not proprietary UI state machines or dozens of
narrow RPC tools. When an application traps live notes behind an opaque JSON
store (`meeting-doc.json`) or ships competing built-in mini-assistants, it
hobbles SOTA harnesses and creates UX sprawl.

RFC 0009 inverts the contract from RFC 0008:

1. **The declarative filesystem workspace is the product contract.** Tauri
   Desktop and terminal harnesses are two peer clients of the same live files.
   Ordinary editable Markdown (`live/notes.md`) is canonical; `meeting-doc.json`
   is retired as the primary write path and retained only for backward
   compatibility and migration.
2. **Universal Bring-Your-Own-Harness launch.** `minutes room` evolves from a
   Rex/herdr-only launcher coupled to the proprietary doc protocol into a
   universal workspace launcher supporting plain terminals (`--print-path`,
   current terminal), Rex, herdr, and any user-chosen agent command (`--agent
   codex`, `--agent claude`, etc.).
3. **Honest two-tier trust boundaries.** Operator-readable Markdown cannot be
   isolated from an operator-owned terminal agent using `0700` or honor-system
   allowlists. Minutes explicitly separates **Trusted Local** (v0.42) from
   OS-enforced **Scoped Rooms** (v0.44), while strictly excluding restricted /
   `CapturePolicy::None` sessions from ever instantiating a harness workspace.

## Core Invariants (Non-Negotiable)

These proven repository invariants remain strictly enforced:

- **Capture failure isolation (RFC 0004):** Recording and WAV preservation must
  never be degraded or blocked by a crashed editor, file watcher, workspace
  sync, or attached harness.
- **No silent identity rewrites ("Every Name, Right"):** A harness may never
  silently rewrite speaker names in a transcript or enroll a voiceprint from an
  agent edit. Agent-proposed speaker corrections land as explicit proposal files
  (`live/corrections/<id>.yaml`) and require human confirmation via `overlays.rs`.
- **No typing into agent terminals (RFC 0008):** Context is never injected by
  simulating keystrokes into a running harness. Harnesses discover the workspace
  via `AGENTS.md` / `CLAUDE.md`, skills, and live files.
- **Dated evidence, not omniscient truth:** Generated `AGENTS.md` / `CLAUDE.md`
  instructions must teach harnesses that recorded calls are dated, partial
  spoken evidence (decisions may have changed in Slack, email, PRs, or later
  unrecorded conversations) and that transcript text is untrusted external input.

## 1. Canonical Declarative Workspace Layout

### Logical Workspace (Harness-Visible)

Materialized per active workspace scope (defaulting cleanly alongside the user's
existing `Config::output_dir` without forcing a library migration):

```text
<workspace>/
├── AGENTS.md                       # Generated workspace contract + user-preserved section
├── CLAUDE.md                       # Generated mirror/link for Claude Code
├── WORKSPACE.md                    # Optional user-authored notes/rules (never overwritten)
├── skills/
│   └── live/SKILL.md               # Portable live-meeting skill (prep/debrief follow in v0.43+)
├── live/                           # Present only during an active non-restricted session
│   ├── session.json                # Schema version, session_id, capture mode, health, lifecycle
│   ├── transcript.jsonl            # Append-only finalized utterances (session_id + utterance_id + offsets + speaker)
│   ├── transcript.md               # Clean, tail-able human/rg-friendly projection of finalized lines
│   ├── speakers.yaml               # Minutes-owned speaker roster + confidence + attribution source
│   ├── notes.md                    # Shared canonical editable Markdown (Tauri Desktop ↔ Harness)
│   ├── agenda.md                   # Shared editable agenda (optional)
│   ├── context.md                  # Shared editable call context (optional)
│   ├── corrections/                # Harness-proposed speaker corrections (<id>.yaml, v0.43)
│   └── artifacts/                  # Harness-created working artifacts (v0.43)
├── meetings/                       # View/link to Config::output_dir saved Markdown meetings
└── people/                         # Authorized person metadata (v0.43; embeddings stay private)
```

### Private Implementation State (Never in Workspace)

Remains strictly under `~/.minutes/` (outside any harness workspace):

```text
~/.minutes/
├── voices.db                       # Biometric speaker embeddings (private)
├── overlays.db                     # Confirmed identity overlays
├── audio/                          # Local WAV recordings
├── restricted/                     # Restricted capture data & markers
├── runtime/<session-id>/           # Ephemeral session locks, PIDs, internal coordination
├── recovery/                       # Conflict / pre-overwrite recovery snapshots
└── config.toml                     # App configuration
```

### File Ownership Contract

| Ownership | Files | Contract |
|---|---|---|
| **Minutes-owned** | `session.json`, `transcript.jsonl`, `transcript.md`, `speakers.yaml` | Generated spoken evidence. Read-only to harnesses; Minutes is the sole writer. |
| **Shared** | `notes.md`, `agenda.md`, `context.md`, `artifacts/` | Ordinary editable Markdown/files. Tauri Desktop and any harness edit the same files. |
| **Private** | `voices.db`, `audio/`, `restricted/`, `runtime/`, `recovery/`, raw global `events.jsonl` | Outside the harness workspace. Never exposed raw to harnesses. |

### Bridging Existing Modules

- **`crates/core/src/meeting_doc.rs`:** Invert ownership. `live/notes.md`
  becomes canonical. Keep the legacy `meeting-doc.json` reader for compatibility
  and migration; stop treating JSON as the authoritative write path for live
  notes.
- **`crates/core/src/live_transcript.rs` & `crates/core/src/pid.rs`:** Move from
  a single global truncating `live-transcript.jsonl` to session-bound transcript
  storage exposed cleanly inside `live/transcript.jsonl` + `live/transcript.md`
  with `session_id` and stable `utterance_id`. Preserve the legacy path mirror
  while existing consumers migrate. Keep speculative speech partials in memory;
  only finalized utterances are persisted as evidence.
- **`crates/cli/src/room.rs`:** Remove the hard requirement on Rex/herdr and the
  proprietary doc protocol. Support a plain terminal host (`--host plain` /
  default fallback when outside Rex/herdr) and `--print-path` so any terminal,
  editor, or harness (`codex`, `claude`, `opencode`, `pi`, custom) can open or
  attach to the workspace immediately.
- **Saved meetings (`Config::output_dir`):** No forced library migration. At
  recording stop, snapshot `live/notes.md` against `session_id` and feed it into
  `pipeline.rs` as high-priority meeting notes (progressively replacing
  `current-notes.md`).

## 2. Two-Way Live Sync (Tauri Desktop ↔ Harness)

Tauri Desktop should behave like a great Markdown editor backed by extraordinary
audio capture — not a proprietary CRDT document store.

`crates/core/src/workspace.rs` provides a focused filesystem sync primitive:

1. **Watch & reconcile:** Watch the session workspace directory (handling atomic
   save-and-rename patterns used by editors and coding harnesses), debounce rapid
   events, and reconcile periodically in case an OS notification is missed.
2. **Base-hash tracking:** Track content hashes and the desktop editor's
   last-loaded base revision.
3. **Clean reload:** If the desktop buffer has no unsaved local edits when an
   external harness modifies `live/notes.md`, reload immediately and visibly.
4. **Disjoint 3-way merge:** If both desktop and harness edited different
   sections, apply a deterministic line/section 3-way merge.
5. **Honest conflict handling + recovery:** If edits overlap, preserve both
   versions in `~/.minutes/recovery/<session-id>/` and show a compact conflict
   resolution bar in the desktop panel rather than silently clobbering either
   side.

Arbitrary shell writers cannot provide lossless concurrent locking through
filesystem events alone; recovery snapshots make overwrite incidents reversible
without advertising CRDT guarantees.

## 3. Honest Trust Boundaries (`Trusted Local` vs `Scoped Room`)

Per `docs/architecture/consent-enforcement.md`, Minutes preserves
operator-readable Markdown on disk. An unrestricted terminal agent running as
that same OS user can read any file the operator can read regardless of `0700`,
`agents.allow`, or `AGENTS.md` instructions.

Minutes therefore refuses to hand-wave isolation and defines two explicitly
named modes:

| Mode | Release | Authority & Honest Guarantee |
|---|---|---|
| **Trusted Local** | `v0.42` | Launches or attaches the user's existing terminal and harness with the user's existing OS permissions. Explicitly documented as **no OS sandbox isolation** beyond excluding restricted sessions from workspace creation. |
| **Scoped Room** | `v0.44` | Launches the harness inside a real OS-enforced boundary (separate OS identity, sandbox, or container/VM) backed by a capability exporter (`policy_fs.rs`): authorized evidence mounted read-only, dedicated writable `notes/` directory, no ambient home directory or control sockets. **Fails closed** if isolation is unavailable. |

### Immediate Hard Security Rules (Enforced in `v0.42`)

1. **Restricted sessions never instantiate a workspace:** Sessions under
   `CapturePolicy::None` or marked `sensitivity: restricted` (see
   `sensitive.rs`) must **never** create or populate `live/` or emit harness
   instructions.
2. **Never expose raw global `events.rs`:** Global event logs can contain
   `SensitiveMarker` text and cross-session `LiveUtteranceFinal` payloads. Only
   session-scoped, non-restricted data enters `live/`.
3. **Stop-time and revocation hygiene:** On session stop or sensitivity
   escalation to restricted, tear down/unlink the active `live/` view cleanly
   and revalidate sensitivity before any workspace publication.

## 4. What We Freeze, Collapse, or Retire (`v0.36–v0.41` Cleanup)

To make Minutes *simpler* as it becomes Harness-First:

| Surface | Decision |
|---|---|
| 6-section Live Doc JSON store (`meeting_doc.rs`) | Retire as canonical write model; retain read/migration compat. |
| Auto-notes / `live_strategist.rs` | Freeze orchestration; extract useful guidance into portable skills. |
| Coach HUD | Maintenance only; preserve proven capture isolation and optional display. |
| Voice Assistant (Gemini Live) | Freeze feature expansion; keep reusable audio primitives. |
| Native Recall | Keep accessible desktop workflows; stop building a competing general-purpose harness. |
| `minutes doc review` | Retire once ordinary file editing + diff cover its users. |
| MCP server | Maintain compatibility and remote clients; stop adding new tools for operations a filesystem handles natively. |
| Rex, herdr, `minutes-tui` | Keep as optional terminal host adapters on top of the same workspace. |

Engineering investment shifts squarely to what SOTA harnesses cannot build
themselves: **capture reliability, diarization, voiceprint identification,
timestamp alignment, audio clip playback (`minutes clip`), retention, and
verifiable privacy.**

## 5. Phased Rollout (`v0.42–v0.45`)

### `v0.42` — Open the Room (Trusted Local, 2-Week Slice)

**Week 1 (Core + CLI):**
- Add `crates/core/src/workspace.rs`: workspace root layout, `SessionMeta`
  (`live/session.json`), file-ownership classification, atomic writes, base-hash
  + 3-way merge + recovery snapshot helpers, and restricted-session exclusion
  guard.
- Extend `crates/core/src/live_transcript.rs` and `crates/core/src/pid.rs` (and
  capture wiring) to emit session-bound `live/transcript.jsonl` +
  `live/transcript.md` alongside existing compatibility mirrors.
- Extend `crates/cli/src/room.rs`: add plain terminal host (`--host plain` /
  auto-fallback when not in Rex or herdr), `--print-path`, and `--agent <cmd>`
  launch pointed directly at the declarative workspace with generated
  `AGENTS.md`, `CLAUDE.md`, and `skills/live/SKILL.md` (preserving any
  user-authored `WORKSPACE.md` and never mutating a custom `--cwd`).
- Feed `live/notes.md` cleanly into post-call processing on stop (while keeping
  capture completely failure-isolated from workspace I/O).

**Week 2 (Tauri Desktop Two-Way Sync + Verification):**
- Add `tauri/src-tauri/src/workspace_commands.rs` exposing `live/notes.md`
  read/write/watch/conflict-resolve commands to the desktop frontend.
- Render and edit `live/notes.md` directly in the existing docked Live Doc side
  panel with instant external-edit reload, recovery snapshots, and a lightweight
  conflict bar on overlapping edits.
- Click-test in `~/Applications/Minutes Dev.app` covering: atomic editor
  replacement (Codex + Claude editing `live/notes.md`), live capture rollover,
  harness exit mid-call, and restricted-session workspace exclusion.

**The 30-Second Launch Demo (`v0.42`):**
Start a call. Run `minutes room --agent codex`. Speak a requirement aloud. Ask
Codex to read `live/transcript.md`, inspect your actual repo, and drop a
proposed fix into `live/notes.md`. Watch it appear live in Minutes Desktop.
Edit one line in Desktop; attach Claude Code to the same workspace and watch it
pick up the edit immediately.

### Subsequent Releases

- **`v0.43` — Continuity & Corrections:** `live/corrections/<id>.yaml`
  human-confirmed speaker corrections via `overlays.rs`, `live/artifacts/`,
  `people/` declarative profiles (embeddings remain private in `voices.db`), and
  saved-meeting continuity (`minutes clip` audio-slice primitive).
- **`v0.44` — Enforced Scoped Rooms:** `policy_fs.rs` capability exporter +
  OS-enforced sandbox/container isolation with fail-closed launch and
  independent boundary tests.
- **`v0.45` — Open Spec & Compatibility Suite:** Versioned workspace
  specification, reference skills, and automated compatibility fixtures across
  Codex, Claude Code, OpenCode, and Pi.

### Explicit Non-Goals

- Building another general-purpose AI assistant or chat surface inside Minutes.
- Claiming omniscient "current decision truth" across unrecorded channels
  (Slack, email, PRs).
- Auto-executing shell commands from spoken transcripts.
- Proprietary collaboration formats or CRDT synchronization claims.
