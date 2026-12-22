// Model-free checks for remote disclosure wording and the settings surface.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const html = readFileSync(new URL('../tauri/src/index.html', import.meta.url), 'utf8');
const scripts = [...html.matchAll(/<script(?:\s[^>]*)?>([\s\S]*?)<\/script>/g)]
  .map((match) => match[1]).filter((script) => script.trim());
for (const script of scripts) new Function(script);

const begin = html.indexOf('    function backendLabel(');
const end = html.indexOf('    function currentModeLabel(', begin);
assert(begin > 0 && end > begin);
const describe = new Function(`${html.slice(begin, end)}; return describeLiveBackendSelection;`)();
const notice = 'Batch transcription is remote: audio is sent to provider.invalid.';
const detail = describe('inherit', 'whisper', ['whisper'], 'openai-compatible', false, notice);
assert(detail.includes('provider.invalid'));
assert(detail.includes('Standalone live transcript uses local Whisper'));
assert(detail.includes('Recording-sidecar live stays local'));
assert(!detail.includes('batch transcription stay on Whisper'));

const settings = html.indexOf('id="settings-transcription-engine"');
assert(settings > 0);
assert(html.slice(settings, html.indexOf('</select>', settings)).includes('value="openai-compatible"'));
assert.match(html, /id="settings-remote-transcription" hidden/);
assert.match(html, /#settings-remote-transcription\[hidden\] \{ display: none; \}/);
assert(html.includes('API key environment variable name (never the key)'));
assert(!html.includes('Local Whisper model (live transcript only)'));
const beforeSettings = html.slice(0, settings);
assert(!beforeSettings.includes('<option value="openai-compatible">OpenAI-compatible — remote, batch only'));
console.log('Remote transcription settings: JavaScript parses; host disclosure, local live wording, hidden controls, and opt-in option pass.');

// Execute shipped rendering and handlers with deterministic DOM/IPC doubles.
const elements = new Map();
const document = {
  getElementById(id) {
    if (!elements.has(id)) {
      const classes = new Set();
      elements.set(id, {
        id, value: '', hidden: false, textContent: '', handlers: {}, dataset: {}, querySelector: () => null,
        classList: {
          toggle(name, on) { if (on) classes.add(name); else classes.delete(name); },
          contains(name) { return classes.has(name); },
        },
        addEventListener(type, handler) { this.handlers[type] = handler; },
      });
    }
    return elements.get(id);
  },
};
const fields = [
  ['settings-transcription-base-url', 'openai_compatible_base_url', 'http://127.0.0.1:9876/v1'],
  ['settings-transcription-remote-model', 'openai_compatible_model', 'synthetic-model'],
  ['settings-transcription-key-env', 'openai_compatible_api_key_env', 'SYNTHETIC_TRANSCRIPTION_KEY'],
  ['settings-transcription-upload-limit', 'openai_compatible_max_upload_bytes', '1234567'],
];
const state = { live_transcript: { backend: 'inherit', resolved_backend: 'whisper', fallback_order: ['whisper'] }, transcription: { engine: 'whisper', resolved_engine: 'whisper', model: 'small' } };
const renderBegin = html.indexOf('    function renderTranscriptionEngine(');
const renderEnd = html.indexOf('    async function loadSettings()', renderBegin);
const fieldsBegin = html.indexOf('        renderTranscriptionEngine(s, true);', renderEnd);
const fieldsEnd = html.indexOf("        document.getElementById('settings-whisper-model').value", fieldsBegin);
assert(renderBegin > 0 && renderEnd > renderBegin && fieldsEnd > fieldsBegin);
const renderTranscriptionEngine = new Function('document', 'describeLiveBackendSelection', 'settingsSelectOption',
  'refreshParakeetInstall', 'renderParakeetSettingsStatus', `${html.slice(renderBegin, renderEnd)}
return renderTranscriptionEngine;`)(
  document, describe, () => null, () => {}, () => {},
);
const render = new Function('s', 'document', 'renderTranscriptionEngine', html.slice(fieldsBegin, fieldsEnd));
const renderSettings = async () => render(state, document, renderTranscriptionEngine);
const calls = [];
const toasts = [];
let rejectEngine = false;
const invoke = async (command, args) => {
  if (command === 'cmd_get_settings') return state;
  if (args.key === 'engine' && rejectEngine) throw new Error('Engine save failed');
  if (args.value === 'bad-url') throw new Error('Invalid URL');
  if (args.key === 'openai_compatible_base_url') {
    state.transcription.openai_compatible_api_key_env = '';
    state.transcription.remote_notice = `Remote: ${new URL(args.value).hostname}`;
  }
  assert.equal(command, 'cmd_set_setting');
  calls.push(args);
  assert.equal(args.section, 'transcription');
  state.transcription[args.key] = args.value;
  if (args.key === 'engine') state.transcription.resolved_engine = args.value;
};
const handlerBegin = html.indexOf('    let remoteSave =', html.indexOf('    // Settings change handlers'));
const handlerEnd = html.indexOf("    document.getElementById('settings-parakeet-model').addEventListener", handlerBegin);
assert(handlerBegin > 0 && handlerEnd > handlerBegin);
new Function('document', 'invoke', 'loadSettings', 'checkSetup', 'showActionToast', 'renderTranscriptionEngine', html.slice(handlerBegin, handlerEnd))(
  document, invoke, renderSettings, async () => {}, (msg, options) => toasts.push([msg, options]), renderTranscriptionEngine,
);
const change = async (id, value) => {
  const element = document.getElementById(id);
  element.value = value;
  await element.handlers.change({ target: element });
};
await renderSettings();
assert.equal(document.getElementById('settings-remote-transcription').hidden, true);
await change('settings-transcription-engine', 'openai-compatible');
assert.equal(document.getElementById('settings-remote-transcription').hidden, false);
assert(document.getElementById('settings-whisper-section').classList.contains('is-hidden'),
  'Remote mode must hide the batch-only model selector, whose preference does not select the live model');
for (const [id, key, value] of fields) {
  await change(id, value);
  assert.equal(state.transcription[key], value);
  document.getElementById(id).value = '';
  await renderSettings();
  assert.equal(document.getElementById(id).value, value);
  assert(calls.some(call => call.key === key && call.value === value));
}
await change('settings-transcription-engine', 'whisper');
assert.equal(document.getElementById('settings-remote-transcription').hidden, true);
assert.equal(document.getElementById('settings-whisper-section').classList.contains('is-hidden'), false);
assert.equal(document.getElementById('settings-whisper-model-label').textContent, 'Whisper model');
for (const [id, key, value] of fields) assert.equal(state.transcription[key], value);
await change('settings-transcription-engine', 'openai-compatible');
const model = document.getElementById('settings-transcription-remote-model');
const saving = change('settings-transcription-base-url', 'https://other.invalid/v1');
model.value = 'typing';
await saving;
assert.equal(model.value, 'typing', 'field saves must not reload the whole form');
assert.equal(document.getElementById('settings-transcription-key-env').value, '');
assert.match(document.getElementById('settings-transcription-engine-detail').textContent, /other.invalid/);
await change('settings-transcription-base-url', 'bad-url');
assert.equal(toasts.at(-1)[1].tone, 'error');
assert.equal(document.getElementById('settings-transcription-base-url').value, 'https://other.invalid/v1');
assert.equal(model.value, 'typing');
const rejectedUrl = change('settings-transcription-base-url', 'bad-url');
const queuedKey = change('settings-transcription-key-env', 'OTHER_PROVIDER');
await Promise.all([rejectedUrl, queuedKey]);
assert.equal(state.transcription.openai_compatible_api_key_env, '', 'do not save a key against a rejected destination');
assert.equal(document.getElementById('settings-transcription-key-env').value, '');
assert.match(toasts.at(-1)[0], /key/i);
await change('settings-transcription-key-env', 'RECONFIRMED_KEY');
assert.equal(state.transcription.openai_compatible_api_key_env, 'RECONFIRMED_KEY');
rejectEngine = true;
const count = toasts.length;
await change('settings-transcription-engine', 'whisper');
assert.equal(toasts.length, count + 1);
assert.equal(toasts.at(-1)[1].tone, 'error');
assert.equal(document.getElementById('settings-transcription-engine').value, 'openai-compatible');
assert.equal(document.getElementById('settings-remote-transcription').hidden, false);
rejectEngine = false;
await change('settings-transcription-engine', 'whisper');
assert.equal(model.value, 'typing', 'switching engine must preserve edits');
assert.equal(document.getElementById('settings-remote-transcription').hidden, true);
console.log('Remote Settings behavior: engine switching, all four setter calls, reload persistence, batch-model visibility, and switching back pass (mock IPC).');
