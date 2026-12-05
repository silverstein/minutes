# Workflow: Pre-Call Brief & Post-Call Follow-Up

## 1. Pre-call briefing (5 minutes before a meeting)

Given the meeting topic and attendee names:

1. Call `get_person_profile` for each external or key attendee.
2. Call `find_open_actions` for each attendee and for the meeting owner.
3. Call `find_decisions` and `search_meetings` for the primary topic.
4. Produce a concise brief (under 20 lines) with three sections:
   - **Open commitments** (owner, task, due date, cited meeting)
   - **Recent decisions & tensions** (decision text, date, cited meeting)
   - **Suggested questions to verify** (grounded in prior context)

If a live Minutes meeting doc is active, you can also seed local memory directly
from the terminal:

```bash
minutes doc prep --topic "<topic>" --person "<attendee>"
```

## 2. Post-call follow-up (after a meeting is saved)

Given the newly saved meeting path:

1. Call `get_meeting` on the saved path to inspect `decisions`, `action_items`,
   and the transcript.
2. Cross-check new `decisions` against `find_decisions` for the same topic to
   surface potential contradictions or reversals.
3. Cross-check `action_items` against `find_open_actions` to avoid duplicate
   follow-ups.
4. Draft (do NOT send):
   - A 5-bullet recap with cited decisions and owners.
   - Proposed follow-up messages or ticket updates.
5. Pause at the human-in-the-loop approval gate before executing any external
   send or write action.
