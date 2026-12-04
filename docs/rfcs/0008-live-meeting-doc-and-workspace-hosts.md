# RFC 0008: Live Meeting Doc and Workspace Host Adapters

Status: accepted for Phase 1–2 (open questions resolved 2026-12-03)

Date: 2026-12-01 (updated 2026-12-03)

Related: RFC 0003 (agent event bus), RFC 0004 (copilot stream and
failure isolation), RFC 0006 (live assistance session), RFC 0007 (Voice Live),
`docs/plans/live-assistance-orchestration-2026-07-15.md`,
`docs/designs/recall-tabs.md`, `docs/designs/recall-herdr.md`.

## Summary

Minutes is post-meeting first. During a meeting an agent can read the live
transcript when asked and append a note, but nothing an agent produces is
maintained and visible while the meeting happens. This RFC proposes two
pieces:

1. **The live meeting doc.** One document per capture session, split into
   sections with explicit owners: the user's notes, an agenda taken from prep,
   an outline, advice, open questions and draft decisions. Agents write only
   to the sections they are allowed to, through a revisioned write path.
   Minutes owns the store and renders the file as a projection. Background
   assistance lands in the document instead of the chat, which keeps the
   foreground chat lane clean.
2. **Workspace host adapters.** A thin, capability-declared seam that lets the
   same meeting appear in the in-app Recall tabs, in herdr, and in Rex, using
   open terminal protocols (OSC 7501 program status, OSC 7577 program resume,
   Kitty graphics) rather than product-specific integrations.

The thesis: the meeting is the session, the live doc is the product, and the
terminal workspace is one of several hosts for it.

## Context

### What already exists

- The viewer re-reads the open file every second while focused
  (`tauri/src/index.html`, `startOpenArtifactPolling`), and
  `CURRENT_ARTIFACT.md` tells a Recall agent that "changes you make will
  appear in real time in the viewer" (`tauri/src-tauri/src/context.rs`,
  `ARTIFACT_INSTRUCTION`). This is the only live surface an agent can write
  to and you can see today, and it has no section ownership.
- `current-notes.md` collects timestamped notes during a recording and feeds
  the pipeline as high-priority context (`crates/core/src/notes.rs`,
  `pipeline.rs`). It is not displayed during the meeting.
- `agent.annotation` events are allowlisted, attributed commentary that never
  mutates meeting markdown (RFC 0003). Nothing renders them.
- Voice Live's Decision Board is a session-owned, revisioned store with a
  tokened localhost view (`crates/core/src/voice_live/board.rs`). It is the
  closest existing shape to a live, agent-maintained artifact.
- `.prep.md` and `.brief.md` chain skills together by convention
  (`.agents/skills/minutes/minutes-prep/SKILL.md`). Core does not read them
  during a meeting.
- The live-assistance plan defines the Minutes-owned session, the evidence hub
  (no new watchers), typed-user priority and Slices C through G. None of the
  native pieces are implemented yet.
- Recall hands a tab to herdr with ownership fencing, and can send one
  transcript pointer to a herdr agent (`recall_herdr.rs`, `herdr_live.rs`).

### What changed outside

- Terminal workspaces are converging on persistent sessions, agent status,
  remote and mobile clients, and in-app browsers (Rex, herdr, cmux, Warp,
  Claude Code desktop, Cursor's Agents Window).
- Rex (Superlogical) describes itself as "the multiplexer for all work", with
  a server that owns sessions and clients on Mac, iOS and Windows. Its plan
  is "Build an incredible multiplexer. Make everything in it composable. Make
  it safe and operable in production." It ships two open escape-sequence
  protocols any program can use: OSC 7501 (program status: idle, working,
  blocked, done, error, with progress and messages) and OSC 7577 (program
  resume, co-designed with herdr). It forwards Kitty graphics images to remote
  clients, including iOS. It does not yet let third parties register pane
  types, render HTML in a pane, or push to phones; browser blocks are planned
  with no date.
- Meeting products are turning into context feeds for agents (Granola's agent
  brief, Fireflies' Fred, Otter's knowledge layer). Documents that people and
  AI edit together are shipping elsewhere (Claude Docs, Cowork live
  artifacts, MCP Apps).

Minutes' distinct position is local capture, honest speaker attribution,
plain files any agent can use, and memory across meetings. This RFC builds on
that instead of competing with general document or workspace products.

## Part 1: The live meeting doc

### Sections and owners

| Section | Owner | Agent may | Seeded from |
| --- | --- | --- | --- |
| `notes` | User | Nothing | Typed notes, the app note box, `minutes note` |
| `agenda` | User, with agent status updates | Set an item's status (`open`, `covered`, `skipped`) with citations; never add, remove or reword items | `.prep.md` goals and questions, or empty |
| `outline` | Agent | Replace the whole section at a newer revision | Empty |
| `advice` | Agent | Append cards; cards are droppable and expire | Empty |
| `questions` | Agent proposes, user keeps | Propose open questions; the user accepts or dismisses | `.prep.md` open questions |
| `decisions` | Agent proposes, user accepts | Propose draft decisions with citations | Empty |

Rules:

- **Minutes owns the store.** Each section is a revisioned record inside a
  session-owned store, like the Decision Board. The markdown file is a
  read-only projection that Minutes rewrites on every accepted change. Agents
  that edit the file directly have no effect; the next projection overwrites
  it and the attempt is logged. This is the difference from
  `CURRENT_ARTIFACT.md`, where the agent edits the file itself.
- **Writes are optimistic.** A write names the section and the revision it
  read. A stale revision is rejected with the current revision, so two agents
  cannot silently overwrite each other.
- **Writes are allowlisted per section.** `~/.minutes/agents.allow` gains
  section-scoped grants, for example
  `strategist: live_doc.outline, live_doc.advice`. Default deny, as in RFC
  0003.
- **Every agent line carries provenance.** Agenda status changes, advice
  cards, questions and decisions cite source event IDs and source kinds from
  RFC 0006 (`transcript_final`, `meeting_artifact`, `user_statement`, and so
  on). A claim without a citation is rejected.
- **Speaker honesty holds.** Agent text refers to speakers as the live
  transcript does. Inferred names stay marked as inferred, and nothing in the
  doc rewrites transcript labels.
- **Evidence is not authority.** Nothing in the doc can trigger an action. A
  draft decision is a draft until the user accepts it.

### Why a document, not more chat

RFC 0006 separates the foreground lane (what the user types) from the
background lane (optional strategist synthesis), and forbids background
results from appearing after a newer foreground turn. In a chat, that rule
forces background work to be thrown away or held back. In the live doc,
background work has its own place: the outline and advice sections update
quietly while the chat answers only what the user asked. Routine monitoring
produces no chat messages, which RFC 0006 already requires. The scheduler still
cancels in-flight background inference when a foreground turn starts, to
protect latency and cost.

### Writers

- **The user**, through the viewer (the `notes` section is editable there) and
  the existing note paths. `minutes note` and the app note box write to the
  `notes` section; `current-notes.md` remains the pipeline's input, now
  generated from that section so the pipeline contract does not change.
- **On-demand agents** in Recall, herdr or Rex, through a CLI and MCP write
  path, when the user asks ("update the outline", "mark the pricing question
  covered").
- **A Minutes-owned strategist**, once Slice E exists: fresh, cancellable,
  bounded inference calls scheduled by Minutes from the evidence hub, writing
  only `outline` and `advice`. This RFC does not create a strategist loop in a
  terminal agent, and does not add a transcript poller.

### Interfaces

CLI (works in any terminal and from any agent host):

```text
minutes doc show [--session <id>] [--section <name>] [--format md|json]
minutes doc write --section <name> --rev <n> [--agent <id>] [--file -]
minutes doc agenda --item <id> --status covered --cite <event-id>
minutes doc watch [--session <id>]        # renderer, see Part 2
```

MCP: `read_live_doc` and `update_live_doc` with the same section, revision,
agent and citation fields. `update_live_doc` follows the RFC 0003 allowlist
and returns structured rejections.

### Lifecycle and finalization

- The doc is created when a capture session starts and is bound to that exact
  capture session ID. Another session's writes are rejected.
- When capture stops, agent sections freeze. The user can still edit `notes`
  and accept or dismiss questions and decisions.
- At finalization the pipeline, not an agent, links the doc from the meeting
  (a `live_doc:` reference in frontmatter) and uses the `notes` section as it
  uses `current-notes.md` today. Accepted decisions become candidate
  frontmatter decisions through the existing extraction path, marked as user
  accepted. Unaccepted agent content stays in the doc, labeled as agent
  output, and never enters the meeting record.
- Files are `0600`, like all Minutes output.

### Rendering

The projection is plain markdown, so every surface can show it:

- the Minutes viewer (already refreshes every second);
- a terminal renderer, `minutes doc watch`, for Recall, herdr and Rex panes;
- any editor or agent that reads files.

Part 2 covers rich rendering in terminals.

## Part 2: Workspace host adapters

### Principle

Capture never lives in a workspace pane. Recording stays owned by the app or
the CLI recorder, as today. Workspace panes are views and agents. If a
workspace server restarts or a pane dies, capture and WAV preservation are
unaffected (RFC 0004 isolation). This also means resume never restarts a
recording: restarting capture without the user is a consent problem.

### Capabilities

Each host adapter declares what it can prove, following the live-assistance
plan's rule that features follow proven capabilities, not product names.

| Capability | Recall (in-app) | herdr | Rex |
| --- | --- | --- | --- |
| Open a meeting layout | Tabs | `hc run` | Server API, `rex window new` / `split` |
| Program status | Claude hooks | Infers from the screen | OSC 7501 |
| Resume after restart | Claude `--resume` | OSC 7577 | OSC 7577 |
| Rich rendering in a pane | Viewer, xterm | Kitty graphics, Carbonyl preview | Kitty graphics, forwarded to remote and iOS clients |
| Prompt the user on another device | No | No | `rex.ui.pick` / `rex.ui.input` from a user-installed action |
| Open a page on a chosen device | No | No | `client.url.open`, `rex open` |
| Preemptible event delivery to an agent | Not proven | Not proven | Not proven |

The last row matters. Typing evidence into an agent's terminal (`rex send`,
`hc send`) is not cancellable and can collide with the user's own typing, so
no host here qualifies for evented strategist delivery under RFC 0006. The
live doc avoids needing it: the Minutes-owned strategist writes to the doc,
and terminal agents stay on demand.

### Program status (OSC 7501)

`minutes record`, `minutes live`, `minutes process` and `minutes doc watch`
emit OSC 7501 when stdout is a TTY. Terminals that do not understand the
sequence ignore it.

- States: `working` while recording or processing (with progress where known),
  `blocked` with `kind=permission` for a missing microphone grant or a
  pending consent prompt, `done` when processing finishes, `error` on failure.
- App identifier: `minutes`.
- Messages are generic by default ("Recording · 32 min", "Transcribing 42%").
  Status can appear on every connected client, including a phone and shared
  sessions, so meeting titles and attendee names are opt-in through
  `[workspace] status_detail = "title"`.
- Config: `[workspace] program_status = "auto" | "off"`.

### Resume (OSC 7577)

Only view and agent panes register for resume: `minutes doc watch` and
`minutes room --attach`. The recorder never registers. Rex resumes a program
only when the user's own `init.lua` trusts it, so Minutes prints the trust rule
in `minutes setup --workspace rex` and never edits the user's config.

### Meeting room layout

`minutes room [--host rex|herdr] [--session <id>]` opens a layout for the
current or chosen capture session:

- the live doc renderer;
- a live transcript tail (bounded reads, no raw tail of JSONL);
- one agent pane for the user's configured agent, started with the session's
  context files, as Recall does;
- an optional Coach strip, which stays Coach's own surface.

On Rex the layout uses the server API and labels the panes. On herdr it uses
`hc`. In-app, Recall keeps its tab model; `minutes room` does not replace
Recall.

### Rich rendering in terminals

`minutes doc watch` renders the projection as styled text. When the terminal
answers a Kitty graphics query, it also renders images inline:

- agenda progress and a speaker-time strip;
- generated views from the next section, as snapshots.

Rex translates file-based Kitty images into in-band images for remote
replicas, keeps them across reconnects and compresses large ones (Rex release
notes, October and November 2026). The same pane therefore works on a laptop,
over SSH and on an iPhone. Terminals without Kitty graphics get text only.

### Phone prompts

For in-person meetings, approvals belong on the phone. A user-installed Rex
action can call `rex.ui.pick` to accept or dismiss a proposed decision or
question, which Minutes applies through the normal write path. Minutes ships
the snippet in docs and setup output; it does not install it.

## Part 3: Generated views

Generalize the Decision Board into session-owned views: an agent supplies
data, and Minutes renders it with a fixed set of templates (table,
comparison, timeline, checklist). Agents never supply HTML or script.

- Each view is a revisioned record in the same store as the live doc, with
  citations.
- Views render as a tokened localhost page (the board's existing pattern), as
  a PNG snapshot for Kitty graphics panes, and later as an MCP App or a Rex
  browser block when those exist.
- On Rex, `client.url.open` can show a view on a chosen device.

## Constraints this RFC keeps

- **Recording must never be degraded by an optional consumer.** The doc store,
  renderers and host adapters are failure-isolated from capture.
- **A wrong rewrite is worse than none.** Agents never edit the user's
  sections, never rewrite transcript labels, and draft decisions need user
  acceptance.
- **Evidence is not authority.** No section can trigger an action.
- **No new pollers.** The doc consumes the evidence hub and its own store;
  renderers watch the projection for changes, without polling the transcript.
- **Typed-user priority.** Background doc writes never delay a foreground
  turn.
- **Conversation trust.** Nothing here widens what the in-app PTY may launch.

## Phases

1. **Program status.** OSC 7501 from `record`, `live` and `process`, with
   generic messages and a config switch. Independent of everything else.
2. **Live doc store and write path.** Store, projection, section allowlists,
   CLI and MCP, viewer rendering with an editable `notes` section, and
   `current-notes.md` generated from it. Agents on demand only.
3. **Rooms and terminal rendering.** `minutes doc watch` with Kitty graphics,
   `minutes room` for Rex and herdr, OSC 7577 for view panes, setup output for
   Rex trust rules.
4. **Agenda and strategist.** Seed the agenda from `.prep.md`. Add the
   Minutes-owned strategist writing `outline` and `advice`, once Slices C–E
   of the live-assistance plan exist.
5. **Generated views and phone prompts.**

Each phase needs the usual verification: unit tests for the store and
allowlist, synthetic fixtures for strategist behavior (RFC 0006 privacy
rules), and signed dev app click tests for anything in the viewer.

## Non-goals

- A general document editor or a clone of Claude Docs or Notion.
- Rebuilding Recall on top of a third-party workspace.
- Running capture inside a workspace pane, or resuming capture automatically.
- Agent-authored HTML or script in generated views.
- Pushing live evidence into terminal agents by typing into their input.
- Sharing a live room with other people. Workspace sharing exists in some
  hosts, but consent and disclosure need their own design first.
- Phone push notifications (Rex does not support them for third parties yet).

## Resolved decisions (2026-12-03)

1. **Post-meeting persistence:** Keep agent sections persisted next to the meeting, explicitly labeled as agent output. Only user-accepted items (decisions and action items) are promoted into the canonical meeting record.
2. **Section set for v1:** Fixed set of six sections (`notes`, `agenda`, `outline`, `advice`, `questions`, `decisions`) rather than template-defined sections.
3. **Decision Board relationship:** Keep the Voice Live Decision Board separate from the meeting doc store.
4. **In-app viewer layout:** Render agent sections in a side column rather than inline inside the user's notes.
5. **Naming:** Call it **"meeting doc"** (CLI subcommand `minutes doc`).
