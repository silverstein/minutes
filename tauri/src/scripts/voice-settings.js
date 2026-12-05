(() => {
  const { core, event: events } = window.__TAURI__;
  const { invoke } = core;
  const find = id => document.getElementById('settings-voice-' + id);
  const section = find('section');
  const entries = document.querySelectorAll('.voice-entry');
  const meet = find('meet');
  const meetEnable = find('meet-enable');
  const toggle = find('enabled');
  const consent = find('consent');
  const consentAccept = find('consent-accept');
  const status = find('status');
  const voice = find('name');
  const modelMode = find('model-mode');
  const persona = find('persona');
  const brainMeta = find('brain-meta');
  const capSwitches = Array.from(document.querySelectorAll('[data-voice-cap]'));
  const key = find('key');
  const keyGet = find('key-get');
  const feedbackLink = find('feedback');
  const keyMask = find('key-mask');
  const keyEditor = find('key-editor');
  const replace = find('key-replace');
  const cancel = find('key-cancel');
  const save = find('key-save');
  const clear = find('key-clear');
  const keyStatus = find('key-status');
  const test = find('test');
  let settings;
  let secret;
  let replacing = false;
  let voiceActive = false;
  let shortcutEnabled = false;
  let busy = false;
  let revision = 0;

  function statusText(message, isError = false) {
    status.textContent = message;
    status.classList.toggle('error', isError);
  }

  function showEntry() {
    for (const entry of entries) {
      entry.hidden = !(settings?.available && settings.enabled);
      entry.setAttribute('aria-pressed', String(voiceActive));
      entry.title = voiceActive ? 'End Voice' : 'Start Voice';
    }
  }

  function showMeet() {
    const label = window.MinutesShortcuts?.voiceLabel();
    find('meet-shortcut').textContent = label ? (shortcutEnabled ? 'Press ' + label + ' to start.' : 'Shortcut ' + label) : '';
    meetEnable.hidden = shortcutEnabled;
    meetEnable.disabled = busy;
  }

  function renderKey() {
    const edit = secret?.supported && (replacing || !secret.keySet);
    keyEditor.hidden = !edit;
    keyMask.hidden = Boolean(edit);
    keyStatus.textContent = secret?.storedKeySet ? 'Saved in Keychain ••••' : secret?.message || '';
    const canReplace = Boolean(secret?.supported && secret.keySet);
    replace.hidden = !canReplace;
    clear.hidden = !secret?.storedKeySet;
    cancel.hidden = !canReplace;
    key.disabled = save.disabled = !edit || busy;
    replace.disabled = clear.disabled = cancel.disabled = busy;
  }

  function render() {
    if (!settings) return;
    section.hidden = !settings.available;
    toggle.textContent = settings.enabled ? 'ON' : 'OFF';
    toggle.setAttribute('aria-checked', String(settings.enabled));
    showEntry();
    showMeet();
    renderKey();

    if (!Array.from(voice.options).some(option => option.value === settings.voiceName)) {
      voice.add(new Option(settings.voiceName, settings.voiceName));
    }
    voice.value = settings.voiceName;
    if (modelMode) {
      let normalizedThinking = (settings.thinkingLevel || 'minimal').toLowerCase();
      if (settings.model === 'gemini-3.8-live-extended-thinking' && (!normalizedThinking || normalizedThinking === 'minimal')) {
        normalizedThinking = 'medium';
      }
      const modeValue = settings.model === 'gemini-3.8-live'
        ? 'gemini-3.8-live:minimal'
        : `${settings.model}:${normalizedThinking}`;
      if (!Array.from(modelMode.options).some(option => option.value === modeValue)) {
        modelMode.add(new Option(`${settings.model} (${normalizedThinking})`, modeValue));
      }
      modelMode.value = modeValue;
      modelMode.disabled = busy;
    }
    if (persona) {
      const nextPersona = settings.persona || '';
      if (!Array.from(persona.options).some(option => option.value === nextPersona)) {
        persona.add(new Option(nextPersona, nextPersona));
      }
      persona.value = nextPersona;
      persona.disabled = busy;
    }
    if (brainMeta) {
      brainMeta.textContent = settings.knowledgePath
        ? `Search and read notes in ${settings.knowledgePath}.`
        : 'Configure a Second Brain folder in Knowledge settings to enable reading your notes.';
    }
    for (const btn of capSwitches) {
      const prop = btn.dataset.voiceCap;
      const on = Boolean(settings[prop]);
      btn.textContent = on ? 'ON' : 'OFF';
      btn.setAttribute('aria-checked', String(on));
      btn.disabled = busy;
    }
    toggle.disabled = voice.disabled = busy;
    test.disabled = busy || !settings.enabled || !secret?.keySet;
  }

  async function refresh() {
    if (busy) return;
    const request = ++revision;
    try {
      const next = await invoke('cmd_voice_settings');
      const nextSecret = next.available ? await invoke('cmd_voice_secret_status') : null;
      if (request !== revision) return;
      settings = next;
      secret = nextSecret;
      render();
    } catch (error) {
      if (request === revision) statusText(String(error), true);
    }
  }

  async function run(action) {
    if (busy) return;
    busy = true;
    revision++;
    render();
    statusText('');
    try {
      await action();
    } catch (error) {
      statusText(String(error), true);
    } finally {
      busy = false;
      render();
    }
  }

  async function setEnabled(enabled, accepted) {
    settings = await invoke('cmd_set_voice_enabled', { enabled, consent: accepted });
    if (!enabled) {
      meet.hidden = true;
    } else if (accepted) {
      meet.hidden = false;
      showMeet();
      find('meet-title').focus();
    }
  }

  toggle.addEventListener('click', () => {
    if (!settings || busy) return;
    if (!settings.enabled && settings.needsConsent && settings.provider === 'Google') {
      find('provider').textContent = settings.provider;
      consent.showModal();
      return;
    }
    run(() => setEnabled(!settings.enabled, false));
  });

  consentAccept.addEventListener('click', () => {
    consent.close();
    run(() => setEnabled(true, true));
  });

  replace.addEventListener('click', () => {
    replacing = true;
    renderKey();
    key.focus();
  });
  cancel.addEventListener('click', () => {
    key.value = '';
    replacing = false;
    renderKey();
    replace.focus();
  });

  const AI_STUDIO_KEY_URL = 'https://aistudio.google.com/apikey';
  const VOICE_FEEDBACK_URL = 'https://github.com/silverstein/minutes/discussions';
  function openExternalUrl(url) {
    const openPromise = window.__TAURI__.shell?.open
      ? window.__TAURI__.shell.open(url)
      : Promise.reject(new Error('shell.open unavailable'));
    Promise.resolve(openPromise).catch(() => {
      invoke('cmd_open_file', { path: url }).catch(error => {
        statusText(String(error), true);
      });
    });
  }
  if (keyGet) {
    keyGet.addEventListener('click', () => openExternalUrl(AI_STUDIO_KEY_URL));
  }
  if (feedbackLink) {
    feedbackLink.addEventListener('click', () => openExternalUrl(VOICE_FEEDBACK_URL));
  }

  function submitKey() {
    const apiKey = key.value.trim();
    if (!apiKey) return;
    key.value = '';
    run(async () => {
      secret = await invoke('cmd_set_voice_api_key', { apiKey });
      replacing = false;
      statusText('Gemini API key saved in system keychain.');
    });
  }
  save.addEventListener('click', submitKey);
  key.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      submitKey();
    }
  });
  clear.addEventListener('click', () => run(async () => {
    secret = await invoke('cmd_clear_voice_api_key');
    key.value = '';
    replacing = false;
  }));

  voice.addEventListener('change', () => {
    const voiceName = voice.value;
    run(async () => {
      await invoke('cmd_set_voice_name', { voiceName });
      settings.voiceName = voiceName;
      statusText('Applies to the next Voice session.');
    });
  });

  if (modelMode) {
    modelMode.addEventListener('change', () => {
      const [model, thinkingLevel] = modelMode.value.split(':');
      run(async () => {
        settings = await invoke('cmd_update_voice_preferences', {
          patch: { model, thinkingLevel: thinkingLevel || 'minimal' },
        });
        statusText('Model updated — applies to the next Voice session.');
      });
    });
  }

  if (persona) {
    persona.addEventListener('change', () => {
      const nextPersona = persona.value;
      run(async () => {
        settings = await invoke('cmd_update_voice_preferences', {
          patch: { persona: nextPersona },
        });
        statusText('Personality updated — applies to the next Voice session.');
      });
    });
  }

  for (const btn of capSwitches) {
    btn.addEventListener('click', () => {
      if (!settings || busy) return;
      const prop = btn.dataset.voiceCap;
      const next = !Boolean(settings[prop]);
      run(async () => {
        settings = await invoke('cmd_update_voice_preferences', {
          patch: { [prop]: next },
        });
        statusText('Updated — applies to the next Voice session.');
      });
    });
  }

  test.addEventListener('click', () => run(async () => {
    const Audio = window.AudioContext || window.webkitAudioContext;
    if (!Audio) throw new Error('Audio playback is unavailable.');
    const context = new Audio();
    try {
      await context.resume();
      statusText('Requesting a sample from Google…');
      const encoded = await invoke('cmd_test_voice');
      const bytes = Uint8Array.from(atob(encoded), character => character.charCodeAt(0));
      const pcm = new DataView(bytes.buffer);
      const sample = context.createBuffer(1, bytes.length / 2, 24000);
      const channel = sample.getChannelData(0);
      for (let i = 0; i < channel.length; i++) {
        channel[i] = pcm.getInt16(i * 2, true) / 32768;
      }
      const source = context.createBufferSource();
      source.buffer = sample;
      source.connect(context.destination);
      statusText('Playing voice sample…');
      await new Promise(resolve => {
        source.onended = resolve;
        source.start();
      });
      statusText('Voice test complete.');
    } finally {
      await context.close();
    }
  }));

  window.addEventListener('minutes:shortcut-changed', ({ detail }) => {
    if (detail?.slot !== 'voice') return;
    shortcutEnabled = detail.enabled;
    showMeet();
  });
  meetEnable.addEventListener('click', () => run(async () => {
    const enabled = await window.MinutesShortcuts.enableVoice();
    if (!enabled) statusText('Could not enable the Voice shortcut. Check the shortcut status below.', true);
  }));
  find('meet-dismiss').addEventListener('click', () => {
    meet.hidden = true;
    toggle.focus();
  });

  async function toggleEntry() {
    for (const entry of entries) entry.disabled = true;
    try {
      await invoke('cmd_toggle_desktop_voice');
      voiceActive = (await invoke('cmd_voice_status')).active;
      showEntry();
    } catch (error) {
      try {
        voiceActive = (await invoke('cmd_voice_status')).active;
      } catch {
        voiceActive = false;
      }
      showEntry();
      window.dispatchEvent(new CustomEvent('minutes:voice-error', { detail: String(error) }));
    } finally {
      for (const entry of entries) entry.disabled = false;
    }
  }
  for (const entry of entries) entry.addEventListener('click', toggleEntry);

  events.listen('voice:event', ({ payload }) => {
    if (payload.type === 'state' || payload.type === 'closed') {
      voiceActive = payload.type !== 'closed' && payload.state !== 'closed' && payload.state !== 'error';
      showEntry();
    }
  });
  events.listen('minutes:voice-error', ({ payload }) => {
    voiceActive = false;
    showEntry();
    const detail = String(payload || '').trim();
    if (detail) {
      window.dispatchEvent(new CustomEvent('minutes:voice-error', { detail }));
    }
  });
  // Discoverability only. Keychain status is read when Capture Settings opens.
  invoke('cmd_voice_settings').then(initial => {
    if (!settings && !revision) settings = initial;
    showEntry();
  }).catch(() => {});

  window.MinutesVoiceSettings = { refresh };
})();
