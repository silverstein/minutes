#!/usr/bin/env node
/**
 * DOM & state-machine contract tests for the Desktop Voice Enrollment Studio
 * (`tauri/src/scripts/voice-enrollment.js` + `tauri/src/index.html` +
 * `tauri/src/styles/voice-enrollment.css`).
 */

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';

const ROOT = path.resolve(path.dirname(new URL(import.meta.url).pathname), '..');
const html = fs.readFileSync(path.join(ROOT, 'tauri/src/index.html'), 'utf8');
const css = fs.readFileSync(path.join(ROOT, 'tauri/src/styles/voice-enrollment.css'), 'utf8');
const scriptSrc = fs.readFileSync(path.join(ROOT, 'tauri/src/scripts/voice-enrollment.js'), 'utf8');

// 1. Static markup & CSS hygiene assertions
for (const id of [
  'voice-studio-overlay',
  'voice-studio-title',
  'voice-studio-sub',
  'voice-studio-mode-bar',
  'voice-studio-tab-enroll',
  'voice-studio-tab-test',
  'voice-studio-stage',
  'voice-studio-footer-meta',
  'voice-studio-footer-actions',
  'btn-voice-studio-close',
  'settings-voice-enroll-card',
  'settings-transcription-voice-row',
  'btn-onboarding-train-voice',
]) {
  assert.ok(html.includes(`id="${id}"`), `index.html must include #${id}`);
}
assert.ok(html.includes('href="styles/voice-enrollment.css"'), 'index.html must link voice-enrollment.css');
assert.ok(html.includes('src="scripts/voice-enrollment.js"'), 'index.html must load voice-enrollment.js');
assert.ok(!/#[0-9a-fA-F]{3,8}\b/.test(css), 'voice-enrollment.css must use design tokens, never hardcoded hex colors');
assert.ok(!/rgba?\(/.test(css), 'voice-enrollment.css must use design tokens, never hardcoded rgb/rgba colors');
assert.ok(css.includes('prefers-reduced-motion: reduce'), 'voice-enrollment.css must respect reduced motion');
assert.ok(css.includes('tabular-nums'), 'voice-enrollment.css must use tabular-nums for live counters/metrics');

// 2. Lightweight DOM harness to exercise real voice-enrollment.js state transitions
class FakeNode {
  constructor(tag, id = '') {
    this.tagName = tag.toUpperCase();
    this.id = id;
    this.className = '';
    this.attributes = new Map();
    this.dataset = {};
    this.style = {};
    this.children = [];
    this.listeners = new Map();
    this.disabled = false;
    this.hidden = false;
    this.value = '';
    this._text = '';
    this.focused = false;
    this.classList = {
      add: (...cls) => {
        const set = new Set(this.className.split(/\s+/).filter(Boolean));
        for (const c of cls) set.add(c);
        this.className = [...set].join(' ');
      },
      remove: (...cls) => {
        const set = new Set(this.className.split(/\s+/).filter(Boolean));
        for (const c of cls) set.delete(c);
        this.className = [...set].join(' ');
      },
      toggle: (c, force) => {
        const has = this.classList.contains(c);
        const next = force === undefined ? !has : Boolean(force);
        if (next) this.classList.add(c);
        else this.classList.remove(c);
      },
      contains: (c) => this.className.split(/\s+/).includes(c),
    };
  }
  get firstChild() {
    return this.children[0] || null;
  }
  get textContent() {
    if (this.children.length === 0) return this._text;
    return this.children.map((c) => c.textContent).join('');
  }
  set textContent(v) {
    this.children = [];
    this._text = String(v ?? '');
  }
  appendChild(child) {
    this.children.push(child);
    return child;
  }
  removeChild(child) {
    const idx = this.children.indexOf(child);
    if (idx >= 0) this.children.splice(idx, 1);
    return child;
  }
  setAttribute(k, v) {
    this.attributes.set(k, String(v));
    if (k === 'id') this.id = String(v);
    if (k.startsWith('data-')) {
      const prop = k.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
      this.dataset[prop] = String(v);
    }
  }
  getAttribute(k) {
    return this.attributes.get(k) ?? null;
  }
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  click() {
    if (this.disabled) return;
    for (const fn of this.listeners.get('click') || []) {
      fn({ target: this, currentTarget: this, preventDefault() {}, stopPropagation() {} });
    }
  }
  focus() {
    this.focused = true;
  }
  findById(id) {
    if (this.id === id) return this;
    for (const c of this.children) {
      const found = c.findById?.(id);
      if (found) return found;
    }
    return null;
  }
}

function makeHarness(initialStatus) {
  let currentStatus = structuredClone(initialStatus);
  const calls = [];
  const eventHandlers = new Map();

  const root = new FakeNode('body');
  const ids = [
    'voice-studio-overlay',
    'voice-studio-title',
    'voice-studio-sub',
    'voice-studio-mode-bar',
    'voice-studio-tab-enroll',
    'voice-studio-tab-test',
    'voice-studio-stage',
    'voice-studio-footer-meta',
    'voice-studio-footer-actions',
    'btn-voice-studio-close',
    'settings-voice-enroll-card',
    'settings-transcription-voice-row',
    'settings-identity-name',
    'settings-diarization',
    'btn-settings',
  ];
  for (const id of ids) {
    root.appendChild(new FakeNode('div', id));
  }

  const doc = {
    readyState: 'complete',
    activeElement: null,
    getElementById: (id) => root.findById(id),
    createElement: (tag) => new FakeNode(tag),
    createTextNode: (text) => {
      const n = new FakeNode('#text');
      n._text = String(text);
      return n;
    },
    addEventListener: (type, fn) => root.addEventListener(type, fn),
  };

  const win = {
    document: doc,
    __TAURI__: {
      core: {
        invoke: async (cmd, args) => {
          calls.push({ cmd, args });
          if (cmd === 'cmd_get_voice_enrollment_status') return structuredClone(currentStatus);
          if (cmd === 'cmd_set_setting') {
            if (args.section === 'identity' && args.key === 'name') {
              currentStatus.identityName = args.value;
              currentStatus.selfSlug = args.value.toLowerCase().replace(/\s+/g, '-');
            }
            if (args.section === 'diarization' && args.key === 'engine') {
              currentStatus.diarizationEnabled = args.value !== 'none';
            }
            return 'ok';
          }
          if (cmd === 'cmd_download_diarization_models') {
            currentStatus.modelsInstalled = true;
            return structuredClone(currentStatus);
          }
          if (cmd === 'cmd_start_voice_capture') {
            return { mode: args.mode, durationSecs: args.durationSecs, minStopSecs: args.mode === 'test' ? 5 : 8 };
          }
          if (cmd === 'cmd_stop_voice_capture' || cmd === 'cmd_cancel_voice_capture') {
            return null;
          }
          if (cmd === 'cmd_remove_voice_profile') {
            currentStatus.selfEnrollment = null;
            currentStatus.mismatchedSelfEnrollment = null;
            currentStatus.enrollments = [];
            return structuredClone(currentStatus);
          }
          throw new Error(`unexpected command: ${cmd}`);
        },
      },
      event: {
        listen: async (name, cb) => {
          eventHandlers.set(name, cb);
          return () => eventHandlers.delete(name);
        },
      },
    },
  };

  const ctx = vm.createContext({
    window: win,
    document: doc,
    console,
    setTimeout,
    requestAnimationFrame: (fn) => fn(),
  });
  vm.runInContext(scriptSrc, ctx);

  return {
    win,
    doc,
    calls,
    setStatus(next) {
      currentStatus = structuredClone(next);
    },
    emit(name, payload) {
      const fn = eventHandlers.get(name);
      assert.ok(fn, `expected listener for ${name}`);
      fn({ payload });
    },
  };
}

const flush = () => new Promise((r) => setTimeout(r, 10));

// Scenario A: Fresh user (no name, no models, not enrolled) -> walks through name -> download -> record -> enroll -> test!
{
  const h = makeHarness({
    identityName: null,
    selfSlug: null,
    activeModelId: 'pyannote_community-1_wespeaker_resnet34_v1',
    activeModelLabel: 'Community-1 (ResNet34)',
    diarizationModel: 'community-1',
    diarizationEnabled: true,
    voiceMatchingEnabled: true,
    modelsInstalled: false,
    downloadingModels: false,
    matchThreshold: 0.65,
    selfEnrollment: null,
    mismatchedSelfEnrollment: null,
    mismatchedModelLabel: null,
    enrollments: [],
    recordingBusy: false,
    captureActive: false,
  });
  await flush();

  const cardText = h.doc.getElementById('settings-voice-enroll-card').textContent;
  assert.ok(cardText.includes('Not trained'), `expected Not trained pill, got: ${cardText}`);
  assert.ok(cardText.includes('Train my voice'), 'expected Train my voice CTA');

  // Open studio -> prompts for name first
  await h.win.minutesVoiceStudio.open('enroll');
  assert.ok(h.doc.getElementById('voice-studio-overlay').classList.contains('open'));
  const nameInput = h.doc.getElementById('voice-studio-name-input');
  assert.ok(nameInput, 'missing-name gate should appear');
  nameInput.value = 'Mat Silverstein';
  h.doc.getElementById('voice-studio-name-save').click();
  await flush();

  // Next gate: download speaker models
  const dlBtn = h.doc.getElementById('voice-studio-download-btn');
  assert.ok(dlBtn, 'download-models gate should appear next');
  h.emit('voice-enroll-download-progress', {
    file: 'embedding-community-1.onnx',
    fileIndex: 2,
    fileCount: 2,
    downloadedBytes: 15_000_000,
    totalBytes: 30_000_000,
    percent: 50,
  });
  assert.ok(h.doc.getElementById('voice-studio-dl-meta').textContent.includes('Model 2 of 2'));
  dlBtn.click();
  await flush();

  // Now ready to record!
  const startBtn = h.doc.getElementById('voice-studio-start-btn');
  assert.ok(startBtn, 'start recording button should appear once prerequisites pass');
  startBtn.click();
  await flush();

  // Live level ticks keep Finish disabled until 8s, then unlock it
  h.emit('voice-enroll-level', { mode: 'enroll', level: 42, elapsedMs: 3000, durationMs: 15000 });
  assert.equal(h.doc.getElementById('voice-studio-stop-btn').disabled, true);
  assert.equal(h.doc.getElementById('voice-studio-timer').textContent, '0:03 / 0:15');
  h.emit('voice-enroll-level', { mode: 'enroll', level: 48, elapsedMs: 8500, durationMs: 15000 });
  assert.equal(h.doc.getElementById('voice-studio-stop-btn').disabled, false);
  assert.equal(h.doc.getElementById('voice-studio-stop-btn').textContent, 'Finish now');

  // Analyzing phase -> completion with quality metrics
  h.emit('voice-enroll-phase', { mode: 'enroll', phase: 'analyzing' });
  assert.equal(h.doc.getElementById('voice-studio-wave').dataset.state, 'analyzing');

  const enrolledStatus = {
    identityName: 'Mat Silverstein',
    selfSlug: 'mat-silverstein',
    activeModelId: 'pyannote_community-1_wespeaker_resnet34_v1',
    activeModelLabel: 'Community-1 (ResNet34)',
    diarizationModel: 'community-1',
    diarizationEnabled: true,
    voiceMatchingEnabled: true,
    modelsInstalled: true,
    downloadingModels: false,
    matchThreshold: 0.65,
    selfEnrollment: {
      person_slug: 'mat-silverstein',
      name: 'Mat Silverstein',
      model_id: 'pyannote_community-1_wespeaker_resnet34_v1',
      sample_count: 1,
      updated_at: '2026-12-07T00:00:00Z',
    },
    mismatchedSelfEnrollment: null,
    mismatchedModelLabel: null,
    enrollments: [],
    recordingBusy: false,
    captureActive: false,
  };
  h.emit('voice-enroll-complete', {
    ok: true,
    mode: 'enroll',
    speechSeconds: 11.4,
    sampleCount: 1,
    quality: { snr: 23.4, clipping: 0.001, window_consistency: 0.91 },
    status: enrolledStatus,
  });
  const stageText = h.doc.getElementById('voice-studio-stage').textContent;
  assert.ok(stageText.includes('Voiceprint saved for Mat Silverstein'), stageText);
  assert.ok(stageText.includes('23.4 dB'), stageText);
  assert.ok(stageText.includes('91%'), stageText);
  assert.ok(h.doc.getElementById('settings-voice-enroll-card').textContent.includes('Enrolled · 1 sample'));

  // Switch to test mode and verify similarity meter
  h.doc.getElementById('voice-studio-tab-test').click();
  h.doc.getElementById('voice-studio-start-btn').click();
  await flush();
  h.emit('voice-enroll-complete', {
    ok: true,
    mode: 'test',
    speechSeconds: 5.8,
    quality: { snr: 22.1, clipping: 0.0, window_consistency: 0.89 },
    testMatch: {
      accepted: true,
      winnerName: 'Mat Silverstein',
      winnerSlug: 'mat-silverstein',
      similarity: 0.88,
      threshold: 0.65,
      reason: 'matched',
    },
    status: enrolledStatus,
  });
  const testText = h.doc.getElementById('voice-studio-stage').textContent;
  assert.ok(testText.includes('Matched · Mat Silverstein'), testText);
  assert.ok(testText.includes('88%'), testText);
}

// Scenario B: Model mismatch detection + 2-step remove confirmation
{
  const h = makeHarness({
    identityName: 'Mat Silverstein',
    selfSlug: 'mat-silverstein',
    activeModelId: 'pyannote_community-1_wespeaker_resnet34_v1',
    activeModelLabel: 'Community-1 (ResNet34)',
    diarizationModel: 'community-1',
    diarizationEnabled: false,
    voiceMatchingEnabled: true,
    modelsInstalled: true,
    downloadingModels: false,
    matchThreshold: 0.65,
    selfEnrollment: null,
    mismatchedSelfEnrollment: {
      person_slug: 'mat-silverstein',
      name: 'Mat Silverstein',
      model_id: 'wespeaker_en_voxceleb_CAM++_v0.3',
      sample_count: 1,
      updated_at: '2026-07-23T09:02:27Z',
    },
    mismatchedModelLabel: 'Legacy (CAM++)',
    enrollments: [],
    recordingBusy: false,
    captureActive: false,
  });
  await flush();

  const cardText = h.doc.getElementById('settings-voice-enroll-card').textContent;
  assert.ok(cardText.includes('Needs re-enrollment'), cardText);
  assert.ok(cardText.includes('Legacy (CAM++)'), cardText);
  assert.ok(cardText.includes('Speaker diarization is currently off'), cardText);

  // 2-step destructive removal
  h.doc.getElementById('btn-voice-remove').click();
  assert.equal(h.calls.filter((c) => c.cmd === 'cmd_remove_voice_profile').length, 0);
  h.doc.getElementById('btn-voice-remove-confirm').click();
  await flush();
  assert.equal(h.calls.filter((c) => c.cmd === 'cmd_remove_voice_profile').length, 1);
  assert.ok(h.doc.getElementById('settings-voice-enroll-card').textContent.includes('Not trained'));
}

console.log('✓ Desktop Voice Enrollment Studio tests passed (all scenarios + CSS token checks)');
