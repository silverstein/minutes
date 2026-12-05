import assert from "node:assert/strict";
import test from "node:test";
import { createTestApp } from "tui";
import { createCockpit } from "./cockpit.ts";
import { createDemoDataSource, sanitizeLine, sanitizeTerminalText } from "./data.ts";

function screenText(lines: string[]): string {
  return lines.join("\n");
}

test("renders Live Cockpit with transcript, meeting doc, agenda meter, and proposals", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 120,
    rows: 34,
  });

  const text = screenText(app.screen());
  assert.match(text, /MINUTES COCKPIT/);
  assert.match(text, /DEMO/);
  assert.match(text, /Agenda 3\/5/);
  assert.match(text, /Live Transcript \(9\)/);
  assert.match(text, /Mat/);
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
    columns: 120,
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
    columns: 120,
    rows: 34,
  });

  // Add note
  app.press("n");
  assert.match(screenText(app.screen()), /Add Note to Live Meeting Doc/);
  app.type("Ship cockpit prototype");
  app.press("enter");
  let text = screenText(app.screen());
  assert.match(text, /Added note n3\./);
  assert.equal(
    demo.loadLiveDoc()?.notes.entries.some((e) => e.text === "Ship cockpit prototype"),
    true,
  );

  // Add agenda item
  app.press("g");
  assert.match(screenText(app.screen()), /Add Agenda Item/);
  app.type("Check Windows VM pass");
  app.press("enter");
  text = screenText(app.screen());
  assert.match(text, /Added agenda item a6\./);
  assert.match(text, /Agenda 3\/6/);

  // Escape cancels without mutating
  const beforeNotes = demo.loadLiveDoc()?.notes.entries.length ?? 0;
  app.press("n");
  app.type("do not save");
  app.press("escape");
  assert.equal(demo.loadLiveDoc()?.notes.entries.length, beforeNotes);
});

test("Meetings tab (/) fuzzy-filters meetings and renders markdown preview", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 120,
    rows: 34,
  });

  app.press("/");
  assert.equal(cockpit.getTab(), "meetings");
  assert.match(screenText(app.screen()), /Filter Meetings \(5\/5\)/);

  app.type("Betaworks");
  const text = screenText(app.screen());
  assert.match(text, /Filter Meetings \(1\/5\)/);
  assert.match(text, /Betaworks Camp Exit 1:1/);
  assert.match(text, /Takeaways/);
  assert.match(text, /customer case study/i);
});

test("clicking tabs with mouse switches views and narrow viewport renders cleanly", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 110,
    rows: 30,
  });

  const docTabPos = app.find("[3] Meeting Doc");
  assert.ok(docTabPos, "expected [3] Meeting Doc tab to be visible");
  app.click(docTabPos.x + 1, docTabPos.y);
  assert.equal(cockpit.getTab(), "doc");

  // Narrow viewport fallback layout
  app.press("1");
  app.resize(74, 26);
  const narrowText = screenText(app.screen());
  assert.match(narrowText, /MINUTES COCKPIT/);
  assert.match(narrowText, /Live Transcript/);
});

test("copies rendered doc or selected meeting path to clipboard (c) and toggles mode (m)", () => {
  const demo = createDemoDataSource();
  const cockpit = createCockpit({
    liveSource: demo,
    demoSource: demo,
    initialMode: "demo",
  });
  const app = createTestApp({
    ...cockpit.appOptions,
    columns: 110,
    rows: 30,
  });

  app.press("c");
  assert.equal(app.copied().length, 1);
  assert.match(app.copied()[0], /Minutes v0\.36 Architecture/);

  app.press("2");
  app.press("c");
  assert.equal(app.copied().length, 2);
  assert.match(app.copied()[1], /^\/demo\/2026-/);

  app.press("m");
  assert.equal(cockpit.getMode(), "live");
});

test("sanitizes ANSI escape sequences and Unicode bidi overrides", () => {
  const nasty = "\x1b[31mRED\x1b[0m \u202Espoof\u202C\x07\nnext";
  assert.equal(sanitizeTerminalText(nasty), "RED spoof\nnext");
  assert.equal(sanitizeLine(nasty), "RED spoof next");
});
