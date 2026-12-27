import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const PANEL = "tauri/src/index.html";
const panel = readFileSync(PANEL, "utf8");
const xterm = readFileSync("tauri/src/vendor/xterm/xterm.js", "utf8");

function extractFunction(name) {
  const asyncStart = panel.indexOf(`async function ${name}(`);
  const start = asyncStart !== -1 ? asyncStart : panel.indexOf(`function ${name}(`);
  assert.notEqual(start, -1, `missing ${name} in ${PANEL}`);
  const bodyStart = panel.indexOf("{", start);
  let depth = 0;
  for (let index = bodyStart; index < panel.length; index += 1) {
    if (panel[index] === "{") depth += 1;
    if (panel[index] === "}") depth -= 1;
    if (depth === 0) return panel.slice(start, index + 1);
  }
  throw new Error(`unterminated ${name} in ${PANEL}`);
}

function createHarness({
  meetingPath = "/meetings/private.md",
  shell = false,
  claudeActive = false,
  prepareResult = true,
} = {}) {
  const source = `
    (() => {
      const tab = { shell: ${JSON.stringify(shell)}, claudeActive: ${JSON.stringify(claudeActive)}, id: 'recall', meetingPath: ${JSON.stringify(meetingPath)}, pending: true, draft: '', reliable: true };
      let active = tab;
      const activeRecallState = () => active;
      const calls = [];
      const notices = [];
      let prepareError = null;
      let nextPrepareResult = ${JSON.stringify(prepareResult)};

      async function invoke(command, args) {
        calls.push({ command, args });
        if (command === 'cmd_prepare_recall_terminal_meeting') {
          if (prepareError) throw new Error(prepareError);
          return nextPrepareResult;
        }
      }

      function setRecallProviderNotice(message, level = 'info') {
        notices.push({ message, level });
      }

      ${extractFunction("forwardRecallTerminalData")}
      ${extractFunction("updateRecallTerminalInputDraft")}
      ${extractFunction("forwardRecallTerminalInput")}

      return {
        send: forwardRecallTerminalData,
        switchTo: other => { active = other; },
        originalTab: tab,
        state: () => ({
          pending: tab.meetingPath,
          contextPending: tab.pending,
          draft: tab.draft,
          reliable: tab.reliable,
          calls: structuredClone(calls),
          notices: structuredClone(notices),
        }),
        setPrepareError: (message) => { prepareError = message; },
        setPrepareResult: (value) => { nextPrepareResult = value; },
      };
    })()
  `;
  return vm.runInNewContext(source, { structuredClone });
}

function commands(harness, command) {
  return harness.state().calls.filter((call) => call.command === command);
}

test("xterm capability replies bypass the human-input shadow line", async () => {
  const harness = createHarness();
  await harness.send("\x1b[12;34R", false);

  const state = harness.state();
  assert.equal(state.draft, "");
  assert.equal(state.reliable, true);
  assert.equal(state.notices.length, 0);
  assert.deepEqual(state.calls, [
    {
      command: "cmd_pty_input",
      args: { sessionId: "recall", data: "\x1b[12;34R" },
    },
  ]);
});

test("the first plain question prepares the meeting before Return", async () => {
  const harness = createHarness();
  await harness.send("What did we decide?\r", true);

  const state = harness.state();
  assert.equal(state.pending, null);
  assert.equal(state.draft, "");
  assert.equal(state.reliable, true);
  assert.deepEqual(
    state.calls.map((call) => call.command),
    ["cmd_pty_input", "cmd_prepare_recall_terminal_meeting", "cmd_pty_input"],
  );
  assert.equal(state.calls[2].args.data, "\r");
});

test("a general question with no selected meeting prepares the meeting directory once", async () => {
  const harness = createHarness({ meetingPath: null, sessionId: "recall" });
  await harness.send("What did I commit to this week?\r", true);
  await harness.send("And last week?\r", true);

  const state = harness.state();
  const prepares = commands(harness, "cmd_prepare_recall_terminal_meeting");
  assert.equal(prepares.length, 1, "the general context is materialized exactly once");
  assert.deepEqual(prepares[0].args, { meetingPath: null, sessionId: "recall" });
  assert.equal(state.pending, null);
  assert.equal(state.contextPending, false);
  assert.match(state.notices.at(-1).message, /meeting directory is ready/);
  assert.equal(state.calls.at(-1).args.data, "\r");
});

test("a general question still cannot bypass the privacy checks", async () => {
  const harness = createHarness({ meetingPath: null, sessionId: "recall" });
  await harness.send("\r", true);

  const state = harness.state();
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 0);
  assert.equal(state.contextPending, true);
  assert.match(state.notices.at(-1).message, /^Not sent\. Minutes did not see a question on the line\./);
});

test("startup terminal replies do not poison the first real question", async () => {
  const harness = createHarness();
  await harness.send("\x1b[?1;2c", false);
  await harness.send("Summarize the risks", true);
  await harness.send("\r", true);

  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 1);
  assert.equal(harness.state().pending, null);
});

test("slash commands pass through without reading the meeting", async () => {
  const harness = createHarness();
  await harness.send("/login\r", true);

  const state = harness.state();
  assert.equal(state.pending, "/meetings/private.md");
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 0);
  assert.equal(state.calls.at(-1).args.data, "\r");
});

test("Ctrl-U then Ctrl-Y submits the restored question with its context", async () => {
  // The shadow cannot replay a yank, but the line is not known to be empty,
  // so it is treated as a question: context first, under the backend's
  // provider check, then Return.
  const harness = createHarness();
  await harness.send("restored question", true);
  await harness.send("\x15", true);
  await harness.send("\x19", true);
  await harness.send("\r", true);

  const state = harness.state();
  assert.equal(state.pending, null);
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 1);
  assert.equal(state.calls.at(-1).args.data, "\r");
});

test("an edited question is sent with its context instead of refused", async () => {
  // Captured from a real session: "today" was deleted with Option-Delete and
  // "the previous" was replaced, so the shadow ended up as
  // "todathe previousmost" while the screen read "the most". Enter must still
  // send, after the meeting context is prepared.
  const harness = createHarness();
  await harness.send("debrief of today", true);
  await harness.send("\x1b\x7f", true);
  await harness.send("the previous", true);
  await harness.send("\x1b[D\x1b[D", true);
  await harness.send("most recent meeting", true);
  await harness.send("\r", true);

  const state = harness.state();
  assert.equal(state.pending, null);
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 1);
  assert.equal(state.calls.at(-1).args.data, "\r");
  assert.ok(!state.notices.some((notice) => /Ctrl-U/.test(notice.message)));
  assert.equal(state.reliable, true, "a submitted line resets the shadow");
  assert.equal(state.draft, "");
});

test("an edited account command still passes without reading the meeting", async () => {
  const harness = createHarness();
  await harness.send("/logn", true);
  await harness.send("\x1b[D", true);
  await harness.send("i", true);
  await harness.send("\r", true);

  const state = harness.state();
  assert.equal(state.pending, "/meetings/private.md");
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 0);
  assert.equal(state.calls.at(-1).args.data, "\r");
});

test("focus changes and mouse movement over the pane do not block a typed question", async () => {
  // Codex enables focus reporting (?1004) and any-motion SGR mouse tracking
  // (?1003 + ?1006), so xterm emits these while the person only types.
  const harness = createHarness();
  await harness.send("\x1b[I", true);
  await harness.send("\x1b[<0;12;30M", true);
  await harness.send("\x1b[<0;12;30m", true);
  await harness.send("What did", true);
  await harness.send("\x1b[<35;40;22M", true);
  await harness.send("\x1b[<65;40;22M", true);
  await harness.send("\x1b[O", true);
  await harness.send("\x1b[I", true);
  await harness.send(" we decide?", true);
  assert.equal(harness.state().draft, "What did we decide?");
  await harness.send("\r", true);

  const state = harness.state();
  assert.equal(state.pending, null);
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 1);
  assert.equal(state.calls.at(-1).args.data, "\r");
  assert.ok(
    state.calls.some((call) => call.args?.data === "\x1b[<35;40;22M"),
    "mouse reports still reach the child unchanged",
  );
});

test("a click inside a line no longer blocks Return", async () => {
  const harness = createHarness();
  await harness.send("question", true);
  await harness.send("\x1b[<0;3;30M", true);
  await harness.send("\r", true);

  const state = harness.state();
  assert.equal(state.pending, null);
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 1);
  assert.equal(state.calls.at(-1).args.data, "\r");
});

test("an empty Return cannot bypass pending meeting preparation", async () => {
  const harness = createHarness();
  await harness.send("\r", true);

  const state = harness.state();
  assert.equal(state.pending, "/meetings/private.md");
  assert.equal(state.calls.length, 0);
  assert.match(state.notices.at(-1).message, /did not see a question on the line/);
});

test("a preparation failure keeps both the meeting and Return pending", async () => {
  const harness = createHarness();
  harness.setPrepareError("not signed in");
  await harness.send("Question", true);
  await harness.send("\r", true);

  const state = harness.state();
  assert.equal(state.pending, "/meetings/private.md");
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 1);
  assert.notEqual(state.calls.at(-1).args?.data, "\r");
  assert.match(state.notices.at(-1).message, /not signed in/);
});

test("the panel wires xterm's user-input signal with a fail-closed fallback", () => {
  assert.ok(
    xterm.includes("onUserInput=this._onUserInput.event") &&
      xterm.includes("this.coreService=") &&
      xterm.includes("this._core=this.register"),
    "the vendored xterm internals used to distinguish human input changed",
  );
  assert.match(panel, /_core\?\.coreService\?\.onUserInput/);
  assert.match(
    panel,
    /const isUserInput = !tab.hasSignal \|\| tab.nextUser/,
  );
});

test("a native screenshot drop, clipboard text, and keys reach only the selected Recall tab", async () => {
  const dropSetup = panel.match(/    \/\/ Tauri's window-level drag-drop handler[\s\S]*?(?=    async function forwardRecallTerminalData\()/)?.[0];
  assert.ok(dropSetup, "production file-drop setup exists");

  const dropListeners = [];
  const writes = [];
  const context = vm.createContext({
    setTimeout, clearTimeout, console, EventTarget, devicePixelRatio: 2,
    document: {
      documentElement: { dataset: { platform: "macos" } },
      addEventListener() {},
      createElement: () => ({ dataset: {}, setAttribute() {} }),
    },
    MutationObserver: class { observe() {} },
    ResizeObserver: class { observe() {} },
    FitAddon: { FitAddon: class { activate() {} } },
    MINUTES_XTERM_THEME_QUERY: { addEventListener() {} },
    __TAURI__: { event: { async listen(name, listener) {
      assert.equal(name, "recall:file-drag");
      dropListeners.push(listener);
    } } },
    recallTerminalContainer: {
      appendChild() {},
      classList: { contains: () => false, toggle() {} },
      getBoundingClientRect: () => ({ width: 100, height: 100, left: 10, right: 110, top: 10, bottom: 110 }),
    },
    recallExpanded: true, isMac: true,
    applyRecallTerminalTheme: () => ({}),
    getTerminalFontSize: () => 13,
    dismissRecallProviderNotice() {},
    setRecallProviderNotice: message => assert.fail(message),
    invoke: async (command, { sessionId, data }) => {
      assert.equal(command, "cmd_pty_input");
      writes.push({ sessionId, data });
    },
  });
  context.self = context;
  context.window = context;
  vm.runInContext(xterm, context);
  vm.runInContext(readFileSync("tauri/src/scripts/recall-tabs.js", "utf8"), context);
  context.Terminal = class extends context.Terminal {
    // Bind real xterm input handlers to event targets without a DOM renderer.
    open() {
      this._core.textarea = Object.assign(new EventTarget(), { value: "" });
      this._core.element = Object.assign(new EventTarget(), { classList: { add() {}, remove() {} } });
      this._core._compositionHelper = { keydown: () => true };
      this._core._initGlobal();
    }
    focus() {}
  };
  const fixture = vm.runInContext(`
    const recallTabStates = new Map();
    let SESSION_ID = 'two';
    ${['recallStateFor', 'activeRecallState', 'initRecallTerminal', 'forwardRecallTerminalData', 'updateRecallTerminalInputDraft', 'forwardRecallTerminalInput'].map(extractFunction).join('\n')}
    ${dropSetup}
    for (const id of ['one', 'two', 'three']) {
      const tab = recallStateFor(id);
      initRecallTerminal(tab);
      tab.alive = true;
    }
    ({ tabs: recallTabStates, select: id => { SESSION_ID = id; } });
  `, context);
  const drain = () => Promise.all([...fixture.tabs.values()].map(tab => tab.queue));

  const textarea = fixture.tabs.get("two").terminal.textarea;
  textarea.dispatchEvent(Object.assign(new Event("paste", { bubbles: true }), {
    clipboardData: { getData: type => type === "text/plain" ? "clipboard text" : "" },
  }));
  for (const [key, keyCode, ctrlKey] of [["x", 88, false], ["v", 86, true]]) {
    textarea.dispatchEvent(Object.assign(new Event("keydown", { cancelable: true }), { key, keyCode, ctrlKey }));
  }
  await drain();
  assert.deepEqual(writes.splice(0), [
    { sessionId: "two", data: "clipboard text" },
    { sessionId: "two", data: "x" },
    { sessionId: "two", data: "\x16" }, // A TUI can use Ctrl+V to read its clipboard.
  ]);

  const dropTerminal = fixture.tabs.get("three").terminal;
  await new Promise(resolve => dropTerminal.write("\x1b[?2004h", resolve));
  const paths = ["/tmp/Screen Shot.png"];
  const drag = type => dropListeners.forEach(listener => listener({ payload: { type, paths, x: 20, y: 20 } }));
  drag("enter");
  fixture.select("three");
  drag("drop");
  await drain();
  assert.deepEqual(writes, [{ sessionId: "three", data: "\x1b[200~/tmp/Screen\\ Shot.png \x1b[201~" }]);
});


test("an input queued for tab A stays on A after selection switches to B", async () => {
  const harness = createHarness();
  const original = harness.originalTab;
  const pending = harness.send("Question for A?\r", true, original);
  const other = { id: "tab-b", meetingPath: "/meetings/b.md", pending: true, draft: "draft B", reliable: true };
  harness.switchTo(other);
  await pending;
  assert.equal(other.draft, "draft B");
  assert.equal(other.pending, true);
  assert.ok(harness.state().calls.every(call => call.args.sessionId === "recall"));
  assert.equal(original.pending, false);
});


test("queued input must never read another tab's selected meeting", async () => {
  const harness = createHarness({ meetingPath: "/meetings/a.md" });
  const a = harness.originalTab;
  const b = { id: "tab-b", meetingPath: "/meetings/b.md", pending: true, draft: "", reliable: true };
  harness.switchTo(b);
  await harness.send("A question\r", true, a);
  const preparation = harness.state().calls.find(call => call.command === 'cmd_prepare_recall_terminal_meeting');
  assert.deepEqual(preparation.args, { meetingPath: "/meetings/a.md", sessionId: "recall" });
  assert.equal(b.pending, true);
});

test("manual Claude in a shell tab never invokes the frontend context gate", async () => {
  const harness = createHarness({ shell: true, claudeActive: true });
  for (const input of ['claude\r', '\r', '/login\r', 'What did we decide?\r']) await harness.send(input, true);
  assert.equal(commands(harness, 'cmd_prepare_recall_terminal_meeting').length, 0);
  assert.equal(commands(harness, 'cmd_pty_input').filter(call => call.args.data === '\r').length, 4);
  assert.equal(harness.state().contextPending, true);
});

test("idle shell commands stay deferred while a foreground non-Claude agent materializes context", async () => {
  const harness = createHarness({ shell: true, prepareResult: false });
  // Empty Enter and slash commands bypass the backend check; shell commands
  // get false from the backend so Enter passes through and context stays pending.
  for (const input of ['\r', '/login\r', 'agy\r']) await harness.send(input, true);
  assert.equal(commands(harness, 'cmd_prepare_recall_terminal_meeting').length, 1);
  assert.equal(commands(harness, 'cmd_pty_input').filter(call => call.args.data === '\r').length, 3);
  assert.equal(harness.state().contextPending, true);
  assert.equal(harness.state().pending, "/meetings/private.md");
  assert.equal(harness.state().notices.length, 0);

  // Once the foreground non-Claude agent owns the PTY, the first question
  // materializes the selected meeting and clears pending state.
  harness.setPrepareResult(true);
  await harness.send('What did we decide?\r', true);
  assert.equal(commands(harness, 'cmd_prepare_recall_terminal_meeting').length, 2);
  assert.equal(harness.state().contextPending, false);
  assert.equal(harness.state().pending, null);
  assert.equal(harness.state().notices.length, 1);
});

test("shell resume requires explicit action and an empty reliable inactive line", async () => {
  const calls = []; const notices = [];
  const tab = { id: 'shell', shell: true, claudeActive: false, draft: '', reliable: true, queue: Promise.resolve() };
  const resume = vm.runInNewContext(`(${extractFunction('resumeRecallTab')})`, {
    recallStateFor: () => tab,
    invoke: async (command, args) => calls.push({ command, args }),
    setRecallProviderNotice: message => notices.push(message),
  });
  assert.equal(calls.length, 0);
  for (const patch of [{ draft: 'unfinished' }, { draft: '', reliable: false }, { reliable: true, claudeActive: true }]) {
    Object.assign(tab, patch); await resume(tab.id);
  }
  assert.equal(calls.length, 0); assert.equal(notices.length, 3);
  tab.claudeActive = false;
  await resume(tab.id);
  assert.deepEqual(calls.map(call => call.command), ['cmd_recall_tab_resume']);
  assert.equal(calls[0].args.tabId, 'shell');
});

test("Discuss never pastes natural language into an idle shell", async () => {
  const pastes = [];
  const tab = { shell: true, claudeActive: false, alive: true, draft: '', reliable: true, terminal: { focus() {}, paste: text => pastes.push(text) } };
  const discuss = vm.runInNewContext(`(${extractFunction('discussMeetingWithAgent')})`, {
    openRecall: async () => true, setRecallPhase() {}, recallDevMode: true, activeRecallState: () => tab,
  });
  await discuss('/meeting.md', 'Board prep'); assert.equal(pastes.length, 0);
  tab.claudeActive = true;
  await discuss('/meeting.md', 'Board prep'); assert.equal(pastes.length, 1);
  assert.ok(pastes[0].includes('CURRENT_MEETING.md'));
});

test("restore activates freshly discovered shell metadata instead of the pre-spawn snapshot", async () => {
  let spawned = false; const selected = []; const updated = [];
  const before = { active: 'migrated', tabs: [{ id: 'migrated', shell: false }] };
  const after = { active: 'migrated', tabs: [{ id: 'migrated', shell: true }] };
  const restore = vm.runInNewContext(`(${extractFunction('restoreRecallTabs')})`, {
    invoke: async command => { assert.equal(command, 'cmd_recall_tabs'); return spawned ? after : before; },
    recallTabsController: { update: model => updated.push(model) }, recallTabsModel: null,
    ensureRecallTabProcesses: async () => { spawned = true; },
    activateRecallTab: async (id, model) => selected.push(model.tabs.find(tab => tab.id === id)),
  });
  await restore(); assert.equal(selected.length, 1); assert.equal(selected[0].shell, true);
  assert.equal(updated.at(-1).tabs[0].shell, true);
});

test("re-entering Terminal preserves the shadow line while the PTY stays alive", async () => {
  let recallDevMode = true;
  let recallModePreferenceExplicit = false;
  const tab = {
    id: "recall",
    alive: true,
    meetingPath: "/meetings/private.md",
    pending: true,
    draft: "unsent draft",
    reliable: false,
    inBracketedPaste: false,
  };
  const requestMode = vm.runInNewContext(`(${extractFunction("requestRecallMode")})`, {
    refreshRecallReadiness: async () => ({ nativeAvailable: true, terminalAvailable: true, terminalAuthenticated: true }),
    syncRecallModeControls() {},
    setRecallProviderNotice() {},
    terminalNoticeForReadiness: () => "",
    applyRecallMode: async () => {},
    localStorage: { setItem() {} },
    recallExpanded: false,
    recallSelectedMeetingPath: "/meetings/private.md",
    activeRecallState: () => tab,
    get recallDevMode() { return recallDevMode; },
    set recallDevMode(v) { recallDevMode = v; },
    get recallModePreferenceExplicit() { return recallModePreferenceExplicit; },
    set recallModePreferenceExplicit(v) { recallModePreferenceExplicit = v; },
  });

  await requestMode(false);
  await requestMode(true);
  assert.equal(tab.draft, "unsent draft");
  assert.equal(tab.reliable, false);

  tab.alive = false;
  await requestMode(true);
  assert.equal(tab.draft, "");
  assert.equal(tab.reliable, true);
});

test("Ctrl-U distrusts the shadow line instead of claiming an empty buffer", async () => {
  const harness = createHarness();
  await harness.send("line 1\nline 2", true);
  await harness.send("\x15", true);

  const afterKill = harness.state();
  assert.equal(afterKill.reliable, false);

  await harness.send("\r", true);
  const afterSubmit = harness.state();
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 1);
  assert.equal(afterSubmit.calls.at(-1).args.data, "\r");
});

test("SGR mouse clicks and private-prefix CSI sequences distrust without corrupting the shadow draft", async () => {
  const harness = createHarness();
  await harness.send("question", true);
  await harness.send("\x1b[<0;3;30M", true);
  assert.equal(harness.state().reliable, false);
  assert.equal(harness.state().draft, "question");

  await harness.send("\x1b[>0;276;0c", true);
  assert.equal(harness.state().reliable, false);
  assert.equal(harness.state().draft, "question");
});

test("multiline bracketed paste is not treated as multiple submissions and stays terminated", async () => {
  const harness = createHarness();
  await harness.send("\x1b[200~line 1\rline 2\x1b[201~", true);

  let state = harness.state();
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 0);
  assert.equal(state.pending, "/meetings/private.md");
  assert.deepEqual(
    commands(harness, "cmd_pty_input").map((call) => call.args.data),
    ["\x1b[200~line 1\rline 2\x1b[201~"],
  );

  await harness.send("\r", true);
  state = harness.state();
  assert.equal(commands(harness, "cmd_prepare_recall_terminal_meeting").length, 1);
  assert.equal(state.pending, null);
  assert.equal(state.calls.at(-1).args.data, "\r");
});

test("bracketed paste with a leading CR or preparation error never leaves paste unterminated", async () => {
  const leadingCr = createHarness();
  await leadingCr.send("\x1b[200~\rline 2\x1b[201~", true);
  assert.equal(commands(leadingCr, "cmd_prepare_recall_terminal_meeting").length, 0);
  assert.equal(leadingCr.state().notices.length, 0);
  assert.deepEqual(
    commands(leadingCr, "cmd_pty_input").map((call) => call.args.data),
    ["\x1b[200~\rline 2\x1b[201~"],
  );

  const failingPrepare = createHarness();
  failingPrepare.setPrepareError("not signed in");
  await failingPrepare.send("\x1b[200~line 1\rline 2\x1b[201~\r", true);
  const ptyWrites = commands(failingPrepare, "cmd_pty_input").map((call) => call.args.data);
  assert.deepEqual(ptyWrites, ["\x1b[200~line 1\rline 2\x1b[201~"]);
  assert.equal(failingPrepare.state().pending, "/meetings/private.md");

  const chunked = createHarness();
  await chunked.send("\x1b[200~line 1\r", true);
  await chunked.send("line 2\x1b[201~", true);
  assert.equal(commands(chunked, "cmd_prepare_recall_terminal_meeting").length, 0);
  await chunked.send("\r", true);
  assert.equal(commands(chunked, "cmd_prepare_recall_terminal_meeting").length, 1);
});
