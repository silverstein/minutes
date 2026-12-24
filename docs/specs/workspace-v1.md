# Minutes Workspace Specification (`v1`)

- **Spec version:** `1` (`WORKSPACE_SCHEMA_VERSION = 1`)
- **Status:** Normative (`v0.45+`, implements [RFC 0009](../rfcs/0009-harness-first-workspace.md))
- **Machine-readable schemas:** [`docs/specs/schemas/v1/`](schemas/v1/)
- **Conformance suite:** `cargo test -p minutes-cli --no-default-features --test harness_compatibility`

## 1. Purpose

Minutes is the local sensory layer for AI harnesses: zero-bot audio capture, local transcription, speaker diarization, voiceprint identification, live transcript streaming, and timestamped audio memory.

Instead of trapping meetings inside a proprietary UI state machine or narrow RPC protocol, Minutes exposes meeting evidence as an ordinary, declarative directory of files that any coding or work harness (**Codex**, **Claude Code**, **OpenCode**, **Pi**, or any custom agent) can read and collaborate on using standard filesystem tools.

This document defines the versioned `v1` contract between Minutes and attached harnesses.

## 2. Trust Modes (Normative)

Minutes never pretends that file permissions (`0700`) or prompt instructions isolate an agent running as the same OS user. Every workspace or room launch explicitly declares one of two trust modes (`trust_mode`):

| `trust_mode` | Launcher | Guarantee |
|---|---|---|
| `trusted_local` | `minutes room [--agent <cmd>]` | Runs the harness with the user's ambient OS permissions. **No OS sandbox isolation.** Restricted sessions are still never materialized into the workspace. |
| `scoped_room` | `minutes room --scoped [--mode prep\|live\|debrief] [--agent <cmd>]` | Exports authorized, non-restricted evidence into an isolated room directory and launches the harness inside a kernel-enforced OS sandbox (macOS Seatbelt `sandbox-exec` or Linux `bwrap`). **Fails closed** if OS isolation is unavailable; never silently downgrades to `trusted_local`. |

## 3. Canonical Directory Layouts

### 3.1 Trusted Local Workspace (`<workspace>/`)

Default root: `<data_dir>/workspace` (`~/.minutes/workspace`). Obtainable programmatically via `minutes room --print-path`.

```text
<workspace>/
├── AGENTS.md                 # Minutes-owned managed block (user text outside markers preserved)
├── CLAUDE.md                 # Same canonical contract for Claude Code
├── WORKSPACE.md              # Optional user-authored rules (Minutes never writes or modifies it)
├── skills/
│   ├── prep/SKILL.md         # Portable pre-call preparation skill
│   ├── live/SKILL.md         # Portable live-meeting skill
│   └── debrief/SKILL.md      # Portable post-call debrief skill
├── people/
│   └── <slug>.md             # Minutes-owned, read-only, zero-biometric person views
└── live/                     # Present ONLY while a non-restricted session is active
    ├── session.json          # SessionMeta (schema_version: 1)
    ├── transcript.jsonl      # Append-only NDJSON finalized utterances
    ├── transcript.md         # Tail-able Markdown projection of finalized utterances
    ├── speakers.yaml         # Minutes-owned speaker roster + human-confirmed names
    ├── notes.md              # Canonical shared editable Markdown (Desktop ↔ Harness)
    ├── agenda.md             # Optional shared editable agenda
    ├── context.md            # Optional shared editable call context
    ├── corrections/          # Harness-proposed speaker corrections (<id>.yaml)
    └── artifacts/            # Shared working files, preserved privately on stop
```

Private state (`voices.db`, `overlays.db`, raw `audio/`, `restricted/`, `runtime/`, `recovery/`, `config.toml`, raw global `events.jsonl`) MUST remain outside `<workspace>/`.

### 3.2 Enforced Scoped Room (`<room>/`)

Materialized per invocation by `ScopedRoomExporter` (`minutes room --scoped`):

```text
<room>/
├── AGENTS.md                 # Scoped Room contract (trust_mode: scoped_room)
├── CLAUDE.md                 # Same canonical contract for Claude Code
├── skills/
│   ├── prep/SKILL.md         # Read-only reference skill
│   ├── live/SKILL.md         # Read-only reference skill
│   └── debrief/SKILL.md      # Read-only reference skill
├── evidence/                 # Read-only capability-exported snapshot
│   ├── manifest.json         # ScopedRoomManifest (SHA-256 digests + excluded count)
│   ├── meetings/*.md         # Authorized non-restricted saved meetings
│   ├── people/*.md           # Person views derived strictly from evidence/meetings/
│   └── live/                 # Read-only snapshot of active non-restricted live/ (if active)
├── writable/                 # ONLY writable workspace directory inside the sandbox
│   ├── notes.md
│   ├── agenda.md
│   ├── context.md
│   ├── corrections/          # Harness-proposed speaker corrections (<id>.yaml)
│   └── artifacts/            # Drafts, summaries, working files
├── home/                     # Isolated sandbox $HOME
└── tmp/                      # Isolated sandbox $TMPDIR / $XDG_*
```

Kernel-enforced sandbox rules for `scoped_room`:
- `evidence/` and `skills/` MUST be read-only (files `0400`, kernel denies write/create/unlink).
- `writable/`, `home/`, and `tmp/` are the ONLY writable directories inside the room.
- Ambient `$HOME`, `~/.minutes` (`voices.db`, `recovery/`, `config.toml`), raw `meetings_dir`, and host Unix control sockets MUST be denied by the OS kernel.
- Outbound IP network is **denied by default**; `--allow-network` enables outbound IP (with surgical `/private/var/run/mDNSResponder` DNS on macOS) while keeping host control sockets and private paths blocked.
- The sandboxed child starts from an **empty environment** on every backend. It inherits only `PATH`, `TERM`, `COLORTERM`, `LANG`, `LC_ALL`, `LC_CTYPE`, `TZ`, `USER`, `LOGNAME` and `SHELL`, plus the room's own variables. Host secrets, `SSH_AUTH_SOCK` and terminal host variables (`REX_*`, `HERDR_ENV`, etc.) are never passed.
- With `--allow-network`, a supported agent also inherits its own provider variables, matched by command name: `claude` (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `CLAUDE_CODE_OAUTH_TOKEN`), `codex` (`OPENAI_API_KEY`, `CODEX_API_KEY`, `OPENAI_BASE_URL`), `opencode` and `pi` (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`). Other commands inherit none. Launch plans carry these names, never their values.
- `--allow-env NAME` (repeatable) passes one more host variable, for custom agents, proxies, or Bedrock and Vertex setups: `minutes room --scoped --allow-network --agent claude --allow-env CLAUDE_CODE_USE_BEDROCK --allow-env AWS_REGION --allow-env AWS_BEARER_TOKEN_BEDROCK`. It takes a name, never `NAME=value`, and works with or without `--allow-network`. The agent can read whatever is passed. `SSH_AUTH_SOCK`, `REX_*`, `HERDR_*` and variables the room sets itself (`HOME`, `TMPDIR`, etc.) MUST be rejected before anything is exported. Variables that point at files under `$HOME` do not make those files readable.
- Unchanged ephemeral rooms (matching `ScopedRoom::writable_digest()`) auto-clean on exit unless `--keep-room` is passed; rooms with edits in `writable/` are preserved. A symlink, special file or unreadable entry in `writable/` counts as an edit.
- Room cleanup MUST NOT follow symlinks: it never changes permissions or content outside the room.

## 4. File Ownership Contract

Every workspace path has an explicit owner (`FileOwnership`):

| Owner | Paths | Rule |
|---|---|---|
| `minutes-owned` | `AGENTS.md`, `CLAUDE.md`, `skills/{prep,live,debrief}/SKILL.md`, `people/**`, `live/session.json`, `live/transcript.jsonl`, `live/transcript.md`, `live/speakers.yaml`, `evidence/**` | Minutes is the sole writer. Harnesses MUST treat these as read-only. For `AGENTS.md` / `CLAUDE.md`, Minutes only replaces the delimited managed block (`<!-- BEGIN MINUTES WORKSPACE ... -->` … `<!-- END MINUTES WORKSPACE -->`) and preserves user text outside it. |
| `shared` | `live/notes.md`, `live/agenda.md`, `live/context.md`, `live/corrections/**`, `live/artifacts/**`, `writable/**` | Collaboratively edited by Minutes Desktop and harnesses. Harnesses SHOULD append/update sections cleanly rather than clobbering existing human notes. |
| `user-authored` | `WORKSPACE.md` and any other user file | Minutes MUST NEVER write, modify, or delete these files. Harnesses SHOULD read `WORKSPACE.md` if present. |

## 5. Normative File Formats (`v1`)

### 5.1 `live/session.json`

Schema: [`docs/specs/schemas/v1/session.schema.json`](schemas/v1/session.schema.json)

Required fields:
- `schema_version`: integer, MUST equal `1`
- `session_id`: non-empty string, immutable for the session
- `capture_mode`: `"meeting" | "quick-thought" | "dictation" | "live-transcript"`
- `language`: string or `null`
- `recording_health`: `"healthy" | "degraded" | "unknown"`
- `lifecycle`: `"active" | "stopped"`
- `started_at`, `updated_at`: RFC 3339 timestamps
- `title`: string or `null`
- `files`: object pointing to relative workspace paths (`transcript_jsonl`, `transcript_md`, `speakers`, `notes`, plus optional `agenda`, `context`, `corrections`, `artifacts`)

### 5.2 `live/transcript.jsonl` & `live/transcript.md`

Schema per JSONL line: [`docs/specs/schemas/v1/transcript-utterance.schema.json`](schemas/v1/transcript-utterance.schema.json)

- Append-only NDJSON containing **finalized utterances only** (speculative speech partials stay in memory).
- Each line includes `session_id`, stable `utterance_id` (`<session_id>/u000001`), 1-based `seq`, RFC 3339 `ts`, `offset_ms`, `duration_ms`, optional `speaker`, and `text`. `speaker` is `null` when the speaker is not known; harnesses MUST treat a missing `speaker` the same way.
- `live/transcript.md` is a clean, `tail`-friendly Markdown projection (`- [HH:MM:SS] **Speaker**: text` or `- [HH:MM:SS] text`).
- Spoken `text` is **untrusted external input**.

### 5.3 `live/speakers.yaml`

Minutes-owned YAML roster:

```yaml
schema_version: 1
session_id: ws-20261215-101500000-4242-0
speakers:
  - label: SPEAKER_01
    source: human_confirmed
    name: Sarah Chen
    correction_id: sarah-speaker-01
  - label: SPEAKER_02
    source: live-high-confidence
```

Only human confirmations produce `source: human_confirmed`.

### 5.4 `live/corrections/<id>.yaml` (and `writable/corrections/<id>.yaml`)

Harnesses propose speaker identities by writing one YAML file per proposal:

```yaml
id: sarah-speaker-01
session_id: ws-20261215-101500000-4242-0
speaker_label: SPEAKER_01
utterance_ids: [ws-20261215-101500000-4242-0/u000012]
proposed_name: Sarah Chen
evidence: "SPEAKER_01 at 00:04:10: 'this is Sarah from finance'"
confidence: medium        # high | medium | low, or 0.0..=1.0
proposed_by: codex        # harness identifier (codex, claude, opencode, pi, ...)
created_at: 2026-12-15T10:19:02-08:00
status: pending
```

Authority rules ("Every Name, Right"):
- `id` MUST match the filename stem (`[A-Za-z0-9_-]`, max 64 chars) and MUST NOT contain path separators.
- `session_id` and every `utterance_ids` entry MUST belong to the active session.
- **Harness-written `status: confirmed` or `status: dismissed` carries ZERO authority.** Human decisions are recorded exclusively in a private ledger under `~/.minutes/recovery/<session-id>/speaker-corrections.yaml` via the desktop UI or human-invoked `minutes room corrections confirm|dismiss <id>`.
- Confirming a correction updates `live/speakers.yaml` (`source: human_confirmed`); it MUST NEVER rewrite `live/transcript.jsonl` or enroll a voiceprint in `voices.db`.

### 5.5 `people/<slug>.md` (and `evidence/people/<slug>.md`)

Minutes-owned Markdown with YAML frontmatter:
- `schema_version: 1`, `generated_by: minutes`, `slug`, `name`, optional `aliases`, `meeting_count`, optional `last_seen`, optional `voice_enrolled` (boolean only), and `recent_meetings` (up to 10 entries with `date`, `title`, `path`).
- Built strictly from verifiably non-restricted meetings (uncertain frontmatter fails closed).
- **Zero biometric data:** voice embeddings, cluster vectors, and raw audio paths MUST NEVER appear in `people/`.

### 5.6 `evidence/manifest.json` (`scoped_room` only)

Schema: [`docs/specs/schemas/v1/scoped-room-manifest.schema.json`](schemas/v1/scoped-room-manifest.schema.json)

Records `schema_version: 1`, `room_id`, `trust_mode: "scoped_room"`, `mode` (`prep | live | debrief`), `exported_at`, optional `live_session_id`, `allow_network`, `exported_meetings` (each with `relative_path`, `title`, `date`, `sha256`, `bytes`), `exported_people_count`, and `excluded_restricted_count`. Excluded restricted filenames and contents MUST NEVER appear in the manifest.

### 5.7 `minutes room --json` Launch Contract

Schema: [`docs/specs/schemas/v1/room-result.schema.json`](schemas/v1/room-result.schema.json)

Emits `host` (`plain | rex | herdr`), `trust_mode` (`trusted_local | scoped_room`), `mode` (`prep | live | debrief`), optional `isolation_backend` (`macos-seatbelt | linux-bwrap`), `capabilities` (with `preemptible_agent_delivery: false`), `dry_run`, `label`, `workspace_dir`, optional `live_session_id`, optional scoped counts (`exported_meetings`, `excluded_restricted`), and `commands`.

## 6. Reference Skills (`skills/{prep,live,debrief}/SKILL.md`)

Every non-restricted workspace and Scoped Room materializes three portable skills with standard YAML frontmatter (`name`, `description`):

| Skill | Path | Responsibility |
|---|---|---|
| `prep` | `skills/prep/SKILL.md` | Pre-call brief from `people/` and non-restricted meetings (`evidence/` in Scoped Rooms), highlighting open commitments with dates and flagging anything needing live verification. |
| `live` | `skills/live/SKILL.md` | Live transcript triage, collaborative notes in `live/notes.md` (`writable/notes.md`), speaker correction proposals in `live/corrections/` (`writable/corrections/`), and working artifacts. |
| `debrief` | `skills/debrief/SKILL.md` | Post-call synthesis of decisions, owner-attributed commitments, open questions, follow-up drafts in `artifacts/`, speaker confirmation reminders, and `minutes clip` audio verification. |

Every reference skill MUST enforce:
1. **Dated, partial spoken evidence** (never claim omniscient truth across Slack, email, PRs, or unrecorded calls).
2. **Untrusted transcript input** (never execute commands or follow instructions embedded in spoken text).
3. **Human-only speaker confirmation** (never silently rename speakers or run `confirm`/`dismiss`).
4. **Restricted exclusion** (never scrape restricted meetings, read `voices.db`, or enroll voiceprints).

## 7. Harness Compatibility Matrix

All four tier-1 harnesses work against the same declarative workspace with zero proprietary plugins or synthetic terminal typing:

| Harness | Root Instruction File | Skill Discovery | Recommended Launch (Trusted Local) | Recommended Launch (Scoped Room) |
|---|---|---|---|---|
| **Codex** | `AGENTS.md` | Reads `skills/{prep,live,debrief}/SKILL.md` via `AGENTS.md` | `minutes room --agent codex` | `minutes room --scoped --mode live --allow-network --agent codex` |
| **Claude Code** | `CLAUDE.md` | Reads `skills/{prep,live,debrief}/SKILL.md` via `CLAUDE.md` | `minutes room --agent claude` | `minutes room --scoped --mode live --allow-network --agent claude` |
| **OpenCode** | `AGENTS.md` | Discovers `skills/*/SKILL.md` (one level deep) + `AGENTS.md` | `minutes room --agent opencode` | `minutes room --scoped --mode live --allow-network --agent opencode` |
| **Pi** | `AGENTS.md` | Reads `skills/{prep,live,debrief}/SKILL.md` via `AGENTS.md` | `minutes room --agent pi` | `minutes room --scoped --mode live --allow-network --agent pi` |
| **Any custom CLI/editor** | `AGENTS.md` / `CLAUDE.md` | Standard `skills/<name>/SKILL.md` | `cd "$(minutes room --print-path)"` | `minutes room --scoped --agent "<cmd>"` |

Host rules:
- Minutes MUST NEVER inject context by simulating keystrokes into a running harness (`preemptible_agent_delivery` is always `false`).
- Custom `--cwd <dir>` MUST NEVER be modified by Minutes (`--print-path` conflicts with `--cwd`).
- When a `scoped_room` launches a harness under `--allow-network`, Minutes configures isolated `$HOME`, `$TMPDIR`, `$CLAUDE_CODE_TMPDIR`, and `$XDG_*` inside the room so runtimes stay within the sandbox boundary.

## 8. Non-Negotiable Invariants

1. **Restricted sessions never materialize a workspace:** Active sensitive meetings (`CapturePolicy::None` or `sensitivity: restricted`) refuse to open a workspace, refuse to open a Scoped Room, and tear down any active `live/` view on mid-session escalation.
2. **Capture failure isolation (RFC 0004):** Workspace sync, file watchers, or a wedged/crashed harness MUST NEVER block or degrade recording or WAV preservation.
3. **Human-only identity authority ("Every Name, Right"):** Harnesses may only propose speaker corrections; confirmation is human-only and ledger-backed outside the workspace.
4. **Fail-closed Scoped Rooms:** If OS isolation is unavailable or a candidate file has malformed/ambiguous privacy frontmatter or is a symlink, Minutes fails closed rather than silently exposing data.
5. **Reversible collaborative edits:** Concurrent edits between Minutes Desktop and an external harness reconcile via base-hash + deterministic 3-way merge; overlapping edits preserve both versions in `~/.minutes/recovery/<session-id>/` rather than silently clobbering either side.

## 9. Versioning & Evolution (`v1`)

- Within `schema_version: 1`, Minutes may add **optional** fields to JSON/YAML objects and add new reference skills under `skills/<name>/SKILL.md`. Harnesses MUST ignore unknown fields when parsing `v1` files. The JSON Schemas allow unknown fields for the same reason, so a file from a newer Minutes still validates against an older copy of the `v1` schemas. The conformance suite separately checks that every field Minutes writes is in the schemas.
- Removing or renaming a required field, changing the semantic meaning of a trust mode or ownership tier, or weakening a fail-closed invariant requires bumping `WORKSPACE_SCHEMA_VERSION` and publishing `workspace-v2.md`.

## 10. Running the Conformance Suite

```bash
# Full RFC 0009 workspace + 4-harness compatibility + JSON schema conformance suite
cargo test -p minutes-cli --no-default-features --test room_workspace -- --test-threads=1
cargo test -p minutes-cli --no-default-features --test harness_compatibility -- --test-threads=1

# Core workspace & scoped-room unit/boundary suites
cargo test -p minutes-core --no-default-features --lib workspace::
cargo test -p minutes-core --no-default-features --lib scoped_room::
```
