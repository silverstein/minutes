# Workflow: Pre-Meeting Living War Room

Seed the active Minutes Live Doc before a call and surface cited open questions or draft decisions for 1-click human approval in the Minutes Desktop App or TUI.

## Prerequisites

Grant `eve` access in `~/.minutes/agents.allow`:

```text
eve: live_doc.advice, live_doc.questions, live_doc.decisions
```

## Steps

1. **Inspect active doc**: Call `get_meeting_doc()` to check the current session ID and section revisions (`advice.rev`, `questions.rev`, `decisions.rev`).
2. **Seed local memory**: Call `prep_meeting_doc({ topic, person, limit: 6 })`. `minutes-core` pulls unresolved decision conflicts, open commitments, and prior meetings while strictly excluding `sensitivity: restricted` meetings.
3. **Cross-check relationships**: Call `get_person_profile({ name })` and `find_decisions({ topic })` if additional context is needed.
4. **Propose cited questions or decisions**: Call `propose_meeting_doc_item({ section: "questions", expected_rev, text, citations: ["meeting:<file-stem>"] })`.
5. **Human-in-the-loop boundary**: Never edit user notes or saved meeting Markdown directly. Every proposal appears in the Minutes Desktop App (**Live Doc**) and TUI (`minutes room`) for explicit 1-click **Accept / Dismiss** and previewed promotion.
