# Terminal meeting cockpit and live meeting notes in the CLI

Last reviewed: 2026-12-05

If your work lives in a terminal alongside Claude Code, Codex, or Rex, Minutes lets you watch live transcripts, review agent-proposed decisions in one keystroke, and fuzzy-search past meetings without leaving the shell or risking audio capture.

## Three terminal surfaces in Minutes

- **`minutes transcript --follow`** — lightweight read-only live transcript stream in any terminal or multiplexer.
- **`minutes room --doc`** — opens a live transcript pane, a live Meeting Doc watch pane (`minutes doc watch`), and your coding agent pane in Rex or herdr without ever typing into the agent.
- **`minutes-tui` (Labs, `tooling/minutes-tui/`)** — interactive mouse + keyboard cockpit built on `vercel-labs/tui` (Node 24+) featuring live transcript + Braille audio oscilloscope, rendered Markdown Meeting Doc, one-keystroke `a`/`d` proposal approval, fuzzy archive search (`/`), Pulse & Commitments (`4`), and a `Ctrl+K` command palette.

## Failure isolation from audio capture

Audio capture and WAV preservation run in the desktop app or `minutes live`. Terminal consumers only read `~/.minutes/live-doc/meeting-doc.json` and CLI JSON output (`status`, `list --no-sync`, `transcript`, `doc`, `actions`). Crashing or closing a TUI pane never interrupts recording, restricted meetings stay excluded, and untrusted text is stripped of ANSI escapes and Unicode bidi overrides before rendering.

## Quick start

```bash
cd tooling/minutes-tui && npm install
npm run demo          # Interactive demo (or `npm start` for real local meetings)
minutes room --doc    # Multi-pane live room in Rex or herdr
```

## Honest boundaries

- `minutes-tui` is a Labs package requiring Node 24+; core recording and CLI commands remain standalone Rust binaries.
- If you want capture bundled directly inside a Linux PipeWire TUI, consider Linux-native tools like `omascribe`. If you prefer a graphical desktop window, use the Minutes desktop app.

## Related

- [AI meeting notes with human approval](/resources/ai-meeting-notes-with-human-approval)
- [Voice AI assistant for meetings](/resources/voice-ai-assistant-for-meetings)
- [Best meeting tools for Claude Code and Codex](/resources/best-meeting-tools-for-claude-code-and-codex)
