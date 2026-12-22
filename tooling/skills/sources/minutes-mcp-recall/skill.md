---
name: minutes-mcp-recall
description: Route meeting-recall questions to the right Minutes MCP tool.
triggers:
  - what did we say about
  - find that meeting about
  - get the full transcript
  - what do I still owe
  - who owes me
  - what is my history with
  - research across my meetings
user_invocable: true
metadata:
  display_name: Minutes MCP Recall
  short_description: Route meeting-recall questions to the right Minutes MCP tool.
  default_prompt: Use Minutes MCP Recall to choose the smallest read-only Minutes MCP tool for this question.
  site_category: Search
  site_example: /minutes-mcp-recall what did we discuss about pricing?
  site_best_for: Route a meeting-memory question to the smallest useful read-only MCP tool.
assets:
  scripts: []
  templates: []
  references:
    - references/tool-map.md
output:
  claude:
    path: .claude/plugins/minutes/skills/minutes-mcp-recall/SKILL.md
  codex:
    path: .agents/skills/minutes/minutes-mcp-recall/SKILL.md
tests:
  golden: true
  lint_commands: true
---

# /minutes-mcp-recall

Route a meeting-memory question to the smallest useful Minutes MCP tool. This
skill is tool-name-oriented for MCP hosts such as OpenClaw, Hermes-agent, and
other MCP clients. Use `minutes-search` instead when the host only has CLI or
shell access.

Read [the complete tool map](references/tool-map.md) only when the decision
table does not cover the request.

## Decision table

| User is asking... | Call |
|---|---|
| "What did we say about X?" or "Find that meeting about Y." | `search_meetings` |
| "What is the full transcript of this specific meeting?" | `get_meeting` after finding its id or date with `list_meetings` or `search_meetings` |
| About what is happening right now, mid-call | `read_live_transcript` with a cursor or time window |
| "What do I still owe?" or "Who owes me?" | `track_commitments` |
| "What is my history with this person?" | `get_person_profile` or `relationship_map` |
| "Have I contradicted myself?" or "Which decisions are stale?" | `consistency_report` |
| "Lint my Markdown wiki citations against meeting truth." | `consistency_report` with `wiki_dir` |
| "Did Whisper mishear any names, prices, or commitments in this meeting?" | `get_acoustic_doubts` (read-only) |
| "Pull the exact audio clip around 01:25–01:45 to verify what was said." | `extract_audio_clip` (after `get_acoustic_doubts` or a known timestamp) |
| Broad research across many meetings | `research_topic` |

## Tool-name prefix by host

- OpenClaw and generic MCP clients use bare tool names such as
  `search_meetings`.
- Hermes-agent prefixes each tool with `mcp_minutes_`, so
  `search_meetings` becomes `mcp_minutes_search_meetings`.

Apply the same prefix rule to every tool in the decision table and tool map.

## Anti-patterns

- Do not call `get_meeting` speculatively to browse. It returns a full
  transcript. Use `search_meetings` or `list_meetings` first to find the right
  id or date and preserve context budget.
- Do not call `read_live_transcript` without a cursor after one is available.
  Replaying the whole transcript wastes tokens and duplicates content already
  in context.
- Do not call `extract_audio_clip` speculatively on wide ranges or before checking `get_acoustic_doubts`. Inspect doubted spans first so you clip only the short window that matters.
- Do not use capture, dictation, processing, annotation, or speaker-mutation
  tools for a recall question.
