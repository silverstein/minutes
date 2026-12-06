#!/usr/bin/env node
import { pathToFileURL } from "node:url";
import {
  center,
  createCanvas,
  createChart,
  createFilter,
  createMarkdown,
  createSpring,
  defaultTheme,
  Dialog,
  drawBox,
  drawCanvas,
  drawLines,
  drawMatches,
  drawMeter,
  drawSparkline,
  Input,
  inset,
  Listbox,
  matchesShortcut,
  mergeStyles,
  paint,
  runApp,
  ScrollArea,
  split,
  Table,
  Tabs,
  text,
  truncate,
  wrap,
} from "tui";
import type {
  AppOptions,
  Frame,
  Key,
  ListboxItem,
  Rect,
  TableColumn,
  TableRow,
  Theme,
} from "tui";
import {
  agendaProgress,
  CliMinutesDataSource,
  createDemoDataSource,
  formatShortDate,
  pendingProposals,
  renderMeetingDocMarkdown,
  sanitizeLine,
  speakerStats,
} from "./data.ts";
import type {
  ActionCommitment,
  CaptureStatus,
  MeetingDoc,
  MeetingSummary,
  MinutesDataSource,
  PendingProposal,
  TranscriptLine,
} from "./data.ts";

export type CockpitTab = "live" | "meetings" | "doc" | "pulse";
type DialogMode = null | "note" | "agenda" | "prep" | "palette";

export interface CockpitOptions {
  liveSource?: MinutesDataSource;
  demoSource?: MinutesDataSource;
  initialMode?: "live" | "demo";
  initialTab?: CockpitTab;
  /** Enable continuous 60fps Braille waveform animation in interactive terminal runs. */
  animateWaveform?: boolean;
  onQuit?: () => void;
}

export const minutesTheme: Theme = {
  ...defaultTheme,
  primary: { fg: "#f59e0b", bold: true },
  success: { fg: "#22c55e", bold: true },
  destructive: { fg: "#ef4444", bold: true },
  muted: { fg: "#94a3b8" },
  highlight: { bg: "#1e293b", fg: "#f8fafc", bold: true },
  selected: { fg: "#fbbf24", bold: true },
  heading: { fg: "#fbbf24", bold: true },
  border: { fg: "#475569" },
  code: { fg: "#38bdf8" },
  link: { fg: "#38bdf8", underline: true },
  match: { fg: "#0f172a", bg: "#fbbf24", bold: true },
};

const SPEAKER_COLORS = ["#38bdf8", "#a78bfa", "#34d399", "#fb923c", "#f472b6"];

function speakerColor(speaker: string): string {
  let hash = 0;
  for (let i = 0; i < speaker.length; i++) {
    hash = (hash * 31 + speaker.charCodeAt(i)) >>> 0;
  }
  return SPEAKER_COLORS[hash % SPEAKER_COLORS.length];
}

function formatDuration(secs?: number): string {
  if (secs === undefined || !Number.isFinite(secs) || secs < 0) {
    return "";
  }
  const m = Math.floor(secs / 60);
  const s = Math.floor(secs % 60);
  return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
}

function typeBadge(contentType: string): string {
  const lower = contentType.toLowerCase();
  if (lower.includes("dict")) return "DICT";
  if (lower.includes("memo")) return "MEMO";
  return "MTG ";
}

function formatProposalItem(proposal: PendingProposal): ListboxItem {
  const kind = proposal.section === "decisions" ? "DECISION" : "QUESTION";
  return {
    value: `${proposal.section}:${proposal.item.id}`,
    label: `● [${kind}] ${sanitizeLine(proposal.item.text)}`,
  };
}

interface PaletteCommand {
  id: string;
  label: string;
  shortcut: string;
  run: (frame: Frame) => void;
}

export interface CockpitController {
  appOptions: AppOptions;
  refresh: () => void;
  advanceDemoBeat: () => string | null;
  getMode: () => "live" | "demo";
  getTab: () => CockpitTab;
}

export function createCockpit(options: CockpitOptions = {}): CockpitController {
  const liveSource = options.liveSource ?? new CliMinutesDataSource();
  const demoSource = options.demoSource ?? createDemoDataSource();
  const animateWaveform = options.animateWaveform ?? false;

  let mode: "live" | "demo" = options.initialMode ?? "live";
  let activeTab: CockpitTab = options.initialTab ?? "live";
  let dialogMode: DialogMode = null;
  let dialogDraft = "";
  let paletteSelected = "";
  let searchQuery = "";
  let selectedMeetingPath = "";
  let selectedProposalKey = "";
  let selectedCommitmentId = "";
  let pendingFocus: string | null = null;
  let statusNotice: { text: string; tone: "muted" | "success" | "error" } = {
    text: "",
    tone: "muted",
  };
  let lastRefreshLabel = "";

  // Cached state from data source
  let captureStatus: CaptureStatus = {
    recording: false,
    live_transcript_active: false,
  };
  let liveDoc: MeetingDoc | null = null;
  let transcript: TranscriptLine[] = [];
  let meetings: MeetingSummary[] = [];
  let commitments: ActionCommitment[] = [];
  let meetingSearchLines: string[] = [];
  const markdownCache = new Map<string, string>();
  let activityHistory: number[] =
    mode === "demo"
      ? [3, 4, 3, 5, 6, 4, 8, 7, 9, 6, 7, 8]
      : [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
  const cadenceSeries: number[] = [72, 88, 95, 112, 134, 128, 152, 146, 138, 124, 131, 142];
  const copilotSeries: number[] = [18, 22, 20, 35, 92, 86, 64, 58, 72, 68, 75, 81];

  // Spring-animated agenda completion bar + Braille canvas + chart
  const progressSpring = createSpring(0, { stiffness: 160, damping: 24 });
  const waveCanvas = createCanvas("braille");
  const cadenceChart = createChart();

  // Incremental fuzzy filter for meetings
  const filter = createFilter();
  let filterSourceVersion = 0;
  let lastFilteredVersion = -1;

  // Markdown renderer (lazily bound to the frame's Styles/Theme)
  let mdRenderer: ReturnType<typeof createMarkdown> | null = null;
  let mdStylesRef: Frame["styles"] | null = null;
  let lastFrame: Frame | null = null;

  function currentSource(): MinutesDataSource {
    return mode === "demo" ? demoSource : liveSource;
  }

  function getMeetingMarkdown(path: string): string {
    if (!path) {
      return "_Select a meeting to inspect its transcript and notes._";
    }
    const cacheKey = `${mode}:${path}`;
    const cached = markdownCache.get(cacheKey);
    if (cached !== undefined) {
      return cached;
    }
    const loaded = currentSource().readMeetingMarkdown(path);
    markdownCache.set(cacheKey, loaded);
    return loaded;
  }

  function refresh(announce = false): void {
    const src = currentSource();
    captureStatus = src.loadStatus();
    liveDoc = src.loadLiveDoc();
    transcript = src.loadTranscriptTail(50);
    meetings = src.loadMeetings(50);
    commitments = src.loadCommitments();
    meetingSearchLines = meetings.map(
      (m) => `${formatShortDate(m.date)} ${m.content_type} ${m.title} ${m.snippet ?? ""}`,
    );
    filterSourceVersion += 1;

    if (
      meetings.length > 0 &&
      !meetings.some((m) => m.path === selectedMeetingPath)
    ) {
      selectedMeetingPath = meetings[0].path;
    }

    const proposals = pendingProposals(liveDoc);
    if (
      proposals.length > 0 &&
      !proposals.some((p) => `${p.section}:${p.item.id}` === selectedProposalKey)
    ) {
      selectedProposalKey = `${proposals[0].section}:${proposals[0].item.id}`;
    } else if (proposals.length === 0) {
      selectedProposalKey = "";
    }

    if (
      commitments.length > 0 &&
      !commitments.some((c) => c.id === selectedCommitmentId)
    ) {
      selectedCommitmentId = commitments[0].id;
    }

    const progress = agendaProgress(liveDoc);
    progressSpring.to(progress.ratio);

    const cadenceSample =
      transcript.length > 0
        ? Math.min(10, Math.max(2, (transcript.length % 6) + (liveDoc?.revision ?? 0) % 4 + 2))
        : 0;
    activityHistory.push(cadenceSample);
    if (activityHistory.length > 24) {
      activityHistory.shift();
    }

    const now = new Date();
    lastRefreshLabel = `${String(now.getHours()).padStart(2, "0")}:${String(now.getMinutes()).padStart(2, "0")}:${String(now.getSeconds()).padStart(2, "0")}`;

    if (announce) {
      statusNotice = {
        text: `Refreshed ${mode === "demo" ? "demo fixture" : "live Minutes data"} at ${lastRefreshLabel}.`,
        tone: "muted",
      };
    }
  }

  refresh(false);
  progressSpring.set(agendaProgress(liveDoc).ratio);

  function setMode(next: "live" | "demo"): void {
    if (mode === next) return;
    mode = next;
    markdownCache.clear();
    selectedMeetingPath = "";
    selectedProposalKey = "";
    activityHistory =
      mode === "demo"
        ? [3, 4, 3, 5, 6, 4, 8, 7, 9, 6, 7, 8]
        : [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    refresh(false);
    statusNotice = {
      text:
        mode === "demo"
          ? "Switched to interactive DEMO mode (sample live meeting + archive)."
          : "Switched to LIVE mode (reading real Minutes CLI & ~/.minutes/live-doc).",
      tone: "success",
    };
  }

  function advanceDemoBeat(): string | null {
    const src = currentSource();
    if (!src.advanceDemoBeat) {
      return null;
    }
    const prevCount = pendingProposals(liveDoc).length;
    const headline = src.advanceDemoBeat();
    if (!headline) {
      return null;
    }
    refresh(false);
    const nextProposals = pendingProposals(liveDoc);
    if (nextProposals.length > prevCount && nextProposals.length > 0) {
      selectedProposalKey = `${nextProposals[0].section}:${nextProposals[0].item.id}`;
    }
    statusNotice = { text: headline, tone: "success" };
    lastFrame?.redraw();
    return headline;
  }

  function openDialog(next: Exclude<DialogMode, null>): void {
    if ((next === "note" || next === "agenda" || next === "prep") && !liveDoc) {
      statusNotice = {
        text: "No active live meeting doc. Start a meeting doc (`minutes doc init`) or press `m` for Demo mode.",
        tone: "error",
      };
      return;
    }
    dialogMode = next;
    dialogDraft = "";
    paletteSelected = "";
    pendingFocus = "dialog-input/field";
  }

  function parsePrepInput(raw: string): { topic?: string; person?: string } {
    const cleaned = sanitizeLine(raw);
    if (!cleaned) return {};
    const personMatch = cleaned.match(/(?:^|\s)@([^\s]+)/);
    const person = personMatch ? personMatch[1].trim() : undefined;
    const topic = cleaned
      .replace(/(?:^|\s)@[^\s]+/g, " ")
      .replace(/\s+/g, " ")
      .trim();
    return {
      topic: topic || undefined,
      person: person || undefined,
    };
  }

  function submitDialog(rawValue: string): void {
    const trimmed = sanitizeLine(rawValue);
    const kind = dialogMode;
    dialogMode = null;
    dialogDraft = "";
    if (!kind || kind === "palette") {
      statusNotice = { text: "Canceled.", tone: "muted" };
      return;
    }
    if (kind === "prep") {
      const { topic, person } = parsePrepInput(trimmed);
      const res = currentSource().prepDoc
        ? currentSource().prepDoc!(topic, person)
        : { ok: false, message: "Memory prep is not supported by this data source." };
      refresh(false);
      statusNotice = {
        text: res.message,
        tone: res.ok ? "success" : "error",
      };
      return;
    }
    if (!trimmed) {
      statusNotice = { text: "Canceled.", tone: "muted" };
      return;
    }
    const res =
      kind === "note"
        ? currentSource().addDocNote(trimmed)
        : currentSource().addDocAgenda(trimmed);
    refresh(false);
    statusNotice = {
      text: res.message,
      tone: res.ok ? "success" : "error",
    };
  }

  function handlePromoteDoc(): void {
    if (!liveDoc) {
      statusNotice = {
        text: "No active live meeting doc to promote.",
        tone: "error",
      };
      return;
    }
    const targetPath = selectedMeetingPath || meetings[0]?.path || "";
    if (!targetPath) {
      statusNotice = {
        text: "No saved meeting file available. Select a meeting on Tab 2 first.",
        tone: "error",
      };
      return;
    }
    const res = currentSource().promoteDoc
      ? currentSource().promoteDoc!(targetPath, false)
      : { ok: false, message: "Doc promotion is not supported by this data source." };
    refresh(false);
    statusNotice = {
      text: res.message,
      tone: res.ok ? "success" : "error",
    };
  }

  function handleProposalDecision(action: "accept" | "dismiss"): boolean {
    const proposals = pendingProposals(liveDoc);
    if (proposals.length === 0) {
      statusNotice = { text: "No pending agent proposals to decide.", tone: "muted" };
      return true;
    }
    const chosen =
      proposals.find((p) => `${p.section}:${p.item.id}` === selectedProposalKey) ??
      proposals[0];
    const res = currentSource().decideDocProposal(
      chosen.section,
      chosen.item.id,
      action,
    );
    refresh(false);
    statusNotice = {
      text: res.message,
      tone: res.ok ? "success" : "error",
    };
    return true;
  }

  function copyContext(frame: Frame): void {
    if (activeTab === "meetings" && selectedMeetingPath) {
      frame.copy(selectedMeetingPath);
      statusNotice = {
        text: `Copied meeting path to clipboard: ${selectedMeetingPath}`,
        tone: "success",
      };
      return;
    }
    if (liveDoc) {
      frame.copy(renderMeetingDocMarkdown(liveDoc));
      statusNotice = {
        text: "Copied rendered Meeting Doc markdown to clipboard.",
        tone: "success",
      };
      return;
    }
    statusNotice = { text: "Nothing selected to copy.", tone: "muted" };
  }

  function paletteCommands(): PaletteCommand[] {
    const cmds: PaletteCommand[] = [
      {
        id: "add-note",
        label: "Add Note to Live Meeting Doc",
        shortcut: "n",
        run: () => openDialog("note"),
      },
      {
        id: "add-agenda",
        label: "Add Agenda Item to Live Meeting Doc",
        shortcut: "g",
        run: () => openDialog("agenda"),
      },
      {
        id: "prep-memory",
        label: "Seed Local Memory Prep Cards (topic / @person)",
        shortcut: "p",
        run: () => openDialog("prep"),
      },
      {
        id: "promote-doc",
        label: "Promote Approved Notes & Decisions to Selected Meeting",
        shortcut: "P",
        run: () => handlePromoteDoc(),
      },
      {
        id: "accept-proposal",
        label: "Accept Highlighted Agent Proposal",
        shortcut: "a",
        run: () => {
          handleProposalDecision("accept");
        },
      },
      {
        id: "dismiss-proposal",
        label: "Dismiss Highlighted Agent Proposal",
        shortcut: "d",
        run: () => {
          handleProposalDecision("dismiss");
        },
      },
      {
        id: "search-meetings",
        label: "Search Meetings Archive",
        shortcut: "/",
        run: () => {
          activeTab = "meetings";
          pendingFocus = "search-input/field";
        },
      },
      {
        id: "open-pulse",
        label: "Open Pulse, Speaker Balance & Commitments",
        shortcut: "4",
        run: () => {
          activeTab = "pulse";
        },
      },
      {
        id: "copy-doc",
        label: "Copy Meeting Doc Markdown / Path (OSC 52)",
        shortcut: "c",
        run: (frame) => copyContext(frame),
      },
      {
        id: "toggle-mode",
        label: mode === "demo" ? "Switch to Live Minutes Data" : "Switch to Interactive Demo Mode",
        shortcut: "m",
        run: () => setMode(mode === "demo" ? "live" : "demo"),
      },
    ];
    if (currentSource().hasMoreDemoBeats?.()) {
      cmds.unshift({
        id: "next-beat",
        label: "Advance Live Demo Beat (Contradiction & Proposals)",
        shortcut: "Space",
        run: () => {
          advanceDemoBeat();
        },
      });
    }
    return cmds;
  }

  function ensureMarkdown(frame: Frame) {
    if (!mdRenderer || mdStylesRef !== frame.styles) {
      mdRenderer = createMarkdown(frame.styles, frame.theme);
      mdStylesRef = frame.styles;
    }
    return mdRenderer;
  }

  function drawPanel(
    frame: Frame,
    rect: Rect,
    title: string,
    focused: boolean,
  ): Rect {
    const borderStyle = frame.styles.style(
      focused ? frame.theme.primary : frame.theme.border,
    );
    const titleStyle = frame.styles.style(
      focused ? frame.theme.primary : frame.theme.heading,
    );
    return drawBox(frame.cells, rect, {
      border: "rounded",
      style: borderStyle,
      title,
      titleStyle,
    });
  }

  function drawHeader(frame: Frame, rect: Rect): void {
    const [topRow, tabRow, ruleRow] = split(rect, "rows", [1, 1, 1]);

    let x = topRow.x;
    x = text(
      frame,
      x,
      topRow.y,
      " MINUTES COCKPIT ",
      { fg: "#0f172a", bg: "#f59e0b", bold: true },
      topRow,
    );
    x += 1;

    if (mode === "demo") {
      const dur = formatDuration(captureStatus.duration_secs);
      x = text(
        frame,
        x,
        topRow.y,
        dur ? ` ● REC ${dur} · DEMO ` : " ◆ DEMO ",
        { fg: "#0f172a", bg: "#38bdf8", bold: true },
        topRow,
      );
    } else if (captureStatus.recording) {
      const dur = formatDuration(captureStatus.duration_secs);
      const label = dur ? ` ● REC ${dur} ` : " ● REC ";
      x = text(
        frame,
        x,
        topRow.y,
        label,
        { fg: "#ffffff", bg: "#dc2626", bold: true },
        topRow,
      );
    } else if (captureStatus.live_transcript_active) {
      x = text(
        frame,
        x,
        topRow.y,
        " ● LIVE ",
        { fg: "#0f172a", bg: "#22c55e", bold: true },
        topRow,
      );
    } else {
      x = text(
        frame,
        x,
        topRow.y,
        " ○ IDLE ",
        { fg: "#e2e8f0", bg: "#334155" },
        topRow,
      );
    }

    x += 1;
    if (liveDoc) {
      const docState = liveDoc.frozen ? "FROZEN" : `rev ${liveDoc.revision}`;
      const proposalsCount = pendingProposals(liveDoc).length;
      const proposalBadge =
        proposalsCount > 0 ? ` · ⚡ ${proposalsCount} pending` : " · ✓ synced";
      x = text(
        frame,
        x,
        topRow.y,
        `doc ${docState}${proposalBadge}`,
        proposalsCount > 0 ? frame.theme.primary : frame.theme.success,
        topRow,
      );
    } else {
      x = text(frame, x, topRow.y, "no live doc", frame.theme.muted, topRow);
    }

    const progress = agendaProgress(liveDoc);
    const springVal = progressSpring.update(frame);
    const meterWidth = 12;
    const sparkWidth = 10;
    const labelStr =
      progress.total > 0
        ? `Agenda ${progress.covered}/${progress.total} `
        : "Agenda 0/0 ";
    const rightBlockWidth = sparkWidth + 2 + labelStr.length + meterWidth;
    if (topRow.x + topRow.columns - x > rightBlockWidth + 2) {
      const rightStart = topRow.x + topRow.columns - rightBlockWidth;
      drawSparkline(
        frame,
        { x: rightStart, y: topRow.y, columns: sparkWidth, rows: 1 },
        activityHistory,
        { min: 0, max: 10, style: { fg: "#38bdf8" } },
      );
      const labelX = rightStart + sparkWidth + 2;
      const meterX = text(
        frame,
        labelX,
        topRow.y,
        labelStr,
        frame.theme.muted,
        topRow,
      );
      drawMeter(
        frame,
        { x: meterX, y: topRow.y, columns: meterWidth, rows: 1 },
        Math.max(0, Math.min(1, springVal)),
        { style: frame.theme.success, track: frame.theme.muted },
      );
    }

    const tabItems: ListboxItem[] = [
      { value: "live", label: "[1] Live Cockpit" },
      { value: "meetings", label: `[2] Meetings (${meetings.length})` },
      { value: "doc", label: "[3] Meeting Doc" },
      { value: "pulse", label: `[4] Pulse & Actions (${commitments.length})` },
    ];
    Tabs.Root(
      frame,
      {
        id: "cockpit-tabs",
        label: "Navigation Tabs",
        items: tabItems,
        value: activeTab,
        onValueChange: (val) => {
          activeTab = val as CockpitTab;
        },
      },
      (tabs) => {
        Tabs.List(tabs, tabRow);
      },
    );

    text(
      frame,
      ruleRow.x,
      ruleRow.y,
      "─".repeat(Math.max(0, ruleRow.columns)),
      frame.theme.border,
      ruleRow,
    );
  }

  function drawWaveformStrip(frame: Frame, rect: Rect): void {
    const active = captureStatus.recording || captureStatus.live_transcript_active;
    const title = active
      ? "Audio & Copilot Stream · 16kHz PCM · Capture Isolated"
      : "Audio Monitor · Idle";
    const inner = drawPanel(frame, rect, title, false);
    if (inner.columns < 6 || inner.rows < 1) return;

    waveCanvas.resize(inner.columns, inner.rows);
    waveCanvas.clear();
    const w = waveCanvas.width;
    const h = waveCanvas.height;
    const mid = Math.floor(h / 2);

    if (!active) {
      waveCanvas.line(0, mid, Math.max(0, w - 1), mid, 0x475569);
      drawCanvas(frame, inner, waveCanvas);
      return;
    }

    if (animateWaveform) {
      frame.animate();
    }
    const t = frame.time / 1000;
    const amp = Math.max(2, h * 0.42);
    let prevY1 = mid;
    let prevY2 = mid;
    for (let x = 0; x < w; x++) {
      const nx = x / Math.max(1, w);
      const envelope = Math.sin(nx * Math.PI);
      const wave1 =
        Math.sin(nx * 16 - t * 6.5) * 0.6 +
        Math.sin(nx * 31 + t * 11.0) * 0.4;
      const wave2 =
        Math.cos(nx * 11 - t * 4.2) * 0.55 +
        Math.sin(nx * 23 - t * 8.0) * 0.45;
      const y1 = Math.max(0, Math.min(h - 1, Math.round(mid + wave1 * amp * envelope)));
      const y2 = Math.max(0, Math.min(h - 1, Math.round(mid + wave2 * amp * 0.72 * envelope)));
      if (x > 0) {
        waveCanvas.line(x - 1, prevY2, x, y2, 0x38bdf8);
        waveCanvas.line(x - 1, prevY1, x, y1, 0xf59e0b);
      }
      prevY1 = y1;
      prevY2 = y2;
    }
    drawCanvas(frame, inner, waveCanvas);
  }

  function drawTranscriptPane(frame: Frame, rect: Rect): void {
    const focused = frame.focused === "transcript-scroll/viewport";
    const inner = drawPanel(
      frame,
      rect,
      `Live Transcript (${transcript.length})`,
      focused,
    );
    if (inner.columns < 4 || inner.rows < 1) return;

    if (transcript.length === 0) {
      const emptyLines = [
        "No active live transcript lines yet.",
        "",
        "• Start a capture (`minutes record`) or desktop recording",
        "• Or press `m` to switch into interactive Demo mode",
      ];
      for (let i = 0; i < emptyLines.length && i < inner.rows; i++) {
        text(
          frame,
          inner.x,
          inner.y + i,
          truncate(emptyLines[i], inner.columns),
          i === 0 ? frame.theme.heading : frame.theme.muted,
          inner,
        );
      }
      return;
    }

    const contentWidth = Math.max(8, inner.columns - 1);
    const displayRows: Array<{
      ts: string;
      speaker: string;
      body: string;
      indent: number;
      continuation: boolean;
    }> = [];

    for (const entry of transcript) {
      const ts = entry.ts ? entry.ts.slice(-8) : "        ";
      const spk = entry.speaker ? entry.speaker.slice(0, 10) : "Speaker";
      const prefixWidth = ts.length + 1 + spk.length + 2;
      const bodyWidth = Math.max(8, contentWidth - prefixWidth);
      const wrapped = wrap(entry.text, bodyWidth);
      wrapped.forEach((line, idx) => {
        displayRows.push({
          ts: idx === 0 ? ts : "",
          speaker: idx === 0 ? spk : "",
          body: line,
          indent: prefixWidth,
          continuation: idx > 0,
        });
      });
    }

    ScrollArea.Root(
      frame,
      {
        id: "transcript-scroll",
        label: "Live Transcript",
        total: displayRows.length,
        stickToEnd: true,
      },
      (scroll) => {
        ScrollArea.Viewport(scroll, inner, (vp) => {
          const offset = vp.api.offset();
          for (
            let row = 0;
            row < vp.rect.rows && offset + row < displayRows.length;
            row++
          ) {
            const item = displayRows[offset + row];
            const y = vp.rect.y + row;
            if (!item.continuation) {
              let cx = text(
                frame,
                vp.rect.x,
                y,
                item.ts,
                frame.theme.muted,
                vp.rect,
              );
              cx += 1;
              cx = text(
                frame,
                cx,
                y,
                item.speaker,
                { fg: speakerColor(item.speaker), bold: true },
                vp.rect,
              );
              cx = text(frame, cx, y, "  ", 0, vp.rect);
              text(frame, cx, y, item.body, 0, vp.rect);
            } else {
              const indent = Math.min(vp.rect.columns - 4, item.indent);
              text(frame, vp.rect.x + indent, y, item.body, 0, vp.rect);
            }
          }
        });
      },
    );
  }

  function drawDocPane(frame: Frame, rect: Rect, scrollId: string): void {
    const focused = frame.focused === `${scrollId}/viewport`;
    const title = liveDoc
      ? `Meeting Doc · ${truncate(sanitizeLine(liveDoc.title || liveDoc.session_id), Math.max(12, rect.columns - 20))}`
      : "Meeting Doc";
    const inner = drawPanel(frame, rect, title, focused);
    if (inner.columns < 4 || inner.rows < 1) return;

    if (!liveDoc) {
      const fallback = [
        "No live meeting doc found in `~/.minutes/live-doc/meeting-doc.json`.",
        "",
        "Run `minutes doc init` during a recording, or press `m` to explore",
        "the interactive Demo cockpit (notes, agenda, and 1-key proposals).",
      ];
      for (let i = 0; i < fallback.length && i < inner.rows; i++) {
        text(
          frame,
          inner.x,
          inner.y + i,
          truncate(fallback[i], inner.columns),
          i === 0 ? frame.theme.heading : frame.theme.muted,
          inner,
        );
      }
      return;
    }

    const md = ensureMarkdown(frame);
    const mdWidth = Math.max(8, inner.columns - 1);
    const lines = md.lines(renderMeetingDocMarkdown(liveDoc), mdWidth);

    ScrollArea.Root(
      frame,
      {
        id: scrollId,
        label: "Meeting Doc",
        total: lines.length,
      },
      (scroll) => {
        ScrollArea.Viewport(scroll, inner, (vp) => {
          drawLines(frame, vp.rect, lines, vp.api.offset());
        });
      },
    );
  }

  function drawProposalsPane(frame: Frame, rect: Rect): void {
    const proposals = pendingProposals(liveDoc);
    const focused = frame.focused === "proposals-list/content";
    const inner = drawPanel(
      frame,
      rect,
      `Agent Proposals (${proposals.length}) · [a] accept [d] dismiss`,
      focused,
    );
    if (inner.columns < 4 || inner.rows < 1) return;

    if (proposals.length === 0) {
      text(
        frame,
        inner.x,
        inner.y,
        truncate(
          "All agent proposals resolved. Press `n` to add a note, `g` for agenda, or `Ctrl+K` for commands.",
          inner.columns,
        ),
        frame.theme.muted,
        inner,
      );
      return;
    }

    const items = proposals.map(formatProposalItem);
    Listbox.Root(
      frame,
      {
        id: "proposals-list",
        label: "Pending Proposals",
        items,
        activation: "automatic",
        value: selectedProposalKey || items[0].value,
        highlighted: selectedProposalKey || items[0].value,
        onHighlight: (val) => {
          selectedProposalKey = val;
        },
        onValueChange: (val) => {
          selectedProposalKey = val;
        },
      },
      (lb) => {
        Listbox.Content(lb, inner);
      },
    );
  }

  function drawLiveTab(frame: Frame, rect: Rect): void {
    const proposals = pendingProposals(liveDoc);
    const proposalHeight = proposals.length > 0 ? Math.min(6, proposals.length + 2) : 3;
    const waveHeight = rect.rows >= 20 ? 4 : 0;

    if (rect.columns >= 90) {
      const [leftCol, rightCol] = split(rect, "columns", [-5, -6], 1);
      if (waveHeight > 0) {
        const [txRect, waveRect] = split(leftCol, "rows", [-1, waveHeight]);
        drawTranscriptPane(frame, txRect);
        drawWaveformStrip(frame, waveRect);
      } else {
        drawTranscriptPane(frame, leftCol);
      }
      const [docRect, propRect] = split(rightCol, "rows", [-1, proposalHeight]);
      drawDocPane(frame, docRect, "doc-scroll-live");
      drawProposalsPane(frame, propRect);
    } else {
      const [topRect, midRect, propRect] = split(rect, "rows", [-4, -5, proposalHeight]);
      drawTranscriptPane(frame, topRect);
      drawDocPane(frame, midRect, "doc-scroll-live");
      drawProposalsPane(frame, propRect);
    }
  }

  function drawMeetingsTab(frame: Frame, rect: Rect): void {
    if (lastFilteredVersion !== filterSourceVersion) {
      filter.update(meetingSearchLines, "", 16);
      lastFilteredVersion = filterSourceVersion;
    }
    filter.update(meetingSearchLines, searchQuery, 8);

    const matchedMeetings: MeetingSummary[] = [];
    for (let i = 0; i < filter.count; i++) {
      const idx = filter.at(i);
      const item = meetings[idx];
      if (item) matchedMeetings.push(item);
    }

    if (
      matchedMeetings.length > 0 &&
      !matchedMeetings.some((m) => m.path === selectedMeetingPath)
    ) {
      selectedMeetingPath = matchedMeetings[0].path;
    }

    const [searchRect, bodyRect] = split(rect, "rows", [3, -1]);

    const searchFocused = frame.focused === "search-input/field";
    const searchInner = drawPanel(
      frame,
      searchRect,
      `Filter Meetings (${matchedMeetings.length}/${meetings.length}) · [/] focus`,
      searchFocused,
    );
    Input.Root(
      frame,
      {
        id: "search-input",
        label: "Filter Meetings",
        value: searchQuery,
        placeholder: "Type keywords to filter meetings (Esc or ↓ to browse results)…",
        onValueChange: (val) => {
          searchQuery = val;
        },
        onSubmit: () => {
          pendingFocus = "meetings-list/content";
        },
      },
      (inp) => {
        Input.Field(inp, searchInner);
      },
    );

    const [listRect, previewRect] =
      bodyRect.columns >= 84
        ? split(bodyRect, "columns", [-4, -6], 1)
        : split(bodyRect, "rows", [-4, -6]);

    const listFocused = frame.focused === "meetings-list/content";
    const listInner = drawPanel(
      frame,
      listRect,
      `Meetings (${matchedMeetings.length})`,
      listFocused,
    );

    if (matchedMeetings.length === 0) {
      text(
        frame,
        listInner.x,
        listInner.y,
        truncate(
          searchQuery
            ? `No meetings match "${searchQuery}".`
            : "No meetings found. Press `m` to browse Demo meetings.",
          listInner.columns,
        ),
        frame.theme.muted,
        listInner,
      );
    } else {
      const listItems: ListboxItem[] = matchedMeetings.map((m) => ({
        value: m.path,
        label: `· ${formatShortDate(m.date)} [${typeBadge(m.content_type)}] ${m.title}`,
      }));
      Listbox.Root(
        frame,
        {
          id: "meetings-list",
          label: "Meetings List",
          items: listItems,
          activation: "automatic",
          value: selectedMeetingPath,
          highlighted: selectedMeetingPath,
          onHighlight: (val) => {
            selectedMeetingPath = val;
          },
          onValueChange: (val) => {
            selectedMeetingPath = val;
          },
        },
        (lb) => {
          Listbox.Content(lb, listInner, (content) => {
            const currentVal = content.api.current();
            const currentIdx = Math.max(
              0,
              matchedMeetings.findIndex((m) => m.path === currentVal),
            );
            if (currentIdx < content.state.offset) {
              content.state.offset = currentIdx;
            } else if (currentIdx >= content.state.offset + content.rect.rows) {
              content.state.offset = currentIdx - content.rect.rows + 1;
            }
            const start = content.state.offset;
            for (
              let row = 0;
              row < content.rect.rows && start + row < matchedMeetings.length;
              row++
            ) {
              const m = matchedMeetings[start + row];
              const rowRect: Rect = {
                x: content.rect.x,
                y: content.rect.y + row,
                columns: content.rect.columns,
                rows: 1,
              };
              const isSelected = m.path === selectedMeetingPath;
              const isCurrent = m.path === currentVal;
              Listbox.Item(
                content,
                rowRect,
                (itemPart) => {
                  const baseStyle =
                    isCurrent && content.focusWithin
                      ? frame.theme.highlight
                      : isSelected
                        ? frame.theme.selected
                        : {};
                  paint(frame, itemPart.rect, baseStyle);
                  let cx = text(
                    frame,
                    itemPart.rect.x,
                    itemPart.rect.y,
                    isSelected ? "▸ " : "  ",
                    isSelected ? frame.theme.primary : frame.theme.muted,
                    itemPart.rect,
                  );
                  cx = text(
                    frame,
                    cx,
                    itemPart.rect.y,
                    `${formatShortDate(m.date)} `,
                    mergeStyles(baseStyle, frame.theme.muted),
                    itemPart.rect,
                  );
                  cx = text(
                    frame,
                    cx,
                    itemPart.rect.y,
                    `${typeBadge(m.content_type)} `,
                    mergeStyles(baseStyle, frame.theme.code),
                    itemPart.rect,
                  );
                  const remaining = Math.max(
                    0,
                    itemPart.rect.x + itemPart.rect.columns - cx,
                  );
                  const titleText = truncate(m.title, remaining);
                  if (searchQuery.trim()) {
                    drawMatches(
                      frame,
                      cx,
                      itemPart.rect.y,
                      titleText,
                      searchQuery.trim(),
                      baseStyle,
                      itemPart.rect,
                    );
                  } else {
                    text(frame, cx, itemPart.rect.y, titleText, baseStyle, itemPart.rect);
                  }
                },
                {
                  value: m.path,
                  label: `· ${formatShortDate(m.date)} ${m.title}`,
                },
              );
            }
          });
        },
      );
    }

    const selectedMeeting = matchedMeetings.find((m) => m.path === selectedMeetingPath);
    const previewFocused = frame.focused === "meeting-preview/viewport";
    const previewTitle = selectedMeeting
      ? truncate(selectedMeeting.title, Math.max(12, previewRect.columns - 8))
      : "Meeting Preview";
    const previewInner = drawPanel(frame, previewRect, previewTitle, previewFocused);
    if (previewInner.columns < 4 || previewInner.rows < 1) return;

    const md = ensureMarkdown(frame);
    const sourceMd = getMeetingMarkdown(selectedMeeting?.path ?? "");
    const lines = md.lines(sourceMd, Math.max(8, previewInner.columns - 1));
    ScrollArea.Root(
      frame,
      {
        id: "meeting-preview",
        label: "Meeting Preview",
        total: lines.length,
      },
      (scroll) => {
        ScrollArea.Viewport(scroll, previewInner, (vp) => {
          drawLines(frame, vp.rect, lines, vp.api.offset());
        });
      },
    );
  }

  function drawDocTab(frame: Frame, rect: Rect): void {
    const proposals = pendingProposals(liveDoc);
    if (proposals.length > 0) {
      const propHeight = Math.min(7, proposals.length + 2);
      const [docRect, propRect] = split(rect, "rows", [-1, propHeight]);
      drawDocPane(frame, docRect, "doc-scroll-full");
      drawProposalsPane(frame, propRect);
    } else {
      drawDocPane(frame, rect, "doc-scroll-full");
    }
  }

  function drawPulseTab(frame: Frame, rect: Rect): void {
    const topHeight = Math.min(11, Math.max(7, Math.floor(rect.rows * 0.42)));
    const [topRect, tableRect] = split(rect, "rows", [topHeight, -1]);

    const [chartRect, speakersRect] =
      topRect.columns >= 84
        ? split(topRect, "columns", [-6, -5], 1)
        : split(topRect, "rows", [-1, -1]);

    // Top-left: Braille multi-series cadence chart
    const chartInner = drawPanel(
      frame,
      chartRect,
      "Conversation Pace (wpm) & Copilot Signal",
      false,
    );
    if (chartInner.columns >= 12 && chartInner.rows >= 3) {
      const [legendRow, plotRect] = split(chartInner, "rows", [1, -1]);
      let lx = text(frame, legendRow.x, legendRow.y, "● Speech wpm  ", frame.theme.primary, legendRow);
      text(frame, lx, legendRow.y, "● Copilot alerts", frame.theme.code, legendRow);
      cadenceChart.draw(frame, plotRect, {
        min: 0,
        max: 160,
        format: (v) => `${Math.round(v)}`,
        series: [
          { values: cadenceSeries, style: frame.theme.primary },
          { values: copilotSeries, style: frame.theme.code },
        ],
      });
    }

    // Top-right: Speaker Talk Balance meters
    const stats = speakerStats(transcript);
    const spkInner = drawPanel(
      frame,
      speakersRect,
      `Speaker Balance (${stats.length})`,
      false,
    );
    if (spkInner.columns >= 14 && spkInner.rows >= 1) {
      if (stats.length === 0) {
        text(
          frame,
          spkInner.x,
          spkInner.y,
          truncate("No live speaker turns recorded yet.", spkInner.columns),
          frame.theme.muted,
          spkInner,
        );
      } else {
        for (let i = 0; i < stats.length && i < spkInner.rows; i++) {
          const s = stats[i];
          const y = spkInner.y + i;
          const pct = `${Math.round(s.ratio * 100)}%`.padStart(4, " ");
          const nameCol = s.speaker.slice(0, 9).padEnd(9, " ");
          const turnsLabel = ` ${pct} (${s.turns}t)`;
          const cx = text(
            frame,
            spkInner.x,
            y,
            nameCol,
            { fg: speakerColor(s.speaker), bold: true },
            spkInner,
          );
          const barW = Math.max(4, spkInner.columns - nameCol.length - turnsLabel.length - 1);
          drawMeter(
            frame,
            { x: cx + 1, y, columns: barW, rows: 1 },
            s.ratio,
            { style: { fg: speakerColor(s.speaker) }, track: frame.theme.muted },
          );
          text(
            frame,
            cx + 1 + barW,
            y,
            turnsLabel,
            frame.theme.muted,
            spkInner,
          );
        }
      }
    }

    // Bottom: Interactive Commitments & Actions Table
    const tableFocused = frame.focused === "commitments-table/content";
    const tableInner = drawPanel(
      frame,
      tableRect,
      `Commitments & Open Actions (${commitments.length})`,
      tableFocused,
    );
    if (tableInner.columns < 12 || tableInner.rows < 2) return;

    if (commitments.length === 0) {
      text(
        frame,
        tableInner.x,
        tableInner.y,
        truncate(
          "No open action items returned by `minutes actions`. Press `m` to inspect Demo commitments.",
          tableInner.columns,
        ),
        frame.theme.muted,
        tableInner,
      );
      return;
    }

    const columns: TableColumn[] = [
      { label: "Owner", width: 10 },
      { label: "State", width: 9 },
      { label: "Commitment" },
      { label: "Source", width: Math.min(28, Math.max(14, Math.floor(tableInner.columns * 0.25))) },
    ];
    const rows: TableRow[] = commitments.map((c) => ({
      value: c.id,
      cells: [
        `· ${c.owner}`,
        c.status === "done" ? "✓ DONE" : c.status === "at_risk" ? "⚠ RISK" : "○ OPEN",
        c.text,
        c.source,
      ],
    }));

    Table.Root(
      frame,
      {
        id: "commitments-table",
        label: "Commitments",
        columns,
        rows,
        value: selectedCommitmentId || rows[0].value,
        highlighted: selectedCommitmentId || rows[0].value,
        onHighlight: (val) => {
          selectedCommitmentId = val;
        },
        onValueChange: (val) => {
          selectedCommitmentId = val;
        },
      },
      (tbl) => {
        Table.Content(tbl, tableInner);
      },
    );
  }

  function drawDialogs(frame: Frame): void {
    if (dialogMode === null) return;

    if (dialogMode === "palette") {
      const commands = paletteCommands();
      const q = dialogDraft.trim().toLowerCase();
      const filtered = q
        ? commands.filter(
            (c) =>
              c.label.toLowerCase().includes(q) ||
              c.shortcut.toLowerCase().includes(q),
          )
        : commands;
      if (
        filtered.length > 0 &&
        !filtered.some((c) => c.id === paletteSelected)
      ) {
        paletteSelected = filtered[0].id;
      }

      const width = Math.min(68, Math.max(36, frame.rect.columns - 6));
      const height = Math.min(15, Math.max(8, filtered.length + 6));
      const modalRect = center(frame.rect, width, height);

      Dialog.Root(
        frame,
        {
          id: "palette-dialog",
          label: "Command Palette",
          open: true,
          title: "Command Palette · Ctrl+K",
          onOpenChange: (open) => {
            if (!open) {
              dialogMode = null;
              dialogDraft = "";
            }
          },
        },
        (dlg) => {
          Dialog.Content(dlg, modalRect, (content) => {
            const inner = inset(content.rect, [1, 1]);
            if (inner.rows < 4 || inner.columns < 12) return;
            const [inputRow, listRow, hintRow] = split(inner, "rows", [1, -1, 1]);
            paint(frame, inputRow, { bg: "#1e293b", fg: "#f8fafc" });
            Input.Root(
              frame,
              {
                id: "dialog-input",
                label: "Command Filter",
                value: dialogDraft,
                placeholder: "Type a command (Enter to run, Esc to close)…",
                onValueChange: (val) => {
                  dialogDraft = val;
                },
                onSubmit: () => {
                  const chosen =
                    filtered.find((c) => c.id === paletteSelected) ?? filtered[0];
                  dialogMode = null;
                  dialogDraft = "";
                  if (chosen) {
                    chosen.run(frame);
                  }
                },
              },
              (inp) => {
                Input.Field(inp, inputRow);
              },
            );

            const items: ListboxItem[] = filtered.map((c) => ({
              value: c.id,
              label: `▸ ${c.label}  [${c.shortcut}]`,
            }));
            if (items.length === 0) {
              text(
                frame,
                listRow.x,
                listRow.y,
                "No matching commands.",
                frame.theme.muted,
                listRow,
              );
            } else {
              Listbox.Root(
                frame,
                {
                  id: "palette-list",
                  label: "Commands",
                  items,
                  activation: "automatic",
                  value: paletteSelected || items[0].value,
                  highlighted: paletteSelected || items[0].value,
                  onHighlight: (val) => {
                    paletteSelected = val;
                  },
                  onValueChange: (val) => {
                    paletteSelected = val;
                  },
                },
                (lb) => {
                  Listbox.Content(lb, listRow);
                },
              );
            }

            text(
              frame,
              hintRow.x,
              hintRow.y,
              "Enter run · Tab select · Esc close",
              frame.theme.muted,
              hintRow,
            );
          });
        },
      );
      return;
    }

    const width = Math.min(70, Math.max(30, frame.rect.columns - 4));
    const height = 7;
    const modalRect = center(frame.rect, width, height);
    const title =
      dialogMode === "note"
        ? "Add Note to Live Meeting Doc"
        : dialogMode === "prep"
          ? "Seed Local Memory Prep Cards"
          : "Add Agenda Item";
    const placeholder =
      dialogMode === "note"
        ? "Type a note for the live meeting doc…"
        : dialogMode === "prep"
          ? "Optional filter: e.g. pricing @Sarah (or press Enter for all)…"
          : "Type a new agenda item…";

    Dialog.Root(
      frame,
      {
        id: "action-dialog",
        label: title,
        open: true,
        title,
        onOpenChange: (open) => {
          if (!open) {
            dialogMode = null;
            dialogDraft = "";
          }
        },
      },
      (dlg) => {
        Dialog.Content(dlg, modalRect, (content) => {
          const inner = inset(content.rect, [1, 1]);
          if (inner.rows < 3 || inner.columns < 10) return;
          const [promptRow, inputRow, hintRow] = split(inner, "rows", [1, 1, 1]);
          text(
            frame,
            promptRow.x,
            promptRow.y,
            dialogMode === "note"
              ? "Appends to `notes` (user-owned, mirrored to current-notes.md):"
              : dialogMode === "prep"
                ? "Queries policy-authorized local memory (`minutes doc prep`, excludes restricted):"
                : "Appends to `agenda` (user-owned, agents may update status only):",
            frame.theme.muted,
            promptRow,
          );
          paint(frame, inputRow, { bg: "#1e293b", fg: "#f8fafc" });
          Input.Root(
            frame,
            {
              id: "dialog-input",
              label: "Dialog Input",
              value: dialogDraft,
              placeholder,
              onValueChange: (val) => {
                dialogDraft = val;
              },
              onSubmit: (val) => {
                submitDialog(val);
              },
            },
            (inp) => {
              Input.Field(inp, inputRow);
            },
          );
          text(
            frame,
            hintRow.x,
            hintRow.y,
            "Enter to save · Esc to cancel",
            frame.theme.muted,
            hintRow,
          );
        });
      },
    );
  }

  function drawFooter(frame: Frame, rect: Rect): void {
    const [noticeRow, helpRow] = split(rect, "rows", [1, 1]);

    const fallbackStatus =
      mode === "demo"
        ? currentSource().hasMoreDemoBeats?.()
          ? `DEMO · press Space for next live beat · press m for real data · refreshed ${lastRefreshLabel}`
          : `DEMO · interactive workspace · press m for real Minutes data · refreshed ${lastRefreshLabel}`
        : `LIVE · failure-isolated CLI/JSON cockpit · refreshed ${lastRefreshLabel}`;
    const msg = statusNotice.text || fallbackStatus;
    const msgStyle =
      statusNotice.tone === "success"
        ? frame.theme.success
        : statusNotice.tone === "error"
          ? frame.theme.destructive
          : frame.theme.muted;
    text(
      frame,
      noticeRow.x,
      noticeRow.y,
      truncate(msg, noticeRow.columns),
      msgStyle,
      noticeRow,
    );

    paint(frame, helpRow, { bg: "#0f172a", fg: "#cbd5e1" });
    const shortcuts =
      activeTab === "meetings"
        ? " 1-4 tabs · / filter · ↑/↓ browse · P promote · c copy path · Ctrl+K commands · m demo/live · q quit "
        : " 1-4 tabs · n note · g agenda · p prep · P promote · a accept · d dismiss · Ctrl+K commands · q quit ";
    text(
      frame,
      helpRow.x,
      helpRow.y,
      truncate(shortcuts, helpRow.columns),
      { bg: "#0f172a", fg: "#cbd5e1" },
      helpRow,
    );
  }

  function view(frame: Frame): void {
    lastFrame = frame;
    if (pendingFocus) {
      frame.focused = pendingFocus;
      pendingFocus = null;
    }

    const [headerRect, mainRect, footerRect] = split(frame.rect, "rows", [
      3,
      -1,
      2,
    ]);

    drawHeader(frame, headerRect);

    if (activeTab === "live") {
      drawLiveTab(frame, mainRect);
    } else if (activeTab === "meetings") {
      drawMeetingsTab(frame, mainRect);
    } else if (activeTab === "doc") {
      drawDocTab(frame, mainRect);
    } else {
      drawPulseTab(frame, mainRect);
    }

    drawFooter(frame, footerRect);
    drawDialogs(frame);
  }

  function keys(key: Key, frame: Frame): boolean {
    if (matchesShortcut(key, "ctrl+k")) {
      if (dialogMode === "palette") {
        dialogMode = null;
        dialogDraft = "";
      } else {
        openDialog("palette");
      }
      return true;
    }

    if (dialogMode !== null) {
      return false;
    }

    if (frame.focused === "search-input/field") {
      if (key.name === "escape" || key.name === "down") {
        frame.focused = "meetings-list/content";
        return true;
      }
      return false;
    }

    if (key.name !== "char" || key.ctrl || key.alt) {
      return false;
    }

    switch (key.text) {
      case "1":
        activeTab = "live";
        return true;
      case "2":
        activeTab = "meetings";
        return true;
      case "3":
        activeTab = "doc";
        return true;
      case "4":
        activeTab = "pulse";
        return true;
      case "/":
        activeTab = "meetings";
        pendingFocus = "search-input/field";
        return true;
      case "n":
        openDialog("note");
        return true;
      case "g":
        openDialog("agenda");
        return true;
      case "p":
        openDialog("prep");
        return true;
      case "P":
        handlePromoteDoc();
        return true;
      case "a":
        return handleProposalDecision("accept");
      case "d":
        return handleProposalDecision("dismiss");
      case "c":
        copyContext(frame);
        return true;
      case " ":
        if (mode === "demo" && currentSource().hasMoreDemoBeats?.()) {
          advanceDemoBeat();
          return true;
        }
        return false;
      case "r":
        refresh(true);
        return true;
      case "m":
        setMode(mode === "demo" ? "live" : "demo");
        return true;
      case "q":
        if (key.alone) {
          options.onQuit?.();
          return true;
        }
        return false;
      default:
        return false;
    }
  }

  return {
    appOptions: {
      view,
      keys,
      mouse: true,
      theme: minutesTheme,
    },
    refresh: () => refresh(false),
    advanceDemoBeat,
    getMode: () => mode,
    getTab: () => activeTab,
  };
}

export interface ParsedCliArgs {
  help: boolean;
  version: boolean;
  demo: boolean;
  demoStream: boolean;
  autoPlay: boolean;
  tab: CockpitTab;
}

export function parseCliArgs(argv: string[]): ParsedCliArgs {
  let help = false;
  let version = false;
  let demo = false;
  let demoStream = false;
  let autoPlay = false;
  let tab: CockpitTab = "live";

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "-h" || arg === "--help") {
      help = true;
    } else if (arg === "-v" || arg === "--version") {
      version = true;
    } else if (arg === "--demo") {
      demo = true;
    } else if (arg === "--play") {
      demo = true;
      demoStream = true;
      autoPlay = true;
    } else if (arg === "--demo-stream") {
      demo = true;
      demoStream = true;
    } else if (arg === "--tab" && argv[i + 1]) {
      const next = argv[++i];
      if (next === "live" || next === "meetings" || next === "doc" || next === "pulse") {
        tab = next;
      }
    }
  }
  return { help, version, demo, demoStream, autoPlay, tab };
}

function printHelp(): void {
  process.stdout.write(
    [
      "minutes-tui — Interactive terminal cockpit for Minutes (Labs prototype)",
      "",
      "Usage:",
      "  minutes-tui                 Launch connected to live Minutes CLI & ~/.minutes/live-doc",
      "  minutes-tui --play          Guided interactive demo call (auto-streams contradiction card; press a to approve)",
      "  minutes-tui --demo          Launch with interactive demo meeting, proposals & archive",
      "  minutes-tui --demo-stream   Step through live demo beats manually with Space",
      "  minutes-tui --tab meetings  Start on a specific tab (live | meetings | doc | pulse)",
      "  minutes-tui --version       Print package version",
      "",
      "Keys:",
      "  1-4         Switch tabs (Live Cockpit / Meetings / Meeting Doc / Pulse & Actions)",
      "  Ctrl+K      Open Command Palette",
      "  Tab         Move focus between panes",
      "  /           Fuzzy-filter Meetings archive",
      "  n / g       Add Note / Agenda item to live meeting doc",
      "  p / P       Seed local-memory Prep cards / Promote approved doc to selected meeting",
      "  a / d       Accept / Dismiss highlighted agent proposal",
      "  c           Copy rendered Meeting Doc or selected meeting path (OSC 52)",
      "  Space       Advance next live demo beat (in --play or --demo-stream mode)",
      "  r           Refresh live state",
      "  m           Toggle Demo / Live data mode",
      "  q / Ctrl+C  Quit",
      "",
    ].join("\n"),
  );
}

const isMain =
  process.argv[1] !== undefined &&
  import.meta.url === pathToFileURL(process.argv[1]).href;

if (isMain) {
  const args = parseCliArgs(process.argv.slice(2));
  if (args.help) {
    printHelp();
    process.exit(0);
  }
  if (args.version) {
    process.stdout.write("minutes-tui 0.1.0\n");
    process.exit(0);
  }

  let stopApp: (() => void) | null = null;
  const demoSource = createDemoDataSource({ streamMode: args.demoStream });
  const controller = createCockpit({
    demoSource,
    initialMode: args.demo ? "demo" : "live",
    initialTab: args.tab,
    animateWaveform: true,
    onQuit: () => stopApp?.(),
  });

  const app = runApp(controller.appOptions);
  let playTimer: ReturnType<typeof setInterval> | null = null;
  if (args.autoPlay) {
    playTimer = setInterval(() => {
      if (!controller.advanceDemoBeat()) {
        if (playTimer) clearInterval(playTimer);
        playTimer = null;
        return;
      }
      app.redraw();
    }, 3200);
    playTimer.unref();
  }

  const timer = setInterval(() => {
    controller.refresh();
    app.redraw();
  }, 2000);
  timer.unref();

  stopApp = () => {
    clearInterval(timer);
    if (playTimer) clearInterval(playTimer);
    app.stop();
  };
}
