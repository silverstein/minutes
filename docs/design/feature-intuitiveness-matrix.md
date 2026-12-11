# Feature UX, UI & Intuitiveness Matrix

> **Living product-craft tracker.** Update this file whenever a user-facing feature ships, gets consolidated, or fails real-world dogfooding. Pair with [Who Minutes is for](../personas.md) and [pre-commit UI verification](../checklists/pre-commit.md).

## Why This Exists

Between `v0.36.0` and `v0.41.0`, Minutes shipped 15+ major capabilities across transcription, speaker identity, Live Meeting Doc, Live Autopilot, Voice Live, terminal workspaces, MCP, and SDKs. Real-world dogfooding (2026-12-11, `#1533`–`#1538`) surfaced a clear pattern:

- Our **invisible** features (word-level diarization, Community-1 consolidation, Silero VAD chunking, stretch-coverage retry fixes, automatic speaker-voice learning) felt effortless.
- Our **visible** features accumulated naming collisions (`Voice` vs `Voice Studio`, two `Prep` buttons), overlapping live-call concepts (`Coach` vs `Live Autopilot Strategist` vs `Live Doc` vs `Recall`), and an overloaded 10-section panel mixing setup, pre-call, in-call, and post-call controls on one screen.

This matrix gives us a shared, repeatable rubric to simplify what we have and prevent new features from adding cognitive debt.

---

## Core UX Principles

1. **Invisible > Progressive > Explicit.** If a feature can improve accuracy or safety automatically with zero chrome (diarization, VAD, entity disambiguation), never add a button. If it needs controls, show them only in the meeting phase where they matter.
2. **One concept, one plain-English name.** Never reuse a noun across unrelated subsystems (`Voice Assistant` vs `My Voiceprint`; `Prep for call` vs `Prep with Recall`). Keep internal RFC names (`Living War Room`, `Live Autopilot Strategist`) out of the UI.
3. **Phase-aware live workspaces.** Pre-call (`Prep`), in-call (`Live`), and post-call (`Wrap-up`) have different jobs. Never stack setup config (`Agent Access`) or post-call merging (`Promote`) at equal visual weight during an active call.
4. **Desktop-first vocabulary; keep CLI/agent plumbing in CLI/MCP.** Desktop users should never have to learn `~/.minutes/agents.allow`, `minutes doc review`, or `minutes room --doc` just to take live notes.
5. **Safe defaults and 1-click Undo.** Destructive or file-mutating actions (`Promote`) must start unselected, confirm when targets look mismatched, and provide immediate undo.

---

## Scoring Rubric (1–5)

- **1** — Confusing, risky, or misleading in real use.
- **2** — Works only if you already know how it was built.
- **3** — Usable, with noticeable friction or visual noise.
- **4** — Clear, predictable, and well-scoped for its audience.
- **5** — Effortless or invisible; zero cognitive load.

---

## Feature Matrix (`v0.36.0` → `v0.41+`)

*Scores show `Baseline (2026-12-11 dogfood)` → `Current` where consolidation work has landed.*

| Feature & PRs | Primary Audience | Surface Tier | Discoverability | Intuitiveness | Ergonomics | Safety / Undo | Status & Next Action |
|---|---|---|---|---|---|---|---|
| **Word-level speaker attribution, Community-1 shards, Silero VAD & stretch coverage** (`#1478`, `#1479`, `#1510`, `#1511`, `#1516`, `#1532`) | Everyone | Invisible (automatic) | 5 | 5 | 5 | 5 | **Gold standard.** Keep invisible. |
| **Person provenance & unambiguous email folding** (`#1506`, `#1526`) | Everyone | Subtle metadata | 4 | 4 | 5 | 5 | **Done.** Enforces "Every Name, Right" without extra UI. |
| **Auto-learn confirmed speaker voices** (`#1490`) | Everyone | Subtle toast | 3 | 4 | 5 | 4 | **Follow-up (P2):** Add a direct `"Manage voiceprints"` link in the toast when a speaker voice is learned. |
| **Voice Enrollment Studio ("Train your voice")** (`#1488`, `#1489`, `#1518`) | Everyone (1-time setup) | Primary setup modal | 2 → **4** | 4 | 4 | 5 | **Phase 1 done:** Clarified subtitle as local speaker voiceprint and made Live Doc's voice chip a clickable 1-click button into Voice Studio. **Follow-up (P2):** Surface in onboarding/first-call wrap-up if unconfigured. |
| **Live Named Speakers feed** (`#1519`, `#1525`) | Everyone on calls | Progressive (in-call) | 3 | 4 | 4 | 5 | **Phase 1 done:** Folded into a collapsible drawer inside Live Doc's `Live` tab so it stops duplicating the left recording/live bar. **Follow-up (P2):** Render detected speaker pills directly on the left Recording/Live card. |
| **Live Meeting Doc side panel** (`#1472`, `#1474`, `#1475`, `#1539`) | Active call users | Primary call companion | 3 → **4** | 2 → **4** | 3 → **4** | 4 | **Phase 1 done:** Docked non-blocking panel (`#1539`), added `Live Doc` button to Recording bar, auto-starts when opened mid-call, split into `Prep` / `Live` / `Wrap-up` tabs, moved `Agent Access` to header `Agents ▾` popover, removed CLI surface explainer. |
| **Auto-notes (formerly Live Autopilot Strategist)** (`#1512`, `#1523`, `#1524`, `#1539`) | Desktop + local LLM users | Compact switch in `Live` tab | 3 | 2 → **4** | 3 → **4** | 4 | **Phase 1 done:** Renamed to plain-English **Auto-notes** (`Auto-notes On/Off` + `Update now`), shared CLI/Desktop OS lease (`#1539`). **Follow-up (P2):** Decide whether Coach and Auto-notes should share one unified live-assistant header menu. |
| **Memory Prep (Calendar + Manual)** (`#1466`, `#1474`, `#1539`) | Pre-call users | `Prep` tab + Calendar card | 3 → **4** | 3 → **4** | 4 | 4 | **Phase 1 done:** Fixed person scoping, false conflicts, and advice dismissal (`#1539`); renamed calendar button to **`Prep for call`** vs meeting detail **`Prep with Recall`** to eliminate the two-`Prep` collision. |
| **Agent Access (`agents.allow` chips + warnings)** (`#1475`, `#1538`, `#1539`) | Agent power users | Header `Agents ▾` popover | 4 | 2 → **4** | 3 → **4** | 4 | **Phase 1 done:** Moved out of the live-call body into a compact `Agents ▾` popover in the Live Doc header (with an indicator dot when `agents.allow` has unknown-capability warnings). |
| **Voice Assistant (Gemini Live)** (`#1462`, `#1463`, `#1518`) | Opt-in testers | Experimental setting | 2 → **3** | 2 → **3** | 3 | 4 | **Phase 1 done:** Renamed section to **`Voice Assistant (Gemini Live)`** to stop colliding with speaker voiceprints. **Follow-up (P2):** Evaluate moving from `Settings → Capture` to `Settings → AI & Privacy`. |
| **`minutes doc review` (browser review split)** (`#1476`, `#1539`) | Terminal / coding-agent users | CLI / agent only | 3 | 3 → **4** | 4 | 4 | **Done:** Renamed button to `Send to Agent & Close Review`, added Promote confirmation & advice dismiss (`#1539`), removed from desktop UI copy. |
| **`minutes room --doc` & `minutes-tui`** (`#1459`, `#1464`, `#1467`) | Terminal power users | CLI / Labs only | 3 | 3 | 4 | 5 | **Follow-up (P2):** Add one crisp comparison table in `docs/live-assistance.md` clarifying `minutes room` (tmux split) vs `minutes-tui` (standalone cockpit). |
| **MCP `minutes://focus`, Live Doc MCP tools, SDK / Eve / `fx`** (`#1464`, `#1465`, `#1469`, `#1473`, `#1477`) | Developers & agent builders | MCP / SDK / docs only | 4 | 4 | 5 | 5 | **Done.** Keep zero desktop chrome. |

---

## Pre-Ship UX Gate (for every new UI PR)

Before adding a button, panel, tab, or setting to the desktop app, answer these 5 questions in the PR description:

1. **Audience:** Is this for *everyone*, *active-call users*, or *CLI/agent power users*? (If CLI/agent power users, keep it out of primary desktop chrome or tuck it into a popover/Settings.)
2. **Invisibility check:** Can we deliver 80% of the value automatically with zero new buttons?
3. **Vocabulary check:** Does the label collide with any existing noun (`Voice`, `Prep`, `Docs`, `Live`, `Coach`, `Recall`)?
4. **Phase check:** Does this belong to *Setup*, *Pre-call (`Prep`)*, *In-call (`Live`)*, or *Post-call (`Wrap-up`)*? Only show it prominently in its own phase.
5. **Wrong-click check:** If a user clicks it hastily 30 seconds before or during a call, is it reversible or guarded?

---

## Consolidation Backlog

### Phase 1 — Landed (pre-`v0.41.1`)
- [x] Fix `#1533`–`#1538` dogfooding blockers (docked drawer, Promote confirm + Undo, scoped Prep + false-conflict suppression + advice dismiss, shared CLI/Desktop Autopilot lease, `agents.allow` typo warnings) — `#1539`
- [x] Refactor Live Doc side panel into phase-aware **`Prep` / `Live` / `Wrap-up`** tabs with auto-selection by meeting phase
- [x] Move **Agent Access** (and allowlist warnings) into a compact **`Agents ▾`** header popover
- [x] Auto-start Live Doc when opened during an active recording/live session and add **`Live Doc`** button to the Recording bar
- [x] Rename **Live Autopilot Strategist** → **Auto-notes** (`Auto-notes On/Off` + `Update now`)
- [x] Collapse duplicate **Live Transcript · Named Speakers** feed by default and make the voice status chip open Voice Studio in 1 click
- [x] Disambiguate naming collisions: **`Voice Assistant (Gemini Live)`** vs local speaker voiceprint, and **`Prep for call`** vs **`Prep with Recall`**
- [x] Remove the CLI surface explainer box from the desktop side panel

### Phase 2 — Next UX Polish Candidates (`v0.42+`)
- [ ] Surface detected live speaker pills directly on the left Recording/Live card (one-click speaker memory without opening a nested drawer)
- [ ] Add a `"Manage voiceprints"` link in the toast shown when a confirmed speaker voice is learned (`#1490`)
- [ ] Decide whether `Settings → Capture` Voice Assistant controls should move into `Settings → AI & Privacy`
- [ ] Evaluate unifying `Coach` and `Auto-notes` under a single `"Live Assistant"` mental model with clear modes (`Auto-notes` vs `Coaching nudges`)
- [ ] Add a 3-row terminal surface comparison (`minutes doc review` vs `minutes room --doc` vs `minutes-tui`) to `docs/live-assistance.md`
