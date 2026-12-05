# Voice AI assistant for meetings and local meeting memory

Last reviewed: 2026-12-05

Minutes Voice Live lets you talk directly to your local Markdown meeting memory, calendar, and Live Meeting Doc from `minutes talk` or the protected Desktop Voice HUD, powered by Gemini 4 Live with explicit opt-in consent and host-reviewed actions.

## Key capabilities

- **Gemini 4 Live (`minimal` and async thinking):** Defaults to `gemini-4-live` with `thinking_level = "minimal"` for fast snap turns, or `low` / `medium` / `high` for native async reasoning with non-blocking tools. Legacy `gemini-3.8-live` and `gemini-3.8-live-extended-thinking` remain supported.
- **Protected Desktop Voice HUD & Settings:** Launch from the menu bar, header button, or global shortcut. Keychain hydration and WebSocket setup run off the main thread; the HUD stays screen-share protected and keeps startup errors visible until dismissed.
- **Live Meeting Doc tools:** Read the live Meeting Doc directly; notes, agenda additions, and decision updates stage behind local host review.
- **Reviewed local-agent handoff:** Optional handoff to your local coding agent (`claude` / `codex`) with bounded dialogue + shared evidence and explicit host approval (rejected, expired, or replaced proposals send immediate context updates to the model).

## Exact privacy boundaries

- **Local by default:** Recording, transcription, and Markdown storage in `~/meetings/` stay on your machine whether Voice Live is enabled or off.
- **Opt-in cloud voice:** Voice Live is off until you accept first-run consent and configure your Gemini API key. During an active Voice session, microphone audio and authorized tool answers are sent to Google's Gemini Live API.
- **Restricted meetings excluded:** Restricted meetings never leave disk through Voice Live tools.

## When a 100% offline stack wins

If policy prohibits any cloud voice/LLM traffic, leave Voice Live off and pair Minutes' local capture and on-device transcription with Ollama or an offline RAG interface reading the same `~/meetings/` Markdown files.

## Related

- [Terminal meeting cockpit and live notes](/resources/terminal-meeting-cockpit-and-live-notes)
- [AI meeting notes with human approval](/resources/ai-meeting-notes-with-human-approval)
- [Minutes security model](/security)
