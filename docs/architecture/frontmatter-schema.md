# Minutes Frontmatter Schema

> **This page is the interop contract.** Any tool, agent, or context graph that
> reads meeting files written by Minutes can rely on the schema below. Any tool
> that wants to produce Minutes-compatible output should emit the same shape.

Minutes writes every meeting, voice memo, and dictation session as a plain
markdown file with a YAML frontmatter block at the top. Agents (Claude Code,
Codex, Gemini CLI, Cursor, OpenCode, Mistral Vibe, and any MCP-compatible
client) read these files directly. The filesystem is the API.

- **File location:** `~/meetings/` by default. Configurable via
  `~/.config/minutes/config.toml`.
- **Encoding:** UTF-8, Unix line endings.
- **Permissions:** `0600` (meeting data is sensitive).
- **Naming:** `YYYY-MM-DD-<slug>.md`.

---

## Schema version

The current schema is **v1** with backward-compatible v2 additions. There is
no required `schema-version` field on existing meetings, and one will not be
added without a corresponding major release. Consumers should treat any
unknown field as passthrough and any missing optional field as `None`.

Breaking changes to any field marked **required** below would trigger a
schema version bump. Additive fields do not.

---

## Top-level fields

### Meta (required)

| Field | Type | Required | Notes |
|---|---|---|---|
| `title` | string | ✓ | Human-readable title. LLM-generated during ingest, editable. |
| `type` | enum | ✓ | One of: `meeting`, `memo`, `dictation`, `note`. |
| `date` | datetime | ✓ | ISO-8601 with timezone. Example: `2026-03-17T14:00:00-07:00`. |
| `duration` | string | ✓ | Human-friendly, e.g. `42m`, `1h 5m`. |

### Meta (optional)

| Field | Type | Notes |
|---|---|---|
| `source` | string | Provenance tag, e.g. `live-recording`, `voice-memo`, `upload`. |
| `status` | enum | One of: `complete`, `transcript-only`, `degraded`, `no-speech`. See [Processing status](#processing-status). |
| `processing_warnings` | list&lt;[ProcessingWarning](#processingwarning)&gt; | Per-step degradation details. Omitted when empty. |
| `tags` | list&lt;string&gt; | Keyword tags. No schema; free-form. |
| `device` | string | Audio device label at capture time. |
| `captured_at` | datetime | When capture started, if different from `date`. |
| `context` | string | Optional free-text notes the user added at record time. |
| `recorded_by` | string | User identity slug (matches `people[]` if the user is in the corpus). |
| `capture` | enum | Optional capture policy. `none` means the artifact came from a sensitive meeting with no audio capture. Omitted for normal captured artifacts. |
| `sensitivity` | enum | Optional sensitivity designation. `restricted` is an enforcement contract: the meeting is excluded by default from agent surfaces (MCP search/tools, the knowledge graph, person profiles, action/decision queries), not just labeled. Omitted means `normal`. See [Restricted meetings](#restricted-meetings-agent-layer-enforcement). |
| `debrief` | enum | Optional debrief state. `pending` means the saved artifact still needs a written debrief. |
| `consent` | enum | Optional capture basis: `verbal_all_parties`, `notice_in_invite`, `recorded_disclosed`, `na`, or `unattested`. |
| `consent_notice` | string | Exact disclosure text used for the recording, when provided or configured. |
| `visibility` | enum | `private` (default) or `team`. Informational; Minutes does not enforce ACLs. |
| `calendar_event` | string | Calendar event id (Google Calendar, Outlook) when matched. |
| `recording_health` | object | Optional capture/diarization diagnostics. See [Recording health](#recording-health) below. Omitted when no warnings or capture-health metadata are present. |

### Processing status

`status` describes the saved artifact, not the processing job's lifecycle.
`processing` and `failed` are not frontmatter status values.

| Value | Meaning |
|---|---|
| `complete` | Finished artifact without reported processing degradation. For audio processed with summarization enabled, the engine returned output; individual extraction fields can still be empty. |
| `transcript-only` | Transcript saved without a summary. Expected with `summarization.engine = "none"`; also used for the initial saved transcript before background refinement. |
| `degraded` | Transcript saved, but a processing step failed, fell back, or produced incomplete output. See `processing_warnings` for the step and reason. |
| `no-speech` | Transcription fell below `transcription.min_words`, or the all-noise suppression gate rejected the transcript. This is not a processing job failure. |

`complete` does not guarantee that every optional field is populated or that
later indexing succeeded. Likewise, `degraded` does not mean the saved
transcript was lost.

### Participants

| Field | Type | Notes |
|---|---|---|
| `attendees` | list&lt;string&gt; | Display names as they appear at the meeting. Preferred field. |
| `people` | list&lt;string&gt; | Canonical slugs (e.g. `alex-kim`, `mat`). Matches `people/` folder entries in a knowledge graph. Zip positionally with `attendees` when both are present and same length. |
| `attendees_raw` | string | Legacy free-text attendee string (e.g. Granola imports). Optional; prefer `attendees`. |
| `entities` | object | Structured entity links. See [Entities](#entities) below. |
| `speaker_map` | list&lt;SpeakerAttribution&gt; | Diarizer speaker label → real person mapping. See [Speaker attribution](#speaker-attribution) below. |
| `name_corrections` | list&lt;NameCorrection&gt; | Applied post-pass name corrections as `{raw, corrected}` records. Omitted when no corrections were made. |
| `spelling_corrections` | list&lt;SpellingCorrection&gt; | Vocabulary misspellings rewritten to the canonical spelling right after transcription, as `{raw, corrected, count}` records. Only misspellings you listed on acronym or term entries (`minutes vocabulary add ... --misspelling`), matched as whole words ignoring case. Omitted when nothing was rewritten. |

### Structured extraction

These fields are the product. They are what agents query when a user asks
"what did I promise Sarah?" or "what got decided about pricing?".

During audio processing, `action_items`, `decisions`, and `intents` are
extracted from the configured summarization engine's output. The summary
itself is written in the Markdown body under `## Summary`, not as a
frontmatter `summary` field. With `summarization.engine = "none"`, these
extraction fields and the summary section are absent by design, normally
with `status: transcript-only` (unless no-speech or degradation applies).
Empty extraction lists are omitted even on `complete` artifacts.

| Field | Type | Notes |
|---|---|---|
| `action_items` | list&lt;[ActionItem](#actionitem)&gt; | Who owes what by when. |
| `decisions` | list&lt;[Decision](#decision)&gt; | What the group chose, grouped by topic. |
| `intents` | list&lt;[Intent](#intent)&gt; | Union type: action items, decisions, open questions, commitments. Used for richer structured extraction that doesn't fit `action_items`. |

---

## Nested types

### ProcessingWarning

`processing_warnings` explains non-fatal degradation on saved artifacts,
such as a configured summarizer returning no output:

```yaml
status: degraded
processing_warnings:
  - step: summarize
    reason: summarize_failed
    timeout_secs: 300
    message: Summarization produced no output. See the summarize event in Minutes logs.
```

| Field | Type | Required | Notes |
|---|---|---|---|
| `step` | string | ✓ | Pipeline step that produced the warning, e.g. `summarize`. |
| `reason` | string | ✓ | Machine-readable reason, e.g. `summarize_failed`. |
| `timeout_secs` | integer | | Timeout budget in seconds, when supplied; its presence alone does not prove a timeout. |
| `retry_at` | date-time | | Earliest known reset for `summarize_rate_limited`, with an explicit UTC offset. |
| `message` | string | | Human-readable detail. Do not parse for logic. |

When the summary agent hits a usage limit, Minutes keeps the transcript and records
`summarize_rate_limited` alongside the incomplete coverage warning. A recognized
five-hour limit with an unambiguous clock and time zone also supplies `retry_at`.
The recording worker finishes without waiting or making another summary attempt.

To wait for that reset and run the summary once, keep this command open in a terminal.

```sh
minutes resummarize "meeting.md" --wait-for-reset --apply
```

The wait is limited to five hours. A past reset runs immediately. Ctrl-C cancels
the wait. If the file changes while waiting, the command stops before sending the
transcript. Without `--apply`, this previews the result and still invokes the model.
For older artifacts or an unknown reset time, omit `--wait-for-reset` and run the
command once usage is available. A successful apply keeps a backup and clears
summary warnings. Other processing warnings remain.

### ActionItem

```yaml
action_items:
  - assignee: mat
    task: Send pricing doc
    due: Friday
    status: open
```

| Field | Type | Required | Notes |
|---|---|---|---|
| `assignee` | string | ✓ | Canonical slug or display name. |
| `task` | string | ✓ | Free-text description. |
| `due` | string | | Free-text date ("Friday", "end of quarter", "2026-03-31"). No strict format. |
| `status` | string | ✓ | `open` or `done`. Extensible (`blocked`, `deferred`) but agents should handle unknown values gracefully. |

### Decision

```yaml
decisions:
  - id: annual-billing-2026
    text: Revert to annual-only billing across all segments
    topic: pricing
    effective_date: "2026-04-01"
    authority: high
    supersedes: "2026-02-28 monthly billing decision"
```

| Field | Type | Required | Version | Notes |
|---|---|---|---|---|
| `id` | string | | v2 (Minutes 0.29.0) | Optional stable decision identity. Preserved by native frontmatter rewrites and resummarization. |
| `effective_date` | string | | v2 (Minutes 0.29.0) | Optional date used to order decision history. Preserved as supplied; consumers validate it before chronology comparisons. |
| `text` | string | ✓ | v1 | The decision statement. |
| `topic` | string | | v1 | Topic bucket for consistency checks. Two decisions with the same normalized `topic` and different `text` flag as potential conflicts in `/minutes-lint`. |
| `authority` | enum | | **v2** | `high` / `medium` / `low`. Optional hint for weighting. A CEO commitment at a board meeting is high; a drive-by aside is low. Consumers can use this to rank conflicting decisions. |
| `supersedes` | string | | **v2** | Reference to the earlier decision this one replaces. A unique, chronologically valid reference can resolve the topic conflict. Missing, ambiguous or competing ancestry remains unresolved. Example: `"2026-02-28 monthly billing decision"`. |

### Intent

Richer structured extraction type. Covers action items, decisions, open
questions, and commitments that don't fit the narrow ActionItem shape.

```yaml
intents:
  - kind: commitment
    what: Ship SSO nested-groups fix
    who: alex
    status: open
    by_date: 2026-04-03
```

| Field | Type | Required | Notes |
|---|---|---|---|
| `kind` | enum | ✓ | `action-item`, `decision`, `open-question`, `commitment`. |
| `what` | string | ✓ | Free-text description. |
| `who` | string | | Assignee slug or name. |
| `status` | string | ✓ | `open`, `done`, or extensible values. |
| `by_date` | string | | Free-text date. |

### Entities

```yaml
entities:
  people:
    - slug: alex-kim
      label: Alex Kim
      aliases: [alex, ak]
      provenance: [invited, spoke]
  projects:
    - slug: sso-nested-groups
      label: SSO nested-groups support
```

| Field | Type | Notes |
|---|---|---|
| `people` | list&lt;EntityRef&gt; | Person entities with stable slugs for graph lookups. |
| `projects` | list&lt;EntityRef&gt; | Project/initiative entities. |

Each `EntityRef` has `slug` (required), `label` (required), `aliases` (optional
list of alternate names), and `provenance` (optional list on `people` entries:
`invited`, `spoke`, `mentioned`; omitted on `projects` and legacy files).
Consumers can use `provenance` to distinguish confirmed speakers (`spoke`) from
calendar-only invitees (`invited`) and people who were only discussed
(`mentioned`).

### Speaker attribution

```yaml
speaker_map:
  - speaker_label: SPEAKER_0
    name: mat
    confidence: high
    source: manual
  - speaker_label: SPEAKER_1
    name: alex
    confidence: medium
    source: llm
```

Each entry has four fields:

| Field | Type | Required | Notes |
|---|---|---|---|
| `speaker_label` | string | ✓ | Diarizer-produced label, e.g. `SPEAKER_0`. |
| `name` | string | ✓ | The real person this speaker is. Matches a slug in `people[]` when possible. |
| `confidence` | enum | ✓ | `high` / `medium` / `low`. |
| `source` | enum | ✓ | `deterministic` / `llm` / `enrollment` / `manual` / `ml-bleed-degraded` / `stem-recovery`. Tells consumers how the attribution was derived. |

Produced by Minutes' diarization + attribution pipeline, separately from
summary extraction. `speaker_map` can be present even when summarization is
disabled and is omitted when empty. Four confidence levels (L0-L3).

**The L-levels below are a conceptual ladder, not the on-disk vocabulary.** The
only values valid in `source` are the six in the table above. The parenthetical
names here describe the level; where one differs from the on-disk value, the
`source:` value is given explicitly.

- **L0** (deterministic, `source: deterministic`): inferred from calendar
  attendee + user identity with no ambiguity. Highest trust.
- **L1** (LLM-suggested, `source: llm`): proposed by an LLM from context. Capped
  at `medium` confidence by design, since wrong names are worse than anonymous.
- **L2** (voice-enrolled, `source: enrollment`): matched against a stored voice
  profile in `~/.minutes/voices.db`. High when the match is strong.
- **L3** (user-confirmed, `source: manual`): the user explicitly confirmed this
  attribution. Highest trust once set. Note the on-disk value is `manual`;
  `user-confirmed` is not a valid value and Minutes never writes it (#595).
- **Degraded-capture recovery** (`ml-bleed-degraded`): ML diarization over a
  voice stem after the primary system-audio stem was degraded. Confidence is
  normally low until a user confirms the attribution.
- **Stem recovery** (`stem-recovery`): post-hoc rewrite from a recovery flow
  that revisits stem-derived speaker labels.

High-confidence attributions can be used by renderers and graph projections as
the speaker's real name. The raw transcript remains valid even when it keeps
`SPEAKER_N` tokens; later user confirmations are layered through the overlay
contract below instead of rewriting historical files.

### Recording health

`recording_health` records capture and diarization diagnostics that should be
visible to tools reading meeting files. It is backend-agnostic: `cpal`,
Core Audio Process Tap, or future capture backends can all report through the
same shape. Minutes omits the field entirely when no health metadata exists.

```yaml
recording_health:
  voice_stem_active_ratio: 0.31
  system_stem_active_ratio: 0.00
  system_dominant_ratio: 0.12
  capture_warnings:
    - kind: silent
      source: system
      message: System audio was silent during capture.
      diagnostic_confidence: inferred
  diarization_path: ml-bleed-degraded
```

| Field | Type | Notes |
|---|---|---|
| `voice_stem_active_ratio` | number | Optional fraction of sampled windows where the voice stem was active. |
| `system_stem_active_ratio` | number | Optional fraction of sampled windows where the system stem was active. |
| `system_dominant_ratio` | number | Optional fraction of active stem-energy windows dominated by system audio. |
| `capture_warnings` | list&lt;CaptureWarning&gt; | Structured capture warnings. Empty lists are omitted. |
| `diarization_path` | enum | `stem-energy`, `ml`, `ml-bleed-degraded`, or `none`. |
| `remote_audio` | enum | `missing` or `partial`. Set only from positive evidence that the remote side of a call did not reach the recording: the live remote-silence alert fired during capture, or a call-intent (`native-call`) capture finished with a silent or near-silent system stem. Absent means no evidence of loss, not verified coverage. When `missing`, the transcript reflects only the local microphone and no line should be attributed to a remote participant. |
| `capture_backend` | string | Capture backend recorded at capture time when it is positively known, e.g. `native-call` (ScreenCaptureKit call capture). Absent when unknown. |
| `call_audio_source` | string | Which source recorded the other side of a native call: `core-audio-tap` (a Core Audio process tap, which hears FaceTime and iPhone calls answered on the Mac), `screencapturekit` (cannot hear those), or `mixed` when capture switched between them. Absent for other capture paths. |

When the live alert fires, `capture_warnings` also carries an entry with
`kind: !other` / `code: live-remote-audio-silent` and `source: system`, and
the meeting's `processing_warnings` gains a `capture` step warning
(`remote_audio_not_captured` or `remote_audio_partially_captured`) that marks
the output `degraded`.

#### CaptureWarning

| Field | Type | Required | Notes |
|---|---|---|---|
| `kind` | enum | ✓ | `silent`, `sparse`, `missing`, `backend-unavailable`, `stream-error`, `source-starved`, `unsupported-format`, `misconfigured-route`, `permission-denied`, `route-unavailable`, or `other: { code: string }`. |
| `source` | enum | ✓ | `voice`, `system`, `both`, or `backend`. |
| `message` | string | ✓ | Human-readable warning text. Render at the edge; do not parse for logic. |
| `diagnostic_confidence` | enum | ✓ | `high` for confirmed backend/permission errors, `inferred` for signal-derived diagnoses. |

### Overlay contract

Minutes treats meeting markdown as raw capture. System-driven confirmations do
not rewrite historical meeting files, even when a user confirms that
`SPEAKER_1` is Alex Kim or merges an alias.

User-confirmed and derived state lives in a sidecar SQLite database:

```text
~/.minutes/overlays.db
```

The current overlay table stores additive rows with these fields:

| Field | Type | Notes |
|---|---|---|
| `entity_key` | string | Stable target key. Speaker confirmations use `meeting:<absolute-path>#speaker:<label>`. |
| `overlay_type` | string | Overlay family, e.g. `speaker`. |
| `value` | string | Confirmed value. For speaker overlays this is the real speaker name. |
| `confidence` | string | `high`, `medium`, or `low`. User confirmations write `high`. |
| `source` | string | `manual`, `llm`, `deterministic`, or `enrollment`. User confirmations write `manual`. |
| `reversible_to` | string? | Previous value, when known, so clients can explain or undo the overlay. |
| `note` | string? | Optional provenance note. |
| `created_at` | string | RFC3339 timestamp for the overlay write. |
| `source_sha256` | string? | Exact source revision visible when the confirmation was written. Legacy unbound rows remain inspectable but cannot authorize graph facts. |

The relationship graph is a process-private, disposable projection rather
than a durable `graph.db`. Each graph operation reads stable, policy-authorized
markdown snapshots, layers an attested correction snapshot from `overlays.db`
and `vocabulary.toml`, materializes into temporary storage, and reauthorizes
the complete input revision before returning results. A third-party tool that
only reads `~/meetings/` still gets the raw source material; a tool that wants
user-confirmed state can also read the correction stores.

---

## Example

A minimal but realistic meeting file:

```markdown
---
title: Q1 Pricing Review
type: meeting
date: 2026-03-17T14:00:00-07:00
duration: 42m
attendees: [Mat S., Alex K., Jordan M.]
people: [mat, alex, jordan]
tags: [pricing, gtm]
action_items:
  - assignee: jordan
    task: Draft pricing landing copy
    due: 2026-03-24
    status: open
decisions:
  - text: Test monthly billing for consultants only
    topic: pricing
    authority: high
speaker_map:
  - speaker_label: SPEAKER_0
    name: mat
    confidence: high
    source: manual
---

## Summary
- Pain: consultants won't commit to annual up front.
- Plan: monthly billing for next three consultant signups.
- Reassess end of Q2.

## Transcript
[SPEAKER_0 0:00] Let's talk pricing...
```

### Sensitive meeting example

Sensitive meetings are regular meeting artifacts with an explicit no-capture
policy. The `capture`, `sensitivity`, and `debrief` fields are written by
Minutes itself; assistant tools should preserve them and add debrief content
through normal notes/summary sections rather than inventing these fields for
other files.

```markdown
---
title: Board prep
type: meeting
date: 2026-06-10T09:00:00-07:00
duration: 18m 12s
source: sensitive
status: complete
capture: none
sensitivity: restricted
consent: na
debrief: pending
---

## Summary
Audio was not captured for this sensitive meeting.

## Notes
[0:12] Opened with pricing risk
[4:05] Follow up on budget owner

## Transcript
Audio was not captured for this sensitive meeting.
```

### Restricted meetings (agent-layer enforcement)

`sensitivity: restricted` is an enforcement contract, not just a label. The
human-readable markdown file stays on disk untouched, but the meeting is
excluded **by default** from the agent surfaces that read the corpus:

- Core, SDK, and MCP meeting readers exclude restricted meetings by default.
  Agent-facing indexed paths are re-read and strictly classified from live
  bytes before a title, excerpt, body, action, or decision is returned. QMD
  and SQLite rank candidates; their cached content is never authorization.
- The knowledge graph rebuild skips restricted meetings, so their people,
  decisions, commitments, and topics never become agent-queryable facts.

An SDK caller can pass `includeRestricted: true`, and human-invoked CLI reads
can use `--include-restricted`; those surfaces log their override. Standalone
MCP is stricter because its request arguments are model-controlled: both a
trusted launch grant (`MINUTES_MCP_RESTRICTED_POLICY=logged-override`) and the
per-call flag are required, and the server fails closed unless it can append a
durable audit record. Native Recall has no override, no MCP server, and no
tools. It accepts only exact, live, normal-sensitivity snapshots and clears
policy-bound history after any byte or sensitivity change.

Only `normal` and `restricted` are valid explicit values. Absence preserves
legacy normal behavior. An unknown value, malformed frontmatter, unreadable
file, or escaped path is policy-uncertain and is excluded even when an
authorized restricted override exists. This keeps "designated sensitive"
meaningful while leaving the operator's own markdown fully readable on disk.
Agents never mutate the field; it is set by a human-initiated Minutes flow.

The full per-surface contract — core search/actions/research, CLI
`--include-restricted` with `sensitivity.override` event logging, knowledge
ingest refusal, the get-by-path stub, and MCP tool parameters — is documented
in [consent-enforcement.md](consent-enforcement.md).

---

## Consuming Minutes

Every file is plain markdown. Read them however you want.

### Python

```python
from pathlib import Path
import yaml

def iter_meetings(root="~/meetings"):
    for p in Path(root).expanduser().rglob("*.md"):
        text = p.read_text()
        if not text.startswith("---\n"):
            continue
        _, fm_str, _ = text.split("---\n", 2)
        yield p, yaml.safe_load(fm_str)

for path, fm in iter_meetings():
    for d in fm.get("decisions", []):
        print(path.name, d["text"])
```

### TypeScript

```ts
import { readdir, readFile } from "node:fs/promises";
import { parse as parseYaml } from "yaml";

async function* iterMeetings(root = `${process.env.HOME}/meetings`) {
  for (const name of await readdir(root, { recursive: true })) {
    if (!name.endsWith(".md")) continue;
    const text = await readFile(`${root}/${name}`, "utf8");
    const m = text.match(/^---\n([\s\S]+?)\n---\n/);
    if (m) yield { name, frontmatter: parseYaml(m[1]) };
  }
}

for await (const { name, frontmatter } of iterMeetings()) {
  for (const d of frontmatter.decisions ?? []) {
    console.log(name, d.text);
  }
}
```

### Rust

Parse with `serde_yaml` (no Minutes-specific crate required):

```rust
use serde::Deserialize;
use std::{fs, path::Path};

#[derive(Deserialize)]
struct Frontmatter {
    title: String,
    #[serde(default)]
    decisions: Vec<Decision>,
}

#[derive(Deserialize)]
struct Decision {
    text: String,
    #[serde(default)]
    authority: Option<String>,
}

for entry in walkdir::WalkDir::new(Path::new(&std::env::var("HOME")?).join("meetings")) {
    let entry = entry?;
    if entry.path().extension().map(|e| e != "md").unwrap_or(true) {
        continue;
    }
    let text = fs::read_to_string(entry.path())?;
    let (_, fm, _) = text.splitn(3, "---\n").collect::<Vec<_>>().try_into().ok()
        .and_then(|a: [&str; 3]| Some((a[0], a[1], a[2])))
        .ok_or("missing frontmatter")?;
    let fm: Frontmatter = serde_yaml::from_str(fm)?;
    for d in &fm.decisions {
        println!("{} — {}", fm.title, d.text);
    }
}
```

Minutes itself uses the `minutes-reader` crate internally (pure Rust, no
audio deps). If you're building a tool inside the Minutes workspace, depend
on it directly; otherwise the serde_yaml approach is easier.

### Shell

```bash
# All open action items assigned to you in the last 90 days
grep -rl "assignee: mat" ~/meetings \
  | xargs -I{} awk '/status: open/{print FILENAME": "$0}' {}
```

### Reference adapters for third-party memory platforms

Working code that pipes Minutes output into other agent-memory platforms.
Each adapter reads from `~/.minutes/demo/` (populated by `npx minutes-mcp --demo`)
by default, so you can run them end-to-end in under a minute.

| Target | Location | What it demonstrates |
|---|---|---|
| [Mem0](https://mem0.ai) | [`examples/mem0/`](https://github.com/silverstein/minutes/tree/main/examples/mem0) | Meetings + decisions + action items as Mem0 memories under a single user/agent pair. |
| [Graphiti](https://github.com/getzep/graphiti) | [`examples/graphiti/`](https://github.com/silverstein/minutes/tree/main/examples/graphiti) | Meetings as temporal episodes; Graphiti extracts entities (people, topics) and builds a temporal fact graph. |

Want to add another? See
[`examples/README.md`](https://github.com/silverstein/minutes/tree/main/examples/README.md)
for the contributor contract.

---

## Stability contract

- **Required fields** (`title`, `type`, `date`, `duration`) will not be
  renamed or removed without a schema version bump and a clear migration
  path.
- **Optional fields** may be added over time. Consumers should gracefully
  handle unknown fields.
- **Enum values** (`type`, `kind`, `status`, `authority`, etc.) may gain new
  variants. Consumers should treat unknown variants as passthrough and not
  fail.
- **Deprecated fields** will remain readable for at least two minor versions
  after deprecation is announced in the changelog.

Questions, feature requests, or interop issues belong in
[GitHub Discussions](https://github.com/silverstein/minutes/discussions).

---

_Last updated: 2026-10-13. Corresponds to Minutes v0.29.0, which preserves optional `id` and `effective_date` fields on `Decision`. These additive fields do not change the frontmatter schema version._
