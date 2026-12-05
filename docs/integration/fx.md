# Using Minutes with Vercel Labs `fx`

[`vercel-labs/fx`](https://github.com/vercel-labs/fx) is a lightweight native Zig coding-agent CLI with fast startup, lazy-loaded MCP tools, and built-in fail-closed permissions. Minutes works with `fx` across three workflows:

1. **Meeting memory inside `fx` (MCP)** — `fx` lazy-loads MCP tool schemas, so Minutes' 34 tools add zero base prompt overhead until you ask about a meeting.
2. **Meeting room agent pane (`minutes room --doc --agent fx`)** — open a live transcript pane and live Meeting Doc pane beside `fx` in Rex or herdr.
3. **Summarization & Voice Live delegation (`agent_command = "fx"`)** — run non-interactive summarization or approved Voice Live `ask_agent` turns through `fx ask --no-save`.

---

## 1. Connect Minutes MCP to `fx`

Add `minutes` to `~/.fx/mcp.json`:

```json
{
  "mcpServers": {
    "minutes": {
      "command": "npx",
      "args": ["minutes-mcp"]
    }
  }
}
```

Verify the connection:

```bash
fx mcp list
fx mcp show minutes
```

Restricted meetings remain excluded by default — `minutes-mcp` enforces the exact same local corpus policy for `fx` as for Claude Code, Codex, and OpenCode.

---

## 2. Launch a live meeting room with `fx`

```bash
minutes room --doc --agent fx
```

Minutes opens a read-only live transcript pane (`minutes transcript --follow`), a live Meeting Doc watch pane (`minutes doc watch`), and an `fx` pane started inside Minutes' managed room context directory (which includes `AGENTS.md`). Recording stays outside workspace panes, and Minutes never types into your `fx` session.

To let `fx` propose Meeting Doc updates (for example outline bullets or cited decisions/questions that wait for your `minutes doc accept` / `minutes-tui` approval), add a scoped grant to `~/.minutes/agents.allow`:

```text
fx: live_doc.outline, live_doc.questions, live_doc.decisions
```

---

## 3. Use `fx` for local summarization and Voice Live delegation

In `~/.config/minutes/config.toml`:

```toml
[summarization]
engine = "agent"
agent_command = "fx"
```

Minutes invokes `fx` as `fx ask --no-save` with the prompt on `stdin` and **never** passes `--full-access` or `--yolo`, so `fx`'s fail-closed permission engine keeps untrusted transcripts from triggering write or shell actions, and one-off summarization turns do not clutter your saved `fx` sessions.

Minutes checks `PATH` as well as `~/.fx/bin`, `~/.local/bin`, `/opt/homebrew/bin`, and `/usr/local/bin` when resolving `fx` from the desktop app.
