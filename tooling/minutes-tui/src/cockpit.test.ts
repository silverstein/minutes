import assert from "node:assert/strict";
import test from "node:test";
import { createTestApp } from "tui";
import { createCockpit, parseCliArgs } from "./cockpit.ts";
import { createDemoDataSource, sanitizeLine, sanitizeTerminalText } from "./data.ts";

function screenText(lines: string[]): string {
  return lines.join("\n");
}

test("renders Live Cockpit with transcript, Braille waveform, meeting doc, agenda meter, and proposals", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 124,
    rows: 34,
  });

  const text = screenText(app.screen());
  assert.match(text, /MINUTES COCKPIT/);
  assert.match(text, /DEMO/);
  assert.match(text, /Agenda 3\/5/);
  assert.match(text, /Live Transcript \(8\)/);
  assert.match(text, /Audio & Copilot Stream/);
  assert.match(text, /Mat/);
  assert.match(text, /Priya/);
  assert.match(text, /Alex/);
  assert.match(text, /Agent Proposals \(3\)/);
  assert.match(text, /\[DECISION\]/);
});

test("accepting (a) and dismissing (d) agent proposals updates doc and toast", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 124,
    rows: 34,
  });

  app.press("a");
  let text = screenText(app.screen());
  assert.match(text, /Accepted decision d1\./);
  assert.match(text, /Agent Proposals \(2\)/);

  app.press("d");
  text = screenText(app.screen());
  assert.match(text, /Dismissed decision d2\./);
  assert.match(text, /Agent Proposals \(1\)/);
});

test("note dialog (n) and agenda dialog (g) append entries and Escape cancels", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 124,
    rows: 34,
  });

  app.press("n");
  assert.match(screenText(app.screen()), /Add Note to Live Meeting Doc/);
  app.type("Pull Nov 26 security receipts");
  app.press("enter");
  let text = screenText(app.screen());
  assert.match(text, /Added note n3\./);
  assert.equal(
    demo.loadLiveDoc()?.notes.entries.some((e) => e.text === "Pull Nov 26 security receipts"),
    true,
  );

  app.press("g");
  assert.match(screenText(app.screen()), /Add Agenda Item/);
  app.type("Audit staging tokens");
  app.press("enter");
  text = screenText(app.screen());
  assert.match(text, /Added agenda item a6\./);
  assert.match(text, /Agenda 3\/6/);

  const beforeNotes = demo.loadLiveDoc()?.notes.entries.length ?? 0;
  app.press("n");
  app.type("do not save");
  app.press("escape");
  assert.equal(demo.loadLiveDoc()?.notes.entries.length, beforeNotes);
});

test("Meetings tab (/) fuzzy-filters meetings and renders security receipt markdown preview", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 124,
    rows: 34,
  });

  app.press("/");
  assert.equal(cockpit.getTab(), "meetings");
  assert.match(screenText(app.screen()), /Filter Meetings \(5\/5\)/);

  app.type("Security");
  const text = screenText(app.screen());
  assert.match(text, /Security Review: Autonomous Agent/);
  assert.match(text, /ENFORCED/);
  assert.match(text, /Zero exceptions before SOC 2/);
});

test("Pulse & Actions tab (4) renders Braille chart, speaker balance, and commitments table", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 124,
    rows: 34,
  });

  app.press("4");
  assert.equal(cockpit.getTab(), "pulse");
  const text = screenText(app.screen());
  assert.match(text, /Conversation Pace \(wpm\)/);
  assert.match(text, /Speaker Balance \(3\)/);
  assert.match(text, /Commitments & Open Actions \(5\)/);
  assert.match(text, /Priya/);
  assert.match(text, /Enforce read-only prod token/);
});

test("Ctrl+K Command Palette filters and runs commands", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 124,
    rows: 34,
  });

  app.press("ctrl+k");
  assert.match(screenText(app.screen()), /Command Palette · Ctrl\+K/);
  app.type("Pulse");
  app.press("enter");
  assert.equal(cockpit.getTab(), "pulse");
});

test("demo-stream choreography advances contradiction beats live", () => {
  const demo = createDemoDataSource({ streamMode: true });
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 124,
    rows: 34,
  });

  assert.match(screenText(app.screen()), /Agenda 2\/5/);
  assert.ok(cockpit.advanceDemoBeat());
  assert.ok(cockpit.advanceDemoBeat());
  app.advance(50);
  assert.match(screenText(app.screen()), /CONTRADICTION/);
  assert.ok(cockpit.advanceDemoBeat());
  app.advance(500);
  assert.match(screenText(app.screen()), /Agenda 3\/5/);
});

test("clicking tabs with mouse switches views, clipboard copies, and narrow viewport renders cleanly", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 120,
    rows: 30,
  });

  app.press("c");
  assert.equal(app.copied().length, 1);
  assert.match(app.copied()[0], /Monday Pre-Board Sync/);

  const docTabPos = app.find("[3] Meeting Doc");
  assert.ok(docTabPos, "expected [3] Meeting Doc tab to be visible");
  app.click(docTabPos.x + 1, docTabPos.y);
  assert.equal(cockpit.getTab(), "doc");

  app.press("1");
  app.resize(74, 26);
  const narrowText = screenText(app.screen());
  assert.match(narrowText, /MINUTES COCKPIT/);
  assert.match(narrowText, /Live Transcript/);
});

test("sanitizes ANSI escape sequences and Unicode bidi overrides", () => {
  const nasty = "\x1b[31mRED\x1b[0m \u202Espoof\u202C\x07\nnext";
  assert.equal(sanitizeTerminalText(nasty), "RED spoof\nnext");
  assert.equal(sanitizeLine(nasty), "RED spoof next");
});

test("parseCliArgs handles --play, --demo, --tab, --help, and --version", () => {
  assert.deepEqual(parseCliArgs(["--play", "--tab", "pulse"]), {
    help: false,
    version: false,
    demo: true,
    demoStream: true,
    autoPlay: true,
    tab: "pulse",
  });
  assert.equal(parseCliArgs(["--version"]).version, true);
  assert.equal(parseCliArgs(["-h"]).help, true);
});

test("prep hotkey seeds cited local-memory cards and P promotes approved doc", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 124,
    rows: 34,
  });

  app.press("p");
  assert.match(screenText(app.screen()), /Seed Local Memory Prep Cards/);
  app.type("pricing @Sarah");
  app.press("enter");
  assert.match(screenText(app.screen()), /Seeded 1 cited memory prep card/);

  app.press("P");
  assert.match(screenText(app.screen()), /Promoted user notes, agenda/);
});
