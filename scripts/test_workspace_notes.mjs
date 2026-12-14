#!/usr/bin/env node
// Execute the shipped harness-workspace notes controller (RFC 0009) with a
// synthetic DOM, Tauri IPC, events, and fake timers.
import assert from "node:assert/strict";
import { createHash, webcrypto } from "node:crypto";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import { test } from "node:test";

const script = readFileSync(
  new URL("../tauri/src/scripts/workspace-notes.js", import.meta.url),
  "utf8"
);

const sha = (text) => createHash("sha256").update(text, "utf8").digest("hex");

function makeHarness(handlers = {}) {
  const elements = new Map();
  const calls = [];
  const listeners = new Map();
  let timeouts = [];
  let nextTimer = 1;

  class Element {
    constructor(tagName = "div") {
      this.tagName = tagName.toUpperCase();
      this.hidden = false;
      this.disabled = false;
      this.value = "";
      this.className = "";
      this.type = "";
      this.title = "";
      this.children = [];
      this.attributes = {};
      this.ownText = "";
      this.dataset = {};
      this.selectionStart = 0;
      this.selectionEnd = 0;
      this.listeners = new Map();
    }
    get textContent() {
      return this.ownText + this.children.map((child) => child.textContent).join("");
    }
    set textContent(text) {
      this.ownText = String(text);
      this.children = [];
    }
    append(...nodes) {
      for (const node of nodes) {
        this.children.push(typeof node === "string" ? { textContent: node, children: [] } : node);
      }
    }
    replaceChildren(...nodes) {
      this.ownText = "";
      this.children = [];
      this.append(...nodes);
    }
    setAttribute(name, value) {
      this.attributes[name] = String(value);
    }
    getAttribute(name) {
      return this.attributes[name] ?? null;
    }
    addEventListener(name, fn) {
      if (!this.listeners.has(name)) this.listeners.set(name, []);
      this.listeners.get(name).push(fn);
    }
    async emit(name, event = {}) {
      for (const fn of this.listeners.get(name) || []) await fn(event);
    }
    setSelectionRange(start, end) {
      this.selectionStart = start;
      this.selectionEnd = end;
    }
  }

  const get = (id) => {
    if (!elements.has(id)) elements.set(id, new Element());
    return elements.get(id);
  };
  const document = {
    readyState: "complete",
    getElementById: get,
    createElement: (tag) => new Element(tag),
    addEventListener() {},
  };
  const window = {
    __TAURI__: {
      core: {
        invoke: async (cmd, args) => {
          calls.push({ cmd, args: args === undefined ? undefined : structuredClone(args) });
          const handler = handlers[cmd];
          if (handler instanceof Error) throw handler;
          return typeof handler === "function" ? await handler(args) : structuredClone(handler);
        },
      },
      event: {
        listen: async (name, fn) => {
          listeners.set(name, fn);
          return () => listeners.delete(name);
        },
      },
    },
  };
  const context = vm.createContext({
    window,
    document,
    console,
    Error,
    Promise,
    Set,
    Array,
    Uint8Array,
    Math,
    String,
    Number,
    TextEncoder,
    crypto: webcrypto,
    setTimeout: (fn, ms) => {
      const id = nextTimer++;
      timeouts.push({ id, fn, ms });
      return id;
    },
    clearTimeout: (id) => {
      timeouts = timeouts.filter((t) => t.id !== id);
    },
    setInterval: () => nextTimer++,
    clearInterval: () => {},
  });
  vm.runInContext(script, context);

  const flush = async () => {
    for (let i = 0; i < 6; i += 1) await new Promise((resolve) => setImmediate(resolve));
  };
  /** Fire pending timeouts (optionally only those due within `maxMs`). */
  const runTimers = async (maxMs = Infinity) => {
    const due = timeouts.filter((t) => t.ms <= maxMs);
    timeouts = timeouts.filter((t) => t.ms > maxMs);
    for (const t of due) await t.fn();
    await flush();
  };
  const fire = async (name) => {
    await listeners.get(name)?.({ payload: null });
    await flush();
  };
  const type = async (text) => {
    const ed = get("live-doc-workspace-editor");
    ed.value = text;
    await ed.emit("input");
  };
  return { get, calls, flush, runTimers, fire, type, handlers, window };
}

const BASE = "# Notes\n\n## Risks\n- none\n\n## Decisions\n- pending\n";

function activeStatus(overrides = {}) {
  const notes = overrides.notes_content ?? BASE;
  return {
    is_active: true,
    is_restricted: false,
    session_id: "s1",
    title: "Design review",
    workspace_path: "/home/me/.minutes/workspace",
    notes_path: "/home/me/.minutes/workspace/live/notes.md",
    transcript_md_path: "/home/me/.minutes/workspace/live/transcript.md",
    notes_content: notes,
    notes_hash: sha(notes),
    lifecycle: "active",
    room_command: "minutes room --agent codex",
    notice: null,
    ...overrides,
  };
}

const saveCalls = (h) => h.calls.filter((c) => c.cmd === "cmd_workspace_save_notes");

test("active session binds the editor to live/notes.md and hides legacy notes", async () => {
  const h = makeHarness({ cmd_workspace_status: activeStatus() });
  await h.flush();
  assert.equal(h.get("live-doc-workspace-section").hidden, false);
  assert.equal(h.get("live-doc-workspace-restricted").hidden, true);
  assert.equal(h.get("live-doc-legacy-notes-section").hidden, true);
  assert.equal(h.get("live-doc-workspace-editor").value, BASE);
  assert.equal(h.get("live-doc-workspace-cmd").textContent, "minutes room --agent codex");
  assert.equal(h.get("live-doc-workspace-pill").dataset.kind, "synced");
});

test("restricted session shows the honest notice and retains no content", async () => {
  let restricted = false;
  const h = makeHarness({
    cmd_workspace_status: () =>
      restricted
        ? { is_active: false, is_restricted: true, notice: "Restricted session — harness workspace disabled" }
        : activeStatus(),
  });
  await h.flush();
  restricted = true;
  await h.fire("workspace:session-changed");
  assert.equal(h.get("live-doc-workspace-section").hidden, true);
  assert.equal(h.get("live-doc-workspace-restricted").hidden, false);
  assert.equal(h.get("live-doc-legacy-notes-section").hidden, false);
  assert.equal(h.get("live-doc-workspace-editor").value, "");
  assert.equal(h.window.MinutesWorkspaceNotes.state().sessionId, null);
});

test("external edit reloads instantly when the desktop buffer is clean", async () => {
  const external = `${BASE}\n## Codex\n- proposed fix\n`;
  const h = makeHarness({
    cmd_workspace_status: activeStatus(),
    cmd_workspace_read_notes: { session_id: "s1", content: external, hash: sha(external), exists: true },
  });
  await h.flush();
  await h.fire("workspace:notes-changed");
  assert.equal(h.get("live-doc-workspace-editor").value, external);
  assert.equal(h.get("live-doc-workspace-pill").textContent, "Synced with live/notes.md");
  assert.equal(saveCalls(h).length, 0);
});

test("external edit never overwrites unsaved local edits; save merges instead", async () => {
  const external = BASE.replace("- pending", "- ship Friday");
  const local = BASE.replace("- none", "- rate limits");
  const merged = local.replace("- pending", "- ship Friday");
  const h = makeHarness({
    cmd_workspace_status: activeStatus(),
    cmd_workspace_read_notes: { session_id: "s1", content: external, hash: sha(external), exists: true },
    cmd_workspace_save_notes: { outcome: "merged", session_id: "s1", content: merged, hash: sha(merged) },
  });
  await h.flush();
  await h.type(local);
  await h.fire("workspace:notes-changed");
  assert.equal(h.get("live-doc-workspace-editor").value, local, "local buffer preserved");
  await h.runTimers();
  const [save] = saveCalls(h);
  assert.deepEqual(save.args.request, {
    session_id: "s1",
    base_hash: sha(BASE),
    base_content: BASE,
    local_content: local,
  });
  assert.equal(h.get("live-doc-workspace-editor").value, merged);
  assert.equal(h.get("live-doc-workspace-pill").textContent, "Merged external edit");
});

test("typing during a save keeps the sent text as the merge base", async () => {
  const sent = BASE.replace("- none", "- a");
  const h = makeHarness({ cmd_workspace_status: activeStatus() });
  h.handlers.cmd_workspace_save_notes = async () => {
    h.get("live-doc-workspace-editor").value = `${sent}- still typing\n`;
    return { outcome: "saved", session_id: "s1", content: sent, hash: sha(sent) };
  };
  await h.flush();
  await h.type(sent);
  await h.runTimers();
  assert.equal(h.get("live-doc-workspace-editor").value, `${sent}- still typing\n`);
  await h.runTimers();
  const second = saveCalls(h)[1];
  assert.equal(second.args.request.base_content, sent);
  assert.equal(second.args.request.base_hash, sha(sent));
});

test("overlapping edits show the conflict bar; keep mine resolves explicitly", async () => {
  const local = BASE.replace("- pending", "- ship Monday");
  const external = BASE.replace("- pending", "- ship Friday");
  const h = makeHarness({
    cmd_workspace_status: activeStatus(),
    cmd_workspace_save_notes: {
      outcome: "conflict",
      session_id: "s1",
      local_content: local,
      external_content: external,
      external_hash: sha(external),
      recovery_path: "/home/me/.minutes/recovery/s1/conflict-1",
    },
    cmd_workspace_resolve_conflict: { outcome: "saved", session_id: "s1", content: local, hash: sha(local) },
  });
  await h.flush();
  await h.type(local);
  await h.runTimers();
  assert.equal(h.get("live-doc-workspace-conflict").hidden, false);
  assert.equal(h.get("live-doc-workspace-conflict-preview").textContent, "- ship Friday");
  assert.match(h.get("live-doc-workspace-recovery").textContent, /recovery\/s1\/conflict-1/);
  assert.equal(h.get("live-doc-workspace-editor").value, local, "never clobbered");
  assert.equal(h.get("live-doc-workspace-pill").dataset.kind, "conflict");
  // No autosave while the conflict is open.
  await h.type(`${local}more\n`);
  await h.runTimers();
  assert.equal(saveCalls(h).length, 1);

  await h.get("live-doc-workspace-keep-mine").emit("click");
  await h.flush();
  const resolve = h.calls.find((c) => c.cmd === "cmd_workspace_resolve_conflict");
  assert.equal(resolve.args.request.resolution, "keep_mine");
  assert.equal(resolve.args.request.external_hash, sha(external));
  assert.equal(resolve.args.request.local_content, `${local}more\n`);
  assert.equal(h.get("live-doc-workspace-conflict").hidden, true);
});

test("use file version adopts the external text", async () => {
  const local = BASE.replace("- pending", "- mine");
  const external = BASE.replace("- pending", "- theirs");
  const h = makeHarness({
    cmd_workspace_status: activeStatus(),
    cmd_workspace_save_notes: {
      outcome: "conflict",
      session_id: "s1",
      local_content: local,
      external_content: external,
      external_hash: sha(external),
      recovery_path: null,
    },
    cmd_workspace_resolve_conflict: { outcome: "reloaded", session_id: "s1", content: external, hash: sha(external) },
  });
  await h.flush();
  await h.type(local);
  await h.runTimers();
  await h.get("live-doc-workspace-use-file").emit("click");
  await h.flush();
  assert.equal(h.get("live-doc-workspace-editor").value, external);
  assert.equal(h.get("live-doc-workspace-conflict").hidden, true);
  assert.equal(h.window.MinutesWorkspaceNotes.state().dirty, false);
});

test("capture rollover preserves the dirty buffer against the old session", async () => {
  let status = activeStatus();
  const h = makeHarness({
    cmd_workspace_status: () => status,
    cmd_workspace_save_notes: {
      outcome: "session_changed",
      session_id: "s2",
      recovery_path: "/home/me/.minutes/recovery/s1/desktop-unsaved-1",
    },
  });
  await h.flush();
  await h.type(`${BASE}- typed late\n`);
  status = activeStatus({ session_id: "s2", notes_content: "# Notes\n\n" });
  await h.fire("workspace:session-changed");
  const [flush] = saveCalls(h);
  assert.equal(flush.args.request.session_id, "s1");
  assert.match(h.get("live-doc-status").textContent, /desktop-unsaved-1/);
  assert.equal(h.get("live-doc-workspace-editor").value, "# Notes\n\n");
  assert.equal(h.window.MinutesWorkspaceNotes.state().sessionId, "s2");
});

test("stopped capture hides the editor", async () => {
  let status = activeStatus();
  const h = makeHarness({ cmd_workspace_status: () => status });
  await h.flush();
  status = { is_active: false, is_restricted: false, workspace_path: "/w", room_command: "minutes room --agent codex" };
  await h.fire("workspace:session-changed");
  assert.equal(h.get("live-doc-workspace-section").hidden, true);
  assert.equal(h.get("live-doc-legacy-notes-section").hidden, false);
});

test("a status read that races a save never reverts the editor", async () => {
  const local = BASE.replace("- none", "- typed");
  const h = makeHarness({ cmd_workspace_status: activeStatus() });
  h.handlers.cmd_workspace_save_notes = async () => {
    // A poll that read the pre-save file lands while the save is in flight.
    await h.window.MinutesWorkspaceNotes.refresh();
    return { outcome: "saved", session_id: "s1", content: local, hash: sha(local) };
  };
  await h.flush();
  await h.type(local);
  await h.runTimers();
  assert.equal(h.get("live-doc-workspace-editor").value, local);
  assert.equal(h.window.MinutesWorkspaceNotes.state().dirty, false);
});

// ── Speaker proposals (live/corrections/) and artifacts (live/artifacts/) ──

const walk = (node) => [node, ...(node.children || []).flatMap(walk)];
const cards = (h, listId) => h.get(listId).children;
const buttonsIn = (node) => walk(node).filter((n) => n.tagName === "BUTTON");
const buttonLabeled = (node, label) => buttonsIn(node).find((b) => b.textContent === label);
const callsTo = (h, cmd) => h.calls.filter((c) => c.cmd === cmd);

function proposal(id, status, overrides = {}) {
  return {
    id,
    session_id: "s1",
    speaker_label: "SPEAKER_01",
    utterance_ids: ["s1/u000012"],
    proposed_name: "Sarah Chen",
    evidence: "SPEAKER_01 at 00:04:10: 'this is Sarah from finance'",
    confidence: "medium",
    proposed_by: "codex",
    status,
    path: `/home/me/.minutes/workspace/live/corrections/${id}.yaml`,
    ...overrides,
  };
}

function correctionsList(corrections, invalid = []) {
  return { is_active: true, is_restricted: false, session_id: "s1", corrections, invalid };
}

function artifactsList(artifacts) {
  return { is_active: true, is_restricted: false, session_id: "s1", artifacts };
}

const ARTIFACTS = [
  {
    name: "clip-0125.wav",
    relative_path: "clip-0125.wav",
    absolute_path: "/home/me/.minutes/workspace/live/artifacts/clip-0125.wav",
    bytes: 1536,
    is_wav: true,
  },
  {
    name: "email.md",
    relative_path: "drafts/email.md",
    absolute_path: "/home/me/.minutes/workspace/live/artifacts/drafts/email.md",
    bytes: 512,
    is_wav: false,
  },
];

test("speaker proposals render stacked with status pills, microcopy, and rejected-file warning", async () => {
  const h = makeHarness({
    cmd_workspace_status: activeStatus(),
    cmd_workspace_list_corrections: correctionsList(
      [
        proposal("c1", "pending"),
        proposal("c2", "confirmed", { speaker_label: "SPEAKER_02", proposed_name: "Bob Lee", confidence: 0.82 }),
        proposal("c3", "dismissed", { proposed_name: "Mallory", unverified_status_claim: true }),
      ],
      [{ file: "broken.yaml", reason: "malformed YAML: unexpected end" }],
    ),
  });
  await h.flush();
  assert.equal(h.get("live-doc-workspace-corrections-section").hidden, false);
  const [pending, confirmed, dismissed] = cards(h, "live-doc-workspace-corrections-list");
  assert.equal(cards(h, "live-doc-workspace-corrections-list").length, 3);

  assert.match(pending.textContent, /SPEAKER_01 → Sarah Chen/);
  assert.match(pending.textContent, /Medium confidence/);
  assert.match(pending.textContent, /Proposed by codex/);
  assert.match(pending.textContent, /this is Sarah from finance/);
  const pill = walk(pending).find((n) => n.dataset?.kind === "pending");
  assert.equal(pill.textContent, "Pending");
  assert.deepEqual(buttonsIn(pending).map((b) => b.textContent), ["Confirm", "Dismiss"]);
  assert.equal(buttonLabeled(pending, "Confirm").getAttribute("aria-label"), "Confirm SPEAKER_01 as Sarah Chen");

  assert.match(confirmed.textContent, /SPEAKER_02 → Bob Lee/);
  assert.match(confirmed.textContent, /82% confidence/);
  assert.ok(walk(confirmed).some((n) => n.dataset?.kind === "confirmed" && n.textContent === "Confirmed"));
  assert.equal(buttonsIn(confirmed).length, 0, "decided proposals have no actions");

  assert.ok(walk(dismissed).some((n) => n.dataset?.kind === "dismissed" && n.textContent === "Dismissed"));
  assert.match(dismissed.textContent, /treated as pending/);
  assert.equal(buttonsIn(dismissed).length, 0);

  assert.equal(h.get("live-doc-workspace-corrections-count").textContent, "1 pending");
  const warning = h.get("live-doc-workspace-corrections-invalid");
  assert.equal(warning.hidden, false);
  assert.match(warning.textContent, /1 proposal file was ignored/);
  assert.match(warning.textContent, /broken\.yaml: malformed YAML/);
  assert.equal(h.get("live-doc-workspace-corrections-error").hidden, true);
});

test("confirm decides for the listed session and refreshes the list", async () => {
  let decided = false;
  const h = makeHarness({
    cmd_workspace_status: activeStatus(),
    cmd_workspace_list_corrections: () =>
      correctionsList([proposal("c1", decided ? "confirmed" : "pending")]),
    cmd_workspace_decide_correction: () => {
      decided = true;
      return { id: "c1", session_id: "s1", status: "confirmed" };
    },
  });
  await h.flush();
  const listsBefore = callsTo(h, "cmd_workspace_list_corrections").length;
  const [card] = cards(h, "live-doc-workspace-corrections-list");
  await buttonLabeled(card, "Confirm").emit("click");
  await h.flush();
  const [decide] = callsTo(h, "cmd_workspace_decide_correction");
  assert.deepEqual(decide.args, { request: { session_id: "s1", id: "c1", decision: "confirm" } });
  assert.ok(callsTo(h, "cmd_workspace_list_corrections").length > listsBefore);
  const [after] = cards(h, "live-doc-workspace-corrections-list");
  assert.ok(walk(after).some((n) => n.dataset?.kind === "confirmed"));
  assert.equal(buttonsIn(after).length, 0);
  assert.equal(h.get("live-doc-workspace-corrections-count").textContent, "1 decided");
});

test("a refused dismiss shows an inline error and keeps the proposal pending", async () => {
  const h = makeHarness({
    cmd_workspace_status: activeStatus(),
    cmd_workspace_list_corrections: correctionsList([proposal("c1", "pending")]),
    cmd_workspace_decide_correction: new Error("This call has ended or changed; the proposal list was refreshed."),
  });
  await h.flush();
  await buttonLabeled(cards(h, "live-doc-workspace-corrections-list")[0], "Dismiss").emit("click");
  await h.flush();
  assert.equal(callsTo(h, "cmd_workspace_decide_correction")[0].args.request.decision, "dismiss");
  const error = h.get("live-doc-workspace-corrections-error");
  assert.equal(error.hidden, false);
  assert.match(error.textContent, /Could not dismiss this proposal: .*call has ended/);
  const [card] = cards(h, "live-doc-workspace-corrections-list");
  assert.equal(buttonLabeled(card, "Dismiss").disabled, false);
});

test("corrections-changed events refresh proposals; empty lists stay hidden", async () => {
  let list = correctionsList([]);
  const h = makeHarness({
    cmd_workspace_status: activeStatus(),
    cmd_workspace_list_corrections: () => list,
  });
  await h.flush();
  assert.equal(h.get("live-doc-workspace-corrections-section").hidden, true);
  list = correctionsList([proposal("c1", "pending")]);
  await h.fire("workspace:corrections-changed");
  assert.equal(h.get("live-doc-workspace-corrections-section").hidden, false);
  assert.equal(cards(h, "live-doc-workspace-corrections-list").length, 1);
});

test("artifacts list renders size, wav badge, folder, and copies the path", async () => {
  let artifacts = [];
  const h = makeHarness({
    cmd_workspace_status: activeStatus(),
    cmd_workspace_list_artifacts: () => artifactsList(artifacts),
    cmd_copy_path: null,
  });
  await h.flush();
  assert.equal(h.get("live-doc-workspace-artifacts-section").hidden, true, "empty stays hidden");
  artifacts = ARTIFACTS;
  await h.fire("workspace:artifacts-changed");
  assert.equal(h.get("live-doc-workspace-artifacts-section").hidden, false);
  assert.equal(h.get("live-doc-workspace-artifacts-count").textContent, "2 files");
  const [clip, email] = cards(h, "live-doc-workspace-artifacts-list");
  assert.match(clip.textContent, /clip-0125\.wav/);
  assert.match(clip.textContent, /1\.5 KB/);
  assert.ok(walk(clip).some((n) => n.className === "live-doc-pill" && n.textContent === ".wav"));
  assert.match(email.textContent, /in drafts\//);
  assert.match(email.textContent, /512 B/);
  assert.ok(!walk(email).some((n) => n.textContent === ".wav"));

  const copy = buttonLabeled(clip, "Copy path");
  await copy.emit("click");
  await h.flush();
  assert.deepEqual(callsTo(h, "cmd_copy_path")[0].args, { path: ARTIFACTS[0].absolute_path });
  assert.equal(copy.textContent, "Copied");
  await h.runTimers();
  assert.equal(copy.textContent, "Copy path");
});

test("restricted or stopped sessions hide both review cards and drop their contents", async () => {
  let status = activeStatus();
  const h = makeHarness({
    cmd_workspace_status: () => status,
    cmd_workspace_list_corrections: correctionsList([proposal("c1", "pending")]),
    cmd_workspace_list_artifacts: artifactsList(ARTIFACTS),
  });
  await h.flush();
  assert.equal(h.get("live-doc-workspace-corrections-section").hidden, false);
  assert.equal(h.get("live-doc-workspace-artifacts-section").hidden, false);

  status = { is_active: false, is_restricted: true, notice: "Restricted session — harness workspace disabled" };
  const listsBefore = callsTo(h, "cmd_workspace_list_corrections").length;
  await h.fire("workspace:session-changed");
  assert.equal(h.get("live-doc-workspace-corrections-section").hidden, true);
  assert.equal(h.get("live-doc-workspace-artifacts-section").hidden, true);
  assert.equal(cards(h, "live-doc-workspace-corrections-list").length, 0);
  assert.equal(cards(h, "live-doc-workspace-artifacts-list").length, 0);
  // Events while restricted never fetch or show proposals.
  await h.fire("workspace:corrections-changed");
  await h.fire("workspace:artifacts-changed");
  assert.equal(callsTo(h, "cmd_workspace_list_corrections").length, listsBefore);
  assert.equal(h.get("live-doc-workspace-corrections-section").hidden, true);

  status = activeStatus();
  await h.fire("workspace:session-changed");
  assert.equal(h.get("live-doc-workspace-corrections-section").hidden, false);

  status = { is_active: false, is_restricted: false, workspace_path: "/w", room_command: "minutes room --agent codex" };
  await h.fire("workspace:session-changed");
  assert.equal(h.get("live-doc-workspace-corrections-section").hidden, true);
  assert.equal(h.get("live-doc-workspace-artifacts-section").hidden, true);
  assert.equal(cards(h, "live-doc-workspace-artifacts-list").length, 0);
});

test("a restricted list response hides the cards even mid-session", async () => {
  const h = makeHarness({
    cmd_workspace_status: activeStatus(),
    cmd_workspace_list_corrections: { is_active: false, is_restricted: true, session_id: null, corrections: [], invalid: [] },
    cmd_workspace_list_artifacts: { is_active: false, is_restricted: true, session_id: null, artifacts: [] },
  });
  await h.flush();
  assert.equal(h.get("live-doc-workspace-corrections-section").hidden, true);
  assert.equal(h.get("live-doc-workspace-artifacts-section").hidden, true);
});

test("review cards sit right below shared notes in the live panel with the safety microcopy", () => {
  const html = readFileSync(new URL("../tauri/src/index.html", import.meta.url), "utf8");
  const at = (needle) => {
    const index = html.indexOf(needle);
    assert.ok(index >= 0, `index.html missing ${needle}`);
    return index;
  };
  const livePhase = at('id="live-doc-phase-live"');
  const notes = at('id="live-doc-workspace-section"');
  const corrections = at('id="live-doc-workspace-corrections-section"');
  const artifacts = at('id="live-doc-workspace-artifacts-section"');
  const autopilot = at('id="live-doc-autopilot-bar"');
  assert.ok(livePhase < notes && notes < corrections && corrections < artifacts && artifacts < autopilot);
  assert.ok(
    html.includes(
      "Confirming updates live/speakers.yaml only — transcript stays unchanged and no voiceprint is enrolled."
    )
  );
  for (const id of ["live-doc-workspace-corrections-section", "live-doc-workspace-artifacts-section"]) {
    assert.match(html, new RegExp(`id="${id}" hidden>`), `${id} starts hidden`);
  }
});
