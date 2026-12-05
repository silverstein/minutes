#!/usr/bin/env node
/**
 * Renders a crisp 1920x1080 30fps H.264 X-ready demo video of `minutes-tui`
 * driven directly from the live immediate-mode `vercel-labs/tui` app via
 * `createTestApp` + headless Chrome Canvas + ffmpeg (zero extra npm deps).
 */
import { spawn } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createTestApp } from "tui";
import { createCockpit } from "../src/cockpit.ts";
import { createDemoDataSource } from "../src/data.ts";

const COLS = 124;
const ROWS = 34;
const FPS = 30;
const DURATION_SEC = 28;
const TOTAL_FRAMES = FPS * DURATION_SEC;
const WIDTH = 1920;
const HEIGHT = 1080;

const OUTPUT_PATH =
  process.argv[2] || "/Users/silverbook/Desktop/minutes-cockpit-demo.mp4";
const CHROME_BIN =
  process.env.CHROME_BIN ||
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

// Standard ANSI 16 palette fallback in case a component uses indexed colors
const PALETTE = [
  "#0f172a", "#ef4444", "#22c55e", "#f59e0b",
  "#3b82f6", "#a855f7", "#06b6d4", "#e2e8f0",
  "#64748b", "#f87171", "#4ade80", "#fbbf24",
  "#60a5fa", "#c084fc", "#22d3ee", "#f8fafc",
];

function resolveColor(color, fallback) {
  if (!color || color === "default") return fallback;
  if (typeof color === "number") return PALETTE[color] || fallback;
  return String(color);
}

/** Compact per-row run-length encoding of the live TUI cell grid. */
function captureGrid(app) {
  const rows = [];
  for (let y = 0; y < ROWS; y++) {
    const runs = [];
    let current = null;
    for (let x = 0; x < COLS; x++) {
      const cell = app.cell(x, y);
      // Skip the right half of wide characters (marked by empty string)
      if (cell.text === "") continue;
      let fg = resolveColor(cell.fg, "#e2e8f0");
      let bg = resolveColor(cell.bg, "");
      if (cell.inverse) {
        const tmp = fg;
        fg = bg || "#0b1120";
        bg = tmp;
      }
      const flags =
        (cell.bold ? 1 : 0) |
        (cell.dim ? 2 : 0) |
        (cell.italic ? 4 : 0) |
        (cell.underline ? 8 : 0);
      const ch = cell.text || " ";
      if (
        current &&
        current[1] === fg &&
        current[2] === bg &&
        current[3] === flags &&
        current[4] + current[5] === x
      ) {
        current[0].push([ch, x]);
        current[5] += 1;
      } else {
        current = [[[ch, x]], fg, bg, flags, x, 1];
        runs.push(current);
      }
    }
    rows.push(runs);
  }
  return rows;
}

function easeInOutCubic(t) {
  return t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;
}

function lerp(a, b, t) {
  return a + (b - a) * t;
}

/** Smoothly interpolated camera keyframes: [timeSec, scale, focusX(0..1), focusY(0..1)] */
const CAMERA_KEYFRAMES = [
  [0.0, 1.0, 0.5, 0.5],
  [2.0, 1.0, 0.5, 0.5],
  // Zoom into Live Transcript when Alex proposes autonomous prod root access
  [3.0, 1.28, 0.24, 0.54],
  [5.8, 1.28, 0.24, 0.54],
  // Glide right to Meeting Doc Contradiction Alert + Proposals tray
  [6.9, 1.22, 0.75, 0.45],
  [9.8, 1.22, 0.75, 0.56],
  // Focus on Accept Decision + Note modal
  [10.6, 1.14, 0.62, 0.56],
  [13.8, 1.12, 0.52, 0.52],
  // Meetings tab fuzzy search + Security Review receipt
  [14.5, 1.06, 0.5, 0.42],
  [16.5, 1.06, 0.5, 0.42],
  [17.5, 1.26, 0.74, 0.46],
  [19.4, 1.26, 0.74, 0.46],
  // Pulse & Actions tab (Braille chart + Speaker balance + Commitments table)
  [20.2, 1.04, 0.5, 0.5],
  [23.5, 1.04, 0.5, 0.5],
  // Command Palette + Outro
  [24.2, 1.14, 0.5, 0.48],
  [26.0, 1.14, 0.5, 0.48],
  [26.8, 1.0, 0.5, 0.5],
  [28.0, 1.0, 0.5, 0.5],
];

function cameraAt(sec) {
  for (let i = 0; i < CAMERA_KEYFRAMES.length - 1; i++) {
    const a = CAMERA_KEYFRAMES[i];
    const b = CAMERA_KEYFRAMES[i + 1];
    if (sec >= a[0] && sec <= b[0]) {
      const span = Math.max(0.001, b[0] - a[0]);
      const t = easeInOutCubic((sec - a[0]) / span);
      return {
        scale: lerp(a[1], b[1], t),
        fx: lerp(a[2], b[2], t),
        fy: lerp(a[3], b[3], t),
      };
    }
  }
  const last = CAMERA_KEYFRAMES[CAMERA_KEYFRAMES.length - 1];
  return { scale: last[1], fx: last[2], fy: last[3] };
}

/** Story beats & UI actions triggered at exact frame timestamps (in seconds). */
function buildTimeline(cockpit, app) {
  const events = [];
  const at = (sec, fn, badge = null) =>
    events.push({ frame: Math.round(sec * FPS), fn, badge });

  // Beat 1: Alex suggests giving the agent root access to production
  at(2.4, () => cockpit.advanceDemoBeat(), { key: "LIVE", label: "Incoming transcript turn" });
  // Beat 2: Contradiction caught live + draft decision proposed!
  at(6.2, () => cockpit.advanceDemoBeat(), { key: "⚡ ALERT", label: "Contradiction caught vs Nov 26 policy" });
  // Beat 3: Agenda item covered -> spring progress meter animates 2/5 -> 3/5
  at(8.6, () => cockpit.advanceDemoBeat(), { key: "AGENDA", label: "Agenda springs 2/5 → 3/5" });
  // Accept draft decision d1 in 1 keystroke!
  at(10.5, () => app.press("a"), { key: "a", label: "Accept draft decision d1" });
  // Open Note dialog and type realistically
  at(11.6, () => app.press("n"), { key: "n", label: "Add note to Meeting Doc" });
  const noteText = "Pull Nov 26 security receipts before board call";
  for (let i = 0; i < noteText.length; i++) {
    const ch = noteText[i];
    at(12.0 + i * 0.032, () => app.type(ch));
  }
  at(13.65, () => app.press("enter"), { key: "Enter", label: "Saved to user-owned notes" });

  // Jump to Meetings archive and fuzzy-search "Security"
  at(14.5, () => app.press("/"), { key: "/", label: "Fuzzy-search Meetings archive" });
  const query = "Security";
  for (let i = 0; i < query.length; i++) {
    const ch = query[i];
    at(15.0 + i * 0.11, () => app.type(ch));
  }
  at(16.1, () => app.press("escape"), { key: "Esc", label: "Inspect rendered Markdown receipt" });

  // Jump to Tab 4: Pulse & Actions (Braille chart + Speaker Balance + Commitments Table)
  at(19.8, () => app.press("4"), { key: "4", label: "Pulse, Braille chart & commitments" });
  at(21.4, () => app.press("tab"));
  at(22.0, () => app.press("down"));
  at(22.6, () => app.press("down"));

  // Command Palette (Ctrl+K)
  at(24.0, () => app.press("ctrl+k"), { key: "Ctrl+K", label: "Command Palette" });
  const palQuery = "Live";
  for (let i = 0; i < palQuery.length; i++) {
    const ch = palQuery[i];
    at(24.6 + i * 0.1, () => app.type(ch));
  }
  at(26.0, () => app.press("escape"));
  at(26.15, () => {
    cockpit.advanceDemoBeat();
    app.press("1");
  }, { key: "1", label: "minutes-tui · powered by vercel-labs/tui" });

  events.sort((a, b) => a.frame - b.frame);
  return events;
}

function buildRendererHtml() {
  return `<!doctype html>
<html>
<head>
<meta charset="utf-8" />
<style>
  html, body { margin: 0; padding: 0; overflow: hidden; background: #070a10; }
  canvas { display: block; width: ${WIDTH}px; height: ${HEIGHT}px; }
</style>
</head>
<body>
<canvas id="stage" width="${WIDTH}" height="${HEIGHT}"></canvas>
<script>
const canvas = document.getElementById('stage');
const ctx = canvas.getContext('2d', { alpha: false });
const COLS = ${COLS};
const ROWS = ${ROWS};
const W = ${WIDTH};
const H = ${HEIGHT};

// Offscreen terminal buffer sized to exact measured SF Mono advance width
const termCanvas = document.createElement('canvas');
const tctx = termCanvas.getContext('2d');
const FONT_SIZE = 20;
const BASE_FONT = FONT_SIZE + 'px "SF Mono", "Menlo", monospace';
tctx.font = '400 ' + BASE_FONT;
const CELL_W = tctx.measureText('M').width;
const CELL_H = 25;
const PAD_X = 24;
const PAD_Y = 18;
const TITLE_H = 44;
const WIN_W = Math.ceil(COLS * CELL_W + PAD_X * 2);
const WIN_H = Math.ceil(ROWS * CELL_H + PAD_Y * 2 + TITLE_H);
termCanvas.width = WIN_W;
termCanvas.height = WIN_H;

function drawRoundedRect(c, x, y, w, h, r) {
  c.beginPath();
  c.moveTo(x + r, y);
  c.lineTo(x + w - r, y);
  c.quadraticCurveTo(x + w, y, x + w, y + r);
  c.lineTo(x + w, y + h - r);
  c.quadraticCurveTo(x + w, y + h, x + w - r, y + h);
  c.lineTo(x + r, y + h);
  c.quadraticCurveTo(x, y + h, x, y + h - r);
  c.lineTo(x, y + r);
  c.quadraticCurveTo(x, y, x + r, y);
  c.closePath();
}

window.renderFrame = function(payload) {
  const { rows, cam, badge, sec } = payload;

  // 1. Render crisp terminal window into offscreen buffer
  tctx.clearRect(0, 0, WIN_W, WIN_H);
  tctx.save();
  drawRoundedRect(tctx, 0, 0, WIN_W, WIN_H, 16);
  tctx.clip();

  // Terminal dark obsidian surface
  tctx.fillStyle = '#0b101b';
  tctx.fillRect(0, 0, WIN_W, WIN_H);

  // macOS title bar
  const titleGrad = tctx.createLinearGradient(0, 0, 0, TITLE_H);
  titleGrad.addColorStop(0, '#161e2e');
  titleGrad.addColorStop(1, '#101725');
  tctx.fillStyle = titleGrad;
  tctx.fillRect(0, 0, WIN_W, TITLE_H);
  tctx.fillStyle = 'rgba(148, 163, 184, 0.14)';
  tctx.fillRect(0, TITLE_H - 1, WIN_W, 1);

  // Traffic lights
  const dots = ['#ef4444', '#f59e0b', '#22c55e'];
  dots.forEach((col, i) => {
    tctx.beginPath();
    tctx.arc(24 + i * 22, TITLE_H / 2, 6, 0, Math.PI * 2);
    tctx.fillStyle = col;
    tctx.fill();
  });

  // Title text
  tctx.font = '600 14px -apple-system, BlinkMacSystemFont, "SF Pro Text", sans-serif';
  tctx.fillStyle = '#cbd5e1';
  tctx.textAlign = 'center';
  tctx.textBaseline = 'middle';
  tctx.fillText('minutes-tui  —  Live Meeting Cockpit  (vercel-labs/tui)', WIN_W / 2, TITLE_H / 2 + 1);

  // Right title badge
  tctx.font = '500 12px "SF Mono", Menlo, monospace';
  tctx.fillStyle = '#f59e0b';
  tctx.textAlign = 'right';
  tctx.fillText('● failure-isolated · local-first', WIN_W - 22, TITLE_H / 2 + 1);

  // Terminal cell grid — exact per-cell placement so borders, tables & scrollbars are laser-aligned
  tctx.textAlign = 'left';
  tctx.textBaseline = 'top';
  for (let y = 0; y < rows.length; y++) {
    const py = TITLE_H + PAD_Y + y * CELL_H;
    const runs = rows[y];
    for (let i = 0; i < runs.length; i++) {
      const [cells, fg, bg, flags, startCol, count] = runs[i];
      const runPx = PAD_X + startCol * CELL_W;
      const runW = count * CELL_W;
      if (bg) {
        tctx.fillStyle = bg;
        tctx.fillRect(Math.floor(runPx), py, Math.ceil(runW + 1), CELL_H);
      }
      const bold = (flags & 1) !== 0;
      const dim = (flags & 2) !== 0;
      const italic = (flags & 4) !== 0;
      const underline = (flags & 8) !== 0;
      tctx.font = (italic ? 'italic ' : '') + (bold ? '700 ' : '400 ') + BASE_FONT;
      tctx.globalAlpha = dim ? 0.62 : 1.0;
      tctx.fillStyle = fg;
      for (let k = 0; k < cells.length; k++) {
        const [ch, col] = cells[k];
        if (ch !== ' ') {
          tctx.fillText(ch, PAD_X + col * CELL_W, py + 2);
        }
      }
      if (underline) {
        tctx.fillRect(runPx, py + CELL_H - 3, runW, 1.5);
      }
      tctx.globalAlpha = 1.0;
    }
  }
  tctx.restore();

  // Crisp subtle window border
  drawRoundedRect(tctx, 0.5, 0.5, WIN_W - 1, WIN_H - 1, 16);
  tctx.strokeStyle = 'rgba(245, 158, 11, 0.26)';
  tctx.lineWidth = 1.5;
  tctx.stroke();

  // 2. Paint 1920x1080 studio canvas with ambient radial glow
  const bgGrad = ctx.createRadialGradient(W * 0.5, H * 0.35, 120, W * 0.5, H * 0.5, W * 0.72);
  bgGrad.addColorStop(0, '#171f33');
  bgGrad.addColorStop(0.52, '#0c111d');
  bgGrad.addColorStop(1, '#05070d');
  ctx.fillStyle = bgGrad;
  ctx.fillRect(0, 0, W, H);

  // Warm amber aura behind cockpit
  const amberGlow = ctx.createRadialGradient(W * 0.5, H * 0.12, 20, W * 0.5, H * 0.12, 680);
  amberGlow.addColorStop(0, 'rgba(245, 158, 11, 0.14)');
  amberGlow.addColorStop(1, 'rgba(245, 158, 11, 0)');
  ctx.fillStyle = amberGlow;
  ctx.fillRect(0, 0, W, H);

  // 3. Apply smooth camera transform & composite terminal window
  const baseScale = Math.min((W - 110) / WIN_W, (H - 104) / WIN_H);
  const finalScale = baseScale * cam.scale;
  const targetX = cam.fx * WIN_W;
  const targetY = cam.fy * WIN_H;
  const drawX = W * 0.5 - targetX * finalScale;
  const drawY = H * 0.5 - targetY * finalScale;

  ctx.save();
  ctx.shadowColor = 'rgba(0, 0, 0, 0.65)';
  ctx.shadowBlur = 46;
  ctx.shadowOffsetY = 20;
  ctx.imageSmoothingEnabled = true;
  ctx.imageSmoothingQuality = 'high';
  ctx.drawImage(termCanvas, drawX, drawY, WIN_W * finalScale, WIN_H * finalScale);
  ctx.restore();

  // 4. Floating keycap / story toast pill in bottom-right (high legibility on X)
  if (badge) {
    ctx.save();
    ctx.font = '700 16px "SF Mono", Menlo, monospace';
    const keyW = ctx.measureText(badge.key).width + 24;
    ctx.font = '600 17px -apple-system, BlinkMacSystemFont, "SF Pro Text", sans-serif';
    const labelW = ctx.measureText(badge.label).width;
    const pillW = keyW + labelW + 40;
    const pillH = 46;
    const px = W - pillW - 36;
    const py = H - pillH - 28;

    ctx.shadowColor = 'rgba(0, 0, 0, 0.5)';
    ctx.shadowBlur = 22;
    drawRoundedRect(ctx, px, py, pillW, pillH, 12);
    ctx.fillStyle = 'rgba(15, 23, 42, 0.92)';
    ctx.fill();
    ctx.shadowBlur = 0;
    ctx.strokeStyle = 'rgba(245, 158, 11, 0.55)';
    ctx.lineWidth = 1.5;
    ctx.stroke();

    // Keycap chip
    drawRoundedRect(ctx, px + 10, py + 8, keyW, 30, 7);
    ctx.fillStyle = '#f59e0b';
    ctx.fill();
    ctx.font = '700 15px "SF Mono", Menlo, monospace';
    ctx.fillStyle = '#0f172a';
    ctx.textAlign = 'center';
    ctx.textBaseline = 'middle';
    ctx.fillText(badge.key, px + 10 + keyW / 2, py + 23.5);

    // Label
    ctx.font = '600 17px -apple-system, BlinkMacSystemFont, "SF Pro Text", sans-serif';
    ctx.fillStyle = '#f8fafc';
    ctx.textAlign = 'left';
    ctx.fillText(badge.label, px + 10 + keyW + 14, py + 23.5);
    ctx.restore();
  }

  // Subtle top-left brand watermark on outro
  if (sec >= 26.2) {
    const alpha = Math.min(1, (sec - 26.2) / 0.5);
    ctx.save();
    ctx.globalAlpha = alpha;
    const wText = 'github.com/silverstein/minutes  ·  open-source meeting memory';
    ctx.font = '600 16px -apple-system, BlinkMacSystemFont, "SF Pro Text", sans-serif';
    const tw = ctx.measureText(wText).width + 32;
    drawRoundedRect(ctx, 36, H - 70, tw, 42, 11);
    ctx.fillStyle = 'rgba(15, 23, 42, 0.9)';
    ctx.fill();
    ctx.strokeStyle = 'rgba(56, 189, 248, 0.45)';
    ctx.lineWidth = 1.5;
    ctx.stroke();
    ctx.fillStyle = '#e2e8f0';
    ctx.textAlign = 'left';
    ctx.textBaseline = 'middle';
    ctx.fillText(wText, 52, H - 48.5);
    ctx.restore();
  }

  return canvas.toDataURL('image/png').slice('data:image/png;base64,'.length);
};
</script>
</body>
</html>`;
}

async function waitForDebuggerUrl(port, timeoutMs = 15000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`http://127.0.0.1:${port}/json/list`);
      const pages = await res.json();
      const page = pages.find((p) => p.type === "page" && p.webSocketDebuggerUrl);
      if (page) return page.webSocketDebuggerUrl;
    } catch {
      // Chrome still booting
    }
    await new Promise((r) => setTimeout(r, 120));
  }
  throw new Error("Timed out waiting for headless Chrome DevTools endpoint");
}

function createCdpClient(wsUrl) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(wsUrl);
    let nextId = 1;
    const pending = new Map();

    ws.addEventListener("open", () => {
      resolve({
        send(method, params = {}) {
          const id = nextId++;
          return new Promise((res, rej) => {
            pending.set(id, { res, rej });
            ws.send(JSON.stringify({ id, method, params }));
          });
        },
        close() {
          ws.close();
        },
      });
    });

    ws.addEventListener("message", (ev) => {
      const msg = JSON.parse(String(ev.data));
      if (msg.id && pending.has(msg.id)) {
        const { res, rej } = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) rej(new Error(msg.error.message || JSON.stringify(msg.error)));
        else res(msg.result);
      }
    });

    ws.addEventListener("error", (err) => reject(err));
  });
}

async function main() {
  const tmpDir = mkdtempSync(join(tmpdir(), "minutes-tui-video-"));
  const htmlPath = join(tmpDir, "renderer.html");
  writeFileSync(htmlPath, buildRendererHtml(), "utf8");

  const port = 19222 + Math.floor(Math.random() * 1000);
  const chrome = spawn(
    CHROME_BIN,
    [
      "--headless=new",
      "--disable-gpu",
      "--no-sandbox",
      `--remote-debugging-port=${port}`,
      `--user-data-dir=${join(tmpDir, "profile")}`,
      `--window-size=${WIDTH},${HEIGHT}`,
      `file://${htmlPath}`,
    ],
    { stdio: ["ignore", "ignore", "pipe"] },
  );

  const ffmpeg = spawn(
    "ffmpeg",
    [
      "-y",
      "-loglevel", "error",
      "-f", "image2pipe",
      "-vcodec", "png",
      "-r", String(FPS),
      "-i", "-",
      "-c:v", "libx264",
      "-pix_fmt", "yuv420p",
      "-crf", "17",
      "-preset", "medium",
      "-movflags", "+faststart",
      OUTPUT_PATH,
    ],
    { stdio: ["pipe", "inherit", "inherit"] },
  );

  const ffmpegDone = new Promise((resolve, reject) => {
    ffmpeg.on("close", (code) =>
      code === 0 ? resolve() : reject(new Error(`ffmpeg exited with code ${code}`)),
    );
    ffmpeg.on("error", reject);
  });

  try {
    const wsUrl = await waitForDebuggerUrl(port);
    const cdp = await createCdpClient(wsUrl);
    await cdp.send("Runtime.enable");
    await cdp.send("Page.enable");

    // Wait for window.renderFrame to be ready
    for (let i = 0; i < 40; i++) {
      const check = await cdp.send("Runtime.evaluate", {
        expression: "typeof window.renderFrame === 'function'",
        returnByValue: true,
      });
      if (check.result?.value === true) break;
      await new Promise((r) => setTimeout(r, 50));
    }

    // Boot real minutes-tui app in streaming demo mode
    const demoSource = createDemoDataSource({ streamMode: true });
    const cockpit = createCockpit({
      liveSource: demoSource,
      demoSource,
      initialMode: "demo",
      initialTab: "live",
      animateWaveform: true,
    });
    const app = createTestApp({
      ...cockpit.appOptions,
      columns: COLS,
      rows: ROWS,
    });

    const timeline = buildTimeline(cockpit, app);
    let eventIdx = 0;
    let activeBadge = { key: "TUI", label: "Minutes Cockpit · vercel-labs/tui" };
    let badgeUntilFrame = Math.round(2.1 * FPS);

    const startedAt = Date.now();
    for (let f = 0; f < TOTAL_FRAMES; f++) {
      while (eventIdx < timeline.length && timeline[eventIdx].frame <= f) {
        const ev = timeline[eventIdx++];
        ev.fn();
        if (ev.badge) {
          activeBadge = ev.badge;
          badgeUntilFrame = f + Math.round(2.4 * FPS);
        }
      }
      if (f > 0) {
        app.advance(1000 / FPS);
      }

      const sec = f / FPS;
      const payload = {
        rows: captureGrid(app),
        cam: cameraAt(sec),
        badge: f <= badgeUntilFrame ? activeBadge : null,
        sec,
      };

      const evalRes = await cdp.send("Runtime.evaluate", {
        expression: `window.renderFrame(${JSON.stringify(payload)})`,
        returnByValue: true,
      });
      const b64 = evalRes.result?.value;
      if (typeof b64 !== "string") {
        throw new Error(`Frame ${f} render failed: ${JSON.stringify(evalRes)}`);
      }
      const pngBuf = Buffer.from(b64, "base64");
      if (!ffmpeg.stdin.write(pngBuf)) {
        await new Promise((r) => ffmpeg.stdin.once("drain", r));
      }

      if ((f + 1) % 120 === 0 || f === TOTAL_FRAMES - 1) {
        const pct = Math.round(((f + 1) / TOTAL_FRAMES) * 100);
        const elapsed = ((Date.now() - startedAt) / 1000).toFixed(1);
        process.stdout.write(`Rendered ${f + 1}/${TOTAL_FRAMES} frames (${pct}%) in ${elapsed}s\n`);
      }
    }

    ffmpeg.stdin.end();
    await ffmpegDone;
    cdp.close();
    process.stdout.write(`\nSaved X-ready 1080p video to ${OUTPUT_PATH}\n`);
  } finally {
    chrome.kill("SIGKILL");
    await new Promise((r) => setTimeout(r, 150));
    try {
      rmSync(tmpDir, { recursive: true, force: true });
    } catch {
      // Chrome helper process may still be releasing tmp profile directory.
    }
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
