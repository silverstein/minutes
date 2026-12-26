import test from "node:test";
import assert from "node:assert/strict";
import {
  auditFrameGeometry,
  createFakeShellScript,
  resolveChromeBinary,
  STRESS_FIXTURES,
} from "./audit_tauri_ui.mjs";

function cleanSnapshot(overrides = {}) {
  return {
    viewportWidth: 1200,
    viewportHeight: 800,
    docScrollWidth: 1200,
    reducedMotionRuleCount: 2,
    consoleErrors: [],
    pageErrors: [],
    controls: [
      {
        id: 0,
        selector: "button#record",
        left: 20,
        top: 20,
        right: 140,
        bottom: 56,
        width: 120,
        height: 36,
        group: "root",
        inHorizontalScroller: false,
        ancestors: [],
      },
      {
        id: 1,
        selector: "button#settings",
        left: 160,
        top: 20,
        right: 260,
        bottom: 56,
        width: 100,
        height: 36,
        group: "root",
        inHorizontalScroller: false,
        ancestors: [],
      },
    ],
    ...overrides,
  };
}

test("auditFrameGeometry passes a clean layout", () => {
  const report = auditFrameGeometry(cleanSnapshot());
  assert.equal(report.ok, true);
  assert.equal(report.findingCount, 0);
});

test("auditFrameGeometry catches horizontal overflow and clipped controls", () => {
  const report = auditFrameGeometry(
    cleanSnapshot({
      docScrollWidth: 1260,
      controls: [
        {
          id: 0,
          selector: "button#offscreen",
          left: 1150,
          top: 20,
          right: 1250,
          bottom: 56,
          width: 100,
          height: 36,
          group: "root",
          inHorizontalScroller: false,
          ancestors: [],
        },
      ],
    }),
  );
  assert.equal(report.ok, false);
  const codes = new Set(report.findings.map((f) => f.code));
  assert.ok(codes.has("horizontal_overflow"));
  assert.ok(codes.has("clipped_interactive"));
});

test("auditFrameGeometry allows controls inside explicit horizontal scrollers", () => {
  const report = auditFrameGeometry(
    cleanSnapshot({
      controls: [
        {
          id: 0,
          selector: "button.tab-item",
          left: 1180,
          top: 20,
          right: 1280,
          bottom: 52,
          width: 100,
          height: 32,
          group: "root",
          inHorizontalScroller: true,
          ancestors: [],
        },
      ],
    }),
  );
  assert.equal(report.ok, true);
});

test("auditFrameGeometry catches overlapping sibling controls but ignores nested ancestors", () => {
  const overlapping = auditFrameGeometry(
    cleanSnapshot({
      controls: [
        {
          id: 0,
          selector: "button#a",
          left: 20,
          top: 20,
          right: 120,
          bottom: 60,
          width: 100,
          height: 40,
          group: "root",
          inHorizontalScroller: false,
          ancestors: [],
        },
        {
          id: 1,
          selector: "button#b",
          left: 100,
          top: 30,
          right: 200,
          bottom: 70,
          width: 100,
          height: 40,
          group: "root",
          inHorizontalScroller: false,
          ancestors: [],
        },
      ],
    }),
  );
  assert.equal(overlapping.ok, false);
  assert.equal(overlapping.findings[0].code, "overlapping_controls");

  // Nested button inside a clickable card ancestor is not an overlap violation.
  const nested = auditFrameGeometry(
    cleanSnapshot({
      controls: [
        {
          id: 0,
          selector: "div.card[role=button]",
          left: 20,
          top: 20,
          right: 320,
          bottom: 100,
          width: 300,
          height: 80,
          group: "root",
          inHorizontalScroller: false,
          ancestors: [],
        },
        {
          id: 1,
          selector: "button#close",
          left: 280,
          top: 28,
          right: 308,
          bottom: 56,
          width: 28,
          height: 28,
          group: "root",
          inHorizontalScroller: false,
          ancestors: [0],
        },
      ],
    }),
  );
  assert.equal(nested.ok, true);
});

test("auditFrameGeometry catches degenerate hit targets, missing reduced motion, and errors", () => {
  const report = auditFrameGeometry(
    cleanSnapshot({
      reducedMotionRuleCount: 0,
      consoleErrors: ["TypeError: undefined"],
      controls: [
        {
          id: 0,
          selector: "button#squished",
          left: 10,
          top: 10,
          right: 14,
          bottom: 30,
          width: 4,
          height: 20,
          group: "root",
          inHorizontalScroller: false,
          ancestors: [],
        },
      ],
    }),
  );
  const codes = new Set(report.findings.map((f) => f.code));
  assert.ok(codes.has("degenerate_hit_target"));
  assert.ok(codes.has("missing_reduced_motion"));
  assert.ok(codes.has("console_error"));
});

test("createFakeShellScript produces syntactically valid JS for default and stress fixtures", () => {
  const src = createFakeShellScript();
  assert.doesNotThrow(() => new Function(src));
  const stressSrc = createFakeShellScript(STRESS_FIXTURES);
  assert.doesNotThrow(() => new Function(stressSrc));
  assert.ok(stressSrc.includes("高橋美咲"));
  assert.ok(stressSrc.includes("عمر الفاروق"));
});

test("resolveChromeBinary accepts an existing explicit binary path", () => {
  assert.equal(resolveChromeBinary(process.execPath), process.execPath);
});
