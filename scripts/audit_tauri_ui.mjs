#!/usr/bin/env node

/**
 * Headless layout and contract auditor for Minutes' Tauri desktop UI.
 *
 * Inspired by Blood's `pkg/ui` (`FakeShell` + `inspect/audit.blood`):
 * renders `tauri/src/index.html` in headless Chrome against a deterministic
 * `window.__TAURI__` fake shell, then audits rendered frames across viewports
 * for horizontal overflow, clipped interactive controls, degenerate hit
 * targets, overlapping interactive siblings, uncaught runtime errors, and
 * `prefers-reduced-motion` support.
 *
 * Usage:
 *   node scripts/audit_tauri_ui.mjs [--json] [--chrome /path/to/chrome]
 */

import { execFileSync, spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

/**
 * Resolve a headless Chromium/Chrome binary across macOS and Linux CI runners.
 */
export function resolveChromeBinary(explicitPath) {
  const candidates = [
    explicitPath,
    process.env.MINUTES_AUDIT_CHROME,
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ].filter(Boolean);

  for (const candidate of candidates) {
    if (existsSync(candidate)) return candidate;
  }

  for (const cmd of ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"]) {
    try {
      const found = execFileSync("which", [cmd], { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim();
      if (found) return found;
    } catch {
      // keep searching
    }
  }
  throw new Error(
    "No Chrome/Chromium binary found (set MINUTES_AUDIT_CHROME or pass --chrome /path/to/chrome)",
  );
}

const DEFAULT_VIEWPORTS = [
  { name: "desktop-standard", width: 1200, height: 800 },
  { name: "desktop-compact", width: 900, height: 640 },
];

/**
 * Worst-case stress fixtures (long unbreakable strings, CJK/RTL/emoji,
 * massive attendee lists, 1-letter titles, missing fields) used to catch
 * real overflow, clipping, and overlap bugs in `tauri/src/index.html`.
 */
export const STRESS_FIXTURES = {
  meetings: [
    {
      path: "/Users/demo/meetings/2026-12-26-unbreakable-enterprise-architecture-review.md",
      title:
        "SupercalifragilisticexpialidociousPlatformInfrastructurePostmortem2026Q4LaunchReadinessSync — alexandra.bartholomew-montgomery@enterprise-subdomain.example.org",
      date: "2026-12-26T15:00:00Z",
      duration: "14h 59m",
      content_type: "meeting",
      attendees: [
        "Mat Silverstein",
        "Alexandra Bartholomew-Montgomery-Smythe",
        "高橋美咲",
        "عمر الفاروق",
        "Priya Subramanian",
        "Jean-Luc Picard",
        "Elena Rostova",
        "Soren Lindqvist",
        "Mei-Ling Zhou",
        "Kwame Mensah",
        "Sofia Alvarez",
        "Nikolai Petrov",
        "Hannah O'Connor",
        "Kenji Watanabe",
        "Fatima Al-Mansoor",
        "Diego Morales",
      ],
      action_items_open: 999,
      decisions_count: 42,
      snippet:
        "https://very-long-internal-runbook-hostname.corp.example.com/incidents/2026/12/26/unbreakable-identifier-string-without-spaces 🚀",
      sensitivity: "normal",
    },
    {
      path: "/Users/demo/meetings/2026-12-25-x.md",
      title: "X",
      date: "2026-12-25T18:30:00Z",
      duration: "0m",
      content_type: "memo",
      attendees: [],
      action_items_open: 0,
      decisions_count: 0,
      snippet: "",
      sensitivity: "normal",
    },
  ],
};

/**
 * Pure geometry and contract audit over one captured frame snapshot.
 * Exported for deterministic unit testing without a browser.
 */
export function auditFrameGeometry(snapshot, options = {}) {
  const {
    overflowTolerancePx = 2,
    clipTolerancePx = 2,
    minHitTargetPx = 8,
    overlapTolerancePx = 4,
  } = options;

  const findings = [];
  const {
    viewportWidth,
    viewportHeight,
    docScrollWidth,
    controls = [],
    consoleErrors = [],
    pageErrors = [],
    reducedMotionRuleCount = 0,
  } = snapshot;

  for (const err of pageErrors) {
    findings.push({
      code: "page_error",
      severity: "error",
      detail: String(err),
    });
  }

  for (const err of consoleErrors) {
    findings.push({
      code: "console_error",
      severity: "error",
      detail: String(err),
    });
  }

  if (docScrollWidth > viewportWidth + overflowTolerancePx) {
    findings.push({
      code: "horizontal_overflow",
      severity: "error",
      detail: `document scrollWidth (${docScrollWidth}px) exceeds viewport width (${viewportWidth}px)`,
    });
  }

  if (reducedMotionRuleCount === 0) {
    findings.push({
      code: "missing_reduced_motion",
      severity: "error",
      detail: "no @media (prefers-reduced-motion: reduce) CSS rule found",
    });
  }

  for (const ctrl of controls) {
    if (ctrl.width < minHitTargetPx || ctrl.height < minHitTargetPx) {
      findings.push({
        code: "degenerate_hit_target",
        severity: "error",
        selector: ctrl.selector,
        detail: `${ctrl.selector} has degenerate visible box ${ctrl.width}x${ctrl.height}px`,
      });
    }

    const clippedHoriz =
      !ctrl.inHorizontalScroller &&
      (ctrl.left < -clipTolerancePx || ctrl.right > viewportWidth + clipTolerancePx);
    const clippedVert =
      !ctrl.inVerticalScroller &&
      (ctrl.top < -clipTolerancePx || ctrl.bottom > viewportHeight + clipTolerancePx);

    if (clippedHoriz || clippedVert) {
      findings.push({
        code: "clipped_interactive",
        severity: "error",
        selector: ctrl.selector,
        detail: `${ctrl.selector} rect (${Math.round(ctrl.left)},${Math.round(ctrl.top)}..${Math.round(ctrl.right)},${Math.round(ctrl.bottom)}) extends outside ${viewportWidth}x${viewportHeight}`,
      });
    }
  }

  // Pairwise overlap check among visible interactive controls in the same
  // stacking group that do not contain each other.
  for (let i = 0; i < controls.length; i += 1) {
    const a = controls[i];
    for (let j = i + 1; j < controls.length; j += 1) {
      const b = controls[j];
      if (a.group !== b.group) continue;
      if (a.ancestors?.includes(b.id) || b.ancestors?.includes(a.id)) continue;

      const overlapX = Math.min(a.right, b.right) - Math.max(a.left, b.left);
      const overlapY = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top);
      if (overlapX > overlapTolerancePx && overlapY > overlapTolerancePx) {
        findings.push({
          code: "overlapping_controls",
          severity: "error",
          selector: `${a.selector} <> ${b.selector}`,
          detail: `${a.selector} overlaps ${b.selector} by ${Math.round(overlapX)}x${Math.round(overlapY)}px`,
        });
      }
    }
  }

  return {
    ok: findings.length === 0,
    viewport: `${viewportWidth}x${viewportHeight}`,
    controlCount: controls.length,
    findingCount: findings.length,
    findings,
  };
}

/**
 * Deterministic FakeShell mock injected before `tauri/src/index.html` loads.
 */
export function createFakeShellScript(fixtures = {}) {
  const meetings = fixtures.meetings ?? [
    {
      path: "/Users/demo/meetings/2026-12-26-q4-roadmap-review.md",
      title: "Q4 Roadmap & Launch Readiness Review with Platform Infrastructure Team",
      date: "2026-12-26T15:00:00Z",
      duration: "42m",
      content_type: "meeting",
      attendees: ["Mat Silverstein", "Dana Chen", "Alex Rivera"],
      action_items_open: 2,
      decisions_count: 1,
      snippet: "Agreed to keep capture failure-isolated from optional consumers.",
      sensitivity: "normal",
    },
    {
      path: "/Users/demo/meetings/2026-12-25-voice-memo-architecture.md",
      title: "Quick voice memo on live doc revision fencing",
      date: "2026-12-25T18:30:00Z",
      duration: "3m",
      content_type: "memo",
      attendees: [],
      action_items_open: 0,
      decisions_count: 0,
      snippet: "Section ownership stays enforced in core.",
      sensitivity: "normal",
    },
  ];

  const responses = {
    cmd_capture_status: {
      recording: false,
      live_transcript_active: false,
      dictation_active: false,
      processing: false,
      processing_stage: null,
      elapsed_secs: 0,
    },
    cmd_status: {
      recording: false,
      live_transcript_active: false,
      dictation_active: false,
      processing: false,
      processing_stage: null,
      elapsed_secs: 0,
    },
    cmd_needs_setup: {
      needsSetup: false,
      hasModel: true,
      engine: "whisper",
      modelName: "small",
      parakeet: { available: false, installed: false },
      batch_transcription: { ready: true, resolved_backend: "whisper", model: "small" },
      standalone_live: { ready: true, resolved_backend: "whisper", model: "small" },
      transcriptionSetup: {
        batch: { needs_setup: false, has_model: true, engine: "whisper", model_name: "small" },
        standaloneLive: { needs_setup: false, has_model: true, engine: "whisper", model_name: "small" },
      },
      modelSelections: { dictation: "small", standaloneLive: "small" },
      hasMeetingsDir: true,
      activation: { first_artifact_saved_at: "2026-12-25T18:30:00Z" },
    },
    cmd_list_meetings: meetings,
    cmd_list_documents: [],
    cmd_processing_jobs: [],
    cmd_recent_artifacts: [],
    cmd_recall_tabs: { entries: [], tabs: [], active: null },
    cmd_recall_context_items: [],
    cmd_recall_herdr_available: false,
    cmd_recall_chat_readiness: { ready: false, reason: "fake-shell" },
    cmd_get_recall_workspace_state: { tabs: [], active_tab_id: null },
    cmd_semantic_status: {
      enabled: false,
      modelInstalled: false,
      workerAvailable: false,
      phase: "idle",
      indexedMeetings: 0,
    },
    cmd_shortcut_status: {
      enabled: false,
      shortcut: "Option+Space",
      keycode: null,
      pending: false,
      needsPermission: false,
      message: "Off.",
    },
    cmd_list_devices: [
      { name: "MacBook Pro Microphone", is_default: true, category: "mic" },
    ],
    cmd_list_agents: [],
    cmd_get_autostart: false,
    cmd_desktop_capabilities: {
      platform: "macos",
      can_capture_system_audio: true,
      supports_global_shortcuts: true,
    },
    cmd_permission_center: {
      microphone: "granted",
      screen_recording: "granted",
      accessibility: "granted",
      input_monitoring: "granted",
    },
    cmd_macos_permission_rows: [],
    cmd_permission_restart_safety: { safe: true },
    cmd_cli_install_state: { installed: true, path: "/Users/demo/.local/bin/minutes" },
    cmd_check_whats_new: { show: false },
    cmd_get_whats_new: { show: false },
    cmd_copilot_surface_status: { active: false },
    cmd_live_transcript_status: { active: false, lines: 0 },
    cmd_dictation_shortcut_settings: { enabled: false, mode: "standard" },
    cmd_live_shortcut_settings: { enabled: false },
    cmd_global_hotkey_settings: { enabled: false },
    cmd_palette_settings: { enabled: true },
    cmd_parakeet_install_status: { installed: false, available: false },
    cmd_transcribe_install_status: {
      inBuild: false,
      pluginPresent: false,
      modelInstalled: false,
      offered: false,
      modelId: "parakeet-tdt-0.6b-v3-q8_0",
      modelDisplayName: "Parakeet TDT 0.6B v3 (Q8_0 GGUF)",
      licenseId: "CC-BY-4.0",
      downloadBytes: 739527233,
      phase: "idle",
      done: 0,
      total: 0,
      error: null,
    },
    cmd_get_customization: {
      mode: "system",
      accent_light: "",
      accent_dark: "",
      accent_light_hex: "#AE5337",
      accent_dark_hex: "#30D158",
      path: "/Users/demo/.config/minutes/theme.toml",
      problems: [],
    },
    cmd_get_coach_settings: { enabled: false, provider: "auto-local" },
    cmd_get_storage_stats: { meeting_count: meetings.length, total_bytes: 12000 },
    cmd_vault_status: {
      enabled: false,
      status: "disabled",
      detail: "",
      strategy: "",
      path: "",
    },
    cmd_get_settings: {
      config_path: "/Users/demo/.config/minutes/config.toml",
      recording: {
        device: null,
        transcript_checkpoints: true,
        desktop_audio_source: "auto",
      },
      transcription: {
        engine: "whisper",
        resolved_engine: "whisper",
        auto_engine_reason: "default",
        sherpa_selectable: false,
        sherpa_in_build: false,
        transcribe_selectable: false,
        transcribe_in_build: false,
        transcribe_plugin_present: false,
        transcribe_model_installed: false,
        transcribe_metal_supported: false,
        transcribe_unavailable_reason: "whisper: configured transcribe engine not compiled",
        transcribe_model: "parakeet-tdt-0.6b-v3-q8_0",
        transcribe_backend: "auto",
        model: "small",
        language: "",
        downloaded_models: ["small"],
      },
      diarization: {
        engine: "none",
      },
      summarization: {
        engine: "none",
        ollama_reachable: false,
        ollama_url: "http://127.0.0.1:11434",
        ollama_model: "",
        anthropic_key_set: false,
        openai_key_set: false,
        openai_compatible_key_set: false,
      },
      privacy: { hide_from_screen_share: false },
      consent: { mode: "remind", disclosure_script: "", default_basis: "" },
      screen_context: { enabled: false, interval_secs: 30 },
      assistant: { agent: "claude", agent_args: [] },
      calendar: {
        ignore_calendars: [],
        ignore_title_contains: [],
        require_attendees_or_url: false,
      },
      ui: { language: "en" },
    },
  };

  return `
    (() => {
      const responses = ${JSON.stringify(responses)};
      const recordedInvokes = [];
      const listeners = new Map();
      window.__AUDIT_FAKE_SHELL__ = { recordedInvokes };
      window.__TAURI__ = {
        core: {
          invoke: async (cmd, args) => {
            recordedInvokes.push({ cmd, args: args ?? null });
            if (Object.prototype.hasOwnProperty.call(responses, cmd)) {
              return structuredClone(responses[cmd]);
            }
            return null;
          },
        },
        event: {
          listen: async (name, handler) => {
            if (!listeners.has(name)) listeners.set(name, []);
            listeners.get(name).push(handler);
            return () => {};
          },
          emit: async () => {},
        },
        app: {
          getVersion: async () => "0.35.1-audit",
          getName: async () => "Minutes",
        },
        window: {
          getCurrentWindow: () => ({
            listen: async () => () => {},
            setTitle: async () => {},
            isFocused: async () => true,
            isMaximized: async () => false,
            innerSize: async () => ({ width: window.innerWidth, height: window.innerHeight }),
            outerSize: async () => ({ width: window.innerWidth, height: window.innerHeight }),
            scaleFactor: async () => 1,
            onResized: async () => () => {},
            onFocusChanged: async () => () => {},
            onCloseRequested: async () => () => {},
            show: async () => {},
            hide: async () => {},
            setFocus: async () => {},
          }),
        },
        dialog: {
          ask: async () => false,
          open: async () => null,
          confirm: async () => false,
          message: async () => {},
        },
        shell: { open: async () => {} },
        menu: { Menu: { new: async () => ({ popup: async () => {} }) } },
        dpi: { LogicalPosition: class { constructor(x, y) { this.x = x; this.y = y; } } },
      };
    })();
  `;
}

class CdpClient {
  constructor(url) {
    this.socket = new WebSocket(url);
    this.nextId = 1;
    this.pending = new Map();
    this.eventHandlers = new Map();
    this.socket.onmessage = (event) => {
      const msg = JSON.parse(event.data);
      if (msg.id) {
        const entry = this.pending.get(msg.id);
        if (!entry) return;
        this.pending.delete(msg.id);
        if (msg.error) entry.reject(new Error(msg.error.message));
        else entry.resolve(msg.result);
      } else if (msg.method) {
        const handlers = this.eventHandlers.get(msg.method) ?? [];
        for (const fn of handlers) fn(msg.params);
      }
    };
  }

  on(method, fn) {
    if (!this.eventHandlers.has(method)) this.eventHandlers.set(method, []);
    this.eventHandlers.get(method).push(fn);
  }

  async ready() {
    if (this.socket.readyState === WebSocket.OPEN) return;
    await new Promise((resolveOpen, rejectOpen) => {
      this.socket.onopen = resolveOpen;
      this.socket.onerror = rejectOpen;
    });
  }

  send(method, params = {}) {
    const id = this.nextId++;
    return new Promise((resolveResult, rejectResult) => {
      this.pending.set(id, { resolve: resolveResult, reject: rejectResult });
      this.socket.send(JSON.stringify({ id, method, params }));
    });
  }

  close() {
    this.socket.close();
  }
}

async function waitForDebugPort(browser, portFile, stderrChunks, timeoutMs = 20_000) {
  const deadline = Date.now() + timeoutMs;
  let exitInfo = null;
  browser.once("exit", (code, signal) => {
    exitInfo = `code=${code} signal=${signal}`;
  });

  while (Date.now() < deadline) {
    // 1. Check stderr for `DevTools listening on ws://127.0.0.1:<port>/...`
    const stderrText = stderrChunks.join("");
    const match = stderrText.match(/DevTools listening on ws:\/\/[^:]+:(\d+)\//);
    if (match) return match[1];

    // 2. Check Chrome's DevToolsActivePort file.
    try {
      const text = await readFile(portFile, "utf8");
      const [port] = text.trim().split("\n");
      if (port && /^\d+$/.test(port)) return port;
    } catch {
      // not written yet
    }

    if (exitInfo) {
      throw new Error(
        `Headless Chrome exited before opening DevTools (${exitInfo}): ${stderrText.trim().slice(-600)}`,
      );
    }
    await new Promise((r) => setTimeout(r, 50));
  }

  const stderrTail = stderrChunks.join("").trim().slice(-600);
  throw new Error(
    `Timed out waiting ${timeoutMs}ms for DevTools port (${portFile})${stderrTail ? `; chrome stderr: ${stderrTail}` : ""}`,
  );
}

const CAPTURE_SNAPSHOT_EXPRESSION = `
  (() => {
    const INTERACTIVE_SELECTOR = [
      'button',
      'a[href]',
      'input:not([type="hidden"])',
      'select',
      'textarea',
      '[role="button"]',
      '[role="tab"]',
    ].join(',');

    const isVisible = (el) => {
      if (!el || !el.isConnected) return false;
      let cur = el;
      while (cur && cur.nodeType === 1) {
        if (cur.hidden) return false;
        const style = window.getComputedStyle(cur);
        if (
          style.display === 'none' ||
          style.visibility === 'hidden' ||
          parseFloat(style.opacity || '1') === 0
        ) {
          return false;
        }
        cur = cur.parentElement;
      }
      const rect = el.getBoundingClientRect();
      return rect.width > 0 || rect.height > 0;
    };

    const inHorizontalScroller = (el) => {
      let cur = el.parentElement;
      while (cur && cur !== document.body && cur !== document.documentElement) {
        const style = window.getComputedStyle(cur);
        if (
          (style.overflowX === 'auto' || style.overflowX === 'scroll') &&
          cur.scrollWidth > cur.clientWidth + 2
        ) {
          return true;
        }
        cur = cur.parentElement;
      }
      return false;
    };

    const inVerticalScroller = (el) => {
      let cur = el.parentElement;
      while (cur && cur !== document.body && cur !== document.documentElement) {
        const style = window.getComputedStyle(cur);
        if (
          (style.overflowY === 'auto' || style.overflowY === 'scroll') &&
          cur.scrollHeight > cur.clientHeight + 2
        ) {
          return true;
        }
        cur = cur.parentElement;
      }
      return false;
    };

    const describe = (el) => {
      const tag = el.tagName.toLowerCase();
      if (el.id) return tag + '#' + el.id;
      const cls = typeof el.className === 'string'
        ? el.className.trim().split(/\\s+/).filter(Boolean).slice(0, 2).join('.')
        : '';
      const label = (el.getAttribute('aria-label') || el.textContent || '')
        .replace(/\\s+/g, ' ')
        .trim()
        .slice(0, 24);
      return tag + (cls ? '.' + cls : '') + (label ? '[' + label + ']' : '');
    };

    const stackingGroup = (el) => {
      let cur = el;
      while (cur && cur.nodeType === 1) {
        if (
          cur.getAttribute('role') === 'dialog' ||
          cur.classList?.contains('modal') ||
          cur.classList?.contains('about-overlay') ||
          cur.classList?.contains('readiness-overlay')
        ) {
          return cur.id || 'modal';
        }
        cur = cur.parentElement;
      }
      return 'root';
    };

    const nodes = Array.from(document.querySelectorAll(INTERACTIVE_SELECTOR)).filter(isVisible);
    const idMap = new WeakMap();
    nodes.forEach((n, idx) => idMap.set(n, idx));

    const controls = nodes.map((el, idx) => {
      const rect = el.getBoundingClientRect();
      const ancestors = [];
      let cur = el.parentElement;
      while (cur) {
        if (idMap.has(cur)) ancestors.push(idMap.get(cur));
        cur = cur.parentElement;
      }
      return {
        id: idx,
        selector: describe(el),
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
        width: rect.width,
        height: rect.height,
        group: stackingGroup(el),
        inHorizontalScroller: inHorizontalScroller(el),
        inVerticalScroller: inVerticalScroller(el),
        ancestors,
      };
    });

    let reducedMotionRuleCount = 0;
    for (const sheet of Array.from(document.styleSheets)) {
      let rules;
      try {
        rules = sheet.cssRules;
      } catch {
        continue;
      }
      if (!rules) continue;
      for (const rule of Array.from(rules)) {
        if (
          rule.type === CSSRule.MEDIA_RULE &&
          rule.conditionText &&
          rule.conditionText.includes('prefers-reduced-motion')
        ) {
          reducedMotionRuleCount += 1;
        }
      }
    }

    return {
      viewportWidth: window.innerWidth,
      viewportHeight: window.innerHeight,
      docScrollWidth: document.documentElement.scrollWidth,
      docScrollHeight: document.documentElement.scrollHeight,
      reducedMotionRuleCount,
      controls,
      invokesCount: window.__AUDIT_FAKE_SHELL__?.recordedInvokes?.length ?? 0,
    };
  })()
`;

export async function runHeadlessAudit({
  chromePath,
  htmlPath = resolve("tauri/src/index.html"),
  viewports = DEFAULT_VIEWPORTS,
  includeStress = false,
} = {}) {
  const resolvedChrome = resolveChromeBinary(chromePath);
  const profile = await mkdtemp(join(tmpdir(), "minutes-ui-audit-"));
  const frontendUrl = pathToFileURL(htmlPath).href;

  const chromeArgs = [
    "--headless=new",
    "--disable-gpu",
    "--hide-scrollbars",
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-extensions",
    "--disable-background-networking",
    "--allow-file-access-from-files",
    "--remote-debugging-port=0",
    "--remote-allow-origins=*",
    `--user-data-dir=${profile}`,
    "--window-size=1200,800",
    ...(process.platform === "linux"
      ? ["--no-sandbox", "--disable-setuid-sandbox", "--disable-dev-shm-usage"]
      : []),
    "about:blank",
  ];

  const stderrChunks = [];
  const browser = spawn(resolvedChrome, chromeArgs, {
    stdio: ["ignore", "ignore", "pipe"],
  });
  browser.stderr?.on("data", (chunk) => {
    if (stderrChunks.length < 64) stderrChunks.push(chunk.toString("utf8"));
  });

  const consoleErrors = [];
  const pageErrors = [];

  try {
    const port = await waitForDebugPort(
      browser,
      join(profile, "DevToolsActivePort"),
      stderrChunks,
    );
    const targets = await fetch(`http://127.0.0.1:${port}/json/list`).then((r) => r.json());
    const page = targets.find((t) => t.type === "page");
    if (!page) throw new Error("Headless Chrome did not expose a debuggable page target");

    const cdp = new CdpClient(page.webSocketDebuggerUrl);
    await cdp.ready();
    await cdp.send("Page.enable");
    await cdp.send("Runtime.enable");

    cdp.on("Runtime.exceptionThrown", (params) => {
      const desc =
        params?.exceptionDetails?.exception?.description ||
        params?.exceptionDetails?.text ||
        "unknown runtime exception";
      pageErrors.push(desc);
    });
    cdp.on("Runtime.consoleAPICalled", (params) => {
      if (params?.type === "error") {
        const text = (params.args ?? [])
          .map((a) => a.value ?? a.description ?? "")
          .join(" ");
        consoleErrors.push(text);
      }
    });

    const scenarios = [
      ...viewports.map((vp) => ({ ...vp, fixtures: {}, openSettings: vp.name === "desktop-standard" })),
      ...(includeStress
        ? [
            { name: "desktop-empty", width: 1200, height: 800, fixtures: { meetings: [] }, openSettings: false },
            { name: "desktop-stress-narrow", width: 760, height: 580, fixtures: STRESS_FIXTURES, openSettings: false },
          ]
        : []),
    ];

    const reports = [];
    let scriptId = null;
    for (const sc of scenarios) {
      consoleErrors.length = 0;
      pageErrors.length = 0;

      if (scriptId) {
        await cdp.send("Page.removeScriptToEvaluateOnNewDocument", { identifier: scriptId });
      }
      const added = await cdp.send("Page.addScriptToEvaluateOnNewDocument", {
        source: createFakeShellScript(sc.fixtures),
      });
      scriptId = added.identifier;

      await cdp.send("Emulation.setDeviceMetricsOverride", {
        width: sc.width,
        height: sc.height,
        deviceScaleFactor: 1,
        mobile: false,
      });
      await cdp.send("Emulation.setEmulatedMedia", {
        features: [{ name: "prefers-reduced-motion", value: "reduce" }],
      });
      await cdp.send("Page.navigate", { url: frontendUrl });
      await new Promise((r) => setTimeout(r, 600));

      const evalRes = await cdp.send("Runtime.evaluate", {
        expression: CAPTURE_SNAPSHOT_EXPRESSION,
        returnByValue: true,
      });
      if (evalRes.exceptionDetails) {
        throw new Error(
          `Snapshot evaluation failed: ${evalRes.exceptionDetails.text}`,
        );
      }
      const snapshot = {
        ...evalRes.result.value,
        consoleErrors: [...consoleErrors],
        pageErrors: [...pageErrors],
      };
      const audit = auditFrameGeometry(snapshot);
      reports.push({
        name: sc.name,
        invokesCount: snapshot.invokesCount,
        reducedMotionRuleCount: snapshot.reducedMotionRuleCount,
        ...audit,
      });

      // On the primary desktop viewport, also exercise opening the Settings
      // overlay and the Live Doc overlay and audit their rendered controls.
      if (sc.openSettings) {
        consoleErrors.length = 0;
        pageErrors.length = 0;
        await cdp.send("Runtime.evaluate", {
          expression: `document.getElementById('btn-settings')?.click()`,
          returnByValue: true,
        });
        await new Promise((r) => setTimeout(r, 350));
        const settingsRes = await cdp.send("Runtime.evaluate", {
          expression: CAPTURE_SNAPSHOT_EXPRESSION,
          returnByValue: true,
        });
        if (settingsRes.exceptionDetails) {
          throw new Error(
            `Settings snapshot failed: ${settingsRes.exceptionDetails.text}`,
          );
        }
        const settingsSnap = {
          ...settingsRes.result.value,
          consoleErrors: [...consoleErrors],
          pageErrors: [...pageErrors],
        };
        const settingsAudit = auditFrameGeometry(settingsSnap);
        reports.push({
          name: "desktop-settings-overlay",
          invokesCount: settingsSnap.invokesCount,
          reducedMotionRuleCount: settingsSnap.reducedMotionRuleCount,
          ...settingsAudit,
        });

        // Close Settings, then open Live Doc overlay and audit its controls.
        consoleErrors.length = 0;
        pageErrors.length = 0;
        await cdp.send("Runtime.evaluate", {
          expression: `(() => {
            document.getElementById('settings-overlay')?.classList.remove('active');
            document.getElementById('btn-live-doc-open')?.click();
          })()`,
          returnByValue: true,
        });
        await new Promise((r) => setTimeout(r, 350));
        const liveDocRes = await cdp.send("Runtime.evaluate", {
          expression: CAPTURE_SNAPSHOT_EXPRESSION,
          returnByValue: true,
        });
        if (liveDocRes.exceptionDetails) {
          throw new Error(
            `Live Doc snapshot failed: ${liveDocRes.exceptionDetails.text}`,
          );
        }
        const liveDocSnap = {
          ...liveDocRes.result.value,
          consoleErrors: [...consoleErrors],
          pageErrors: [...pageErrors],
        };
        const liveDocAudit = auditFrameGeometry(liveDocSnap);
        reports.push({
          name: "desktop-live-doc-overlay",
          invokesCount: liveDocSnap.invokesCount,
          reducedMotionRuleCount: liveDocSnap.reducedMotionRuleCount,
          ...liveDocAudit,
        });
      }
    }

    cdp.close();
    const ok = reports.every((r) => r.ok);
    return { ok, htmlPath, reports };
  } finally {
    browser.kill("SIGKILL");
    await rm(profile, { recursive: true, force: true });
  }
}

const isCli =
  process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url;

if (isCli) {
  const args = process.argv.slice(2);
  const asJson = args.includes("--json");
  const includeStress = args.includes("--stress");
  const chromeIdx = args.indexOf("--chrome");
  const chromePath = chromeIdx >= 0 ? args[chromeIdx + 1] : undefined;

  try {
    const result = await runHeadlessAudit({ chromePath, includeStress });
    if (asJson) {
      console.log(JSON.stringify(result, null, 2));
    } else {
      for (const r of result.reports) {
        const badge = r.ok ? "PASS" : "FAIL";
        console.log(
          `[${badge}] ${r.name} (${r.viewport}) — ${r.controlCount} controls, ${r.invokesCount} FakeShell invokes, ${r.reducedMotionRuleCount} reduced-motion rules, ${r.findingCount} findings`,
        );
        for (const f of r.findings) {
          console.log(`  - ${f.code}: ${f.detail}`);
        }
      }
    }
    process.exit(result.ok ? 0 : 1);
  } catch (err) {
    console.error(`audit_tauri_ui failed: ${err.message}`);
    process.exit(2);
  }
}
