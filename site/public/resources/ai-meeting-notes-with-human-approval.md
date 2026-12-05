# AI meeting notes with human approval and citations

Last reviewed: 2026-12-05

Silent AI rewrites corrupt meeting memory when a hypothetical remark or misattributed speaker gets logged as a firm decision. Minutes uses a revisioned, section-owned Live Meeting Doc (`minutes doc`) so agents propose with provenance citations and only you approve what becomes canonical.

## Six-section ownership contract

- **`notes`** (User only) — agents may never write or edit your notes; mirrored to `current-notes.md`.
- **`agenda`** (User items, agent status) — you own item wording; allowlisted agents may only update status (`open`, `covered`, `skipped`) with citations.
- **`outline`** (Allowlisted agents) — replaced atomically at a matching section revision.
- **`advice`** (Allowlisted agents) — append-only expiring copilot cards (e.g., contradiction alerts), bounded to 32 cards.
- **`questions`** (Agent proposes, user accepts/dismisses) — open questions backed by citations.
- **`decisions`** (Agent proposes, user accepts/dismisses) — draft decisions stay unpromoted until you accept them (`minutes doc accept` or `a` in `minutes-tui`).

## Guardrails enforced in `minutes-core`

1. **Allowlist grants** in `~/.minutes/agents.allow` per section scope (`live_doc.outline`, `live_doc.decisions`, etc.).
2. **Mandatory citations** (`transcript_final:<id>`, `meeting_artifact:<id>`, `user_statement:<id>`, `prep_artifact:<id>`, `calendar_context:<id>`).
3. **SHA-256 projection integrity** — direct agent edits to the projected `meeting-doc.md` are detected and overwritten on the next projection.
4. **Post-call freeze** — `minutes doc freeze` locks agent sections while letting you continue adding notes and accepting/dismissing proposals.

## When an alternative wins

If you want multi-user real-time collaborative editing inside a hosted web notepad (like Granola or Notion), a hosted workspace is smoother for shared editing. Minutes is designed for local-first inspectable Markdown memory with strict human approval gates.

## Related

- [Terminal meeting cockpit and live notes](/resources/terminal-meeting-cockpit-and-live-notes)
- [Voice AI assistant for meetings](/resources/voice-ai-assistant-for-meetings)
- [Best MCP meeting memory tools](/resources/best-mcp-meeting-memory-tools)
