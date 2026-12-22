---
name: minutes-setup
description: Guided first-time setup for Minutes — download whisper model, create directories, configure audio input. Use when the user says "set up minutes", "install minutes", "first time setup", "configure minutes", "get started with minutes", "how do I start using minutes", or when verify shows missing components.
triggers:
  - set up minutes
  - install minutes
  - first time setup
  - configure minutes
  - get started with minutes
  - how do I start using minutes
user_invocable: true
metadata:
  display_name: Minutes Setup
  short_description: Guided first-time setup for Minutes — download whisper model, create directories, configure audio input.
  default_prompt: Use Minutes Setup for this task.
  site_category: Capture
  site_example: /minutes-setup
  site_best_for: Walk a first-time user through getting Minutes ready to record.
assets:
  scripts: []
  templates: []
  references: []
output:
  claude:
    path: .claude/plugins/minutes/skills/minutes-setup/SKILL.md
  codex:
    path: .agents/skills/minutes/minutes-setup/SKILL.md
tests:
  golden: true
  lint_commands: true
---

# /minutes-setup

Walk the user through first-time Minutes setup, step by step.

## Setup steps

### 1. Check current state first

Run the verify skill's script to see what's already done:
```bash
bash "${CLAUDE_PLUGIN_ROOT}/skills/minutes-verify/scripts/verify-setup.sh"
```

Skip any steps that already pass.

### 2. Install Minutes (if missing)

Choose the install method that fits the user's machine:

- **macOS Desktop app (includes bundled CLI & native call capture):**
  ```bash
  brew install --cask silverstein/tap/minutes
  ```
- **Standalone CLI (macOS Homebrew or cross-platform Cargo):**
  ```bash
  brew install silverstein/tap/minutes
  # or:
  cargo install minutes-cli
  ```
- **MCP Server (for Claude Desktop, Codex, Cursor, OpenCode):**
  ```bash
  npx -y minutes-mcp
  ```

### 3. Download speech & optional audio models

Ask the user which Whisper quality level they want using AskUserQuestion:

| Model | Size | Speed | Quality | Best for |
|-------|------|-------|---------|----------|
| `tiny` | 75 MB | ~10x real-time | Low | Quick tests, short memos |
| `small` | 466 MB | ~4x real-time | Good | Daily meetings (recommended) |
| `medium` | 1.5 GB | ~2x real-time | Great | Important meetings, accents |
| `large-v3` | 3.1 GB | ~1x real-time | Best | Legal, medical, foreign language |

Then run:
```bash
minutes setup --model <chosen-model>
```

**Optional SOTA audio add-ons (ask if the user wants them):**
- **Offline speaker diarization (~34 MB):** `minutes setup --diarization`
- **Live 1.04s streaming diarization (`Sortformer v2.1-LL`, ~469 MB):** `minutes setup --diarization --model sortformer-ll`
- **Neural speech enhancement (`DeepFilterNet3-ONNX`, 8.6 MB, MIT):** `minutes setup --enhance`
- **Voiceprint-gated target speaker extraction (`MossFormer2-SS-16K` INT8, ~91 MB):** `minutes setup --enhance --model mossformer2-tse` (or `--enhance --model all`)

### 4. Create directories

```bash
mkdir -p ~/meetings/memos
```

### 5. Audio input & call capture

- **In-person conversations:** The built-in microphone works out of the box.
- **Zoom / Google Meet / Teams / Slack Huddles on macOS 14.2+:** Minutes captures both your microphone and system call audio **natively** via Core Audio Tap / ScreenCaptureKit (`minutes record --call` or the Desktop app) — no virtual audio driver needed. Grant Microphone and Screen/System Audio Recording permission when macOS prompts.
- **Optional fallback (older macOS or custom routing):** BlackHole 2ch (`brew install blackhole-2ch` + Multi-Output Device in Audio MIDI Setup). See `minutes-record/references/audio-devices.md` if needed.

### 6. Verify

Run verify again to confirm everything passes:
```bash
bash "${CLAUDE_PLUGIN_ROOT}/skills/minutes-verify/scripts/verify-setup.sh"
```

### 7. Test recording

```bash
minutes record --title "Test recording"
# Speak for 10-15 seconds
minutes stop
```

Check the output file exists in `~/meetings/` and has a transcript.

## Gotchas

- **First model download can be slow** — The `small` model is 466 MB. On slow connections, `tiny` is a good starting point (75 MB).
- **Use the Desktop Readiness Center for macOS TCC permissions** — Shell-context checks can disagree with the signed `Minutes.app` permission identity.
- **Voiceprint re-enrollment after v0.46.0** — If the user previously enrolled a Legacy CAM++ voiceprint before v0.46.0, run `minutes voice status` to check if it is flagged as stale (`v0.3`) and re-enroll cleanly under `v0.4`.
