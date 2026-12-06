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

export interface ActionCommitment {
  id: string;
  owner: string;
  status: "open" | "done" | "at_risk";
  text: string;
  source: string;
}

export interface PendingProposal {
  section: "decisions" | "questions";
  item: ProposedItem;
}

export interface ActionResult {
  ok: boolean;
  message: string;
}

export interface SpeakerShare {
  speaker: string;
  turns: number;
  words: number;
  ratio: number;
}

export interface MinutesDataSource {
  readonly mode: "live" | "demo";
  loadStatus(): CaptureStatus;
  loadMeetings(limit?: number): MeetingSummary[];
  readMeetingMarkdown(path: string): string;
  loadLiveDoc(): MeetingDoc | null;
  loadTranscriptTail(maxLines?: number): TranscriptLine[];
  loadCommitments(): ActionCommitment[];
  addDocNote(text: string): ActionResult;
  addDocAgenda(text: string): ActionResult;
  decideDocProposal(
    section: "questions" | "decisions",
    itemId: string,
    action: "accept" | "dismiss",
  ): ActionResult;
  prepDoc?: (topic?: string, person?: string) => ActionResult;
  promoteDoc?: (path: string, dryRun?: boolean) => ActionResult;
  /** Optional live-demo beat stepper (used by `--demo-stream` & Space/Beat trigger). */
  advanceDemoBeat?: () => string | null;
  hasMoreDemoBeats?: () => boolean;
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

export function speakerStats(lines: readonly TranscriptLine[]): SpeakerShare[] {
  const counts = new Map<string, { turns: number; words: number }>();
  let totalWords = 0;
  for (const line of lines) {
    const name = sanitizeLine(line.speaker || "Speaker") || "Speaker";
    const words = line.text.trim().split(/\s+/).filter(Boolean).length;
    const prev = counts.get(name) ?? { turns: 0, words: 0 };
    prev.turns += 1;
    prev.words += words;
    counts.set(name, prev);
    totalWords += words;
  }
  return [...counts.entries()]
    .map(([speaker, stat]) => ({
      speaker,
      turns: stat.turns,
      words: stat.words,
      ratio: totalWords > 0 ? stat.words / totalWords : 0,
    }))
    .sort((a, b) => b.words - a.words);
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

  // Live Advice surfaced near the top when active so contradiction alerts stand out!
  const activeAdvice = (doc.advice?.cards ?? []).filter((card) => {
    if (!card.expires_at) return true;
    const exp = Date.parse(card.expires_at);
    return Number.isNaN(exp) || exp > Date.now();
  });
  if (activeAdvice.length) {
    sections.push("## Live Copilot Alerts");
    for (const card of activeAdvice) {
      sections.push(
        `> **${sanitizeLine(card.author_agent)}:** ${sanitizeLine(card.text)}`,
      );
    }
  }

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

  loadTranscriptTail(maxLines = 50): TranscriptLine[] {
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

  loadCommitments(): ActionCommitment[] {
    const res = this.runCli(["actions", "--format", "json"], 2000);
    if (!res.ok) {
      return [];
    }
    const items = extractJsonPayload<Array<Record<string, unknown>>>(res.stdout);
    if (!Array.isArray(items)) {
      return [];
    }
    return items.slice(0, 20).map((item, idx) => ({
      id: String(item.id ?? `act-${idx + 1}`),
      owner: sanitizeLine(String(item.assignee ?? item.owner ?? "Unassigned")),
      status: item.status === "done" ? "done" : "open",
      text: sanitizeLine(String(item.task ?? item.text ?? "")),
      source: sanitizeLine(String(item.meeting_title ?? item.source ?? "Meeting")),
    }));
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

  prepDoc(topic?: string, person?: string): ActionResult {
    const args = ["doc", "prep"];
    const cleanTopic = topic ? sanitizeLine(topic) : "";
    const cleanPerson = person ? sanitizeLine(person) : "";
    if (cleanTopic) {
      args.push("--topic", cleanTopic);
    }
    if (cleanPerson) {
      args.push("--person", cleanPerson);
    }
    const res = this.runCli(args, 5000);
    return res.ok
      ? {
          ok: true,
          message: sanitizeLine(res.stdout) || "Seeded local-memory prep cards into live doc.",
        }
      : { ok: false, message: res.error || "Failed to seed local-memory prep cards." };
  }

  promoteDoc(path: string, dryRun = false): ActionResult {
    const cleanPath = sanitizeLine(path);
    if (!cleanPath) {
      return { ok: false, message: "No saved meeting selected to promote into." };
    }
    const args = ["doc", "promote", cleanPath];
    if (dryRun) {
      args.push("--dry-run");
    }
    const res = this.runCli(args, 4000);
    return res.ok
      ? {
          ok: true,
          message:
            sanitizeLine(res.stdout) ||
            (dryRun
              ? `Previewed approved doc block for ${cleanPath}.`
              : `Promoted approved doc block into ${cleanPath}.`),
        }
      : { ok: false, message: res.error || `Failed to promote doc into ${cleanPath}.` };
  }
}

export interface DemoOptions {
  /** Start early in the meeting and stream beats on demand via `advanceDemoBeat()`. */
  streamMode?: boolean;
}

/** Deterministic in-memory demo source for `--demo`, `--demo-stream`, video capture, and tests. */
export function createDemoDataSource(options: DemoOptions = {}): MinutesDataSource {
  let noteCounter = 3;
  let agendaCounter = 6;
  let durationSecs = options.streamMode ? 482 : 1032;
  let beatIndex = 0;

  const doc: MeetingDoc = {
    schema_version: 1,
    session_id: "live-2026-12-04-pre-board-sync",
    title: "Monday Pre-Board Sync · Security & v0.36 Launch",
    revision: options.streamMode ? 4 : 7,
    frozen: false,
    created_at: "2026-12-04T15:45:00Z",
    updated_at: "2026-12-04T16:02:12Z",
    notes: {
      rev: 2,
      entries: [
        {
          id: "n1",
          created_at: "2026-12-04T15:49:10Z",
          elapsed: "04:10",
          text: "Capture ring buffer stays failure-isolated from copilots & TUI.",
        },
        {
          id: "n2",
          created_at: "2026-12-04T15:56:22Z",
          elapsed: "11:22",
          text: "Double-check Nov 26 security policy before board deck goes out.",
        },
      ],
    },
    agenda: {
      rev: 4,
      items: [
        { id: "a1", text: "Confirm v0.35.2 desktop + CLI patch release", status: "covered" },
        { id: "a2", text: "Review Gemini 4 Live latency (~0.39s minimal)", status: "covered" },
        {
          id: "a3",
          text: "Autonomous security agent prod permissions",
          status: options.streamMode ? "open" : "covered",
        },
        { id: "a4", text: "Terminal cockpit & Rex room workflow", status: "open" },
        { id: "a5", text: "Board call talking points & Q1 milestones", status: "open" },
      ],
    },
    outline: {
      rev: 3,
      updated_by: "claude-room",
      updated_at: "2026-12-04T16:01:50Z",
      body: options.streamMode
        ? [
            "- **v0.35.2 Shipped:** Desktop + CLI release green across macOS, Linux, and Windows.",
            "- **Voice Live on Gemini 4:** `minimal` thinking hits ~390ms turns with non-blocking tool calls.",
            "- **Up Next:** Reviewing autonomous security agent permissions before Friday's board call.",
          ].join("\n")
        : [
            "- **Security Policy Guardrail:** Caught live contradiction against Nov 26 security review — prod root access remains blocked without human approval.",
            "- **Voice Live on Gemini 4:** `minimal` thinking hits ~390ms snap responses while keeping capture failure-isolated.",
            "- **Terminal Cockpit:** Immediate-mode `vercel-labs/tui` cockpit streams live transcript, rendered Meeting Doc, and 1-key decisions.",
          ].join("\n"),
    },
    advice: {
      rev: 2,
      cards: options.streamMode
        ? [
            {
              id: "c0",
              author_agent: "minutes-copilot",
              created_at: "2026-12-04T15:54:00Z",
              text: "Related prior meeting loaded: 2026-11-26 Security Review — Agent Prod Policy (2 enforced rules).",
            },
          ]
        : [
            {
              id: "c1",
              author_agent: "contradiction-guard",
              created_at: "2026-12-04T15:57:32Z",
              text: "CONTRADICTION: Nov 26 Security Review banned autonomous prod root access without human approval (2026-11-26-security-review-agent-prod-policy.md).",
            },
            {
              id: "c2",
              author_agent: "claude-room",
              created_at: "2026-12-04T16:00:40Z",
              text: "12 min left before board call — lock the staging-only rule into Decisions now.",
            },
          ],
    },
    decisions: {
      rev: 2,
      items: options.streamMode
        ? [
            {
              id: "d0",
              text: "Keep minutes-tui failure-isolated as a CLI/JSON consumer with zero capture coupling.",
              status: "proposed",
              proposed_by: "claude-room",
              proposed_at: "2026-12-04T15:55:30Z",
            },
          ]
        : [
            {
              id: "d1",
              text: "Block autonomous prod root access; require human approval per Nov 26 security policy.",
              status: "proposed",
              proposed_by: "contradiction-guard",
              proposed_at: "2026-12-04T15:57:34Z",
            },
            {
              id: "d2",
              text: "Keep minutes-tui as a failure-isolated CLI/JSON cockpit under tooling/minutes-tui/.",
              status: "proposed",
              proposed_by: "claude-room",
              proposed_at: "2026-12-04T15:59:15Z",
            },
          ],
    },
    questions: {
      rev: 1,
      items: options.streamMode
        ? []
        : [
            {
              id: "q1",
              text: "Should staging auto-patch still require a signed PR review before Friday's board demo?",
              status: "proposed",
              proposed_by: "contradiction-guard",
              proposed_at: "2026-12-04T15:58:02Z",
            },
          ],
    },
  };

  const baseTranscript: TranscriptLine[] = [
    { ts: "15:55:04", speaker: "Mat", text: "Quick Monday sync before the board call. v0.35.2 shipped cleanly and Gemini 4 Live is hitting 390ms turns." },
    { ts: "15:55:42", speaker: "Priya", text: "Awesome. And capture stays completely isolated from copilots, so nothing can ever degrade a recording." },
    { ts: "15:56:19", speaker: "Mat", text: "Non-negotiable. Next up — did everyone see what the autonomous security agent did overnight?" },
  ];

  const fullTranscript: TranscriptLine[] = [
    ...baseTranscript,
    { ts: "15:57:18", speaker: "Alex", text: "Yeah, it fixed three bugs overnight! Honestly, let's just give it root access to production so it can patch zero-days automatically before Friday." },
    { ts: "15:57:35", speaker: "Mat", text: "Hold on — Minutes just flagged a contradiction from last week's security review. Pulling the receipts right now." },
    { ts: "15:58:12", speaker: "Priya", text: "Whoa, good catch! On Nov 26 we explicitly banned autonomous prod write access without human approval." },
    { ts: "15:58:49", speaker: "Alex", text: "Fair — glad the cockpit caught that live. Let's scope it to staging PRs with human sign-off." },
    { ts: "15:59:24", speaker: "Mat", text: "Accepting that decision into the meeting doc now — and let's drop a note for the board call." },
  ];

  const transcript: TranscriptLine[] = options.streamMode
    ? [...baseTranscript]
    : [...fullTranscript];

  const commitments: ActionCommitment[] = [
    {
      id: "act-1",
      owner: "Priya",
      status: "open",
      text: "Enforce read-only prod token for autonomous security agent",
      source: "2026-11-26 Security Review",
    },
    {
      id: "act-2",
      owner: "Mat",
      status: "open",
      text: "Share customer proof points & Nov 26 security receipts in board call",
      source: "Monday Pre-Board Sync",
    },
    {
      id: "act-3",
      owner: "Alex",
      status: "at_risk",
      text: "Scope auto-patch bot strictly to staging PRs with signed review",
      source: "Monday Pre-Board Sync",
    },
    {
      id: "act-4",
      owner: "Mat",
      status: "done",
      text: "Verify Gemini 4 Live minimal mode (~0.39s) + voice-live desktop build",
      source: "Gemini 4 Live Latency Review",
    },
    {
      id: "act-5",
      owner: "Alex",
      status: "done",
      text: "Ship v0.35.2 desktop & CLI patch across macOS, Linux, Windows",
      source: "Weekly Engineering Audit",
    },
  ];

  const demoBeats: Array<() => string> = [
    () => {
      durationSecs += 44;
      transcript.push(fullTranscript[3]);
      return "Live transcript: Alex proposed autonomous root access to production";
    },
    () => {
      durationSecs += 14;
      doc.advice.cards.unshift({
        id: "c1",
        author_agent: "contradiction-guard",
        created_at: "2026-12-04T15:57:32Z",
        text: "CONTRADICTION: Nov 26 Security Review banned autonomous prod root access without human approval (2026-11-26-security-review-agent-prod-policy.md).",
      });
      doc.decisions.items.unshift({
        id: "d1",
        text: "Block autonomous prod root access; require human approval per Nov 26 security policy.",
        status: "proposed",
        proposed_by: "contradiction-guard",
        proposed_at: "2026-12-04T15:57:34Z",
      });
      doc.questions.items.push({
        id: "q1",
        text: "Should staging auto-patch still require a signed PR review before Friday's board demo?",
        status: "proposed",
        proposed_by: "contradiction-guard",
        proposed_at: "2026-12-04T15:58:02Z",
      });
      doc.outline.body = [
        "- **Contradiction Caught Live:** Agent flagged Nov 26 Security Review banning autonomous prod root access.",
        "- **Voice Live on Gemini 4:** `minimal` thinking hits ~390ms turns with non-blocking tool calls.",
        "- **Decision Proposed (`d1`):** Keep prod human-approved; scope auto-patcher to staging PRs.",
      ].join("\n");
      doc.revision += 1;
      return "⚡ contradiction-guard flagged Nov 26 Security Review & proposed decision d1";
    },
    () => {
      durationSecs += 22;
      transcript.push(fullTranscript[4], fullTranscript[5]);
      const item = doc.agenda.items.find((a) => a.id === "a3");
      if (item) item.status = "covered";
      doc.agenda.rev += 1;
      doc.revision += 1;
      return "Agenda item 3 covered (3/5) — Priya confirmed Nov 26 policy";
    },
    () => {
      durationSecs += 31;
      transcript.push(fullTranscript[6], fullTranscript[7]);
      const item = doc.agenda.items.find((a) => a.id === "a4");
      if (item) item.status = "covered";
      doc.agenda.rev += 1;
      doc.revision += 1;
      return "Agenda item 4 covered (4/5) — Ready to lock decision & pull receipts";
    },
  ];

  const demoMeetings: Array<MeetingSummary & { markdown: string }> = [
    {
      path: "/demo/2026-11-26-security-review-agent-prod-policy.md",
      title: "Security Review: Autonomous Agent Production Policy",
      date: "2026-11-26T14:00:00-08:00",
      content_type: "meeting",
      snippet: "Hard ban on autonomous prod root/write access without human approval",
      markdown: [
        "# Security Review: Autonomous Agent Production Policy",
        "",
        "**Date:** 2026-11-26 · **Type:** meeting · **Participants:** Mat, Priya, Security Team",
        "",
        "## Enforced Policy Decisions",
        "| Rule | Scope | Status |",
        "| --- | --- | --- |",
        "| **No autonomous prod root access** | All AI agents & patch bots | **ENFORCED** |",
        "| **Human-in-the-loop approval** | Every prod deploy / migration | **ENFORCED** |",
        "| **Staging PR auto-patches** | Staging branch only + signed review | **ALLOWED** |",
        "",
        "## Exact Transcript Receipt (`14:22:11`)",
        "> **Priya:** \"Zero exceptions before SOC 2: no agent ever gets root or direct write credentials in production. Staging PRs with human sign-off only.\"",
        "> **Mat:** \"Agreed 100%. Lock that as policy.\"",
      ].join("\n"),
    },
    {
      path: "/demo/2026-12-04-monday-pre-board-sync.md",
      title: "Monday Pre-Board Sync · Security & v0.36 Launch",
      date: "2026-12-04T15:45:00-08:00",
      content_type: "meeting",
      snippet: "Live contradiction catch, Gemini 4 Live 390ms latency, and terminal cockpit",
      markdown: [
        "# Monday Pre-Board Sync · Security & v0.36 Launch",
        "",
        "**Date:** 2026-12-04 · **Type:** meeting · **Participants:** Mat, Priya, Alex",
        "",
        "## Summary",
        "Minutes caught a live policy contradiction when autonomous prod root access was proposed, surfacing the Nov 26 security review receipt in real time.",
        "",
        "## Key Decisions",
        "- Block autonomous prod root access; enforce human approval per Nov 26 security policy.",
        "- Keep `minutes-tui` failure-isolated as a standalone CLI/JSON cockpit.",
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
        duration_secs: durationSecs,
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
    loadTranscriptTail(maxLines = 50): TranscriptLine[] {
      return transcript.slice(-maxLines);
    },
    loadCommitments(): ActionCommitment[] {
      return commitments.map((c) => ({ ...c }));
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
        elapsed: "15:59",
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
    prepDoc(topic?: string, person?: string): ActionResult {
      const cleanTopic = topic ? sanitizeLine(topic) : "";
      const cleanPerson = person ? sanitizeLine(person) : "";
      const filterLabel = [cleanTopic, cleanPerson ? `@${cleanPerson}` : ""]
        .filter(Boolean)
        .join(" ");
      const cardId = `adv-prep-${doc.advice.cards.length + 1}`;
      const text = filterLabel
        ? `Memory Prep (${filterLabel}): Open commitment — confirm SOC2 + Q2 pricing guardrails before board deck.`
        : "Memory Prep: 1 open commitment (confirm SOC2 renewal date) + 1 prior pricing decision cited.";
      doc.advice.cards.unshift({
        id: cardId,
        text,
        author_agent: "minutes-memory-prep",
        created_at: new Date().toISOString(),
        citations: [{ event_id: "2026-11-26-security-architecture.md", source_kind: "meeting" }],
      });
      doc.advice.rev += 1;
      doc.revision += 1;
      doc.updated_at = new Date().toISOString();
      return {
        ok: true,
        message: filterLabel
          ? `Seeded 1 cited memory prep card for "${filterLabel}".`
          : "Seeded 1 cited local-memory prep card.",
      };
    },
    promoteDoc(path: string, dryRun = false): ActionResult {
      const target = demoMeetings.find((m) => m.path === path) ?? demoMeetings[0];
      if (!target) {
        return { ok: false, message: "No saved meeting selected to promote into." };
      }
      const acceptedDecisions = doc.decisions.items.filter((d) => d.status === "accepted");
      const acceptedQuestions = doc.questions.items.filter((q) => q.status === "accepted");
      if (!dryRun) {
        const block = [
          "",
          "## Approved Live Meeting Record",
          `- Notes: ${doc.notes.entries.length} · Agenda: ${doc.agenda.items.length} · Accepted decisions: ${acceptedDecisions.length} · Accepted questions: ${acceptedQuestions.length}`,
          ...acceptedDecisions.map((d) => `- **Decision:** ${d.text}`),
        ].join("\n");
        const existing = markdownByPath.get(target.path) ?? target.markdown;
        if (!existing.includes("## Approved Live Meeting Record")) {
          markdownByPath.set(target.path, `${existing}\n${block}`);
        }
      }
      return {
        ok: true,
        message: dryRun
          ? `Preview ready (${acceptedDecisions.length} accepted decision(s)) for ${target.title}.`
          : `Promoted user notes, agenda & ${acceptedDecisions.length} accepted decision(s) into ${target.title}.`,
      };
    },
    advanceDemoBeat(): string | null {
      if (beatIndex >= demoBeats.length) {
        return null;
      }
      return demoBeats[beatIndex++]();
    },
    hasMoreDemoBeats(): boolean {
      return beatIndex < demoBeats.length;
    },
  };
}
