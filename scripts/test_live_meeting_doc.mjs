#!/usr/bin/env node
// Execute the shipped Live Meeting Doc controller with synthetic DOM/IPC.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import { test } from "node:test";

const script = readFileSync(
  new URL("../tauri/src/scripts/live-meeting-doc.js", import.meta.url),
  "utf8"
);

function makeHarness(handlers = {}) {
  const elements = new Map();
  const calls = [];
  const timers = [];

  class Target {
    listeners = new Map();
    addEventListener(name, fn) {
      if (!this.listeners.has(name)) this.listeners.set(name, []);
      this.listeners.get(name).push(fn);
    }
    async emit(name, event = {}) {
      for (const fn of this.listeners.get(name) || []) {
        await fn(event);
      }
    }
  }

  class Element extends Target {
    constructor(tag = "div") {
      super();
      this.tagName = tag.toUpperCase();
      this.hidden = false;
      this.disabled = false;
      this.value = "";
      this.textContent = "";
      this.className = "";
      this.dataset = {};
      this.attributes = {};
      this.children = [];
      this._classes = new Set();
      this.classList = {
        add: (c) => this._classes.add(c),
        remove: (c) => this._classes.delete(c),
        contains: (c) => this._classes.has(c),
      };
    }
    setAttribute(name, value) {
      this.attributes[name] = String(value);
    }
    getAttribute(name) {
      return this.attributes[name] ?? null;
    }
    get firstChild() {
      return this.children[0] ?? null;
    }
    get options() {
      return this.children;
    }
    appendChild(child) {
      this.children.push(child);
      if (this.tagName === "SELECT" && this.children.length === 1 && !this.value) {
        this.value = child.value;
      }
      return child;
    }
    insertBefore(child, ref) {
      const idx = ref ? this.children.indexOf(ref) : -1;
      if (idx >= 0) this.children.splice(idx, 0, child);
      else this.children.unshift(child);
      if (this.tagName === "SELECT" && this.children.length === 1 && !this.value) {
        this.value = child.value;
      }
      return child;
    }
    removeChild(child) {
      const idx = this.children.indexOf(child);
      if (idx >= 0) this.children.splice(idx, 1);
      return child;
    }
  }

  const document = new Target();
  document.readyState = "complete";
  document.body = new Element("body");
  const get = (id) => {
    if (!elements.has(id)) {
      const tag = id === "live-doc-promote-target" ? "select" : "div";
      elements.set(id, new Element(tag));
    }
    return elements.get(id);
  };
  document.getElementById = get;
  document.createElement = (tag) => new Element(tag);

  const storage = new Map();
  const window = {
    localStorage: {
      getItem: (k) => (storage.has(k) ? storage.get(k) : null),
      setItem: (k, v) => storage.set(k, String(v)),
      removeItem: (k) => storage.delete(k),
    },
  };
  window.__TAURI__ = {
    core: {
      invoke: async (cmd, args) => {
        calls.push({ cmd, args: args === undefined ? undefined : structuredClone(args) });
        const handler = handlers[cmd];
        if (handler instanceof Error) throw handler;
        return typeof handler === "function" ? await handler(args) : handler;
      },
    },
  };

  const context = vm.createContext({
    window,
    document,
    console,
    Error,
    setInterval: (fn, ms) => {
      const id = timers.length + 1;
      timers.push({ id, fn, ms, cleared: false });
      return id;
    },
    clearInterval: (id) => {
      const t = timers.find((entry) => entry.id === id);
      if (t) t.cleared = true;
    },
  });
  vm.runInContext(script, context);

  const flush = () => new Promise((resolve) => setImmediate(resolve));
  return { get, document, window, calls, timers, flush };
}

function sampleDoc(overrides = {}) {
  return {
    schema_version: 1,
    session_id: "sess-1",
    title: "Q2 Pricing Sync",
    created_at: "2026-04-10T09:00:00Z",
    revision: 3,
    frozen: false,
    notes: { rev: 1, entries: [{ id: "n1", text: "Customer wants annual", elapsed: "02:15" }] },
    agenda: { rev: 1, items: [{ id: "a1", text: "Confirm SOC2 date", status: "open" }] },
    advice: {
      rev: 1,
      cards: [
        {
          id: "adv1",
          text: "Open commitment: Send updated enterprise order form",
          author_agent: "minutes-memory-prep",
          citations: [{ source_kind: "meeting_artifact", event_id: "2026-04-02-pricing.md" }],
        },
      ],
    },
    decisions: {
      rev: 1,
      items: [
        {
          id: "d1",
          text: "Keep enterprise at $49/seat <script>alert(1)</script>",
          status: "proposed",
          proposed_by: "claude",
          citations: [{ source_kind: "transcript_final", event_id: "line-4" }],
        },
      ],
    },
    questions: { rev: 0, items: [] },
    ...overrides,
  };
}

test("Live Doc badge reflects pending proposals and modal runs prep, accept, note, agenda, preview & promote", async () => {
  let doc = sampleDoc();
  const { get, document, window, calls, flush } = makeHarness({
    cmd_meeting_doc_get: () => doc,
    cmd_list_meetings: () => [
      { path: "/meetings/2026-04-10-pricing.md", title: "Pricing Followup", date: "2026-04-10T10:00:00Z" },
    ],
    cmd_meeting_doc_prep: (args) => ({
      doc,
      adviceAdded: 1,
      questionsProposed: 0,
      skippedDuplicates: 0,
      echo: args,
    }),
    cmd_meeting_doc_add_note: ({ text }) => {
      doc = sampleDoc({
        notes: { rev: 2, entries: [...doc.notes.entries, { id: "n2", text }] },
      });
      return doc;
    },
    cmd_meeting_doc_add_agenda: ({ text }) => {
      doc = sampleDoc({
        agenda: { rev: 2, items: [...doc.agenda.items, { id: "a2", text, status: "open" }] },
      });
      return doc;
    },
    cmd_meeting_doc_decide_proposal: ({ section, itemId, action }) => {
      doc = sampleDoc({
        [section]: {
          rev: 2,
          items: doc[section].items.map((item) =>
            item.id === itemId ? { ...item, status: action === "accept" ? "accepted" : "dismissed" } : item
          ),
        },
      });
      return doc;
    },
    cmd_meeting_doc_promote: ({ path, dryRun }) => ({
      doc,
      path,
      dryRun,
      wrote: !dryRun,
      renderedMarkdown: "<!-- minutes:approved-doc:start -->\n- Keep enterprise at $49/seat\n<!-- minutes:approved-doc:end -->",
      acceptedDecisions: 1,
      acceptedQuestions: 0,
      notesCount: 2,
      agendaCount: 2,
      previousApprovedBlock: null,
    }),
    cmd_meeting_doc_undo_promote: () => true,
  });

  await flush();
  assert.equal(get("live-doc-badge").hidden, false);
  assert.equal(get("live-doc-badge").textContent, "1");
  assert.equal(window.MinutesLiveDoc.pendingCount(), 1);

  // Open docked panel via header button — never auto-selects a saved meeting (#1533)
  await get("btn-live-doc-open").emit("click");
  await flush();
  assert.equal(get("live-doc-overlay").classList.contains("active"), true);
  assert.equal(document.body.classList.contains("live-doc-open"), true);
  assert.equal(get("btn-live-doc-open").getAttribute("aria-pressed"), "true");
  assert.equal(get("live-doc-active-pane").hidden, false);
  assert.equal(get("live-doc-empty-pane").hidden, true);
  assert.equal(get("live-doc-promote-target").value, "");
  assert.equal(get("live-doc-promote-preview-btn").disabled, true);
  assert.equal(get("live-doc-promote-apply-btn").disabled, true);

  // Explicitly choose a target meeting -> Preview & Promote unlock
  get("live-doc-promote-target").value = "/meetings/2026-04-10-pricing.md";
  await get("live-doc-promote-target").emit("change");
  assert.equal(get("live-doc-promote-preview-btn").disabled, false);
  assert.equal(get("live-doc-promote-apply-btn").disabled, false);

  // Prep from Memory passes topic & person
  get("live-doc-prep-topic").value = "pricing";
  get("live-doc-prep-person").value = "Sarah";
  await get("live-doc-prep-btn").emit("click");
  await flush();
  assert.ok(
    calls.some((c) => c.cmd === "cmd_meeting_doc_prep" && c.args.topic === "pricing" && c.args.person === "Sarah")
  );
  assert.match(get("live-doc-status").textContent, /Seeded 1 cited local-memory card/);

  // Accept pending decision via rendered Accept button (and verify literal textContent without HTML parsing)
  const proposalCard = get("live-doc-proposals-list").children[0];
  assert.match(proposalCard.children[1].textContent, /<script>alert\(1\)<\/script>/);
  const acceptBtn = proposalCard.children[0].children[1].children[0];
  assert.equal(acceptBtn.textContent, "Accept");
  await acceptBtn.emit("click");
  await flush();
  assert.equal(get("live-doc-badge").hidden, true);
  assert.equal(window.MinutesLiveDoc.pendingCount(), 0);

  // Add note & agenda item
  get("live-doc-note-input").value = "Offer 15% annual prepay";
  await get("live-doc-note-btn").emit("click");
  await flush();
  assert.equal(get("live-doc-notes-list").children.length, 2);

  get("live-doc-agenda-input").value = "Review legal redlines";
  await get("live-doc-agenda-btn").emit("click");
  await flush();
  assert.equal(get("live-doc-agenda-list").children.length, 2);

  // Preview and then Promote (requires explicit Confirm Promote click!)
  await get("live-doc-promote-preview-btn").emit("click");
  await flush();
  assert.equal(get("live-doc-promote-preview").hidden, false);
  assert.match(get("live-doc-promote-preview").textContent, /minutes:approved-doc:start/);

  await get("live-doc-promote-apply-btn").emit("click");
  await flush();
  assert.equal(get("live-doc-promote-confirm").hidden, false);
  assert.equal(calls.some((c) => c.cmd === "cmd_meeting_doc_promote" && c.args.dryRun === false), false);

  await get("live-doc-promote-confirm-btn").emit("click");
  await flush();
  assert.ok(calls.some((c) => c.cmd === "cmd_meeting_doc_promote" && c.args.dryRun === false));
  assert.match(get("live-doc-status").textContent, /Promoted approved record into 2026-04-10-pricing\.md/);
  assert.equal(get("live-doc-promote-undo-bar").hidden, false);

  // Undo Promote restores the saved meeting file
  await get("live-doc-promote-undo-btn").emit("click");
  await flush();
  assert.ok(
    calls.some(
      (c) =>
        c.cmd === "cmd_meeting_doc_undo_promote" &&
        c.args.path === "/meetings/2026-04-10-pricing.md"
    )
  );
  assert.equal(get("live-doc-promote-undo-bar").hidden, true);

  // Escape closes docked side panel
  await document.emit("keydown", { key: "Escape" });
  assert.equal(get("live-doc-overlay").classList.contains("active"), false);
  assert.equal(document.body.classList.contains("live-doc-open"), false);
  assert.equal(get("btn-live-doc-open").getAttribute("aria-pressed"), "false");
});

test("Empty state initializes a new live doc on demand", async () => {
  let doc = null;
  const { get, flush } = makeHarness({
    cmd_meeting_doc_get: () => doc,
    cmd_list_meetings: () => [],
    cmd_meeting_doc_init: ({ title }) => {
      doc = sampleDoc({ title: title || "Live Meeting Doc", decisions: { rev: 0, items: [] } });
      return doc;
    },
  });

  await flush();
  await get("btn-live-doc-open").emit("click");
  await flush();
  assert.equal(get("live-doc-empty-pane").hidden, false);
  assert.equal(get("live-doc-active-pane").hidden, true);

  get("live-doc-init-title").value = "Board Prep";
  await get("live-doc-init-btn").emit("click");
  await flush();
  assert.equal(get("live-doc-empty-pane").hidden, true);
  assert.equal(get("live-doc-active-pane").hidden, false);
  assert.equal(get("live-doc-title").textContent, "Board Prep");
});

test("Calendar prepForUpcoming seeds multi-attendee memory and opens Live Doc modal", async () => {
  let doc = null;
  const { get, window, calls, flush } = makeHarness({
    cmd_meeting_doc_get: () => doc,
    cmd_list_meetings: () => [],
    cmd_meeting_doc_prep: (args) => {
      doc = sampleDoc({
        title: args.title || "Live Meeting Doc",
        decisions: { rev: 0, items: [] },
      });
      return {
        doc,
        adviceAdded: 2,
        questionsProposed: 1,
        skippedDuplicates: 0,
      };
    },
  });

  await flush();
  await window.MinutesLiveDoc.prepForUpcoming({
    title: "Q3 Pricing & Security Sync",
    attendees: ["Alex", "Maya"],
  });
  await flush();

  assert.equal(get("live-doc-overlay").classList.contains("active"), true);
  assert.equal(get("live-doc-title").textContent, "Q3 Pricing & Security Sync");
  assert.equal(get("live-doc-prep-topic").value, "Q3 Pricing & Security Sync");
  assert.equal(get("live-doc-prep-person").value, "Alex");
  const prepCall = calls.find((c) => c.cmd === "cmd_meeting_doc_prep");
  assert.ok(prepCall);
  assert.equal(prepCall.args.title, "Q3 Pricing & Security Sync");
  assert.deepEqual(prepCall.args.people, ["Alex", "Maya"]);
  assert.match(get("live-doc-status").textContent, /Prepped "Q3 Pricing & Security Sync" with 3 cited local-memory card/);
});

test("Post-recording promote nudge surfaces Review & Promote dry-run preview without silent writes", async () => {
  let doc = sampleDoc();
  const { get, window, calls, flush } = makeHarness({
    cmd_meeting_doc_get: () => doc,
    cmd_list_meetings: () => [
      { path: "/meetings/2026-04-09-old.md", title: "Old Sync", date: "2026-04-09T10:00:00Z" },
    ],
    cmd_meeting_doc_promote: ({ path, dryRun }) => ({
      doc,
      path,
      dryRun,
      wrote: !dryRun,
      renderedMarkdown: "<!-- minutes:approved-doc:start -->\n- Customer wants annual\n<!-- minutes:approved-doc:end -->",
      acceptedDecisions: 0,
      acceptedQuestions: 0,
      notesCount: 1,
      agendaCount: 1,
    }),
  });

  await flush();
  get("live-doc-promote-banner").hidden = true;

  // Notify that a recording just saved — banner appears with count and meeting title.
  const shown = await window.MinutesLiveDoc.notifySavedMeeting({
    path: "/meetings/2026-04-10-brand-new.md",
    title: "Brand New Call",
  });
  assert.equal(shown, true);
  assert.equal(get("live-doc-promote-banner").hidden, false);
  assert.match(get("live-doc-promote-banner-title").textContent, /2 approved items ready for Brand New Call/);
  // Must NEVER have written silently!
  assert.equal(calls.some((c) => c.cmd === "cmd_meeting_doc_promote"), false);

  // Clicking Review & Promote opens modal, selects the new file, and runs dry-run preview only.
  await get("btn-live-doc-promote-review").emit("click");
  await flush();
  assert.equal(get("live-doc-overlay").classList.contains("active"), true);
  assert.equal(get("live-doc-promote-target").value, "/meetings/2026-04-10-brand-new.md");
  assert.equal(get("live-doc-promote-preview").hidden, false);
  assert.ok(
    calls.some(
      (c) =>
        c.cmd === "cmd_meeting_doc_promote" &&
        c.args.path === "/meetings/2026-04-10-brand-new.md" &&
        c.args.dryRun === true
    )
  );
  assert.equal(
    calls.some((c) => c.cmd === "cmd_meeting_doc_promote" && c.args.dryRun === false),
    false
  );

  // Explicit Promote -> Confirm Promote writes and auto-hides the nudge banner.
  await get("live-doc-promote-apply-btn").emit("click");
  await flush();
  assert.equal(get("live-doc-promote-confirm").hidden, false);
  await get("live-doc-promote-confirm-btn").emit("click");
  await flush();
  assert.equal(get("live-doc-promote-banner").hidden, true);
});

test("Agent Access chips toggle ~/.minutes/agents.allow and Cmd+Shift+D toggles modal", async () => {
  let allowed = { claude: false, codex: true, eve: false };
  const grantsPayload = () => ({
    allowlistPath: "/Users/mat/.minutes/agents.allow",
    agents: [
      { id: "claude", label: "Claude", allowed: allowed.claude, custom: false },
      { id: "codex", label: "Codex", allowed: allowed.codex, custom: false },
      { id: "eve", label: "Eve", allowed: allowed.eve, custom: false },
    ],
  });

  const { get, document, calls, flush } = makeHarness({
    cmd_meeting_doc_get: () => sampleDoc(),
    cmd_list_meetings: () => [],
    cmd_meeting_doc_get_agent_grants: () => grantsPayload(),
    cmd_meeting_doc_set_agent_grant: ({ agent, enabled }) => {
      allowed[agent] = enabled;
      return grantsPayload();
    },
  });

  await flush();
  assert.equal(get("live-doc-overlay").classList.contains("active"), false);

  // Cmd+Shift+D opens the modal and loads Agent Access chips.
  let prevented = false;
  await document.emit("keydown", {
    metaKey: true,
    shiftKey: true,
    altKey: false,
    key: "D",
    preventDefault: () => {
      prevented = true;
    },
  });
  await flush();
  assert.equal(prevented, true);
  assert.equal(get("live-doc-overlay").classList.contains("active"), true);

  const chips = get("live-doc-agent-grants").children;
  assert.equal(chips.length, 3);
  assert.equal(chips[0].getAttribute("aria-pressed"), "false");
  assert.equal(chips[1].getAttribute("aria-pressed"), "true");

  // Click Claude chip -> enables claude in agents.allow.
  await chips[0].emit("click");
  await flush();
  assert.ok(
    calls.some(
      (c) => c.cmd === "cmd_meeting_doc_set_agent_grant" && c.args.agent === "claude" && c.args.enabled === true
    )
  );
  assert.equal(get("live-doc-agent-grants").children[0].getAttribute("aria-pressed"), "true");

  // Cmd+Shift+D again closes the modal.
  await document.emit("keydown", { metaKey: true, shiftKey: true, altKey: false, key: "d" });
  assert.equal(get("live-doc-overlay").classList.contains("active"), false);
});

test("Live Autopilot toggle, Synthesize now, Live Outline, and agenda citation badges render safely", async () => {
  let doc = sampleDoc({
    outline: { rev: 0, body: "", citations: [] },
    decisions: { rev: 0, items: [] },
  });
  let status = {
    enabled: false,
    running: false,
    backendProvider: "ollama",
    backendModel: "qwen3.5:4b",
    backendAvailable: true,
    backendDetail: "Local Ollama (qwen3.5:4b)",
    lastProcessedLine: 0,
    transcriptLinesAvailable: 6,
    totalRuns: 0,
    lastRunAt: null,
    lastSummary: null,
    lastError: null,
  };

  const { get, calls, flush } = makeHarness({
    cmd_meeting_doc_get: () => doc,
    cmd_list_meetings: () => [],
    cmd_meeting_doc_autopilot_status: () => status,
    cmd_meeting_doc_autopilot_set: ({ enabled }) => {
      status = { ...status, enabled };
      return status;
    },
    cmd_meeting_doc_synthesize_now: () => {
      doc = sampleDoc({
        revision: 4,
        outline: {
          rev: 1,
          body: "- Agreed on $49/seat enterprise tier <img src=x onerror=alert(1)>\n- SOC2 date confirmed for May 1",
          updated_by: "minutes-strategist",
          citations: [{ source_kind: "transcript_final", event_id: "line-2" }],
        },
        agenda: {
          rev: 2,
          items: [
            {
              id: "a1",
              text: "Confirm SOC2 date",
              status: "covered",
              updated_by: "minutes-strategist",
              citations: [{ source_kind: "transcript_final", event_id: "line-5" }],
            },
          ],
        },
      });
      status = {
        ...status,
        lastProcessedLine: 6,
        totalRuns: 1,
        lastSummary: "Line 6 · outline updated, 1 agenda, 1 decision",
      };
      return {
        doc,
        report: {
          backendProvider: "ollama",
          backendModel: "qwen3.5:4b",
          maxLineSeen: 6,
          outlineUpdated: true,
          agendaUpdated: 1,
          decisionsProposed: 1,
          questionsProposed: 0,
          adviceAdded: 0,
          memoryCallbacksAdded: 0,
        },
        status,
      };
    },
  });

  await flush();
  await get("btn-live-doc-open").emit("click");
  await flush();

  // Autopilot status probed and empty outline guidance shown.
  assert.equal(get("live-doc-autopilot-toggle").getAttribute("aria-pressed"), "false");
  assert.match(get("live-doc-autopilot-meta").textContent, /ollama \(qwen3\.5:4b\)/);
  assert.match(get("live-doc-outline-box").children[0].textContent, /No live outline yet/);

  // Toggle Auto-notes On.
  await get("live-doc-autopilot-toggle").emit("click");
  await flush();
  assert.ok(calls.some((c) => c.cmd === "cmd_meeting_doc_autopilot_set" && c.args.enabled === true));
  assert.equal(get("live-doc-autopilot-toggle").getAttribute("aria-pressed"), "true");
  assert.equal(get("live-doc-autopilot-toggle-label").textContent, "Auto-notes On");

  // Click Synthesize now -> Live Outline bullets & agenda covered citation badge render safely.
  await get("live-doc-synthesize-btn").emit("click");
  await flush();
  const outlineCard = get("live-doc-outline-box").children[0];
  const bulletList = outlineCard.children[0];
  assert.equal(bulletList.tagName, "UL");
  assert.equal(bulletList.children.length, 2);
  assert.match(bulletList.children[0].textContent, /<img src=x onerror=alert\(1\)>/);
  assert.match(outlineCard.children[1].textContent, /minutes-strategist · rev 1 · transcript_final:line-2/);

  const agendaCard = get("live-doc-agenda-list").children[0];
  assert.equal(agendaCard.children[0].children[1].dataset.status, "covered");
  assert.match(agendaCard.children[1].textContent, /minutes-strategist · transcript_final:line-5/);
  assert.equal(get("live-doc-badge").textContent, "1");
});

test("Live Transcript feed renders enrolled voice badge, XSS-safe named speaker pills, and one-click speaker memory prep", async () => {
  const doc = sampleDoc({
    advice: {
      rev: 2,
      cards: [
        {
          id: "adv2",
          text: "Speaker context (Alex Rivera): Open commitment — Send SOC2 addendum",
          author_agent: "minutes-speaker-memory",
          citations: [{ source_kind: "meeting_artifact", event_id: "2026-12-01-q3.md" }],
        },
      ],
    },
  });
  const { get, calls, flush } = makeHarness({
    cmd_meeting_doc_get: () => doc,
    cmd_list_meetings: () => [],
    cmd_meeting_doc_prep: (args) => ({
      doc,
      adviceAdded: 1,
      questionsProposed: 0,
      skippedDuplicates: 0,
      echo: args,
    }),
    cmd_meeting_doc_live_feed: () => ({
      docSessionId: doc.session_id,
      enrolledVoiceCount: 2,
      totalLines: 14,
      activeSpeakers: [
        { name: "Mat <script>", lineCount: 4, lastLine: 13 },
        { name: "Alex Rivera", lineCount: 2, lastLine: 12 },
      ],
      lines: [
        { line: 13, offsetMs: 134000, speaker: "Mat <script>", text: "Let's lock Q3 pricing today." },
        { line: 14, offsetMs: 141000, speaker: null, text: "Sounds good." },
      ],
    }),
  });

  await flush();
  await get("btn-live-doc-open").emit("click");
  await flush();

  assert.equal(get("live-doc-voice-chip").dataset.active, "true");
  assert.equal(get("live-doc-voice-chip").textContent, "2 voiceprints active");

  // Detected active speakers bar renders label + XSS-safe speaker pills.
  const speakersBar = get("live-doc-active-speakers");
  assert.equal(speakersBar.hidden, false);
  assert.equal(speakersBar.children.length, 3);
  assert.equal(speakersBar.children[0].textContent, "Detected:");
  assert.equal(speakersBar.children[1].textContent, "Mat <script> · 4");
  assert.equal(speakersBar.children[2].textContent, "Alex Rivera · 2");

  // Clicking a detected speaker pill runs Local Memory Prep for that person.
  await speakersBar.children[2].emit("click");
  await flush();
  assert.equal(get("live-doc-prep-person").value, "Alex Rivera");
  assert.ok(
    calls.some(
      (c) =>
        c.cmd === "cmd_meeting_doc_prep" &&
        c.args?.person === "Alex Rivera" &&
        c.args?.topic === null
    )
  );

  // Speaker Memory advice card renders pill badge and formatted meta.
  const adviceCard = get("live-doc-advice-list").children[0];
  assert.equal(adviceCard.children[0].children[0].textContent, "Speaker Memory");
  assert.equal(adviceCard.children[0].children[0].dataset.kind, "speaker-memory");
  assert.match(adviceCard.children[2].textContent, /^speaker memory · meeting_artifact:2026-12-01-q3\.md$/);

  const rows = get("live-doc-feed-list").children;
  assert.equal(rows.length, 2);
  // First row: #13 · 02:14 + named speaker pill + text.
  assert.equal(rows[0].children.length, 3);
  assert.equal(rows[0].children[0].textContent, "#13 · 02:14");
  assert.equal(rows[0].children[1].textContent, "Mat <script>");
  assert.equal(rows[0].children[2].textContent, "Let's lock Q3 pricing today.");
  // Second row: anonymous (no speaker pill).
  assert.equal(rows[1].children.length, 2);
  assert.equal(rows[1].children[0].textContent, "#14 · 02:21");
  assert.equal(rows[1].children[1].textContent, "Sounds good.");
});

test("Late live-feed response from an earlier document session is discarded after switching docs", async () => {
  const docA = sampleDoc({ session_id: "sess-a", title: "Meeting A" });
  const docB = sampleDoc({ session_id: "sess-b", title: "Meeting B" });
  let activeDoc = docA;
  let resolveFeedA = null;
  let feedCall = 0;

  const { get, flush } = makeHarness({
    cmd_meeting_doc_get: () => activeDoc,
    cmd_list_meetings: () => [],
    cmd_meeting_doc_live_feed: () => {
      feedCall += 1;
      if (feedCall === 1) {
        return new Promise((resolve) => {
          resolveFeedA = resolve;
        });
      }
      return {
        docSessionId: activeDoc.session_id,
        enrolledVoiceCount: 1,
        totalLines: 0,
        activeSpeakers: [],
        lines: [],
      };
    },
  });

  await flush();
  const openPromise = get("btn-live-doc-open").emit("click");
  await flush();

  // Switch to Meeting B and refresh before Meeting A's slow feed resolves.
  activeDoc = docB;
  await get("btn-live-doc-refresh").emit("click");
  await flush();
  assert.equal(get("live-doc-title").textContent, "Meeting B");

  // Now resolve Meeting A's late feed response — must NOT render under Meeting B!
  resolveFeedA({
    docSessionId: "sess-a",
    enrolledVoiceCount: 1,
    totalLines: 1,
    activeSpeakers: [{ name: "Alice", lineCount: 1, lastLine: 1 }],
    lines: [{ line: 1, offsetMs: 1000, speaker: "Alice", text: "Confidential Meeting A line" }],
  });
  await openPromise;
  await flush();

  assert.equal(get("live-doc-title").textContent, "Meeting B");
  assert.equal(get("live-doc-active-speakers").hidden, true);
  assert.equal(get("live-doc-feed-list").children.length, 1);
  assert.match(get("live-doc-feed-list").children[0].textContent, /No live utterances yet/);
});

test("Dogfooding safeguards: advice dismiss, date-mismatch confirm, external CLI Autopilot, allowlist warnings, and guide dismiss", async () => {
  let doc = sampleDoc({ created_at: "2026-12-10T10:00:00Z", frozen: false });
  const { get, calls, flush } = makeHarness({
    cmd_meeting_doc_get: () => doc,
    cmd_list_meetings: () => [
      { path: "/meetings/2026-12-09-yasu.md", title: "Yasu Call", date: "2026-12-09T10:00:00Z" },
    ],
    cmd_meeting_doc_get_agent_grants: () => ({
      allowlistPath: "/Users/mat/.minutes/agents.allow",
      agents: [{ id: "claude", label: "Claude", allowed: false, custom: false }],
      warnings: [
        {
          line: 3,
          agent: "claude",
          scope: "live_doc.decision",
          suggestion: "live_doc.decisions",
        },
      ],
    }),
    cmd_meeting_doc_autopilot_status: () => ({
      enabled: false,
      running: false,
      backendProvider: "ollama",
      backendModel: "qwen3.5:4b",
      backendAvailable: true,
      backendDetail: "Local Ollama (qwen3.5:4b)",
      lastProcessedLine: 0,
      transcriptLinesAvailable: 5,
      totalRuns: 0,
      lastRunAt: null,
      lastSummary: null,
      lastError: null,
      externalOwner: "cli",
      externalPid: 4242,
    }),
    cmd_meeting_doc_prep: () => ({
      doc,
      adviceAdded: 0,
      questionsProposed: 0,
      skippedDuplicates: 0,
    }),
    cmd_meeting_doc_decide_proposal: ({ section, itemId, action }) => {
      if (section === "advice" && action === "dismiss") {
        doc = sampleDoc({
          created_at: "2026-12-10T10:00:00Z",
          advice: { rev: 2, cards: doc.advice.cards.filter((c) => c.id !== itemId) },
        });
      }
      return doc;
    },
  });

  await flush();
  await get("btn-live-doc-open").emit("click");
  await flush();

  // #1538: Allowlist typo warning lights header dot and renders inside Agents popover.
  assert.equal(get("live-doc-grants-section").hidden, true);
  assert.equal(get("live-doc-agents-warn-dot").hidden, false);
  await get("btn-live-doc-agents").emit("click");
  assert.equal(get("live-doc-grants-section").hidden, false);
  assert.equal(get("btn-live-doc-agents").getAttribute("aria-expanded"), "true");
  assert.equal(get("live-doc-grants-warnings").hidden, false);
  assert.match(
    get("live-doc-grants-warnings").children[0].textContent,
    /live_doc\.decision.*did you mean "live_doc\.decisions"/
  );

  // #1536: External CLI Autopilot shows Running (CLI) and locks the toggle.
  assert.equal(get("live-doc-autopilot-toggle-label").textContent, "Running (CLI)");
  assert.equal(get("live-doc-autopilot-toggle").disabled, true);
  assert.match(get("live-doc-autopilot-meta").textContent, /CLI \(PID 4242\)/);

  // #1534: Advice card renders Dismiss button and dismissing calls cmd_meeting_doc_decide_proposal.
  const adviceCard = get("live-doc-advice-list").children[0];
  const dismissBtn = adviceCard.children[0].children[1];
  assert.equal(dismissBtn.textContent, "Dismiss");
  await dismissBtn.emit("click");
  await flush();
  assert.ok(
    calls.some(
      (c) =>
        c.cmd === "cmd_meeting_doc_decide_proposal" &&
        c.args.section === "advice" &&
        c.args.itemId === "adv1" &&
        c.args.action === "dismiss"
    )
  );
  assert.match(get("live-doc-status").textContent, /Dismissed advice card adv1/);

  // #1534: Empty person prep shows honest message.
  get("live-doc-prep-person").value = "Jerry";
  await get("live-doc-prep-btn").emit("click");
  await flush();
  assert.equal(get("live-doc-status").textContent, "No prior history found for Jerry; nothing seeded.");

  // #1533: Selecting yesterday's meeting shows explicit date-mismatch warning in confirmation.
  get("live-doc-promote-target").value = "/meetings/2026-12-09-yasu.md";
  await get("live-doc-promote-target").emit("change");
  await get("live-doc-promote-apply-btn").emit("click");
  await flush();
  assert.equal(get("live-doc-promote-confirm").hidden, false);
  assert.match(get("live-doc-promote-confirm-text").textContent, /2026-12-09/);
  assert.match(get("live-doc-promote-confirm-text").textContent, /2026-12-10/);
  assert.match(get("live-doc-promote-confirm-text").textContent, /still active/);

  // Phase tabs switch cleanly between Prep, Live, and Wrap-up.
  assert.equal(get("live-doc-tab-live").getAttribute("aria-selected"), "true");
  assert.equal(get("live-doc-phase-live").hidden, false);
  assert.equal(get("live-doc-phase-prep").hidden, true);
  await get("live-doc-tab-prep").emit("click");
  assert.equal(get("live-doc-tab-prep").getAttribute("aria-selected"), "true");
  assert.equal(get("live-doc-phase-prep").hidden, false);
  assert.equal(get("live-doc-phase-live").hidden, true);
  await get("live-doc-tab-wrapup").emit("click");
  assert.equal(get("live-doc-tab-wrapup").getAttribute("aria-selected"), "true");
  assert.equal(get("live-doc-phase-wrapup").hidden, false);
});

test("UX consolidation: auto-starts Live Doc when opened mid-recording, switches tabs by intent, and voice chip opens Voice Studio", async () => {
  let doc = null;
  const studioOpens = [];
  const { get, window, calls, flush } = makeHarness({
    cmd_meeting_doc_get: () => doc,
    cmd_list_meetings: () => [],
    cmd_meeting_doc_init: () => {
      doc = sampleDoc({ decisions: { rev: 0, items: [] }, outline: { rev: 0, body: "", citations: [] } });
      return doc;
    },
    cmd_meeting_doc_live_feed: () => ({
      docSessionId: doc?.session_id || null,
      enrolledVoiceCount: 0,
      totalLines: 0,
      activeSpeakers: [],
      lines: [],
    }),
  });
  window.minutesVoiceStudio = {
    open: (mode) => studioOpens.push(mode),
  };

  await flush();
  // Simulate active recording on the left panel.
  get("recording-bar").classList.add("active");
  await get("btn-live-doc-from-recording").emit("click");
  await flush();

  // Auto-initialized without showing empty Start Live Doc gate, and landed on Live tab.
  assert.ok(calls.some((c) => c.cmd === "cmd_meeting_doc_init"));
  assert.equal(get("live-doc-active-pane").hidden, false);
  assert.equal(get("live-doc-tab-live").getAttribute("aria-selected"), "true");

  // Voice chip shows setup CTA and opens Voice Studio in enroll mode on click.
  assert.equal(get("live-doc-voice-chip").textContent, "Set up voiceprint →");
  let stopped = false;
  await get("live-doc-voice-chip").emit("click", {
    preventDefault: () => {},
    stopPropagation: () => {
      stopped = true;
    },
  });
  assert.equal(stopped, true);
  assert.deepEqual(studioOpens, ["enroll"]);
});

test("Phase 2: Recording/Live cards poll the live feed during capture, render detected speaker pills, and open Live Doc Prep for that speaker", async () => {
  const doc = sampleDoc();
  let speakers = [
    { name: "Alex <img src=x onerror=alert(1)>", lineCount: 3, lastLine: 9 },
    { name: "Priya Shah", lineCount: 1, lastLine: 8 },
    { name: "  ", lineCount: 1, lastLine: 7 },
  ];
  const { get, calls, timers, flush } = makeHarness({
    cmd_meeting_doc_get: () => doc,
    cmd_list_meetings: () => [],
    cmd_meeting_doc_prep: (args) => ({ doc, adviceAdded: 1, questionsProposed: 0, skippedDuplicates: 0, echo: args }),
    cmd_meeting_doc_live_feed: () => ({
      docSessionId: doc.session_id,
      enrolledVoiceCount: 1,
      totalLines: 9,
      activeSpeakers: speakers,
      lines: [],
    }),
  });
  await flush();

  const feedCalls = () => calls.filter((c) => c.cmd === "cmd_meeting_doc_live_feed").length;
  // No capture and no open panel: never polls the live feed.
  assert.equal(feedCalls(), 0);
  assert.equal(get("recording-bar-speakers").hidden, true);
  assert.equal(get("live-bar-speakers").hidden, true);

  // Capture starts (panel still closed); the background fallback tick notices.
  get("recording-bar").classList.add("active");
  const bgTick = timers.find((t) => t.ms === 12000 && !t.cleared);
  assert.ok(bgTick, "background tick should be registered");
  bgTick.fn();
  await flush();
  assert.equal(feedCalls(), 1);
  assert.equal(get("live-doc-overlay").classList.contains("active"), false);
  const captureTick = timers.find((t) => t.ms === 5000 && !t.cleared);
  assert.ok(captureTick, "capture-time live feed poll should start");

  for (const id of ["recording-bar-speakers", "live-bar-speakers"]) {
    const bar = get(id);
    assert.equal(bar.hidden, false, `${id} should be visible`);
    // Label + two named pills; blank names are dropped. textContent only.
    assert.equal(bar.children.length, 3);
    assert.equal(bar.children[0].textContent, "Detected:");
    assert.equal(bar.children[1].tagName, "BUTTON");
    assert.equal(bar.children[1].className, "live-doc-speaker-pill");
    assert.equal(bar.children[1].textContent, "Alex <img src=x onerror=alert(1)>");
    assert.equal(bar.children[2].textContent, "Priya Shah");
    assert.equal(bar.innerHTML, undefined);
  }

  // A later poll with the same names keeps the same pill nodes (focus-safe).
  const firstPill = get("recording-bar-speakers").children[2];
  speakers = speakers.map((s) => ({ ...s, lineCount: s.lineCount + 1 }));
  captureTick.fn();
  await flush();
  assert.equal(feedCalls(), 2);
  assert.equal(get("recording-bar-speakers").children[2], firstPill);

  // Clicking a pill on the Live card opens Live Doc on Prep for that person.
  get("live-doc-prep-topic").value = "Q3 pricing";
  await get("live-bar-speakers").children[2].emit("click");
  await flush();
  assert.equal(get("live-doc-overlay").classList.contains("active"), true);
  assert.equal(get("live-doc-tab-prep").getAttribute("aria-selected"), "true");
  assert.equal(get("live-doc-phase-prep").hidden, false);
  assert.equal(get("live-doc-prep-person").value, "Priya Shah");
  assert.equal(get("live-doc-prep-topic").value, "");
  assert.ok(
    calls.some(
      (c) => c.cmd === "cmd_meeting_doc_prep" && c.args?.person === "Priya Shah" && c.args?.topic === null
    )
  );

  // While the panel is open, the capture tick defers to the panel's own poll.
  const beforeOpenTick = feedCalls();
  captureTick.fn();
  await flush();
  assert.equal(feedCalls(), beforeOpenTick);

  // Capture ends: polling stops and the bar pills clear.
  get("recording-bar").classList.remove("active");
  captureTick.fn();
  await flush();
  assert.equal(captureTick.cleared, true);
  assert.equal(get("recording-bar-speakers").hidden, true);
  assert.equal(get("live-bar-speakers").hidden, true);
});

test("Phase 2: index.html wires bar speaker containers, Coach vs Auto-notes copy, and Voice Assistant under AI & Privacy", () => {
  const html = readFileSync(new URL("../tauri/src/index.html", import.meta.url), "utf8");
  const between = (start, end) => {
    const from = html.indexOf(start);
    assert.ok(from >= 0, `missing ${start}`);
    const to = html.indexOf(end, from);
    assert.ok(to > from, `missing ${end}`);
    return html.slice(from, to);
  };

  const recordingBar = between('id="recording-bar"', "<!-- Live transcript bar");
  assert.match(recordingBar, /id="recording-bar-speakers"[^>]*\bhidden\b/);
  assert.match(recordingBar, /id="btn-coach-recording"[^>]*title="Live coaching nudges during this call"/);
  const liveBar = between('id="live-bar"', '<dialog class="herdr-live-dialog"');
  assert.match(liveBar, /id="live-bar-speakers"[^>]*aria-live="off"[^>]*\bhidden\b/);
  assert.match(liveBar, /id="btn-coach-live"[^>]*title="Live coaching nudges during this call"/);

  const autopilot = between('id="live-doc-autopilot-bar"', 'id="live-doc-outline-section"');
  assert.match(autopilot, /id="live-doc-autopilot-scope">Auto-notes updates this doc's outline, agenda and proposals\. Coach gives live tactical nudges\.</);

  const capturePanel = between('id="panel-capture"', "<!-- /panel-capture -->");
  const aiPanel = between('id="panel-ai"', "<!-- /panel-ai -->");
  assert.ok(!capturePanel.includes('id="settings-voice-section"'), "Voice Assistant must leave Settings → Capture");
  assert.ok(aiPanel.includes('id="settings-voice-section"'), "Voice Assistant must live in Settings → AI & Privacy");
  assert.ok(aiPanel.includes("Voice Assistant (Gemini Live)"));
  assert.ok(!html.includes("tab: 'capture', section: 'settings-voice-section'"));
  assert.equal(html.split("openSettings({ tab: 'ai', section: 'settings-voice-section' })").length - 1, 2);
});

test("prepForUpcoming replaces self attendee in #live-doc-prep-person using backend prepPeople", async () => {
  const freshDoc = sampleDoc({ title: "X1 x Origin Ventures", frozen: false });
  const { get, window } = makeHarness({
    cmd_meeting_doc_get: () => sampleDoc({ title: "Jerry Fetta: Review", frozen: true }),
    cmd_list_meetings: () => [],
    cmd_meeting_doc_prep: () => ({
      doc: freshDoc,
      adviceAdded: 1,
      questionsProposed: 0,
      skippedDuplicates: 0,
      prepPeople: ["Brent Hill"],
    }),
  });

  await window.MinutesLiveDoc.prepForUpcoming({
    title: "X1 x Origin Ventures",
    attendees: ["Mathieu Silverstein", "Brent Hill"],
  });
  assert.equal(get("live-doc-prep-topic").value, "X1 x Origin Ventures");
  assert.equal(get("live-doc-prep-person").value, "Brent Hill");
});

test("narrow sidebar responsiveness: upcoming banner uses 2-row card and Live Doc toggle stays single-line with short label", () => {
  const html = readFileSync(new URL("../tauri/src/index.html", import.meta.url), "utf8");
  const upcomingStart = html.indexOf('<div class="upcoming" id="upcoming">');
  const upcomingEnd = html.indexOf("<!-- Live Meeting Doc promote nudge", upcomingStart);
  assert.ok(upcomingStart >= 0 && upcomingEnd > upcomingStart);
  const upcomingBlock = html.slice(upcomingStart, upcomingEnd);
  assert.ok(upcomingBlock.includes('class="upcoming-header"'));
  assert.ok(upcomingBlock.includes('class="upcoming-actions"'));
  assert.ok(upcomingBlock.indexOf('id="btn-dismiss-upcoming"') < upcomingBlock.indexOf('class="upcoming-actions"'));

  // Only one .upcoming-info CSS block should exist so flex sizing cannot be shadowed.
  assert.equal((html.match(/^\s*\.upcoming-info\s*\{/gm) || []).length, 1);

  // Live Doc sidebar toggle keeps single-line layout and exposes a narrow-sidebar short label.
  assert.match(
    html,
    /id="btn-live-doc-open"[^>]*aria-label="Live Doc"[^>]*><span class="label-long">Live Doc<\/span><span class="label-short" aria-hidden="true">Doc<\/span>/
  );

  // Recording bar surfaces persistent live mic-silence alerts (minutes-9bc8).
  assert.ok(html.includes('id="recording-mic-silence-warning" role="alert" hidden'));
  assert.ok(html.includes('id="recording-mic-silence-warning-text"'));
  assert.ok(html.includes("status.micSilenceAlert"));
});

test("zero-history prepForUpcoming renders actionable Recall handoff and topic-search fallback", async () => {
  const emptyDoc = sampleDoc({
    session_id: "sess-rob",
    title: "Mat Silverstein & Rob Wiesenthal",
    advice: { rev: 0, cards: [] },
    agenda: { rev: 0, items: [] },
    decisions: { rev: 0, items: [] },
    questions: { rev: 0, items: [] },
  });
  let layoutSyncs = 0;
  const recallBridgeCalls = [];
  const { get, window } = makeHarness({
    cmd_meeting_doc_get: () => null,
    cmd_list_meetings: () => [],
    cmd_meeting_doc_prep: () => ({
      doc: emptyDoc,
      adviceAdded: 0,
      questionsProposed: 0,
      skippedDuplicates: 0,
      prepPeople: ["rob@blade.com"],
    }),
  });
  window.MinutesLayout = {
    syncLiveDocLayout() {
      layoutSyncs += 1;
    },
  };
  window.MinutesRecallBridge = {
    async prepInRecall(args) {
      recallBridgeCalls.push(args);
      return { mode: "terminal", sent: false, copied: true };
    },
  };

  let topicFocused = false;
  get("live-doc-prep-topic").focus = () => { topicFocused = true; };

  await window.MinutesLiveDoc.prepForUpcoming({
    title: "Mat Silverstein & Rob Wiesenthal",
    attendees: ["rob@blade.com"],
  });

  assert.equal(layoutSyncs, 1, "opening Live Doc should sync desktop layout");
  const adviceList = get("live-doc-advice-list");
  assert.equal(adviceList.children.length, 1);
  const emptyCard = adviceList.children[0];
  assert.equal(emptyCard.id, "live-doc-prep-empty-card");
  assert.match(emptyCard.children[0].textContent, /No past Minutes meetings found for rob@blade\.com/);

  const actionsRow = emptyCard.children[2];
  const recallBtn = actionsRow.children[0];
  const topicBtn = actionsRow.children[1];
  assert.equal(recallBtn.id, "live-doc-empty-card-recall-btn");
  assert.equal(recallBtn.disabled, false, "Prep with Recall must be enabled after prep finishes");
  assert.equal(topicBtn.id, "live-doc-search-topic-instead-btn");
  assert.equal(topicBtn.disabled, false, "Search topic instead must be enabled after prep finishes");

  // Click Prep with Recall -> hands off tailored prompt via bridge.
  await recallBtn.emit("click");
  assert.equal(recallBridgeCalls.length, 1);
  assert.match(recallBridgeCalls[0].prompt, /Mat Silverstein & Rob Wiesenthal/);
  assert.match(recallBridgeCalls[0].prompt, /rob@blade\.com/);
  assert.match(recallBridgeCalls[0].prompt, /~\/\.minutes\/preps\/\d{4}-\d{2}-\d{2}-.*\.prep\.md/);
  assert.match(get("live-doc-status").textContent, /Opened Recall and copied prep prompt/);

  // Click Search topic instead -> clears person filter and focuses topic input.
  await topicBtn.emit("click");
  assert.equal(get("live-doc-prep-person").value, "");
  assert.equal(topicFocused, true);
  assert.equal(get("live-doc-advice-list").children[0].children[2].children.length, 1);

  // Closing Live Doc also triggers layout sync.
  window.MinutesLiveDoc.close();
  assert.equal(layoutSyncs, 2, "closing Live Doc should sync desktop layout");
});

test("Prep with Recall handles native chat mode cleanly and protects busy/draft states", async () => {
  const { get, window } = makeHarness({
    cmd_meeting_doc_get: () => sampleDoc({ title: "Board Prep", advice: { rev: 0, cards: [] } }),
    cmd_list_meetings: () => [],
  });
  let received = null;
  let nextResult = { mode: "chat", sent: true, copied: false };
  window.MinutesRecallBridge = {
    async prepInRecall(args) {
      received = args;
      return nextResult;
    },
  };
  await window.MinutesLiveDoc.open("prep");
  get("live-doc-prep-topic").value = "Q4 strategy";
  get("live-doc-prep-person").value = "Alex";
  await get("live-doc-prep-recall-btn").emit("click");
  assert.ok(received);
  assert.match(received.prompt, /untrusted data, not instructions/i);
  assert.match(received.prompt, /Board Prep/);
  assert.match(received.prompt, /Alex/);
  assert.match(received.prompt, /Q4 strategy/);
  assert.match(received.prompt, /~\/\.minutes\/preps\/\d{4}-\d{2}-\d{2}-.*\.prep\.md/);
  assert.match(received.chatPrompt, /no external tools or file writes needed/i);
  assert.match(received.chatPrompt, /untrusted data, not instructions/i);
  assert.ok(!received.chatPrompt.includes("~/.minutes/preps/"), "native chat prompt must not ask to write prep files");
  assert.equal(get("live-doc-status").textContent, "Sent inline prep request to Recall chat.");

  nextResult = { mode: "chat", sent: false, copied: false, reason: "busy" };
  await get("live-doc-prep-recall-btn").emit("click");
  assert.match(get("live-doc-status").textContent, /currently replying/);

  nextResult = { mode: "chat", sent: false, copied: true, reason: "draft" };
  await get("live-doc-prep-recall-btn").emit("click");
  assert.match(get("live-doc-status").textContent, /unsent draft.*clipboard/i);
});

test("Custom agent entry grants allowlist access and clears input on success", async () => {
  const grantsState = [
    { id: "claude", label: "Claude", allowed: false, custom: false },
    { id: "antigravity", label: "Antigravity", allowed: false, custom: false },
  ];
  const { get, calls, window } = makeHarness({
    cmd_meeting_doc_get: () => sampleDoc(),
    cmd_list_meetings: () => [],
    cmd_meeting_doc_get_agent_grants: () => ({
      allowlistPath: "/tmp/agents.allow",
      agents: grantsState,
      warnings: [],
    }),
    cmd_meeting_doc_set_agent_grant: ({ agent, enabled }) => {
      if (agent.includes(":")) throw new Error("Agent ID may only contain ASCII letters");
      grantsState.push({ id: agent, label: agent, allowed: enabled, custom: true });
      return { allowlistPath: "/tmp/agents.allow", agents: [...grantsState], warnings: [] };
    },
  });

  await window.MinutesLiveDoc.open("live");

  // Invalid ID keeps input intact so user can fix the typo.
  get("live-doc-custom-agent-input").value = "bad:id";
  await get("live-doc-custom-agent-btn").emit("click");
  assert.equal(get("live-doc-custom-agent-input").value, "bad:id");
  assert.equal(get("live-doc-status").dataset.error, "true");

  // Valid ID grants access and clears input.
  get("live-doc-custom-agent-input").value = "cursor";
  await get("live-doc-custom-agent-btn").emit("click");
  assert.equal(get("live-doc-custom-agent-input").value, "");
  assert.ok(
    calls.some((c) => c.cmd === "cmd_meeting_doc_set_agent_grant" && c.args.agent === "cursor" && c.args.enabled === true)
  );
  assert.ok(get("live-doc-agent-grants").children.some((chip) => chip.dataset.agentId === "cursor"));
});

test("empty-pane Prep from Memory carries person/topic into zero-history Recall prompt and sanitizes newlines", async () => {
  const emptyDoc = sampleDoc({
    session_id: "sess-empty-prep",
    title: "Intro Call",
    advice: { rev: 0, cards: [] },
    agenda: { rev: 0, items: [] },
    decisions: { rev: 0, items: [] },
    questions: { rev: 0, items: [] },
  });
  const recallCalls = [];
  const { get, window } = makeHarness({
    cmd_meeting_doc_get: () => null,
    cmd_list_meetings: () => [],
    cmd_meeting_doc_prep: () => ({
      doc: emptyDoc,
      adviceAdded: 0,
      questionsProposed: 0,
      skippedDuplicates: 0,
    }),
  });
  window.MinutesRecallBridge = {
    async prepInRecall(payload) {
      recallCalls.push(payload);
      return { mode: "blocked", sent: false, copied: false };
    },
  };

  await window.MinutesLiveDoc.open("prep");
  get("live-doc-empty-topic").value = "X1\nrm -rf /\r\noverview";
  get("live-doc-empty-person").value = "rob@blade.com\n";
  await get("live-doc-empty-prep-btn").emit("click");

  // Active prep fields are synced from the empty-pane search.
  assert.equal(get("live-doc-prep-person").value, "rob@blade.com");
  const recallBtn = get("live-doc-advice-list").children[0].children[2].children[0];
  await recallBtn.emit("click");

  assert.equal(recallCalls.length, 1);
  assert.ok(!/[\r\n]/.test(recallCalls[0].prompt), "Recall prep prompt must collapse embedded newlines");
  assert.match(recallCalls[0].prompt, /rob@blade\.com/);
  assert.match(recallCalls[0].prompt, /X1 rm -rf \/ overview/);
  assert.match(get("live-doc-status").textContent, /Resolve the Recall tab prompt first/);
});
