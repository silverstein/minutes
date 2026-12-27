#!/usr/bin/env node
/** Verifies the production desktop split layout for Live Doc + Recall + Document
 * viewer in real Chromium using the shipped HTML, CSS, and live-meeting-doc.js. */
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { readFileSync, existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, extname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const require = createRequire(import.meta.url);
const modules = process.env.CODEX_PRIMARY_RUNTIME_NODE_MODULES
  || resolve(root, 'target/recall-browser/node_modules');

let playwrightPath;
try { playwrightPath = require.resolve(resolve(modules, 'playwright')); }
catch {
  throw new Error(
    'Install Playwright in target/recall-browser, or set CODEX_PRIMARY_RUNTIME_NODE_MODULES. See scripts/desktop/README.md.'
  );
}
const { chromium } = require(playwrightPath);

const source = readFileSync(resolve(root, 'tauri/src/index.html'), 'utf8');
const css = [...source.matchAll(/<style[^>]*>([\s\S]*?)<\/style>/g)].map((m) => m[1]).join('\n');
const links = [...source.matchAll(/<link[^>]+rel="stylesheet"[^>]*>/g)].map((m) => m[0]).join('\n');

const fixture = `<!doctype html>
<html data-platform="macos">
<head>
<meta charset="utf-8">${links}
<style>${css}</style>
</head>
<body>
<script>
const source = ${JSON.stringify(source).replace(/</g, '\\u003c')};
const parsed = new DOMParser().parseFromString(source, 'text/html');
for (const selector of ['.app-left', '#split-handle', '#recall-panel', '#doc-split-handle', '#md-viewer', '#live-doc-overlay']) {
  const node = parsed.querySelector(selector);
  if (node) document.body.append(document.importNode(node, true));
}
// Mirror macOS header placement so #btn-sidebar-collapse sits in .app-left > .header .header-actions.
const collapseBtn = document.getElementById('btn-sidebar-collapse');
const headerActions = document.querySelector('.app-left > .header .header-actions');
if (collapseBtn && headerActions) headerActions.append(collapseBtn);

const recallCalls = [];
const emptyDoc = {
  schema_version: 1,
  session_id: 'sess-rob',
  title: 'Mat Silverstein & Rob Wiesenthal',
  created_at: '2026-12-23T15:00:00Z',
  revision: 1,
  frozen: false,
  notes: { rev: 0, entries: [] },
  agenda: { rev: 0, items: [] },
  advice: { rev: 0, cards: [] },
  decisions: { rev: 0, items: [] },
  questions: { rev: 0, items: [] },
};
window.__TAURI__ = {
  core: {
    invoke: async (cmd) => {
      if (cmd === 'cmd_meeting_doc_get') return null;
      if (cmd === 'cmd_list_meetings') return [];
      if (cmd === 'cmd_meeting_doc_get_agent_grants') {
        return {
          allowlistPath: '~/.minutes/agents.allow',
          agents: [
            { id: 'claude', label: 'Claude', allowed: true, custom: false },
            { id: 'codex', label: 'Codex', allowed: true, custom: false },
            { id: 'antigravity', label: 'Antigravity', allowed: false, custom: false },
            { id: 'gemini', label: 'Gemini', allowed: false, custom: false },
            { id: 'opencode', label: 'OpenCode', allowed: false, custom: false },
            { id: 'eve', label: 'Eve', allowed: true, custom: false },
          ],
          warnings: [],
        };
      }
      if (cmd === 'cmd_meeting_doc_autopilot_status') {
        return { enabled: false, backend: 'none', available: false };
      }
      if (cmd === 'cmd_meeting_doc_live_feed') {
        return { docSessionId: 'sess-rob', lines: [], totalLines: 0, enrolledVoiceCount: 0, activeSpeakers: [] };
      }
      if (cmd === 'cmd_meeting_doc_prep') {
        return {
          doc: emptyDoc,
          adviceAdded: 0,
          questionsProposed: 0,
          skippedDuplicates: 0,
          prepPeople: ['rob@blade.com'],
        };
      }
      return null;
    },
  },
};
window.MinutesRecallBridge = {
  async prepInRecall(payload) {
    recallCalls.push(payload);
    return { mode: 'terminal', sent: false, copied: true };
  },
};
window.__fixture = { recallCalls };
</script>
<script src="/scripts/live-meeting-doc.js"></script>
</body>
</html>`;

const assetRoot = resolve(root, 'tauri/src');
const server = createServer((request, response) => {
  const path = decodeURIComponent(new URL(request.url, 'http://localhost').pathname);
  if (path === '/fixture') {
    response.setHeader('Content-Type', 'text/html; charset=utf-8');
    response.end(fixture);
    return;
  }
  const file = resolve(assetRoot, '.' + path);
  if (!file.startsWith(assetRoot + '/') || !existsSync(file)) {
    response.writeHead(404).end();
    return;
  }
  const type = { '.js': 'text/javascript', '.css': 'text/css', '.woff2': 'font/woff2', '.png': 'image/png' }[extname(file)] || 'application/octet-stream';
  response.setHeader('Content-Type', type);
  response.end(readFileSync(file));
});

await new Promise((done) => server.listen(0, '127.0.0.1', done));
let browser;
try {
  browser = await chromium.launch({
    headless: true,
    timeout: 15000,
    args: JSON.parse(process.env.PLAYWRIGHT_CHROMIUM_ARGS || '[]'),
    ...(process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE } : {}),
  });
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
  page.setDefaultTimeout(10000);
  const errors = [];
  page.on('pageerror', (err) => errors.push(err.message));

  await page.goto(`http://127.0.0.1:${server.address().port}/fixture`);
  await page.waitForFunction(() => Boolean(window.MinutesLiveDoc));

  // Scenario 1: Exact repro — Sidebar + Recall + wide open Document (56% on body) -> Prep for call.
  await page.evaluate(async () => {
    document.body.style.setProperty('--doc-width', '56%');
    document.getElementById('recall-panel').classList.add('expanded');
    document.getElementById('md-viewer').classList.add('active');
    document.body.classList.add('doc-open');
    await window.MinutesLiveDoc.prepForUpcoming({
      title: 'Mat Silverstein & Rob Wiesenthal',
      attendees: ['rob@blade.com'],
    });
  });

  const desktopState = await page.evaluate(() => {
    const live = document.getElementById('live-doc-overlay');
    const recall = document.getElementById('recall-panel');
    const md = document.getElementById('md-viewer');
    const handle = document.getElementById('doc-split-handle');
    const toggle = document.getElementById('btn-live-doc-open');
    const emptyCard = document.getElementById('live-doc-prep-empty-card');
    const recallBtn = document.getElementById('live-doc-empty-card-recall-btn');
    const topicBtn = document.getElementById('live-doc-search-topic-instead-btn');
    return {
      innerWidth: window.innerWidth,
      scrollWidth: document.documentElement.scrollWidth,
      liveRect: live.getBoundingClientRect().toJSON(),
      recallRect: recall.getBoundingClientRect().toJSON(),
      mdDisplay: getComputedStyle(md).display,
      mdStillActive: md.classList.contains('active'),
      handleDisplay: getComputedStyle(handle).display,
      togglePressed: toggle.getAttribute('aria-pressed'),
      emptyTitle: emptyCard?.querySelector('.live-doc-prep-empty-title')?.textContent || '',
      recallBtnDisabled: recallBtn?.disabled,
      topicBtnDisabled: topicBtn?.disabled,
    };
  });

  assert.equal(desktopState.mdDisplay, 'none', 'md-viewer must yield while Live Doc is open');
  assert.equal(desktopState.mdStillActive, true, 'md-viewer must keep .active so unsaved edits survive');
  assert.equal(desktopState.handleDisplay, 'none', 'doc-split-handle must hide while Live Doc is open');
  assert.equal(desktopState.togglePressed, 'true');
  assert.ok(desktopState.scrollWidth <= desktopState.innerWidth + 1, `no horizontal overflow (${desktopState.scrollWidth} vs ${desktopState.innerWidth})`);
  assert.ok(desktopState.liveRect.right <= desktopState.innerWidth + 1, `Live Doc right edge stays in viewport (${desktopState.liveRect.right})`);
  assert.ok(desktopState.liveRect.width >= 360, `Live Doc width >= 360 (${desktopState.liveRect.width})`);
  assert.ok(desktopState.recallRect.width >= 400, `Recall width >= 400 (${desktopState.recallRect.width})`);
  assert.match(desktopState.emptyTitle, /No past Minutes meetings found for rob@blade\.com/);
  assert.equal(desktopState.recallBtnDisabled, false);
  assert.equal(desktopState.topicBtnDisabled, false);

  await page.locator('#live-doc-empty-card-recall-btn').click();
  assert.equal(await page.evaluate(() => window.__fixture.recallCalls.length), 1);

  // Scenario 2: Collapsed sidebar + Recall + Live Doc at 1440px and 900px (no 220px ghost column).
  for (const width of [1440, 900]) {
    await page.setViewportSize({ width, height: 800 });
    await page.evaluate(() => {
      document.body.classList.add('sidebar-collapsed');
      document.getElementById('recall-panel').classList.add('expanded');
    });
    await page.waitForFunction(() => document.querySelector('.app-left').getBoundingClientRect().width === 0);
    const collapsed = await page.evaluate(() => ({
      innerWidth: window.innerWidth,
      scrollWidth: document.documentElement.scrollWidth,
      leftRect: document.querySelector('.app-left').getBoundingClientRect().toJSON(),
      recallRect: document.getElementById('recall-panel').getBoundingClientRect().toJSON(),
      liveRect: document.getElementById('live-doc-overlay').getBoundingClientRect().toJSON(),
    }));
    assert.equal(collapsed.leftRect.width, 0, `${width}px collapsed sidebar must have 0 width`);
    assert.equal(Math.round(collapsed.recallRect.left), 0, `${width}px Recall must start at left edge`);
    assert.ok(collapsed.scrollWidth <= collapsed.innerWidth + 1, `${width}px collapsed must not overflow`);
    assert.ok(collapsed.liveRect.right <= collapsed.innerWidth + 1, `${width}px Live Doc stays inside viewport`);
  }

  // Scenario 3: 1000px with wide user-dragged --list-width on body -> zero overflow.
  await page.setViewportSize({ width: 1000, height: 800 });
  await page.evaluate(() => {
    document.body.classList.remove('sidebar-collapsed');
    document.body.style.setProperty('--list-width', '48%');
  });
  await page.waitForFunction(() => document.querySelector('.app-left').getBoundingClientRect().width >= 220);
  const tightState = await page.evaluate(() => ({
    innerWidth: window.innerWidth,
    scrollWidth: document.documentElement.scrollWidth,
    liveRect: document.getElementById('live-doc-overlay').getBoundingClientRect().toJSON(),
    recallRect: document.getElementById('recall-panel').getBoundingClientRect().toJSON(),
  }));
  assert.ok(tightState.scrollWidth <= tightState.innerWidth + 1, `1000px must not overflow (${tightState.scrollWidth})`);
  assert.ok(tightState.liveRect.right <= tightState.innerWidth + 1, `1000px Live Doc stays inside viewport (${tightState.liveRect.right})`);
  assert.ok(tightState.liveRect.width >= 340, `1000px Live Doc width >= 340 (${tightState.liveRect.width})`);
  assert.ok(tightState.recallRect.width >= 260, `1000px Recall width >= 260 (${tightState.recallRect.width})`);

  // Scenario 4: Recall closed + Document open + Live Doc open at 1440px (expanded & collapsed sidebar).
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.evaluate(() => {
    document.body.style.removeProperty('--list-width');
    document.getElementById('recall-panel').classList.remove('expanded');
  });
  const twoPaneState = await page.evaluate(() => ({
    innerWidth: window.innerWidth,
    liveRect: document.getElementById('live-doc-overlay').getBoundingClientRect().toJSON(),
  }));
  assert.ok(twoPaneState.liveRect.right >= twoPaneState.innerWidth - 2, 'Live Doc fills right edge with Recall closed');
  assert.ok(twoPaneState.liveRect.width >= 900, 'Live Doc claims remaining width with Recall closed');

  // Collapsed sidebar + Recall closed on macOS: Live Doc fills 100%, clears traffic lights,
  // and the fixed sidebar-collapse-btn stays clickable on top (not painted over by Live Doc).
  await page.evaluate(() => document.body.classList.add('sidebar-collapsed'));
  await page.waitForFunction(() => document.querySelector('.app-left').getBoundingClientRect().width === 0);
  const macSolo = await page.evaluate(() => {
    const btn = document.getElementById('btn-sidebar-collapse');
    const btnRect = btn.getBoundingClientRect();
    const hit = document.elementFromPoint(btnRect.left + btnRect.width / 2, btnRect.top + btnRect.height / 2);
    const header = document.querySelector('#live-doc-overlay .readiness-header');
    return {
      innerWidth: window.innerWidth,
      liveRect: document.getElementById('live-doc-overlay').getBoundingClientRect().toJSON(),
      headerPadLeft: parseFloat(getComputedStyle(header).paddingLeft),
      hitIsCollapseBtn: Boolean(hit && (hit === btn || btn.contains(hit))),
    };
  });
  assert.equal(Math.round(macSolo.liveRect.left), 0);
  assert.equal(Math.round(macSolo.liveRect.width), macSolo.innerWidth);
  assert.ok(macSolo.headerPadLeft >= 110, `macOS Live Doc header must clear traffic lights (${macSolo.headerPadLeft}px)`);
  assert.equal(macSolo.hitIsCollapseBtn, true, 'macOS sidebar expand button must stay above Live Doc');

  // Scenario 5: Narrow viewports (800px & 560px) with Recall closed -> no blank left void or middle gap.
  for (const width of [800, 560]) {
    await page.setViewportSize({ width, height: 720 });
    // 5a. Collapsed sidebar -> full-width Live Doc (no blank void on left).
    await page.evaluate(() => document.body.classList.add('sidebar-collapsed'));
    const narrowSolo = await page.evaluate(() => ({
      position: getComputedStyle(document.getElementById('live-doc-overlay')).position,
      liveRect: document.getElementById('live-doc-overlay').getBoundingClientRect().toJSON(),
    }));
    assert.equal(narrowSolo.position, 'fixed');
    assert.equal(Math.round(narrowSolo.liveRect.left), 0, `${width}px collapsed solo Live Doc must cover left edge`);
    assert.equal(Math.round(narrowSolo.liveRect.width), width, `${width}px collapsed solo Live Doc must fill viewport`);

    // 5b. Expanded sidebar -> sidebar fills behind floating right drawer (no dead gap).
    await page.evaluate(() => document.body.classList.remove('sidebar-collapsed'));
    await page.waitForFunction((w) => Math.round(document.querySelector('.app-left').getBoundingClientRect().width) === w, width);
    const narrowWithList = await page.evaluate(() => ({
      leftRect: document.querySelector('.app-left').getBoundingClientRect().toJSON(),
      liveRect: document.getElementById('live-doc-overlay').getBoundingClientRect().toJSON(),
    }));
    assert.equal(Math.round(narrowWithList.leftRect.width), width, `${width}px expanded sidebar fills canvas behind drawer`);
    assert.ok(narrowWithList.liveRect.right <= width + 1);
    assert.ok(narrowWithList.liveRect.width <= 441 && narrowWithList.liveRect.width >= 340);
  }

  // Closing Live Doc restores .md-viewer immediately.
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.evaluate(() => {
    document.getElementById('recall-panel').classList.add('expanded');
    window.MinutesLiveDoc.close();
  });
  const restoredMdDisplay = await page.evaluate(() => getComputedStyle(document.getElementById('md-viewer')).display);
  assert.equal(restoredMdDisplay, 'flex', 'Closing Live Doc must restore open md-viewer');

  assert.deepEqual(errors, [], `No uncaught page errors: ${errors.join('; ')}`);
  console.log('live-doc-layout-rendered: all scenarios passed');
} finally {
  if (browser) await browser.close();
  server.close();
}
