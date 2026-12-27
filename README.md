# minutes

[![GitHub stars](https://img.shields.io/github/stars/silverstein/minutes?style=social)](https://github.com/silverstein/minutes)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![crates.io](https://img.shields.io/crates/v/minutes-cli.svg)](https://crates.io/crates/minutes-cli)
[![npm](https://img.shields.io/npm/v/minutes-mcp.svg)](https://www.npmjs.com/package/minutes-mcp)

[useminutes.app](https://useminutes.app)

Minutes is a free, open-source conversation memory app for the AI you already use. Record and transcribe meetings, calls, voice memos, and dictation on your device, then let Claude Code, Codex, Cursor, or another MCP client search the history you choose to share. Your records are Markdown files you own in `~/meetings/`.

Capture and storage run locally, and transcription is local by default. [Explicitly opting in to remote batch transcription](docs/configuration/openai-compatible-transcription.md) sends policy-authorized audio to your configured host. If you choose a cloud AI assistant or summarizer, the meeting context you authorize is sent to that provider.

**Your conversations. Your memory. Ready for the AI you use.**

<p align="center">
  <img src="docs/assets/demo.gif" alt="minutes demo; record, dictate, phone sync, AI recall" width="750">
</p>

## Install

Choose the desktop app or one standalone CLI installation. The desktop app
includes a CLI: use **About Minutes → Set up CLI** to add it to your PATH.

**On Linux x86-64**, follow the [prebuilt CLI quickstart](docs/install.md#linux)
for Debian 12, Ubuntu 24.04, or a compatible distribution. The same guide
covers building from source on older distributions.

```bash
brew install --cask silverstein/tap/minutes  # Desktop app, with bundled CLI
brew install silverstein/tap/minutes         # Standalone CLI alternative
cargo install minutes-cli                   # Standalone CLI via Cargo
```

For an agent connection, we recommend Node.js 22. Add the MCP server with
`claude mcp add minutes -- npx -y minutes-mcp` (or run `npx minutes-mcp`
from another MCP client).

If Homebrew reports an untrusted tap, run `brew trust silverstein/tap` once.

## Ask your agent

Add Minutes to your agent, seed five sample meetings (no mic needed), then ask about them:

```bash
claude mcp add minutes -- npx -y minutes-mcp
minutes demo --full
```

> What did Da5id promise about the rendering pipeline, and did he deliver?

Da5id promised a fix by Friday in Metaverse Infrastructure Standup. In Intel
Debrief, Hiro reported that the fix still hadn't landed.

A direct MCP call uses the same local meeting files:

```text
search_meetings({"query":"rendering pipeline"})
```

Record a real one with `minutes record`, then `minutes stop` to transcribe. `minutes demo --clean` removes the samples.
Setup: [Codex, Gemini CLI, and Claude Desktop](docs/integration/clients.md#any-mcp-client-claude-code-codex-opencode-gemini-cli-claude-desktop-or-your-own-agent),
[Cursor](docs/integration/cursor-agent.md),
[OpenCode](docs/integration/clients.md#opencode-cli),
[Pi](docs/integration/pi-agent.md),
[Mistral Vibe](docs/integration/clients.md#mistral-vibe), and
[Cowork or Dispatch](docs/integration/clients.md#cowork--dispatch).

### Works with

Claude Code · Codex · Cursor · OpenCode · Pi · Gemini CLI · Claude Desktop ·
Mistral Vibe · Cowork · Dispatch · Obsidian · Logseq · any MCP client

## Live Terminal Cockpit & Meeting Room

Watch live transcripts, approve agent-proposed decisions in one keystroke, and search your meeting memory without leaving the terminal.

<p align="center">
  <img src="docs/assets/minutes-cockpit-live.png" alt="minutes-tui live terminal cockpit showing live transcript, Braille audio stream, live Markdown meeting doc with contradiction alert, agenda meter, and one-keystroke agent proposals" width="820">
</p>

- **Interactive Terminal Cockpit (`tooling/minutes-tui/`, Labs):** Built on [`vercel-labs/tui`](https://github.com/vercel-labs/tui) — split live transcript + Braille audio waveform, rendered Markdown Live Meeting Doc, 1-keystroke `a`/`d` proposal accept/dismiss, fuzzy Meetings archive (`/`), Pulse & Commitments tab (`4`), and `Ctrl+K` Command Palette. Strictly failure-isolated: reads only `~/.minutes/live-doc/meeting-doc.json` and CLI/JSON output.
- **Harness workspace (`minutes room --agent codex`):** Launches any agent (Codex, Claude Code, OpenCode, Pi, your own) in a plain terminal inside a declarative workspace: generated `AGENTS.md` / `CLAUDE.md`, a portable `skills/live/SKILL.md`, and, while a call is captured, read-only `live/transcript.md` plus shared, editable `live/notes.md` that feed the saved meeting at stop. Agents propose speaker identities as `live/corrections/<id>.yaml` that only you confirm (`minutes room corrections`), and working files in `live/artifacts/` are preserved privately when the call stops. `cd "$(minutes room --print-path)"` works with any tool. Restricted sessions never get a workspace. Trusted Local: no sandbox ([RFC 0009](docs/rfcs/0009-harness-first-workspace.md)).
- **Audio clips (`minutes clip <meeting> 01:25-01:45`):** Cuts a WAV clip of any moment from a saved meeting's retained audio. Restricted meetings are refused, and pruned raw audio is reported honestly.
- **Meeting Room (`minutes room --doc` & `minutes doc watch`):** Opens a read-only live transcript pane, a live Meeting Doc pane (user-owned `notes` and `agenda`, citation-backed agent `outline`, `advice`, `questions`, and `decisions`), and your agent pane in [Rex](docs/integration/rex.md) or herdr.

```bash
# Try the interactive terminal cockpit right now (Node 24+)
cd tooling/minutes-tui && npm install
npm run demo          # Interactive demo (or `npm start` for your real local meetings)

# Or open a live transcript + meeting doc + agent workspace in Rex/herdr
minutes room --doc
```

## How it compares

| Workflow | Granola | Otter.ai | Anarlog (formerly Hyprnote) | Minutes |
|---|---|---|---|---|
| Product | Hosted meeting notepad | Hosted meeting assistant | Local meeting notepad | Local conversation memory |
| Agent access | Hosted MCP | Hosted integrations | CLI + MCP | Local files, MCP, CLI, SDK |
| Primary storage | Hosted workspace | Hosted workspace | Local SQLite + files | Local Markdown + YAML |
| Local AI | Cloud transcription | Cloud transcription | With local providers | Local transcription; AI provider of your choice |

Reviewed September 5, 2026 against [Granola MCP](https://docs.granola.ai/help-center/sharing/integrations/mcp), [Otter privacy and security](https://otter.ai/privacy-security), and the [Anarlog repository](https://github.com/fastrepl/anarlog). Anarlog's community app is MIT; its enterprise components use a commercial license. See [the detailed comparison](https://useminutes.app/compare/hyprnote-vs-minutes) and [open-source alternatives](https://useminutes.app/resources/open-source-alternatives-to-granola-ai) for fit and limitations.

## Who it's for

Agent-first users treat Minutes as the capture layer of a local second brain.
They search meetings through Claude Code, Cursor, Codex, OpenCode, MCP, or the
CLI, then fold useful context into a vault or wiki they own.

Desktop notetaker users record and read results in the app. They value reliable
setup, clear processing and recovery, Recall, documents, Coach, and summary
quality. See the full [persona notes](docs/personas.md).

## Surfaces

| Surface | What it provides | Docs |
|---|---|---|
| Desktop app | Menu bar capture, dictation, protected Voice HUD, Recall, documents, and Coach. | [Install](docs/install.md#desktop-app) |
| Terminal cockpit (Labs) | Interactive `vercel-labs/tui` live transcript, Meeting Doc, fuzzy archive, and commitments. | [Cockpit README](tooling/minutes-tui/README.md) |
| CLI (60 commands) | Local recording, processing, live Meeting Doc (`minutes doc`), `minutes room`, search, and automation. | [Commands](docs/features.md) |
| MCP server (37 tools) | Local meeting tools and resources for any MCP client. | [MCP reference](docs/integration/agent-integrations.md) |
| Claude Code plugin (23 skills) | Prep, capture, live help, debrief, and memory workflows. | [Client setup](docs/integration/clients.md#claude-code-plugin) |
| SDK | TypeScript access to meeting files without MCP. | [Agent architecture](docs/architecture/README.md#building-your-own-agent-on-minutes) |

## Dictation

The desktop Dictation settings bring writing preferences, personal spellings and snippets, microphone selection, and recent text together. Cursor context is optional and stays on the Mac. Recovery restores text for review; local edits use an explicit Ollama preview, and spelling corrections require confirmation.

See [dictation behavior and evaluation boundaries](docs/design/dictation-experience.md) for supported fields, safe insertion and undo, clipboard restoration, and the synthetic benchmark.

## Voice Live

Talk directly to your meeting memory, calendar, and live Meeting Doc with **Gemini 4 Live** (default `minimal` mode for ~0.39s turns, or `low`/`medium`/`high` async reasoning) from either `minutes talk` in the terminal or the protected **Desktop Voice HUD** (with Settings, consent gate, and global shortcut).

Voice Live can read your live Meeting Doc, propose notes/agenda/decision updates behind local host review, and optionally hand off bounded recent dialogue and already-shared evidence to your local coding agent (`claude`/`codex`) with exact host approval before dispatch. Context preparation uses your configured local agent CLI and needs no extra OpenAI key.
See [voice delegation context](docs/architecture/voice-continuity-integration.md#voice-delegation-context)
for disclosure, truncation, and verification boundaries.

## Output format

Meetings are plain markdown with structured YAML frontmatter:

```yaml
---
title: Q2 Pricing Discussion with Alex
type: meeting
date: 2026-03-17T14:00:00
duration: 42m
context: Discuss Q2 pricing
action_items:
  - assignee: mat
    task: Send pricing doc
    due: Friday
    status: open
decisions:
  - text: Test monthly billing with 10 advisors
---
```

See the [frontmatter schema](docs/architecture/frontmatter-schema.md). Files work
with [Obsidian](https://obsidian.md), grep, and any markdown tool.

## Privacy & consent

- Transcription and speaker processing run on-device. Audio stays on your machine.
- Sensitive meetings save typed markers without audio and default to restricted.
- Consent reminders, acknowledgement, and provenance help you disclose recording.
- Text leaves the machine only when you send authorized context to a cloud agent or summarizer.

See the [security documentation](docs/security/) and
[consent enforcement design](docs/architecture/consent-enforcement.md).

## Docs

- [Features and commands](docs/features.md)
- [Live Terminal Cockpit (Labs)](tooling/minutes-tui/README.md)
- [Rex & terminal meeting rooms](docs/integration/rex.md)
- [Install, setup, updating, and troubleshooting](docs/install.md)
- [Agent and MCP client integrations](docs/integration/clients.md)
- [Phone voice memo pipeline](docs/phone-voice-memo-pipeline.md)
- [Summarization and automation](docs/architecture/summarization.md)
- [Configuration](docs/configuration.md)
- [Architecture and agent development](docs/architecture/README.md)
- [Evidence, retrieval, and decision-history contracts](docs/architecture/evidence-memory.md)
- [Recall and speech evaluation](tests/eval/v02/README.md)
- [Switching from Granola and importing archives](docs/switching-from-granola.md)
- [Frontmatter schema](docs/architecture/frontmatter-schema.md)
- [Security](docs/security/)
- [Personas](docs/personas.md)
- [Native call capture recovery](docs/native-capture-recovery.md) (`minutes recover-stem`)
- [Opt-in automatic call recording](docs/call-auto-record.md) for Teams and Zoom desktop on macOS
- [MCP tools](https://useminutes.app/docs/mcp/tools)
- [Error reference](https://useminutes.app/docs/errors)
- [Agent index](https://useminutes.app/llms.txt)
- [Full agent index](https://useminutes.app/llms-full.txt)

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Minutes is MIT licensed and staying that way: no relicensing, no paid tier for anything in this repo.

MIT. Built by [Mat Silverstein](https://github.com/silverstein), founder of
[X1 Wealth](https://x1wealth.com).

## Star History

[![Star History Chart](https://star-history.dera.page/svg?repos=silverstein/minutes&type=Date)](https://star-history.dera.page/#silverstein/minutes&Date)
