import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

export interface CaptureStatus {
  recording: boolean;
  pid?: number;
  duration_secs?: number;
  live_transcript_active: boolean;
  session_id?: string;
  source?: string;
}

export interface TranscriptLine {
  ts: string;
  speaker?: string;
  text: string;
}

export interface Citation {
  event_id: string;
  source_kind: string;
}

export interface NoteEntry {
  id: string;
  created_at: string;
  elapsed?: string;
  text: string;
}

export interface AgendaItem {
  id: string;
  text: string;
  status: "open" | "covered" | "skipped" | string;
  updated_by?: string;
  citations?: Citation[];
}

export interface AdviceCard {
  id: string;
  text: string;
  author_agent: string;
  created_at: string;
  expires_at?: string;
  citations?: Citation[];
}

export interface ProposedItem {
  id: string;
  text: string;
  status: "proposed" | "accepted" | "dismissed" | string;
  proposed_by: string;
  proposed_at: string;
  decided_at?: string;
  citations?: Citation[];
}

export interface MeetingDoc {
  schema_version: number;
  session_id: string;
  title?: string;
  revision: number;
  frozen: boolean;
  created_at: string;
  updated_at: string;
  notes: { rev: number; entries: NoteEntry[] };
  agenda: { rev: number; items: AgendaItem[] };
  outline: { rev: number; body: string; updated_by?: string; updated_at?: string; citations?: Citation[] };
  advice: { rev: number; cards: AdviceCard[] };
  questions: { rev: number; items: ProposedItem[] };
  decisions: { rev: number; items: ProposedItem[] };
}

export interface MeetingSummary {
  path: string;
  title: string;
  date: string;
  content_type: string;
  snippet?: string;
}

export interface PendingProposal {
  section: "decisions" | "questions";
  item: ProposedItem;
}

export interface ActionResult {
  ok: boolean;
  message: string;
}

export interface MinutesDataSource {
  readonly mode: "live" | "demo";
  loadStatus(): CaptureStatus;
  loadMeetings(limit?: number): MeetingSummary[];
  readMeetingMarkdown(path: string): string;
  loadLiveDoc(): MeetingDoc | null;
  loadTranscriptTail(maxLines?: number): TranscriptLine[];
  addDocNote(text: string): ActionResult;
  addDocAgenda(text: string): ActionResult;
  decideDocProposal(
    section: "questions" | "decisions",
    itemId: string,
    action: "accept" | "dismiss",
  ): ActionResult;
}

const ANSI_ESCAPE_RE = /\x1B(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1B]*(?:\x07|\x1B\\)|[@-Z\\-_])/g;
const BIDI_AND_CONTROL_RE = /[\x00-\x08\x0B-\x1F\x7F-\x9F\u061C\u200E\u200F\u202A-\u202E\u2066-\u2069]/g;

/** Strip ANSI escape sequences, bidi overrides, and non-newline control bytes. */
export function sanitizeTerminalText(raw: string): string {
  return raw.replace(ANSI_ESCAPE_RE, "").replace(BIDI_AND_CONTROL_RE, "");
}

/** Single-line variant that also collapses newlines and tabs to spaces. */
export function sanitizeLine(raw: string): string {
  return sanitizeTerminalText(raw).replace(/[\r\n\t]+/g, " ").trim();
}

export function extractJsonPayload<T>(raw: string): T | null {
  const trimmed = raw.trim();
  if (!trimmed) {
    return null;
  }
  try {
    return JSON.parse(trimmed) as T;
  } catch {
    // Some CLI subcommands may emit leading status lines before the JSON block.
    const arrIdx = trimmed.indexOf("[");
    const objIdx = trimmed.indexOf("{");
    const start =
      arrIdx >= 0 && objIdx >= 0
        ? Math.min(arrIdx, objIdx)
        : arrIdx >= 0
          ? arrIdx
          : objIdx;
    if (start < 0) {
      return null;
    }
    try {
      return JSON.parse(trimmed.slice(start)) as T;
    } catch {
      return null;
    }
  }
}

export function agendaProgress(doc: MeetingDoc | null): {
  covered: number;
  skipped: number;
  total: number;
  ratio: number;
} {
  if (!doc || !doc.agenda?.items?.length) {
    return { covered: 0, skipped: 0, total: 0, ratio: 0 };
  }
  const items = doc.agenda.items;
  const covered = items.filter((item) => item.status === "covered").length;
  const skipped = items.filter((item) => item.status === "skipped").length;
  const done = covered + skipped;
  return {
    covered,
    skipped,
    total: items.length,
    ratio: items.length > 0 ? done / items.length : 0,
  };
}

export function pendingProposals(doc: MeetingDoc | null): PendingProposal[] {
  if (!doc) {
    return [];
  }
  const out: PendingProposal[] = [];
  for (const item of doc.decisions?.items ?? []) {
    if (item.status === "proposed") {
      out.push({ section: "decisions", item });
    }
  }
  for (const item of doc.questions?.items ?? []) {
    if (item.status === "proposed") {
      out.push({ section: "questions", item });
    }
  }
  return out;
}

export function formatShortDate(iso: string): string {
  if (!iso) {
    return "---- -- --";
  }
  const match = iso.match(/^(\d{4}-\d{2}-\d{2})/);
  return match ? match[1] : sanitizeLine(iso).slice(0, 10);
}

export function renderMeetingDocMarkdown(doc: MeetingDoc): string {
  const sections: string[] = [];
  const title = sanitizeLine(doc.title || doc.session_id || "Live Meeting Doc");
  const statusTag = doc.frozen ? "FROZEN" : `REV ${doc.revision}`;
  sections.push(`# ${title}`);
  sections.push(`> Session \`${sanitizeLine(doc.session_id)}\` · **${statusTag}**`);

  // Agenda
  if (doc.agenda?.items?.length) {
    const progress = agendaProgress(doc);
    sections.push(`## Agenda (${progress.covered}/${progress.total} covered)`);
    for (const item of doc.agenda.items) {
      const box =
        item.status === "covered"
          ? "[x]"
          : item.status === "skipped"
            ? "[-]"
            : "[ ]";
      const suffix = item.status === "skipped" ? " *(skipped)*" : "";
      sections.push(`- ${box} ${sanitizeLine(item.text)}${suffix}`);
    }
  }

  // Live Outline
  if (doc.outline?.body?.trim()) {
    sections.push("## Live Outline");
    sections.push(sanitizeTerminalText(doc.outline.body.trim()));
  }

  // Advice Cards
  const activeAdvice = (doc.advice?.cards ?? []).filter((card) => {
    if (!card.expires_at) return true;
    const exp = Date.parse(card.expires_at);
    return Number.isNaN(exp) || exp > Date.now();
  });
  if (activeAdvice.length) {
    sections.push("## Live Advice");
    for (const card of activeAdvice) {
      sections.push(
        `- **${sanitizeLine(card.author_agent)}:** ${sanitizeLine(card.text)}`,
      );
    }
  }

  // Decisions
  const visibleDecisions = (doc.decisions?.items ?? []).filter(
    (item) => item.status !== "dismissed",
  );
  if (visibleDecisions.length) {
    sections.push("## Decisions");
    for (const item of visibleDecisions) {
      const badge = item.status === "accepted" ? "**[ACCEPTED]**" : "_[DRAFT]_";
      sections.push(
        `- ${badge} ${sanitizeLine(item.text)} *(by ${sanitizeLine(item.proposed_by)})*`,
      );
    }
  }

  // Open Questions
  const visibleQuestions = (doc.questions?.items ?? []).filter(
    (item) => item.status !== "dismissed",
  );
  if (visibleQuestions.length) {
    sections.push("## Open Questions");
    for (const item of visibleQuestions) {
      const badge = item.status === "accepted" ? "**[TRACKED]**" : "_[PROPOSED]_";
      sections.push(
        `- ${badge} ${sanitizeLine(item.text)} *(by ${sanitizeLine(item.proposed_by)})*`,
      );
    }
  }

  // User Notes
  sections.push("## Your Notes");
  if (doc.notes?.entries?.length) {
    for (const entry of doc.notes.entries) {
      const stamp = entry.elapsed ? `\`${sanitizeLine(entry.elapsed)}\` ` : "";
      sections.push(`- ${stamp}${sanitizeLine(entry.text)}`);
    }
  } else {
    sections.push("_No notes yet. Press `n` to capture one._");
  }

  return sections.join("\n\n");
}

function stripFrontmatter(markdown: string): string {
  const clean = sanitizeTerminalText(markdown);
  if (!clean.startsWith("---\n")) {
    return clean;
  }
  const endIdx = clean.indexOf("\n---\n", 4);
  if (endIdx < 0) {
    return clean;
  }
  return clean.slice(endIdx + 5).trimStart();
}

export class CliMinutesDataSource implements MinutesDataSource {
  readonly mode = "live" as const;
  private readonly bin: string;
  private readonly docPath: string;

  constructor(options?: { bin?: string; docPath?: string }) {
    this.bin = options?.bin || process.env.MINUTES_BIN || "minutes";
    this.docPath =
      options?.docPath ||
      join(homedir(), ".minutes", "live-doc", "meeting-doc.json");
  }

  private runCli(args: string[], timeoutMs = 2500): { ok: boolean; stdout: string; error?: string } {
    try {
      const stdout = execFileSync(this.bin, args, {
        encoding: "utf8",
        timeout: timeoutMs,
        stdio: ["ignore", "pipe", "pipe"],
      });
      return { ok: true, stdout };
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      return { ok: false, stdout: "", error: sanitizeLine(message) };
    }
  }

  loadStatus(): CaptureStatus {
    const statusRes = this.runCli(["status"], 1500);
    const parsedStatus = statusRes.ok
      ? extractJsonPayload<Record<string, unknown>>(statusRes.stdout)
      : null;

    const txRes = this.runCli(["transcript", "--status", "--format", "json"], 1500);
    const parsedTx = txRes.ok
      ? extractJsonPayload<Record<string, unknown>>(txRes.stdout)
      : null;

    return {
      recording: Boolean(parsedStatus?.recording),
      pid: typeof parsedStatus?.pid === "number" ? parsedStatus.pid : undefined,
      duration_secs:
        typeof parsedStatus?.duration_secs === "number"
          ? parsedStatus.duration_secs
          : undefined,
      live_transcript_active: Boolean(parsedTx?.active),
      session_id:
        typeof parsedTx?.session_id === "string"
          ? sanitizeLine(parsedTx.session_id)
          : undefined,
      source:
        typeof parsedTx?.source === "string"
          ? sanitizeLine(parsedTx.source)
          : undefined,
    };
  }

  loadMeetings(limit = 40): MeetingSummary[] {
    // Always pass --no-sync and never pass --include-restricted so restricted
    // meetings remain excluded and listing stays fast and read-only.
    const res = this.runCli(["list", "--limit", String(limit), "--no-sync"], 3500);
    if (!res.ok) {
      return [];
    }
    const items = extractJsonPayload<Array<Record<string, unknown>>>(res.stdout);
    if (!Array.isArray(items)) {
      return [];
    }
    return items
      .filter((item) => typeof item.path === "string" && typeof item.title === "string")
      .map((item) => ({
        path: String(item.path),
        title: sanitizeLine(String(item.title)),
        date: typeof item.date === "string" ? item.date : "",
        content_type:
          typeof item.content_type === "string"
            ? sanitizeLine(item.content_type)
            : "meeting",
        snippet:
          typeof item.snippet === "string" ? sanitizeLine(item.snippet) : undefined,
      }));
  }

  readMeetingMarkdown(path: string): string {
    try {
      if (!path || !existsSync(path)) {
        return "_Meeting file not found on disk._";
      }
      const raw = readFileSync(path, "utf8");
      // Cap at 64 KiB for instant rendering even on multi-hour transcripts.
      const bounded =
        raw.length > 65536
          ? `${raw.slice(0, 65536)}\n\n---\n_Preview truncated at 64 KiB._`
          : raw;
      return stripFrontmatter(bounded);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      return `_Unable to read meeting file: ${sanitizeLine(msg)}_`;
    }
  }

  loadLiveDoc(): MeetingDoc | null {
    // Fast path: read the canonical JSON store directly if present.
    try {
      if (existsSync(this.docPath)) {
        const raw = readFileSync(this.docPath, "utf8");
        const parsed = JSON.parse(raw) as MeetingDoc;
        if (parsed && typeof parsed.session_id === "string") {
          return parsed;
        }
      }
    } catch {
      // Fall through to CLI query.
    }

    const res = this.runCli(["doc", "show", "--format", "json"], 1500);
    if (!res.ok) {
      return null;
    }
    return extractJsonPayload<MeetingDoc>(res.stdout);
  }

  loadTranscriptTail(maxLines = 40): TranscriptLine[] {
    const res = this.runCli(
      ["transcript", "--since", "60m", "--format", "json"],
      2000,
    );
    if (!res.ok) {
      return [];
    }
    const payload = extractJsonPayload<unknown>(res.stdout);
    const rawLines = Array.isArray(payload)
      ? payload
      : payload &&
          typeof payload === "object" &&
          Array.isArray((payload as { lines?: unknown[] }).lines)
        ? (payload as { lines: unknown[] }).lines
        : [];

    const parsed: TranscriptLine[] = [];
    for (const entry of rawLines) {
      if (!entry || typeof entry !== "object") continue;
      const obj = entry as Record<string, unknown>;
      const textVal =
        typeof obj.text === "string"
          ? obj.text
          : typeof obj.line === "string"
            ? obj.line
            : "";
      if (!textVal.trim()) continue;
      const tsRaw =
        typeof obj.ts === "string"
          ? obj.ts
          : typeof obj.timestamp === "string"
            ? obj.timestamp
            : typeof obj.elapsed === "string"
              ? obj.elapsed
              : "";
      const speakerRaw =
        typeof obj.speaker === "string" ? sanitizeLine(obj.speaker) : undefined;
      parsed.push({
        ts: sanitizeLine(tsRaw),
        speaker: speakerRaw || undefined,
        text: sanitizeLine(textVal),
      });
    }
    return parsed.slice(-maxLines);
  }

  addDocNote(text: string): ActionResult {
    const cleaned = sanitizeLine(text);
    if (!cleaned) {
      return { ok: false, message: "Note text cannot be empty." };
    }
    const res = this.runCli(["doc", "note", cleaned], 2500);
    return res.ok
      ? { ok: true, message: "Added note to live meeting doc." }
      : { ok: false, message: res.error || "Failed to add note." };
  }

  addDocAgenda(text: string): ActionResult {
    const cleaned = sanitizeLine(text);
    if (!cleaned) {
      return { ok: false, message: "Agenda item cannot be empty." };
    }
    const res = this.runCli(["doc", "add-agenda", cleaned], 2500);
    return res.ok
      ? { ok: true, message: "Added agenda item to live meeting doc." }
      : { ok: false, message: res.error || "Failed to add agenda item." };
  }

  decideDocProposal(
    section: "questions" | "decisions",
    itemId: string,
    action: "accept" | "dismiss",
  ): ActionResult {
    const res = this.runCli(
      ["doc", action, "--section", section, "--item", itemId],
      2500,
    );
    return res.ok
      ? {
          ok: true,
          message: `${action === "accept" ? "Accepted" : "Dismissed"} ${section.slice(0, -1)} ${itemId}.`,
        }
      : { ok: false, message: res.error || `Failed to ${action} ${itemId}.` };
  }
}

/** Deterministic in-memory demo source for `--demo` mode and headless tests. */
export function createDemoDataSource(): MinutesDataSource {
  let noteCounter = 3;
  let agendaCounter = 6;

  const doc: MeetingDoc = {
    schema_version: 1,
    session_id: "live-2026-12-04-cockpit-sync",
    title: "Minutes v0.36 Architecture & Terminal Cockpit Sync",
    revision: 7,
    frozen: false,
    created_at: "2026-12-04T18:30:00Z",
    updated_at: "2026-12-04T18:47:12Z",
    notes: {
      rev: 2,
      entries: [
        {
          id: "n1",
          created_at: "2026-12-04T18:34:10Z",
          elapsed: "04:10",
          text: "Keep capture failure-isolated: terminal cockpit reads CLI/JSON only.",
        },
        {
          id: "n2",
          created_at: "2026-12-04T18:41:22Z",
          elapsed: "11:22",
          text: "Try vercel-labs/tui in tooling/minutes-tui/ as a Labs prototype first.",
        },
      ],
    },
    agenda: {
      rev: 4,
      items: [
        { id: "a1", text: "Ship v0.35.2 desktop + CLI patch release", status: "covered" },
        { id: "a2", text: "Review Gemini 4 Live latency (~0.39s minimal mode)", status: "covered" },
        { id: "a3", text: "Live Meeting Doc watch + Rex room workflow", status: "covered" },
        { id: "a4", text: "Evaluate vercel-labs/tui interactive cockpit", status: "open" },
        { id: "a5", text: "Confirm Q1 travel testing checklist", status: "open" },
      ],
    },
    outline: {
      rev: 3,
      updated_by: "claude-room",
      updated_at: "2026-12-04T18:46:50Z",
      body: [
        "- **Voice Live on Gemini 4:** `minimal` thinking hits ~390ms snap responses while keeping tool execution non-blocking.",
        "- **Meeting Doc Loop:** Agents propose decisions/questions with citations; host accepts or dismisses in one keystroke.",
        "- **Terminal Cockpit:** Immediate-mode `vercel-labs/tui` prototype adds mouse, live markdown rendering, and fuzzy meeting search without coupling to Rust capture.",
      ].join("\n"),
    },
    advice: {
      rev: 2,
      cards: [
        {
          id: "c1",
          author_agent: "morris-voice",
          created_at: "2026-12-04T18:45:10Z",
          text: "Agenda item 5 (travel testing) only has 12 minutes left — confirm who owns the Windows VM pass before wrapping.",
        },
        {
          id: "c2",
          author_agent: "claude-room",
          created_at: "2026-12-04T18:46:40Z",
          text: "Keep tooling/minutes-tui isolated from Cargo.toml so 4-platform release builds stay untouched.",
        },
      ],
    },
    decisions: {
      rev: 2,
      items: [
        {
          id: "d1",
          text: "Keep minutes-tui as a standalone Labs package under tooling/minutes-tui/ talking strictly to Minutes CLI/JSON.",
          status: "proposed",
          proposed_by: "claude-room",
          proposed_at: "2026-12-04T18:45:30Z",
        },
        {
          id: "d2",
          text: "Default Voice Live to gemini-4-live with minimal thinking and opt-in capabilities in Settings.",
          status: "proposed",
          proposed_by: "morris-voice",
          proposed_at: "2026-12-04T18:46:15Z",
        },
      ],
    },
    questions: {
      rev: 1,
      items: [
        {
          id: "q1",
          text: "Should `minutes room --cockpit` launch minutes-tui automatically when installed?",
          status: "proposed",
          proposed_by: "claude-room",
          proposed_at: "2026-12-04T18:47:02Z",
        },
      ],
    },
  };

  const transcript: TranscriptLine[] = [
    { ts: "18:31:04", speaker: "Mat", text: "Alright, quick sync before I pack for the trip. First up, v0.35.2 release is moving cleanly." },
    { ts: "18:32:18", speaker: "Alex", text: "Confirmed. All 41 CI checks are green on the doc-watch and Gemini 4 Live PRs too." },
    { ts: "18:34:05", speaker: "Mat", text: "Love how snappy Gemini 4 Live feels in minimal mode — under 400 milliseconds on voice turns." },
    { ts: "18:36:40", speaker: "Alex", text: "And because the capture ring buffer is failure-isolated, even if a copilot stalls, the WAV keeps recording." },
    { ts: "18:39:12", speaker: "Mat", text: "That's non-negotiable. Now look at vercel-labs/tui — immediate mode, real markdown, mouse clicks, tiny footprint." },
    { ts: "18:41:08", speaker: "Alex", text: "If we wire a cockpit in tooling/minutes-tui/ that only calls minutes CLI and reads meeting-doc.json, it's zero risk to Rust capture." },
    { ts: "18:43:29", speaker: "Mat", text: "Yes! One pane for live transcript + meeting doc, one keystroke to accept draft decisions or drop a quick note." },
    { ts: "18:45:14", speaker: "Alex", text: "Plus a fuzzy Meetings browser tab so you can search past calls and read rendered markdown right inside Rex." },
    { ts: "18:46:55", speaker: "Mat", text: "Let's prototype it on a Labs branch right now so I can test it on the road." },
  ];

  const demoMeetings: Array<MeetingSummary & { markdown: string }> = [
    {
      path: "/demo/2026-12-04-minutes-v036-cockpit-sync.md",
      title: "Minutes v0.36 Architecture & Terminal Cockpit Sync",
      date: "2026-12-04T18:30:00-08:00",
      content_type: "meeting",
      snippet: "Live Meeting Doc, Gemini 4 Live latency, and vercel-labs/tui Labs cockpit",
      markdown: [
        "# Minutes v0.36 Architecture & Terminal Cockpit Sync",
        "",
        "**Date:** 2026-12-04 · **Type:** meeting · **Participants:** Mat, Alex",
        "",
        "## Summary",
        "Aligned on keeping the new terminal cockpit strictly isolated in `tooling/minutes-tui/` while reading live state from Minutes CLI and `meeting-doc.json`.",
        "",
        "## Key Decisions",
        "- Default Voice Live to `gemini-4-live` with `minimal` thinking (~0.39s response time).",
        "- Build `minutes-tui` as a standalone Labs prototype before any core CLI integration.",
        "",
        "## Action Items",
        "- [ ] Click-test Settings → Capture → Voice in `Minutes Dev.app` after travel.",
        "- [x] Verify `minutes doc watch` + `minutes room --doc` CI green.",
      ].join("\n"),
    },
    {
      path: "/demo/2026-12-03-betaworks-camp-exit-1-1.md",
      title: "Betaworks Camp Exit 1:1: Customer-Led Pre-Seed Strategy",
      date: "2026-12-03T10:53:38-08:00",
      content_type: "meeting",
      snippet: "Customer proof points, narrative clarity, and follow-up deck sequencing",
      markdown: [
        "# Betaworks Camp Exit 1:1: Customer-Led Pre-Seed Strategy",
        "",
        "**Date:** 2026-12-03 · **Type:** meeting",
        "",
        "## Takeaways",
        "- Lead every investor conversation with live customer pull and retention rather than abstract TAM slides.",
        "- Keep the follow-up memo under one page with three concrete customer workflows.",
        "",
        "## Follow-ups",
        "- [ ] Send updated customer case study blurb by Monday.",
        "- [ ] Share Q1 roadmap milestones with advisors.",
      ].join("\n"),
    },
    {
      path: "/demo/2026-12-02-gemini-4-live-voice-latency-review.md",
      title: "Gemini 4 Live Voice Latency & Tool Calling Review",
      date: "2026-12-02T15:10:00-08:00",
      content_type: "meeting",
      snippet: "Comparing minimal vs low/medium/high thinking levels on v1beta",
      markdown: [
        "# Gemini 4 Live Voice Latency & Tool Calling Review",
        "",
        "**Date:** 2026-12-02 · **Type:** meeting",
        "",
        "## Benchmark Results",
        "| Mode | Median First Audio | Tool Behavior |",
        "| --- | --- | --- |",
        "| `minimal` | 0.39s | Standard blocking tool calls |",
        "| `low` | 0.85s | Async reasoning + `NON_BLOCKING` |",
        "| `medium` | 1.30s | Deeper tool synthesis |",
        "",
        "## Notes",
        "- Screen capture stays opt-in (`screen_on_request`) and requires explicit user ask.",
      ].join("\n"),
    },
    {
      path: "/demo/2026-12-01-quick-voice-memo-packing-list.md",
      title: "Quick Voice Memo: Travel Testing & Demo Prep",
      date: "2026-12-01T20:15:00-08:00",
      content_type: "memo",
      snippet: "Offline Whisper verification, USB-C mic check, and Rex room demo",
      markdown: [
        "# Quick Voice Memo: Travel Testing & Demo Prep",
        "",
        "**Date:** 2026-12-01 · **Type:** memo",
        "",
        "- Verify offline transcription on airplane Wi-Fi (no network required).",
        "- Test `minutes-tui --demo` inside a split Rex pane.",
        "- Pack spare USB-C cable for lapel mic.",
      ].join("\n"),
    },
    {
      path: "/demo/2026-11-29-weekly-engineering-reliability-audit.md",
      title: "Weekly Engineering: Capture Reliability & WAV Preservation",
      date: "2026-11-29T11:00:00-08:00",
      content_type: "meeting",
      snippet: "Stop-deadline WAV preservation invariants and consumer failure isolation",
      markdown: [
        "# Weekly Engineering: Capture Reliability & WAV Preservation",
        "",
        "**Date:** 2026-11-29 · **Type:** meeting",
        "",
        "## Invariants Verified",
        "1. Consumer crash or stall never drops audio frames from the capture writer.",
        "2. Stop-deadline always flushes WAV headers cleanly before process exit.",
        "3. Uncertain speaker attribution stays anonymous rather than making a wrong merge.",
      ].join("\n"),
    },
  ];

  const markdownByPath = new Map(demoMeetings.map((m) => [m.path, m.markdown]));

  return {
    mode: "demo",
    loadStatus(): CaptureStatus {
      return {
        recording: true,
        pid: 4242,
        duration_secs: 1032,
        live_transcript_active: true,
        session_id: doc.session_id,
        source: "demo-capture",
      };
    },
    loadMeetings(limit = 40): MeetingSummary[] {
      return demoMeetings.slice(0, limit).map(({ markdown: _md, ...summary }) => summary);
    },
    readMeetingMarkdown(path: string): string {
      return markdownByPath.get(path) ?? "_Demo meeting not found._";
    },
    loadLiveDoc(): MeetingDoc {
      return structuredClone(doc);
    },
    loadTranscriptTail(maxLines = 40): TranscriptLine[] {
      return transcript.slice(-maxLines);
    },
    addDocNote(text: string): ActionResult {
      const cleaned = sanitizeLine(text);
      if (!cleaned) {
        return { ok: false, message: "Note text cannot be empty." };
      }
      const id = `n${noteCounter++}`;
      doc.notes.entries.push({
        id,
        created_at: new Date().toISOString(),
        elapsed: "17:15",
        text: cleaned,
      });
      doc.notes.rev += 1;
      doc.revision += 1;
      doc.updated_at = new Date().toISOString();
      return { ok: true, message: `Added note ${id}.` };
    },
    addDocAgenda(text: string): ActionResult {
      const cleaned = sanitizeLine(text);
      if (!cleaned) {
        return { ok: false, message: "Agenda item cannot be empty." };
      }
      const id = `a${agendaCounter++}`;
      doc.agenda.items.push({
        id,
        text: cleaned,
        status: "open",
      });
      doc.agenda.rev += 1;
      doc.revision += 1;
      doc.updated_at = new Date().toISOString();
      return { ok: true, message: `Added agenda item ${id}.` };
    },
    decideDocProposal(
      section: "questions" | "decisions",
      itemId: string,
      action: "accept" | "dismiss",
    ): ActionResult {
      const targetList =
        section === "decisions" ? doc.decisions.items : doc.questions.items;
      const item = targetList.find((candidate) => candidate.id === itemId);
      if (!item) {
        return { ok: false, message: `Proposal ${itemId} not found.` };
      }
      item.status = action === "accept" ? "accepted" : "dismissed";
      item.decided_at = new Date().toISOString();
      doc[section].rev += 1;
      doc.revision += 1;
      doc.updated_at = new Date().toISOString();
      return {
        ok: true,
        message: `${action === "accept" ? "Accepted" : "Dismissed"} ${section.slice(0, -1)} ${itemId}.`,
      };
    },
  };
}
