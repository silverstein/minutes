/* Desktop Voice Enrollment & Speaker Identity Studio controller.
 * All audio capture, quality gating, and embedding storage live in Rust
 * (`voice_enroll_commands.rs` -> `minutes_core::voice`). This controller renders
 * live level feedback, quality diagnostics, and safe DOM states via textContent. */
(() => {
  'use strict';

  const ENROLL_PROMPTS = [
    '“Good morning everyone — let’s quickly review the roadmap, lock in our top three priorities for this quarter, and confirm who owns each follow-up before we wrap up.”',
    '“Thanks for jumping on. Before we dive into the details, I want to make sure the launch timeline still works for engineering, design, and customer support.”',
    '“Quick recap from our last conversation: we agreed to ship the local update on Thursday, check the benchmarks on real hardware, and share clean notes right after.”',
    '“Before we close out, let’s double-check the budget numbers, flag any open risks for Monday’s review, and make sure everyone has what they need for the week.”',
  ];

  const TEST_PROMPT =
    '“Hey everyone, quick audio check — can you all hear me clearly before we jump into today’s agenda?”';

  const BAR_COUNT = 32;
  const ENROLL_DURATION_SECS = 15;
  const TEST_DURATION_SECS = 7;
  const MIN_VOICED_MS_ENROLL = 4500;
  const MIN_VOICED_MS_TEST = 2500;
  const VOICED_LEVEL_THRESHOLD = 10;

  const $ = (id) => document.getElementById(id);
  const invoke = (cmd, args) => window.__TAURI__.core.invoke(cmd, args);
  const listen = (event, cb) =>
    window.__TAURI__?.event?.listen ? window.__TAURI__.event.listen(event, cb) : Promise.resolve(() => {});

  let status = null;
  let mode = 'enroll'; // 'enroll' | 'test'
  let phase = 'idle'; // 'idle' | 'recording' | 'analyzing' | 'result'
  let promptIdx = 0;
  let minStopSecs = 8;
  let activeDurationSecs = ENROLL_DURATION_SECS;
  let lastResult = null;
  let removeConfirmArmed = false;
  let othersExpanded = false;
  let removeOtherSlug = null;
  let voicedMs = 0;
  let lastLevelTickMs = 0;
  let lastVoicedElapsedMs = 0;
  let listenersBound = false;
  let waveHistory = new Array(BAR_COUNT).fill(0);
  let lastTriggerEl = null;

  function resetCaptureMetrics() {
    voicedMs = 0;
    lastLevelTickMs = 0;
    lastVoicedElapsedMs = 0;
  }

  function needsLabelingEnabled(s) {
    return Boolean(s && (!s.diarizationEnabled || s.voiceMatchingEnabled === false));
  }

  function otherEnrolledPeople(s) {
    if (!s || !Array.isArray(s.enrollments) || s.enrollments.length === 0) return [];
    const selfSlug = s.selfSlug || s.selfEnrollment?.person_slug || s.mismatchedSelfEnrollment?.person_slug || null;
    const bySlug = new Map();
    for (const item of s.enrollments) {
      if (!item || !item.person_slug || item.person_slug === selfSlug) continue;
      const existing = bySlug.get(item.person_slug);
      const isActiveModel = item.model_id === s.activeModelId;
      if (!existing || (isActiveModel && existing.model_id !== s.activeModelId)) {
        bySlug.set(item.person_slug, item);
      }
    }
    return Array.from(bySlug.values()).sort((a, b) =>
      String(a.name || a.person_slug).localeCompare(String(b.name || b.person_slug))
    );
  }

  async function enableSpeakerLabeling(btn) {
    if (btn) btn.disabled = true;
    try {
      if (!status?.diarizationEnabled) {
        await invoke('cmd_set_setting', { section: 'diarization', key: 'engine', value: 'pyannote-rs' });
        const toggle = $('settings-diarization');
        if (toggle) {
          toggle.textContent = 'On';
          toggle.classList.add('active');
        }
      }
      if (status?.voiceMatchingEnabled === false) {
        await invoke('cmd_set_setting', { section: 'voice', key: 'enabled', value: 'true' });
      }
      await refreshStatus();
      renderStudio();
    } catch (err) {
      console.error('[voice-enroll] enable speaker labeling:', err);
      if (btn) btn.disabled = false;
    }
  }

  function renderOnboardingVoiceRow() {
    const btn = $('btn-onboarding-train-voice');
    if (!btn) return;
    const row = btn.closest('.onboarding-voice-row');
    const copy = row?.querySelector('.onboarding-voice-copy');
    const enrolled = Boolean(status?.selfEnrollment);
    if (row) row.dataset.enrolled = enrolled ? 'true' : 'false';
    if (enrolled) {
      if (copy) {
        copy.textContent = `✓ Voiceprint ready for ${status.identityName || 'you'} — Minutes will label your lines by name.`;
      }
      btn.textContent = 'Test voice';
    } else {
      if (copy) {
        copy.textContent = 'Optional: train your voice in 15 seconds so Minutes labels you by name on calls.';
      }
      btn.textContent = 'Train my voice';
    }
  }

  function formatTimer(ms) {
    const totalSecs = Math.max(0, Math.floor(ms / 1000));
    const mins = Math.floor(totalSecs / 60);
    const secs = totalSecs % 60;
    return `${mins}:${String(secs).padStart(2, '0')}`;
  }

  function formatBytes(bytes) {
    if (!Number.isFinite(bytes) || bytes <= 0) return '0 MB';
    if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
    return `${Math.max(1, Math.round(bytes / 1024))} KB`;
  }

  function formatPercent(value) {
    if (!Number.isFinite(value)) return '0%';
    return `${Math.round(Math.max(0, Math.min(1, value)) * 100)}%`;
  }

  function snrQualityLabel(snr) {
    if (!Number.isFinite(snr)) return 'Checked';
    if (snr >= 18) return 'Clean';
    if (snr >= 12) return 'Good';
    return 'Usable';
  }

  function consistencyLabel(consistency) {
    if (!Number.isFinite(consistency)) return 'Checked';
    if (consistency >= 0.85) return 'Strong';
    if (consistency >= 0.75) return 'Steady';
    return 'Passed';
  }

  function friendlyQualityAdvice(reason) {
    const lower = String(reason || '').toLowerCase();
    // Check consistency before quiet/short because the consistency diagnostic
    // mentions "speech windows".
    if (lower.includes('inconsistent') || lower.includes('consistency') || lower.includes('one person')) {
      return 'The voice signal varied too much across the clip (often from another voice, long pauses, or moving away from the mic). Try one steady take alone.';
    }
    if (lower.includes('clip')) {
      return 'Your microphone clipped slightly. Step back a few inches or lower your input gain and try again.';
    }
    if (lower.includes('snr') || lower.includes('noise')) {
      return 'Background noise made the sample unclear. Pause background audio or try a quieter spot.';
    }
    if (
      lower.includes('quiet') ||
      lower.includes('rms') ||
      lower.includes('silence') ||
      lower.includes('usable signal') ||
      lower.includes('at least') ||
      lower.includes('too few')
    ) {
      return 'Your microphone sounded a little too quiet or short. Move slightly closer and speak steadily through the full sentence.';
    }
    return reason || 'That sample did not pass the voice quality check. Try one steady read in a quiet spot.';
  }

  function clearChildren(el) {
    if (!el) return;
    while (el.firstChild) el.removeChild(el.firstChild);
  }

  function el(tag, attrs = {}, text = null) {
    const node = document.createElement(tag);
    for (const [key, value] of Object.entries(attrs)) {
      if (value === null || value === undefined || value === false) continue;
      if (key === 'className') node.className = value;
      else if (key.startsWith('data-')) node.setAttribute(key, String(value));
      else if (key.startsWith('aria-') || key === 'role' || key === 'id' || key === 'type' || key === 'for' || key === 'placeholder') {
        node.setAttribute(key, String(value));
      } else if (key === 'disabled' && value === true) {
        node.disabled = true;
      } else if (key === 'hidden' && value === true) {
        node.hidden = true;
      } else {
        node[key] = value;
      }
    }
    if (text !== null) node.textContent = text;
    return node;
  }

  function buildWaveBars(container) {
    if (!container) return;
    clearChildren(container);
    for (let i = 0; i < BAR_COUNT; i += 1) {
      const bar = el('span', { className: 'voice-studio-bar' });
      bar.style.animationDelay = `${(i % 6) * 110}ms`;
      container.appendChild(bar);
    }
  }

  function paintWave(level = 0, nextState = 'idle') {
    const container = $('voice-studio-wave');
    if (!container) return;
    container.dataset.state = nextState;

    if (nextState === 'idle') {
      waveHistory.fill(0);
      delete container.dataset.signal;
      for (const bar of container.children) {
        bar.style.transform = 'scaleY(0.14)';
      }
      return;
    }

    if (nextState === 'analyzing') {
      delete container.dataset.signal;
      for (const bar of container.children) {
        bar.style.transform = '';
      }
      return;
    }

    // Shift rolling level history so voice motion travels across the bars.
    const clamped = Math.max(0, Math.min(100, Number(level) || 0));
    waveHistory.shift();
    waveHistory.push(clamped);

    const signalState = clamped >= 94 ? 'hot' : clamped < 6 ? 'quiet' : 'good';
    container.dataset.signal = signalState;

    const bars = container.children;
    for (let i = 0; i < bars.length; i += 1) {
      // Gentle center-weighted envelope so edges feel organic.
      const center = (BAR_COUNT - 1) / 2;
      const dist = Math.abs(i - center) / center;
      const envelope = 1 - dist * 0.32;
      const norm = Math.pow(waveHistory[i] / 100, 0.72) * envelope;
      const scale = Math.max(0.14, Math.min(1, 0.14 + norm * 0.86));
      bars[i].style.transform = `scaleY(${scale.toFixed(3)})`;
    }
  }

  function renderSettingsSummary() {
    renderOnboardingVoiceRow();
    const card = $('settings-voice-enroll-card');
    const transcriptionRow = $('settings-transcription-voice-row');
    if (!card && !transcriptionRow) return;

    const s = status;
    const enrolled = Boolean(s?.selfEnrollment);
    const mismatched = Boolean(!enrolled && s?.mismatchedSelfEnrollment);
    const sampleCount = s?.selfEnrollment?.sample_count ?? 0;
    const sampleWord = sampleCount === 1 ? 'sample' : 'samples';

    if (card) {
      clearChildren(card);
      const top = el('div', { className: 'voice-id-card-top' });
      const heading = el('div', { className: 'voice-id-heading' });
      const titleRow = el('div', { className: 'voice-id-title-row' });
      titleRow.appendChild(el('span', { className: 'voice-id-title' }, 'Your voiceprint'));

      const pill = el('span', {
        className: 'voice-id-pill',
        'data-tone': enrolled ? 'ready' : mismatched ? 'warn' : 'muted',
      });
      pill.appendChild(el('span', { className: 'voice-id-pill-dot', 'aria-hidden': 'true' }));
      pill.appendChild(
        document.createTextNode(
          !s
            ? 'Checking…'
            : enrolled
              ? `Enrolled · ${sampleCount} ${sampleWord}`
              : mismatched
                ? 'Needs re-enrollment'
                : 'Not trained'
        )
      );
      titleRow.appendChild(pill);
      heading.appendChild(titleRow);

      let copyText =
        'Train once in 15 seconds so Minutes labels your lines by name instead of SPEAKER_X. Stays 100% on this device.';
      if (s && enrolled) {
        copyText = `Active for ${s.identityName || 'you'} using ${s.activeModelLabel}. Add another sample from a different mic or room to improve accuracy.`;
      } else if (s && mismatched) {
        copyText = `Your saved voiceprint uses ${s.mismatchedModelLabel || 'another model'}, but speaker ID is set to ${s.activeModelLabel}. Record one quick sample to keep matching active.`;
      } else if (s && !s.modelsInstalled) {
        copyText = 'Download the local speaker models once (~35 MB), then read one short sentence so Minutes recognizes your voice.';
      }
      heading.appendChild(el('div', { className: 'about-controls-meta' }, copyText));
      top.appendChild(heading);

      const actions = el('div', { className: 'voice-id-actions' });
      if (enrolled) {
        const testBtn = el(
          'button',
          { type: 'button', className: 'btn btn-secondary btn-sm', id: 'btn-settings-voice-test-id' },
          'Test voice'
        );
        testBtn.addEventListener('click', (e) => openStudio('test', e.currentTarget));
        const addBtn = el(
          'button',
          { type: 'button', className: 'btn btn-secondary btn-sm', id: 'btn-settings-voice-add-sample' },
          'Add sample'
        );
        addBtn.addEventListener('click', (e) => openStudio('enroll', e.currentTarget));
        actions.appendChild(testBtn);
        actions.appendChild(addBtn);
      } else {
        const trainBtn = el(
          'button',
          { type: 'button', className: 'btn btn-primary btn-sm', id: 'btn-settings-voice-train' },
          mismatched ? `Re-enroll for ${s.activeModelLabel.split(' ')[0]}` : 'Train my voice'
        );
        trainBtn.addEventListener('click', (e) => openStudio('enroll', e.currentTarget));
        actions.appendChild(trainBtn);
      }
      top.appendChild(actions);
      card.appendChild(top);

      if (needsLabelingEnabled(s)) {
        const banner = el('div', { className: 'voice-id-banner' });
        const bannerText = !s.diarizationEnabled
          ? 'Speaker diarization is currently off — turn it on so your voiceprint runs on meetings.'
          : 'Voiceprint matching is currently off — turn it on so Minutes labels recognized speakers by name.';
        banner.appendChild(el('span', {}, bannerText));
        const enableBtn = el(
          'button',
          { type: 'button', className: 'btn btn-secondary btn-sm', id: 'btn-voice-enable-diarization' },
          'Turn on'
        );
        enableBtn.addEventListener('click', () => enableSpeakerLabeling(enableBtn));
        banner.appendChild(enableBtn);
        card.appendChild(banner);
      }

      if (s && (enrolled || mismatched)) {
        const footer = el('div', { className: 'voice-id-footer' });
        const thresholdPct = Math.round((s.matchThreshold || 0.65) * 100);
        footer.appendChild(
          el(
            'span',
            { className: 'voice-id-meta-inline' },
            `${s.activeModelLabel} · Match threshold ${thresholdPct}% · Stored in ~/.minutes/voices.db`
          )
        );
        const dangerRow = el('div', { className: 'voice-id-danger-row' });
        const targetSlug = (s.selfEnrollment || s.mismatchedSelfEnrollment)?.person_slug || s.selfSlug;
        if (removeConfirmArmed && targetSlug) {
          const confirmBtn = el(
            'button',
            { type: 'button', className: 'voice-id-link-btn', 'data-danger': 'true', id: 'btn-voice-remove-confirm' },
            'Confirm remove'
          );
          confirmBtn.addEventListener('click', async () => {
            confirmBtn.disabled = true;
            try {
              status = await invoke('cmd_remove_voice_profile', { slug: targetSlug });
              removeConfirmArmed = false;
              renderSettingsSummary();
            } catch (err) {
              console.error('[voice-enroll] remove failed:', err);
              confirmBtn.disabled = false;
            }
          });
          const cancelBtn = el(
            'button',
            { type: 'button', className: 'voice-id-link-btn', id: 'btn-voice-remove-cancel' },
            'Cancel'
          );
          cancelBtn.addEventListener('click', () => {
            removeConfirmArmed = false;
            renderSettingsSummary();
          });
          dangerRow.appendChild(confirmBtn);
          dangerRow.appendChild(cancelBtn);
        } else if (targetSlug) {
          const removeBtn = el(
            'button',
            { type: 'button', className: 'voice-id-link-btn', 'data-danger': 'true', id: 'btn-voice-remove' },
            'Remove voiceprint'
          );
          removeBtn.addEventListener('click', () => {
            removeConfirmArmed = true;
            renderSettingsSummary();
          });
          dangerRow.appendChild(removeBtn);
        }
        footer.appendChild(dangerRow);
        card.appendChild(footer);
      }

      const others = otherEnrolledPeople(s);
      if (others.length > 0) {
        const othersWrap = el('div', { className: 'voice-id-others' });
        const toggleBtn = el(
          'button',
          {
            type: 'button',
            className: 'voice-id-others-toggle',
            id: 'btn-voice-others-toggle',
            'aria-expanded': String(othersExpanded),
          },
          null
        );
        toggleBtn.appendChild(
          el('span', {}, `Also recognized on this Mac (${others.length})`)
        );
        toggleBtn.appendChild(el('span', { 'aria-hidden': 'true' }, othersExpanded ? '▾' : '▸'));
        toggleBtn.addEventListener('click', () => {
          othersExpanded = !othersExpanded;
          removeOtherSlug = null;
          renderSettingsSummary();
        });
        othersWrap.appendChild(toggleBtn);

        if (othersExpanded) {
          const list = el('div', { className: 'voice-id-others-list', id: 'voice-id-others-list' });
          for (const person of others) {
            const row = el('div', { className: 'voice-id-other-row' });
            const info = el('div', { className: 'voice-id-other-info' });
            info.appendChild(el('span', { className: 'voice-id-other-name' }, person.name || person.person_slug));
            const count = person.sample_count || 1;
            const word = count === 1 ? 'sample' : 'samples';
            const modelNote = person.model_id === s.activeModelId ? s.activeModelLabel : 'Older model';
            info.appendChild(el('span', { className: 'voice-id-other-meta' }, `${count} ${word} · ${modelNote}`));
            row.appendChild(info);

            const controls = el('div', { className: 'voice-id-danger-row' });
            if (removeOtherSlug === person.person_slug) {
              const confirmBtn = el(
                'button',
                {
                  type: 'button',
                  className: 'voice-id-link-btn',
                  'data-danger': 'true',
                  'data-remove-confirm-slug': person.person_slug,
                },
                'Confirm remove'
              );
              confirmBtn.addEventListener('click', async () => {
                confirmBtn.disabled = true;
                try {
                  status = await invoke('cmd_remove_voice_profile', { slug: person.person_slug });
                  removeOtherSlug = null;
                  renderSettingsSummary();
                } catch (err) {
                  console.error('[voice-enroll] remove other voice failed:', err);
                  confirmBtn.disabled = false;
                }
              });
              const cancelBtn = el('button', { type: 'button', className: 'voice-id-link-btn' }, 'Cancel');
              cancelBtn.addEventListener('click', () => {
                removeOtherSlug = null;
                renderSettingsSummary();
              });
              controls.appendChild(confirmBtn);
              controls.appendChild(cancelBtn);
            } else {
              const removeBtn = el(
                'button',
                {
                  type: 'button',
                  className: 'voice-id-link-btn',
                  'data-danger': 'true',
                  'data-remove-slug': person.person_slug,
                },
                'Remove'
              );
              removeBtn.addEventListener('click', () => {
                removeOtherSlug = person.person_slug;
                renderSettingsSummary();
              });
              controls.appendChild(removeBtn);
            }
            row.appendChild(controls);
            list.appendChild(row);
          }
          othersWrap.appendChild(list);
        }
        card.appendChild(othersWrap);
      }
    }

    if (transcriptionRow) {
      clearChildren(transcriptionRow);
      const group = el('div', { className: 'about-controls-group' });
      group.appendChild(el('div', { className: 'about-controls-copy' }, 'Your voiceprint'));
      const detail = !s
        ? 'Checking local voice enrollment…'
        : enrolled
          ? `Enrolled for ${s.identityName || 'you'} (${sampleCount} ${sampleWord} · ${s.activeModelLabel}).`
          : mismatched
            ? `Enrolled on ${s.mismatchedModelLabel || 'another model'} — re-enroll for ${s.activeModelLabel}.`
            : 'Not trained yet. Train in 15 seconds so your lines show your name instead of SPEAKER_X.';
      group.appendChild(el('div', { className: 'about-controls-meta' }, detail));
      transcriptionRow.appendChild(group);

      const btn = el(
        'button',
        { type: 'button', className: 'btn btn-secondary btn-sm', id: 'btn-transcription-voice-open' },
        enrolled ? 'Test or update…' : 'Train my voice…'
      );
      btn.addEventListener('click', (e) => openStudio(enrolled ? 'test' : 'enroll', e.currentTarget));
      transcriptionRow.appendChild(btn);
    }
  }

  function renderStudio() {
    const overlay = $('voice-studio-overlay');
    if (!overlay || !overlay.classList.contains('open')) return;

    const titleEl = $('voice-studio-title');
    const subEl = $('voice-studio-sub');
    const modeBar = $('voice-studio-mode-bar');
    const stage = $('voice-studio-stage');
    const footerMeta = $('voice-studio-footer-meta');
    const footerActions = $('voice-studio-footer-actions');

    const s = status;
    const hasActiveEnrollment = Boolean(s?.selfEnrollment);

    if (titleEl) {
      titleEl.textContent =
        mode === 'test'
          ? 'Test your voice'
          : hasActiveEnrollment
            ? 'Strengthen your voiceprint'
            : 'Train your voice';
    }
    if (subEl) {
      subEl.textContent =
        '100% local on this device · raw audio is deleted immediately after extracting your voiceprint.';
    }

    // Segmented mode switch only appears when an active voiceprint exists to test.
    if (modeBar) {
      modeBar.hidden = !hasActiveEnrollment;
      const enrollTab = $('voice-studio-tab-enroll');
      const testTab = $('voice-studio-tab-test');
      const locked = phase === 'recording' || phase === 'analyzing';
      if (enrollTab) {
        enrollTab.classList.toggle('is-active', mode === 'enroll');
        enrollTab.setAttribute('aria-selected', String(mode === 'enroll'));
        enrollTab.disabled = locked;
      }
      if (testTab) {
        testTab.classList.toggle('is-active', mode === 'test');
        testTab.setAttribute('aria-selected', String(mode === 'test'));
        testTab.disabled = locked;
      }
    }

    clearChildren(stage);
    clearChildren(footerActions);

    // Loading state before first status arrives
    if (!s) {
      const gate = el('div', { className: 'voice-studio-gate' });
      gate.appendChild(el('div', { className: 'voice-studio-gate-title' }, 'Checking local voice setup…'));
      stage.appendChild(gate);
      if (footerMeta) footerMeta.textContent = '';
      return;
    }

    // Prerequisite 1: Identity name required for enrollment
    if (mode === 'enroll' && !s.identityName && phase === 'idle') {
      const gate = el('div', { className: 'voice-studio-gate' });
      gate.appendChild(el('div', { className: 'voice-studio-gate-title' }, 'What should Minutes call you?'));
      gate.appendChild(
        el(
          'div',
          { className: 'voice-studio-gate-copy' },
          'Your name appears on your transcript lines whenever Minutes recognizes your voice.'
        )
      );
      const row = el('div', { className: 'voice-studio-name-row' });
      const input = el('input', {
        type: 'text',
        id: 'voice-studio-name-input',
        className: 'settings-field',
        placeholder: 'e.g. Mat Silverstein',
        'aria-label': 'Your name',
      });
      const saveBtn = el(
        'button',
        { type: 'button', className: 'btn btn-primary btn-sm', id: 'voice-studio-name-save' },
        'Continue'
      );
      const errNote = el('div', { className: 'about-controls-meta', id: 'voice-studio-name-err', hidden: true });
      const submitName = async () => {
        const val = input.value.trim();
        if (!val) {
          errNote.textContent = 'Enter your name to continue.';
          errNote.hidden = false;
          input.focus();
          return;
        }
        saveBtn.disabled = true;
        try {
          await invoke('cmd_set_setting', { section: 'identity', key: 'name', value: val });
          const settingsInput = $('settings-identity-name');
          if (settingsInput) settingsInput.value = val;
          await refreshStatus();
          renderStudio();
        } catch (err) {
          errNote.textContent = `Could not save name: ${err}`;
          errNote.hidden = false;
          saveBtn.disabled = false;
        }
      };
      saveBtn.addEventListener('click', submitName);
      input.addEventListener('keydown', (e) => {
        if (e.key === 'Enter') {
          e.preventDefault();
          submitName();
        }
      });
      row.appendChild(input);
      row.appendChild(saveBtn);
      gate.appendChild(row);
      gate.appendChild(errNote);
      stage.appendChild(gate);
      if (footerMeta) footerMeta.textContent = 'Step 1 of 2 · Name';
      requestAnimationFrame(() => input.focus());
      return;
    }

    // Prerequisite 2: Diarization ONNX models not downloaded yet
    if (!s.modelsInstalled && phase === 'idle') {
      const gate = el('div', { className: 'voice-studio-gate' });
      gate.appendChild(
        el('div', { className: 'voice-studio-gate-title' }, 'Download speaker models once')
      );
      gate.appendChild(
        el(
          'div',
          { className: 'voice-studio-gate-copy' },
          `Minutes uses local on-device speaker models (${s.activeModelLabel}, ~35 MB) to extract your voiceprint and identify speakers with zero cloud calls.`
        )
      );
      const track = el('div', {
        className: 'voice-studio-progress-track',
        id: 'voice-studio-dl-track',
        hidden: !s.downloadingModels,
      });
      track.appendChild(el('div', { className: 'voice-studio-progress-fill', id: 'voice-studio-dl-fill' }));
      const meta = el(
        'div',
        {
          className: 'voice-studio-progress-meta',
          id: 'voice-studio-dl-meta',
          hidden: !s.downloadingModels,
        },
        s.downloadingModels ? 'Downloading speaker models…' : ''
      );
      gate.appendChild(track);
      gate.appendChild(meta);
      stage.appendChild(gate);

      const dlBtn = el(
        'button',
        {
          type: 'button',
          className: 'btn btn-primary btn-sm',
          id: 'voice-studio-download-btn',
          disabled: s.downloadingModels,
        },
        s.downloadingModels ? 'Downloading…' : 'Download speaker models'
      );
      dlBtn.addEventListener('click', async () => {
        dlBtn.disabled = true;
        dlBtn.textContent = 'Downloading…';
        track.hidden = false;
        meta.hidden = false;
        meta.textContent = 'Connecting…';
        try {
          status = await invoke('cmd_download_diarization_models');
          renderSettingsSummary();
          renderStudio();
        } catch (err) {
          meta.textContent = `Download failed: ${err}`;
          dlBtn.disabled = false;
          dlBtn.textContent = 'Retry download';
        }
      });
      footerActions.appendChild(dlBtn);
      if (footerMeta) footerMeta.textContent = s.activeModelLabel;
      return;
    }

    // Prerequisite 3: Another recording is using the microphone
    if (s.recordingBusy && phase === 'idle') {
      const gate = el('div', { className: 'voice-studio-gate' });
      gate.appendChild(el('div', { className: 'voice-studio-gate-title' }, 'Microphone is currently in use'));
      gate.appendChild(
        el(
          'div',
          { className: 'voice-studio-gate-copy' },
          'Finish your active meeting recording or dictation first, then come right back here to train your voice.'
        )
      );
      stage.appendChild(gate);
      const retryBtn = el('button', { type: 'button', className: 'btn btn-secondary btn-sm' }, 'Check again');
      retryBtn.addEventListener('click', async () => {
        await refreshStatus();
        renderStudio();
      });
      footerActions.appendChild(retryBtn);
      if (footerMeta) footerMeta.textContent = 'Recording active';
      return;
    }

    // Prerequisite 4: OS microphone permission is blocked
    if (s.micPermissionBlocked && phase === 'idle') {
      const gate = el('div', { className: 'voice-studio-gate', id: 'voice-studio-mic-gate' });
      gate.appendChild(el('div', { className: 'voice-studio-gate-title' }, 'Allow microphone access'));
      gate.appendChild(
        el(
          'div',
          { className: 'voice-studio-gate-copy' },
          s.micPermissionReason ||
            'Minutes needs Microphone permission to capture your 15-second voice sample locally.'
        )
      );
      stage.appendChild(gate);
      const checkBtn = el(
        'button',
        { type: 'button', className: 'btn btn-secondary btn-sm', id: 'voice-studio-mic-recheck' },
        'Check again'
      );
      checkBtn.addEventListener('click', async () => {
        await refreshStatus();
        renderStudio();
      });
      footerActions.appendChild(checkBtn);
      if (s.micSettingsUrl) {
        const openSettingsBtn = el(
          'button',
          { type: 'button', className: 'btn btn-primary btn-sm', id: 'voice-studio-mic-settings-btn' },
          'Open Microphone Settings'
        );
        openSettingsBtn.addEventListener('click', () => {
          invoke('cmd_open_file', { path: s.micSettingsUrl }).catch((err) => {
            console.error('[voice-enroll] open mic settings failed:', err);
          });
        });
        footerActions.appendChild(openSettingsBtn);
      }
      if (footerMeta) footerMeta.textContent = 'Microphone permission required';
      return;
    }

    // Result screen (enroll success, test verdict, or quality coaching)
    if (phase === 'result' && lastResult) {
      renderResultStage(stage, footerMeta, footerActions, lastResult);
      return;
    }

    // Ready / Recording / Analyzing studio stage
    const promptCard = el('div', { className: 'voice-studio-prompt-card' });
    const promptTop = el('div', { className: 'voice-studio-prompt-top' });
    promptTop.appendChild(
      el(
        'span',
        { className: 'voice-studio-prompt-eyebrow' },
        mode === 'test'
          ? 'SAY NATURALLY · ~7 SECONDS'
          : `READ ALOUD NATURALLY · ~${ENROLL_DURATION_SECS} SECONDS`
      )
    );
    if (mode === 'enroll') {
      const shuffleBtn = el(
        'button',
        {
          type: 'button',
          className: 'voice-id-link-btn',
          id: 'voice-studio-shuffle',
          disabled: phase !== 'idle',
        },
        'Another prompt'
      );
      shuffleBtn.addEventListener('click', () => {
        promptIdx = (promptIdx + 1) % ENROLL_PROMPTS.length;
        renderStudio();
      });
      promptTop.appendChild(shuffleBtn);
    }
    promptCard.appendChild(promptTop);
    promptCard.appendChild(
      el(
        'p',
        { className: 'voice-studio-prompt-text', id: 'voice-studio-prompt-text' },
        mode === 'test' ? TEST_PROMPT : ENROLL_PROMPTS[promptIdx]
      )
    );
    stage.appendChild(promptCard);

    const meterBox = el('div', { className: 'voice-studio-meter-box' });
    const wave = el('div', {
      className: 'voice-studio-wave',
      id: 'voice-studio-wave',
      'aria-hidden': 'true',
      'data-state': phase === 'analyzing' ? 'analyzing' : phase === 'recording' ? 'recording' : 'idle',
    });
    buildWaveBars(wave);
    meterBox.appendChild(wave);

    const telemetry = el('div', { className: 'voice-studio-telemetry' });
    const signal = el('span', {
      className: 'voice-studio-signal',
      id: 'voice-studio-signal',
      'data-tone': phase === 'recording' ? 'live' : 'idle',
    });
    signal.appendChild(el('span', { className: 'voice-studio-signal-dot', 'aria-hidden': 'true' }));
    signal.appendChild(
      el(
        'span',
        { id: 'voice-studio-signal-text', role: 'status', 'aria-live': 'polite' },
        phase === 'analyzing'
          ? 'Checking clarity and extracting voiceprint…'
          : phase === 'recording'
            ? 'Listening… speak at your normal meeting distance'
            : 'Speak at your normal meeting distance'
      )
    );
    telemetry.appendChild(signal);
    const dur = mode === 'test' ? TEST_DURATION_SECS : ENROLL_DURATION_SECS;
    telemetry.appendChild(
      el(
        'span',
        { className: 'voice-studio-timer', id: 'voice-studio-timer' },
        phase === 'analyzing' ? 'Analyzing' : `0:00 / ${formatTimer(dur * 1000)}`
      )
    );
    meterBox.appendChild(telemetry);
    stage.appendChild(meterBox);

    if (phase === 'idle') {
      if (footerMeta) {
        footerMeta.textContent = s.inputDevice
          ? `Mic: ${s.inputDevice} · ${s.activeModelLabel}`
          : `${s.identityName || 'Self'} · ${s.activeModelLabel}`;
      }
      const startBtn = el(
        'button',
        { type: 'button', className: 'btn btn-primary btn-sm', id: 'voice-studio-start-btn' },
        mode === 'test' ? `Start ${TEST_DURATION_SECS}s voice test` : `Start ${ENROLL_DURATION_SECS}s recording`
      );
      startBtn.addEventListener('click', startCapture);
      footerActions.appendChild(startBtn);
    } else if (phase === 'recording') {
      if (footerMeta) {
        footerMeta.textContent = s.inputDevice ? `Recording via ${s.inputDevice}…` : 'Recording locally…';
      }
      const cancelBtn = el(
        'button',
        { type: 'button', className: 'btn btn-secondary btn-sm', id: 'voice-studio-cancel-btn' },
        'Cancel'
      );
      cancelBtn.addEventListener('click', cancelCapture);
      const stopBtn = el(
        'button',
        { type: 'button', className: 'btn btn-primary btn-sm', id: 'voice-studio-stop-btn', disabled: true },
        `Keep speaking (${minStopSecs}s)`
      );
      stopBtn.addEventListener('click', stopCaptureEarly);
      footerActions.appendChild(cancelBtn);
      footerActions.appendChild(stopBtn);
    } else if (phase === 'analyzing') {
      if (footerMeta) footerMeta.textContent = 'Extracting local voiceprint…';
      const busyBtn = el(
        'button',
        { type: 'button', className: 'btn btn-secondary btn-sm', disabled: true },
        'Analyzing…'
      );
      footerActions.appendChild(busyBtn);
    }
  }

  function renderResultStage(stage, footerMeta, footerActions, res) {
    const isTest = res.mode === 'test';
    let tone = 'success';
    let icon = '✓';
    let title = '';
    let body = '';

    if (!res.ok) {
      tone = res.errorKind === 'low_quality' ? 'warn' : 'error';
      icon = '!';
      title = res.errorKind === 'low_quality' ? 'Sample needs another take' : 'Could not complete capture';
      body = res.errorKind === 'low_quality' ? friendlyQualityAdvice(res.error) : res.error || 'Unknown error.';
    } else if (isTest && res.testMatch) {
      const tm = res.testMatch;
      const pct = tm.similarity != null ? Math.round(tm.similarity * 100) : 0;
      const threshPct = Math.round((tm.threshold || 0.65) * 100);
      if (tm.accepted) {
        tone = 'success';
        icon = '✓';
        title = `Matched · ${tm.winnerName || status?.identityName || 'You'}`;
        const delta = pct - threshPct;
        body = `${pct}% voice similarity (+${Math.max(0, delta)} pts above the ${threshPct}% safety threshold). Minutes will recognize you on new meetings.`;
      } else {
        tone = 'warn';
        icon = '!';
        title = 'Not a confident match yet';
        body = `${pct}% similarity (below the ${threshPct}% safety threshold). Add one more sample with this microphone to strengthen your voiceprint.`;
      }
    } else {
      const count = res.sampleCount ?? status?.selfEnrollment?.sample_count ?? 1;
      const word = count === 1 ? 'sample' : 'samples';
      title = `Voiceprint saved for ${status?.identityName || 'you'}`;
      body = `Minutes now has ${count} quality-checked ${word} on ${status?.activeModelLabel || 'this device'}. Your raw recording has already been deleted.`;
    }

    const panel = el('div', { className: 'voice-studio-result', 'data-tone': tone });
    const head = el('div', { className: 'voice-studio-result-head' });
    head.appendChild(el('div', { className: 'voice-studio-result-icon', 'aria-hidden': 'true' }, icon));
    const headCopy = el('div');
    headCopy.appendChild(el('div', { className: 'voice-studio-result-title' }, title));
    headCopy.appendChild(el('div', { className: 'voice-studio-result-body' }, body));
    if (!res.ok && res.errorKind === 'low_quality' && res.error && res.error !== body) {
      headCopy.appendChild(
        el('div', { className: 'voice-studio-result-detail', id: 'voice-studio-result-detail' }, res.error)
      );
    }
    head.appendChild(headCopy);
    panel.appendChild(head);

    if (res.ok && isTest && res.testMatch) {
      const tm = res.testMatch;
      const pct = tm.similarity != null ? Math.max(0, Math.min(100, Math.round(tm.similarity * 100))) : 0;
      const threshPct = Math.max(10, Math.min(95, Math.round((tm.threshold || 0.65) * 100)));
      const simWrap = el('div', { className: 'voice-studio-sim' });
      const labels = el('div', { className: 'voice-studio-sim-labels' });
      labels.appendChild(el('span', { className: 'voice-studio-sim-score' }, `${pct}%`));
      labels.appendChild(el('span', {}, `Safety threshold: ${threshPct}%`));
      simWrap.appendChild(labels);

      const track = el('div', {
        className: 'voice-studio-sim-track',
        role: 'meter',
        'aria-label': 'Voice similarity score',
        'aria-valuemin': '0',
        'aria-valuemax': '100',
        'aria-valuenow': String(pct),
      });
      const fill = el('div', { className: 'voice-studio-sim-fill' });
      fill.style.width = `${pct}%`;
      const marker = el('div', { className: 'voice-studio-sim-threshold', 'aria-hidden': 'true' });
      marker.style.left = `${threshPct}%`;
      track.appendChild(fill);
      track.appendChild(marker);
      simWrap.appendChild(track);
      panel.appendChild(simWrap);
    }

    if (res.ok && res.quality) {
      const metrics = el('div', { className: 'voice-studio-metrics' });
      const m1 = el('div', { className: 'voice-studio-metric' });
      m1.appendChild(el('span', { className: 'voice-studio-metric-label' }, 'Clarity'));
      m1.appendChild(el('span', { className: 'voice-studio-metric-value' }, `${res.quality.snr.toFixed(1)} dB`));
      m1.appendChild(el('span', { className: 'voice-studio-metric-sub' }, snrQualityLabel(res.quality.snr)));
      metrics.appendChild(m1);

      const m2 = el('div', { className: 'voice-studio-metric' });
      m2.appendChild(el('span', { className: 'voice-studio-metric-label' }, 'Consistency'));
      m2.appendChild(
        el('span', { className: 'voice-studio-metric-value' }, formatPercent(res.quality.window_consistency))
      );
      m2.appendChild(
        el('span', { className: 'voice-studio-metric-sub' }, consistencyLabel(res.quality.window_consistency))
      );
      metrics.appendChild(m2);

      const m3 = el('div', { className: 'voice-studio-metric' });
      m3.appendChild(el('span', { className: 'voice-studio-metric-label' }, 'Speech'));
      m3.appendChild(
        el(
          'span',
          { className: 'voice-studio-metric-value' },
          `${Number(res.speechSeconds || 0).toFixed(1)} s`
        )
      );
      m3.appendChild(
        el(
          'span',
          { className: 'voice-studio-metric-sub' },
          `${(res.quality.clipping * 100).toFixed(1)}% clipping`
        )
      );
      metrics.appendChild(m3);
      panel.appendChild(metrics);
    }

    stage.appendChild(panel);

    if (res.ok && needsLabelingEnabled(status)) {
      const banner = el('div', { className: 'voice-id-banner', id: 'voice-studio-enable-labeling-banner' });
      const bannerCopy = !status.diarizationEnabled
        ? 'Speaker diarization is off — turn it on now so Minutes labels you on new calls.'
        : 'Voiceprint matching is off — turn it on so Minutes labels you by name.';
      banner.appendChild(el('span', {}, bannerCopy));
      const enableBtn = el(
        'button',
        { type: 'button', className: 'btn btn-secondary btn-sm', id: 'btn-studio-enable-labeling' },
        'Turn on'
      );
      enableBtn.addEventListener('click', () => enableSpeakerLabeling(enableBtn));
      banner.appendChild(enableBtn);
      stage.appendChild(banner);
    }

    if (footerMeta) {
      footerMeta.textContent = res.ok ? 'Raw audio deleted · local only' : 'No audio was saved';
    }

    if (!res.ok) {
      const retryBtn = el('button', { type: 'button', className: 'btn btn-primary btn-sm' }, 'Try again');
      retryBtn.addEventListener('click', () => {
        phase = 'idle';
        lastResult = null;
        renderStudio();
      });
      footerActions.appendChild(retryBtn);
    } else if (isTest) {
      const secondBtn = el(
        'button',
        { type: 'button', className: 'btn btn-secondary btn-sm' },
        res.testMatch?.accepted ? 'Test again' : 'Add a sample'
      );
      secondBtn.addEventListener('click', () => {
        if (!res.testMatch?.accepted) mode = 'enroll';
        phase = 'idle';
        lastResult = null;
        renderStudio();
      });
      const doneBtn = el('button', { type: 'button', className: 'btn btn-primary btn-sm' }, 'Done');
      doneBtn.addEventListener('click', closeStudio);
      footerActions.appendChild(secondBtn);
      footerActions.appendChild(doneBtn);
    } else {
      const addAnother = el('button', { type: 'button', className: 'btn btn-secondary btn-sm' }, 'Add another');
      addAnother.addEventListener('click', () => {
        promptIdx = (promptIdx + 1) % ENROLL_PROMPTS.length;
        phase = 'idle';
        lastResult = null;
        renderStudio();
      });
      const testNow = el('button', { type: 'button', className: 'btn btn-primary btn-sm' }, 'Test my voice');
      testNow.addEventListener('click', () => {
        mode = 'test';
        phase = 'idle';
        lastResult = null;
        renderStudio();
      });
      const doneBtn = el('button', { type: 'button', className: 'btn btn-secondary btn-sm' }, 'Done');
      doneBtn.addEventListener('click', closeStudio);
      footerActions.appendChild(doneBtn);
      footerActions.appendChild(addAnother);
      footerActions.appendChild(testNow);
    }
  }

  async function startCapture() {
    if (phase !== 'idle') return;
    const requestedSecs = mode === 'test' ? TEST_DURATION_SECS : ENROLL_DURATION_SECS;
    try {
      const started = await invoke('cmd_start_voice_capture', {
        mode,
        durationSecs: requestedSecs,
      });
      activeDurationSecs = started.durationSecs || requestedSecs;
      minStopSecs = started.minStopSecs || (mode === 'test' ? 5 : 8);
      phase = 'recording';
      lastResult = null;
      waveHistory.fill(0);
      resetCaptureMetrics();
      renderStudio();
    } catch (err) {
      phase = 'result';
      lastResult = {
        ok: false,
        mode,
        error: String(err),
        errorKind: 'system',
      };
      renderStudio();
    }
  }

  async function stopCaptureEarly() {
    if (phase !== 'recording') return;
    const stopBtn = $('voice-studio-stop-btn');
    if (stopBtn) stopBtn.disabled = true;
    try {
      await invoke('cmd_stop_voice_capture');
    } catch (err) {
      console.error('[voice-enroll] stop failed:', err);
    }
  }

  async function cancelCapture() {
    if (phase !== 'recording') return;
    try {
      await invoke('cmd_cancel_voice_capture');
    } catch (err) {
      console.error('[voice-enroll] cancel failed:', err);
    }
    phase = 'idle';
    waveHistory.fill(0);
    resetCaptureMetrics();
    renderStudio();
  }

  async function refreshStatus() {
    try {
      status = await invoke('cmd_get_voice_enrollment_status');
      renderSettingsSummary();
      if ($('voice-studio-overlay')?.classList.contains('open') && phase === 'idle') {
        renderStudio();
      }
      return status;
    } catch (err) {
      console.error('[voice-enroll] status error:', err);
      return null;
    }
  }

  async function bindEventsOnce() {
    if (listenersBound) return;
    listenersBound = true;

    await listen('voice-enroll-level', (event) => {
      if (phase !== 'recording') return;
      const payload = event.payload || {};
      paintWave(payload.level || 0, 'recording');

      const elapsedMs = Number(payload.elapsedMs || 0);
      const durationMs = Number(payload.durationMs || activeDurationSecs * 1000);
      const deltaMs =
        lastLevelTickMs > 0 ? Math.max(0, Math.min(250, elapsedMs - lastLevelTickMs)) : Math.min(250, Math.max(45, elapsedMs));
      lastLevelTickMs = elapsedMs;

      const timerEl = $('voice-studio-timer');
      if (timerEl) {
        timerEl.textContent = `${formatTimer(elapsedMs)} / ${formatTimer(durationMs)}`;
      }

      const signalEl = $('voice-studio-signal');
      const signalText = $('voice-studio-signal-text');
      const lvl = Number(payload.level || 0);
      if (lvl >= VOICED_LEVEL_THRESHOLD) {
        voicedMs += deltaMs;
        lastVoicedElapsedMs = elapsedMs;
      }
      if (signalEl && signalText) {
        if (lvl >= 94) {
          signalEl.dataset.tone = 'hot';
          signalText.textContent = 'A little loud — step back slightly';
        } else if (lvl >= VOICED_LEVEL_THRESHOLD) {
          signalEl.dataset.tone = 'live';
          signalText.textContent = 'Clear signal — keep reading naturally';
        } else if (elapsedMs >= 2500 && voicedMs < 500) {
          signalEl.dataset.tone = 'warn';
          signalText.textContent = 'Not hearing you — check your mic or mute switch';
        } else if (elapsedMs > 1500 && elapsedMs - lastVoicedElapsedMs >= 1500) {
          signalEl.dataset.tone = 'warn';
          signalText.textContent = 'Speak a little louder toward your mic';
        }
      }

      const stopBtn = $('voice-studio-stop-btn');
      if (stopBtn) {
        const elapsedSecs = Math.floor(elapsedMs / 1000);
        const minVoicedMs = mode === 'test' ? MIN_VOICED_MS_TEST : MIN_VOICED_MS_ENROLL;
        if (elapsedSecs >= minStopSecs && voicedMs >= minVoicedMs) {
          stopBtn.disabled = false;
          stopBtn.textContent = 'Finish now';
        } else if (elapsedSecs >= minStopSecs) {
          stopBtn.disabled = true;
          stopBtn.textContent = 'Keep speaking…';
        } else {
          stopBtn.disabled = true;
          stopBtn.textContent = `Keep speaking (${minStopSecs - elapsedSecs}s)`;
        }
      }
    });

    await listen('voice-enroll-phase', (event) => {
      const payload = event.payload || {};
      if (payload.phase === 'analyzing') {
        phase = 'analyzing';
        renderStudio();
        paintWave(0, 'analyzing');
      }
    });

    await listen('voice-enroll-complete', (event) => {
      const payload = event.payload || {};
      if (payload.status) status = payload.status;
      lastResult = payload;
      phase = 'result';
      removeConfirmArmed = false;
      renderSettingsSummary();
      renderStudio();
    });

    await listen('voice-enroll-cancelled', () => {
      phase = 'idle';
      waveHistory.fill(0);
      renderStudio();
    });

    await listen('voice-enroll-download-progress', (event) => {
      const payload = event.payload || {};
      const fill = $('voice-studio-dl-fill');
      const meta = $('voice-studio-dl-meta');
      const track = $('voice-studio-dl-track');
      if (track) track.hidden = false;
      if (meta) {
        meta.hidden = false;
        const idx = payload.fileIndex || 1;
        const totalFiles = payload.fileCount || 2;
        const pct = Number(payload.percent || 0);
        const bytesLabel =
          payload.totalBytes > 0
            ? `${formatBytes(payload.downloadedBytes)} / ${formatBytes(payload.totalBytes)}`
            : formatBytes(payload.downloadedBytes);
        meta.textContent = `Model ${idx} of ${totalFiles} · ${pct}% (${bytesLabel})`;
      }
      if (fill) {
        const base = ((Number(payload.fileIndex || 1) - 1) / Math.max(1, Number(payload.fileCount || 2))) * 100;
        const slice = (Number(payload.percent || 0) / Math.max(1, Number(payload.fileCount || 2)));
        fill.style.width = `${Math.min(100, Math.round(base + slice))}%`;
      }
    });
  }

  async function openStudio(initialMode = 'enroll', triggerEl = null) {
    lastTriggerEl = triggerEl || document.activeElement;
    mode = initialMode === 'test' ? 'test' : 'enroll';
    phase = 'idle';
    lastResult = null;
    waveHistory.fill(0);
    resetCaptureMetrics();

    const overlay = $('voice-studio-overlay');
    if (!overlay) return;
    overlay.classList.add('open');
    await bindEventsOnce();
    await refreshStatus();
    if (mode === 'test' && !status?.selfEnrollment) {
      mode = 'enroll';
    }
    renderStudio();
    requestAnimationFrame(() => {
      const focusTarget =
        $('voice-studio-name-input') ||
        $('voice-studio-start-btn') ||
        $('voice-studio-download-btn') ||
        $('btn-voice-studio-close');
      if (focusTarget) focusTarget.focus();
    });
  }

  // Opens Settings → General on the voiceprint card with the learned-people
  // list ("Also recognized on this Mac") expanded, so a voice remembered from
  // a confirmed speaker (#1490) is one click away from review or removal.
  async function managePeopleVoiceprints() {
    othersExpanded = true;
    removeOtherSlug = null;
    window.openSettings?.({ tab: 'general', section: 'settings-voice-enroll-card' });
    return refreshStatus();
  }

  // One-click "Manage voiceprints" action for confirmation feedback banners.
  // Built with DOM nodes and textContent only.
  function createManageVoiceprintsAction() {
    const btn = el(
      'button',
      { type: 'button', className: 'detail-feedback-action', 'data-action': 'manage-voiceprints' },
      'Manage voiceprints'
    );
    btn.addEventListener('click', (e) => {
      if (typeof e?.stopPropagation === 'function') e.stopPropagation();
      void managePeopleVoiceprints();
    });
    return btn;
  }

  function closeStudio() {
    if (phase === 'recording') {
      cancelCapture();
      return;
    }
    if (phase === 'analyzing') return;
    const overlay = $('voice-studio-overlay');
    if (overlay) overlay.classList.remove('open');
    phase = 'idle';
    lastResult = null;
    if (lastTriggerEl && typeof lastTriggerEl.focus === 'function') {
      lastTriggerEl.focus();
    }
  }

  function init() {
    const closeBtn = $('btn-voice-studio-close');
    if (closeBtn) closeBtn.addEventListener('click', closeStudio);

    const overlay = $('voice-studio-overlay');
    if (overlay) {
      overlay.addEventListener('click', (e) => {
        if (e.target === overlay && phase !== 'analyzing') closeStudio();
      });
    }

    const enrollTab = $('voice-studio-tab-enroll');
    const testTab = $('voice-studio-tab-test');
    if (enrollTab) {
      enrollTab.addEventListener('click', () => {
        if (phase === 'recording' || phase === 'analyzing') return;
        mode = 'enroll';
        phase = 'idle';
        lastResult = null;
        renderStudio();
      });
    }
    if (testTab) {
      testTab.addEventListener('click', () => {
        if (phase === 'recording' || phase === 'analyzing') return;
        mode = 'test';
        phase = 'idle';
        lastResult = null;
        renderStudio();
      });
    }

    document.addEventListener('keydown', (e) => {
      const studioOpen = $('voice-studio-overlay')?.classList.contains('open');
      if (!studioOpen) return;
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        closeStudio();
        return;
      }
      if (e.key === ' ' || e.code === 'Space') {
        const active = document.activeElement;
        const tag = active?.tagName?.toUpperCase?.() || '';
        if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || active?.isContentEditable) {
          return;
        }
        // Let other explicitly focused buttons handle Space natively.
        if (
          tag === 'BUTTON' &&
          active.id !== 'voice-studio-start-btn' &&
          active.id !== 'voice-studio-stop-btn'
        ) {
          return;
        }
        if (phase === 'idle') {
          const startBtn = $('voice-studio-start-btn');
          if (startBtn && !startBtn.disabled) {
            e.preventDefault();
            startCapture();
          }
        } else if (phase === 'recording') {
          const stopBtn = $('voice-studio-stop-btn');
          if (stopBtn && !stopBtn.disabled) {
            e.preventDefault();
            stopCaptureEarly();
          }
        }
      }
    });

    // Refresh voiceprint status whenever Settings opens or identity name changes.
    const settingsBtn = $('btn-settings');
    if (settingsBtn) settingsBtn.addEventListener('click', () => refreshStatus());
    const identityInput = $('settings-identity-name');
    if (identityInput) {
      identityInput.addEventListener('change', () => setTimeout(() => refreshStatus(), 250));
    }

    // Delegated handler for onboarding optional CTA (rendered dynamically).
    document.addEventListener('click', (e) => {
      const btn = e.target?.closest?.('#btn-onboarding-train-voice');
      if (btn) openStudio(status?.selfEnrollment ? 'test' : 'enroll', btn);
    });

    // Expose tiny hook so Settings loader & tests can trigger refresh/open cleanly.
    window.minutesVoiceStudio = {
      open: openStudio,
      close: closeStudio,
      refresh: refreshStatus,
      managePeople: managePeopleVoiceprints,
      createManageVoiceprintsAction,
      _testHooks: {
        friendlyQualityAdvice,
        formatTimer,
        snrQualityLabel,
        consistencyLabel,
      },
    };

    refreshStatus();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();
