# `minutes-tui` (Labs Cockpit Prototype)

An interactive, immediate-mode terminal cockpit for [Minutes](https://github.com/silverstein/minutes), built with [`vercel-labs/tui`](https://github.com/vercel-labs/tui).

## Design Principles

- **Strictly failure-isolated from capture (RFC 0004 / RFC 0008):** `minutes-tui` only reads `~/.minutes/live-doc/meeting-doc.json` and calls existing `minutes` CLI subcommands (`status`, `list --no-sync`, `transcript`, `doc`, `actions`). It never touches audio capture, WAV buffers, or the Rust workspace.
- **Restricted-meeting safe:** Never passes `--include-restricted` to `minutes list`.
- **Untrusted-text safe:** Strips ANSI escape sequences, C0/C1 controls, and Unicode bidirectional override characters before rendering.
- **Zero impact on core release builds:** Lives completely standalone under `tooling/minutes-tui/`.

## Quick Start

Requires Node.js 24+ (uses built-in `--experimental-strip-types`).

```bash
cd tooling/minutes-tui
npm install

# Launch connected to your real local Minutes data + live meeting doc
npm start

# Launch interactive demo (live transcript, Braille waveform, proposals, archive, pulse chart)
npm run demo

# Launch streaming contradiction-catch demo (press Space to step through live beats)
npm run demo:stream

# Render the 1920x1080 30fps H.264 demo video (requires Google Chrome + ffmpeg)
npm run video -- ~/Desktop/minutes-cockpit-demo.mp4
```

You can override the `minutes` binary path with `MINUTES_BIN=/path/to/minutes`.

## Views & Keybindings

| Key | Action |
| --- | --- |
| `1` – `4` | Switch tabs: **Live Cockpit** · **Meetings** · **Meeting Doc** · **Pulse & Actions** (or click tabs with the mouse) |
| `Ctrl+K` | Open **Command Palette** (fuzzy-filter and run any cockpit action) |
| `Tab` | Cycle focus between panes |
| `/` | Jump to Meetings tab and fuzzy-filter meetings (`Esc` or `↓` to browse) |
| `n` / `g` | Open modal to append a user note (`minutes doc note`) or agenda item (`minutes doc add-agenda`) |
| `a` / `d` | Accept or dismiss the highlighted agent-proposed decision or question |
| `c` | Copy rendered Meeting Doc markdown (or selected meeting path) via OSC 52 clipboard |
| `Space` | Advance next live story beat (in `--demo-stream` mode) |
| `r` | Refresh live state immediately (also auto-polls every 2s) |
| `m` | Toggle between **Live** and **Demo** data sources |
| `q` / `Ctrl+C` | Quit |

## Testing

Headless UI tests run directly against `vercel-labs/tui`'s `createTestApp`:

```bash
npm test
```

## Optional: Native Binary via `scriptc`

`package.json` includes `scriptc` for compiling a standalone native binary (`npm run build` → `dist/minutes-tui`). If npm's `allowScripts` blocks `scriptc`'s native postinstall script, allow it first or run directly on Node 24 via `npm start`.
