# Minutes in Rex

[Rex](https://www.superlogical.com/rex) is a terminal and multiplexer from
Superlogical. From Minutes 0.35.1, `minutes record`, `minutes live` and
`minutes process` report what they are doing to Rex, so you can see that a
recording is still running, or that processing finished, without switching to
its pane.

There is nothing to set up. Run Minutes in a Rex pane and Rex picks up the
reports.

## What Rex shows

Minutes uses Rex's [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status)
(OSC 7501). Rex shows the status as a spinner or status symbol on tabs you are
not looking at, in the tab's hover card, and in the session picker and command
palette. On the Mac, the setting is **Show activity in tabs** under
**Settings > Notifications > Program Activity**.

| Command | While it runs | When it ends |
|---|---|---|
| `minutes record` | "Waiting for consent confirmation" (needs attention) while the consent prompt is open, then "Recording", which becomes "Recording · 12 min" and updates once a minute. A quick-thought recording shows "Recording a memo". After you stop it: "Saving recording" | "Recording saved; processing in the background", or "Recording failed" |
| `minutes live` | "Live transcript", then "Live transcript · 12 min"; "Finishing live transcript" after you stop it | "Live transcript saved", or "Live transcript failed" |
| `minutes process` | "Processing", then each step: "Transcribing", "Identifying speakers", "Summarizing", "Saving" | "Processed", or "Processing failed" |

The running and waiting states clear when the command exits. Saved and failed
stay after it exits, so a tab you were not watching still tells you how it
ended.

The messages are always the generic ones above. Minutes never puts a meeting
title, a participant's name or transcript text in a status report, so nothing
private shows up on a tab, in a hover card or on another device attached to
the same Rex session.

`minutes record` finishes processing in the background after it stops, so its
pane ends at "Recording saved; processing in the background". To watch each
processing step, run `minutes process <file>` in a pane instead.

## Turning it off

```toml
# ~/.config/minutes/config.toml
[workspace]
program_status = "off"
```

Minutes only sends reports when its error output is a terminal. Piping or
redirecting it, as scripts do, sends nothing, and so does `TERM=dumb`. On
Windows, Minutes reports only inside Rex or Windows Terminal. Terminals that do
not support the protocol ignore it. See
[configuration](../configuration.md) for the full setting.

## A meeting layout

A layout that works well: Minutes capturing in one pane and your agent in the
pane beside it. Pick the capture command by where the other people are.

For a call (Zoom, Meet, Teams), capture both sides:

```bash
rex split -- minutes record --call
```

`minutes live` listens to one input device, your microphone unless you pass
`--device`, so on headphones it only hears you. `minutes record --call` also
records the call audio, and it keeps a live transcript while it records unless
`live_transcript.recording_sidecar` is off. Call audio needs a system-audio
route on your Mac; see [multi-source capture](../architecture/multi-source-capture.md).

For people in the same room, the microphone is enough:

```bash
rex split -- minutes live
```

Either way, ask your agent in the original pane to read the transcript when
you want help:

```bash
minutes transcript --status
minutes transcript --since 2m --include-current
```

Switch to another tab and the Minutes tab keeps showing "Recording · N min" or
"Live transcript · N min", so you can see it is still running. Stop it with
`minutes stop`. See [live assistance](../live-assistance.md) for how agents
read the live transcript and what they may and may not do with it.

## Meeting room and live meeting doc

`minutes room` opens a ready-made layout in Rex (or herdr) with a live
transcript pane (`minutes transcript --follow`) beside your configured agent
pane, without starting or resuming capture inside the workspace panes:

```bash
minutes room --host rex --doc
```

Pass `--doc` to add a live `minutes doc watch` pane beneath the transcript
pane. To let Rex auto-resume read-only transcript and meeting-doc view panes
after a restart, print the opt-in `init.lua` trust snippet with:

```bash
minutes room --print-resume-rule
```

## What is planned

[RFC 0008](../rfcs/0008-live-meeting-doc-and-workspace-hosts.md) tracks the
remaining workspace-host slices: MCP tools for the live meeting doc, automatic
capture-lifecycle doc creation and post-meeting linking, Kitty graphics strips
in `minutes doc watch`, and generated views.
