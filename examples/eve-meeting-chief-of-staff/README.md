# Minutes × Vercel Eve — Meeting Chief-of-Staff Template

A filesystem-first agent workspace template showing how to connect
[Minutes](https://useminutes.app) conversation memory (`minutes-sdk` + `minutes-mcp`)
to a [Vercel Eve](https://github.com/vercel/eve) or [Vercel AI SDK](https://sdk.vercel.ai)
durable agent workflow with human-in-the-loop approvals.

> **Reference template:** Like the other adapters under `examples/`, this is a
> runnable starting point meant to be copied and adapted to your workspace —
> not a hosted service or runtime dependency inside Minutes.

## Architecture

```text
~/meetings/*.md  (local markdown + YAML frontmatter)
        │
        ▼
  minutes-sdk  ──► createMinutesToolDefinitions({ dir, includeRestricted: false })
        │                 │
        │                 ├─► list_meetings / search_meetings / get_meeting
        │                 ├─► find_open_actions / find_decisions / get_person_profile
        │                 └─► Policy-enforced corpus lease (restricted files excluded by default)
        ▼
  Eve / AI SDK Agent
        │  reads AGENT.md + policies/privacy.md + workflows/post-meeting-brief.md
        │
        ▼
  Human Approval Gate (HITL)
        │  proposes follow-up emails, Linear/Jira tickets, or Slack recaps
        │  NEVER sends external messages or mutates meeting files without approval
```

## Workspace layout

- [`AGENT.md`](./AGENT.md) — Role instructions, operating loop, and citation rules.
- [`policies/privacy.md`](./policies/privacy.md) — Non-negotiable sensitivity and approval guardrails (`sensitivity: restricted` exclusion, no silent rewrites, explicit HITL before side effects).
- [`workflows/post-meeting-brief.md`](./workflows/post-meeting-brief.md) — Repeatable pre-call dossier and post-call follow-up procedure.
- [`tools/minutes.ts`](./tools/minutes.ts) — Ready-to-wire TypeScript tool module using `createMinutesToolDefinitions` from `minutes-sdk` (with a zero-glue adapter snippet for Vercel AI SDK `tool()` + `jsonSchema()`).

## Quick start (local dry-run)

```bash
# 1. Generate a local demo corpus if you don't want to point at ~/meetings yet
npx minutes-mcp --demo

# 2. Point the template at the demo corpus (or omit for ~/meetings)
export MEETINGS_DIR="$HOME/.minutes/demo"

# 3. Inspect the generated toolset with tsx (from your app or this repo)
npx tsx -e '
  import { minutesTools } from "./examples/eve-meeting-chief-of-staff/tools/minutes.ts";
  const recent = await minutesTools.list_meetings.execute({ limit: 5 });
  console.log(JSON.stringify(recent, null, 2));
'
```

## Pairing with MCP (`minutes-mcp`)

If your Eve workspace or coding agent already connects to MCP servers, you can
also attach `minutes-mcp` directly alongside `tools/minutes.ts`:

```json
{
  "mcpServers": {
    "minutes": {
      "command": "npx",
      "args": ["-y", "minutes-mcp"]
    }
  }
}
```
