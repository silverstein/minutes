#!/usr/bin/env node
import { pathToFileURL } from "node:url";
import {
  center,
  createFilter,
  createMarkdown,
  createSpring,
  defaultTheme,
  Dialog,
  drawBox,
  drawLines,
  drawMatches,
  drawMeter,
  drawSparkline,
  Input,
  inset,
  Listbox,
  mergeStyles,
  paint,
  runApp,
  ScrollArea,
  split,
  Tabs,
  text,
  truncate,
  wrap,
} from "tui";
import type { AppOptions, Frame, Key, ListboxItem, Rect, Theme } from "tui";
import {
  agendaProgress,
  CliMinutesDataSource,
  createDemoDataSource,
  formatShortDate,
  pendingProposals,
  renderMeetingDocMarkdown,
  sanitizeLine,
} from "./data.ts";
import type {
  CaptureStatus,
  MeetingDoc,
  MeetingSummary,
  MinutesDataSource,
  PendingProposal,
  TranscriptLine,
} from "./data.ts";

export type CockpitTab = "live" | "meetings" | "doc";
type DialogMode = null | "note" | "agenda";

export interface CockpitOptions {
  liveSource?: MinutesDataSource;
  demoSource?: MinutesDataSource;
  initialMode?: "live" | "demo";
  initialTab?: CockpitTab;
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
  // Leading bullet prevents Listbox typeahead from hijacking single-letter hotkeys (a/d/n/g/q).
  return {
    value: `${proposal.section}:${proposal.item.id}`,
    label: `● [${kind}] ${sanitizeLine(proposal.item.text)}`,
  };
}

export interface CockpitController {
  appOptions: AppOptions;
  refresh: () => void;
  getMode: () => "live" | "demo";
  getTab: () => CockpitTab;
}

export function createCockpit(options: CockpitOptions = {}): CockpitController {
  const liveSource = options.liveSource ?? new CliMinutesDataSource();
  const demoSource = options.demoSource ?? createDemoDataSource();
  let mode: "live" | "demo" = options.initialMode ?? "live";
  let activeTab: CockpitTab = options.initialTab ?? "live";
  let dialogMode: DialogMode = null;
  let dialogDraft = "";
  let searchQuery = "";
  let selectedMeetingPath = "";
  let selectedProposalKey = "";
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
  let meetingSearchLines: string[] = [];
  const markdownCache = new Map<string, string>();
  let activityHistory: number[] =
    mode === "demo"
      ? [2, 3, 2, 4, 5, 3, 6, 4, 5, 7, 5, 6]
      : [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

  // Spring-animated agenda completion bar
  const progressSpring = createSpring(0, { stiffness: 160, damping: 24 });

  // Incremental fuzzy filter for meetings
  const filter = createFilter();
  let filterSourceVersion = 0;
  let lastFilteredVersion = -1;

  // Markdown renderer (lazily bound to the frame's Styles/Theme)
  let mdRenderer: ReturnType<typeof createMarkdown> | null = null;
  let mdStylesRef: Frame["styles"] | null = null;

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

    const progress = agendaProgress(liveDoc);
    progressSpring.to(progress.ratio);

    // Push a lightweight cadence tick for the sparkline
    const cadenceSample =
      transcript.length > 0
        ? Math.min(10, Math.max(1, (transcript.length % 7) + (liveDoc?.revision ?? 0) % 4 + 1))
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

  // Initial synchronous hydration so frame 1 is immediately rich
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
        ? [2, 3, 2, 4, 5, 3, 6, 4, 5, 7, 5, 6]
        : [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    refresh(false);
    statusNotice = {
      text:
        mode === "demo"
          ? "Switched to interactive DEMO mode (sample live meeting + meetings archive)."
          : "Switched to LIVE mode (reading real Minutes CLI & ~/.minutes/live-doc).",
      tone: "success",
    };
  }

  function openDialog(next: Exclude<DialogMode, null>): void {
    if (!liveDoc) {
      statusNotice = {
        text: "No active live meeting doc. Start a meeting doc (`minutes doc init`) or press `m` for Demo mode.",
        tone: "error",
      };
      return;
    }
    dialogMode = next;
    dialogDraft = "";
    pendingFocus = "dialog-input/field";
  }

  function submitDialog(rawValue: string): void {
    const trimmed = sanitizeLine(rawValue);
    const kind = dialogMode;
    dialogMode = null;
    dialogDraft = "";
    if (!kind || !trimmed) {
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

    // Row 0: brand + status badge + doc rev + sparkline + agenda meter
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
      x = text(
        frame,
        x,
        topRow.y,
        " ◆ DEMO ",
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
        proposalsCount > 0 ? ` · ${proposalsCount} pending` : "";
      x = text(
        frame,
        x,
        topRow.y,
        `doc ${docState}${proposalBadge}`,
        proposalsCount > 0 ? frame.theme.primary : frame.theme.muted,
        topRow,
      );
    } else {
      x = text(frame, x, topRow.y, "no live doc", frame.theme.muted, topRow);
    }

    // Right side of header: sparkline + spring-animated agenda meter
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

    // Row 1: Interactive Tabs
    const tabItems: ListboxItem[] = [
      { value: "live", label: "[1] Live Cockpit" },
      { value: "meetings", label: `[2] Meetings (${meetings.length})` },
      { value: "doc", label: "[3] Meeting Doc" },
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

    // Row 2: Subtle divider rule
    text(
      frame,
      ruleRow.x,
      ruleRow.y,
      "─".repeat(Math.max(0, ruleRow.columns)),
      frame.theme.border,
      ruleRow,
    );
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

    // Pre-wrap transcript turns into styled display rows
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
          "All agent-proposed decisions & questions resolved. Press `n` to add a note or `g` for agenda.",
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
    const proposalHeight = proposals.length > 0 ? Math.min(7, proposals.length + 2) : 3;

    if (rect.columns >= 90) {
      const [leftCol, rightCol] = split(rect, "columns", [-5, -6], 1);
      drawTranscriptPane(frame, leftCol);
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
    // Re-sync filter if the underlying meetings list changed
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

    // Search Bar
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

    // Left: Filtered Meetings Listbox with match highlighting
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
        // Leading dot keeps single-key shortcuts free from typeahead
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
            // Keep highlighted item scrolled into view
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

    // Right: Rendered Markdown Preview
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

  function drawDialogs(frame: Frame): void {
    if (dialogMode === null) return;
    const width = Math.min(70, Math.max(30, frame.rect.columns - 4));
    const height = 7;
    const modalRect = center(frame.rect, width, height);
    const title =
      dialogMode === "note"
        ? " Add Note to Live Meeting Doc "
        : " Add Agenda Item ";
    const placeholder =
      dialogMode === "note"
        ? "Type a note for the live meeting doc…"
        : "Type a new agenda item…";

    Dialog.Root(
      frame,
      {
        id: "action-dialog",
        label: title.trim(),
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

    // Status/toast line
    const fallbackStatus =
      mode === "demo"
        ? `DEMO · interactive sample workspace · press m for live data · refreshed ${lastRefreshLabel}`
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

    // Contextual keybinding bar
    paint(frame, helpRow, { bg: "#0f172a", fg: "#cbd5e1" });
    const shortcuts =
      activeTab === "meetings"
        ? " 1-3 tabs · Tab focus · / filter · ↑/↓ browse · c copy path · r refresh · m demo/live · q quit "
        : " 1-3 tabs · Tab focus · n note · g agenda · a accept · d dismiss · c copy doc · / search · r refresh · m demo/live · q quit ";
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
    } else {
      drawDocTab(frame, mainRect);
    }

    drawFooter(frame, footerRect);
    drawDialogs(frame);
  }

  function keys(key: Key, frame: Frame): boolean {
    if (dialogMode !== null) {
      return false;
    }

    // If the user is typing in the Meetings search box, let Esc or Down jump to the list.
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
      case "a":
        return handleProposalDecision("accept");
      case "d":
        return handleProposalDecision("dismiss");
      case "c":
        if (activeTab === "meetings" && selectedMeetingPath) {
          frame.copy(selectedMeetingPath);
          statusNotice = {
            text: `Copied meeting path to clipboard: ${selectedMeetingPath}`,
            tone: "success",
          };
          return true;
        }
        if (liveDoc) {
          frame.copy(renderMeetingDocMarkdown(liveDoc));
          statusNotice = {
            text: "Copied rendered Meeting Doc markdown to clipboard.",
            tone: "success",
          };
          return true;
        }
        statusNotice = { text: "Nothing selected to copy.", tone: "muted" };
        return true;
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
    getMode: () => mode,
    getTab: () => activeTab,
  };
}

function parseCliArgs(argv: string[]): {
  help: boolean;
  demo: boolean;
  tab: CockpitTab;
} {
  let help = false;
  let demo = false;
  let tab: CockpitTab = "live";

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "-h" || arg === "--help") {
      help = true;
    } else if (arg === "--demo") {
      demo = true;
    } else if (arg === "--tab" && argv[i + 1]) {
      const next = argv[++i];
      if (next === "live" || next === "meetings" || next === "doc") {
        tab = next;
      }
    }
  }
  return { help, demo, tab };
}

function printHelp(): void {
  process.stdout.write(
    [
      "minutes-tui — Interactive terminal cockpit for Minutes (Labs prototype)",
      "",
      "Usage:",
      "  npm start                  Launch connected to live Minutes CLI & ~/.minutes/live-doc",
      "  npm start -- --demo        Launch with interactive demo meeting, proposals & archive",
      "  npm start -- --tab meetings  Start on a specific tab (live | meetings | doc)",
      "",
      "Keys:",
      "  1 / 2 / 3   Switch tabs (Live Cockpit / Meetings / Meeting Doc)",
      "  Tab         Move focus between panes",
      "  /           Fuzzy-filter Meetings archive",
      "  n / g       Add Note / Agenda item to live meeting doc",
      "  a / d       Accept / Dismiss highlighted agent proposal",
      "  c           Copy rendered Meeting Doc or selected meeting path (OSC 52)",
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

  let stopApp: (() => void) | null = null;
  const controller = createCockpit({
    initialMode: args.demo ? "demo" : "live",
    initialTab: args.tab,
    onQuit: () => stopApp?.(),
  });

  const app = runApp(controller.appOptions);
  stopApp = () => {
    clearInterval(timer);
    app.stop();
  };

  // Gentle 2s background poll so live transcripts & agent writes stream in automatically.
  const timer = setInterval(() => {
    controller.refresh();
    app.redraw();
  }, 2000);
  timer.unref();
}
