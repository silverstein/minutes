/* Harness workspace notes (RFC 0009): two-way live sync between the docked
 * Live Doc panel and live/notes.md, the file terminal harnesses (Codex,
 * Claude Code, ...) edit during a call. Also renders the call's speaker
 * proposals (live/corrections/, confirmed or dismissed only by the user here)
 * and working files (live/artifacts/).
 *
 * All reconciliation (clean save, clean reload, disjoint 3-way merge, honest
 * conflict + recovery snapshots, session-rollover safety, restricted-session
 * exclusion) lives in the Rust commands. This controller tracks the editor's
 * base revision, debounces saves, reacts to watcher events, and falls back to
 * periodic reconciliation in case an OS file event is missed. It never
 * overwrites a buffer with unsaved local edits. */
(() => {
  'use strict';

  const $ = (id) => document.getElementById(id);
  const tauri = () => window.__TAURI__ || {};
  const invoke = (cmd, args) => tauri().core.invoke(cmd, args);

  const SAVE_DEBOUNCE_MS = 700;
  const POLL_MS = 3000;
  const FLASH_MS = 2400;
  const PREVIEW_LINE_LIMIT = 12;
  const SYNCED_TEXT = 'Synced with live/notes.md';
  const INVALID_PREVIEW_LIMIT = 3;
  const STATUS_LABELS = { pending: 'Pending', confirmed: 'Confirmed', dismissed: 'Dismissed' };

  const state = {
    sessionId: null,
    active: false,
    restricted: false,
    workspacePath: null,
    roomCommand: null,
    baseContent: '',
    baseHash: '',
    conflict: null,
    saving: false,
    saveQueued: false,
    // Bumped on every write/adopt so a disk read that started earlier is
    // never mistaken for a newer external edit.
    epoch: 0,
  };
  // Proposals and artifacts of the active session (null while hidden).
  const review = {
    corrections: null,
    artifacts: null,
    deciding: new Set(),
    error: null,
  };
  let saveTimer = null;
  let flashTimer = null;
  let pollTimer = null;

  const editor = () => $('live-doc-workspace-editor');

  function isDirty() {
    const ed = editor();
    return Boolean(ed && state.sessionId && ed.value !== state.baseContent);
  }

  async function sha256Hex(text) {
    const subtle = globalThis.crypto?.subtle;
    if (!subtle || typeof TextEncoder === 'undefined') return null;
    try {
      const digest = await subtle.digest('SHA-256', new TextEncoder().encode(text));
      return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, '0')).join('');
    } catch {
      return null;
    }
  }

  function setPill(kind, text, { flash = false } = {}) {
    const pill = $('live-doc-workspace-pill');
    if (!pill) return;
    if (flashTimer) {
      clearTimeout(flashTimer);
      flashTimer = null;
    }
    pill.dataset.kind = kind;
    pill.textContent = text;
    if (flash) {
      flashTimer = setTimeout(() => {
        flashTimer = null;
        if (!state.conflict && !isDirty()) setPill('synced', SYNCED_TEXT);
      }, FLASH_MS);
    }
  }

  function setPanelStatus(text, isError = false) {
    const el = $('live-doc-status');
    if (!el) return;
    el.hidden = !text;
    el.textContent = text || '';
    el.dataset.error = String(Boolean(text && isError));
  }

  /** Replace the editor text, keeping the caret where it was when possible. */
  function setEditorValue(text) {
    const ed = editor();
    if (!ed || ed.value === text) return;
    const start = typeof ed.selectionStart === 'number' ? ed.selectionStart : null;
    const end = typeof ed.selectionEnd === 'number' ? ed.selectionEnd : null;
    ed.value = text;
    if (start !== null && typeof ed.setSelectionRange === 'function') {
      const clamp = (n) => Math.min(n, text.length);
      ed.setSelectionRange(clamp(start), clamp(end ?? start));
    }
  }

  function adoptBase(content, hash) {
    state.baseContent = content;
    state.baseHash = hash;
    state.epoch += 1;
  }

  function renderVisibility() {
    const section = $('live-doc-workspace-section');
    const restricted = $('live-doc-workspace-restricted');
    const legacyNotes = $('live-doc-legacy-notes-section');
    const showEditor = state.active && !state.restricted;
    if (section) section.hidden = !showEditor;
    if (restricted) restricted.hidden = !state.restricted;
    // live/notes.md is canonical while a workspace session runs (RFC 0009).
    if (legacyNotes) legacyNotes.hidden = showEditor;
    const cmd = $('live-doc-workspace-cmd');
    if (cmd && state.roomCommand) cmd.textContent = state.roomCommand;
    const copyPath = $('live-doc-workspace-copy-path');
    if (copyPath) copyPath.disabled = !state.workspacePath;
  }

  function hideConflict() {
    state.conflict = null;
    const bar = $('live-doc-workspace-conflict');
    if (bar) bar.hidden = true;
  }

  function externalOnlyLines(local, external) {
    const mine = new Set(String(local).split('\n'));
    return String(external)
      .split('\n')
      .filter((line) => line.trim() && !mine.has(line));
  }

  function showConflict(res) {
    state.conflict = {
      externalHash: res.external_hash,
      externalContent: res.external_content,
      recoveryPath: res.recovery_path || null,
    };
    const bar = $('live-doc-workspace-conflict');
    const preview = $('live-doc-workspace-conflict-preview');
    const recovery = $('live-doc-workspace-recovery');
    if (preview) {
      const lines = externalOnlyLines(res.local_content, res.external_content);
      const shown = lines.slice(0, PREVIEW_LINE_LIMIT);
      if (lines.length > shown.length) shown.push(`… ${lines.length - shown.length} more line(s)`);
      preview.textContent = shown.length ? shown.join('\n') : '(only removals)';
    }
    if (recovery) {
      recovery.hidden = !state.conflict.recoveryPath;
      recovery.textContent = state.conflict.recoveryPath
        ? `Both versions saved in ${state.conflict.recoveryPath}`
        : '';
    }
    if (bar) bar.hidden = false;
    setPill('conflict', 'Conflict — choose a version');
  }

  function clearSession() {
    state.sessionId = null;
    hideConflict();
    setEditorValue('');
    adoptBase('', '');
  }

  /** Preserve a dirty buffer when its session ended or rolled over. */
  async function flushOrphanedBuffer() {
    const ed = editor();
    if (!ed || !state.sessionId || ed.value === state.baseContent) return;
    try {
      const res = await invoke('cmd_workspace_save_notes', {
        request: {
          session_id: state.sessionId,
          base_hash: state.baseHash,
          base_content: state.baseContent,
          local_content: ed.value,
        },
      });
      if (res?.outcome === 'session_changed' && res.recovery_path) {
        setPanelStatus(`Call changed before your last notes synced. They are saved in ${res.recovery_path}`);
      }
    } catch (err) {
      setPanelStatus(`Could not preserve unsaved notes: ${String(err)}`, true);
    }
  }

  function reconcileWithDisk(content, hash) {
    if (!hash || hash === state.baseHash || state.conflict) return;
    if (!isDirty()) {
      setEditorValue(content);
      adoptBase(content, hash);
      setPill('synced', SYNCED_TEXT, { flash: true });
      return;
    }
    // Local edits pending: the save path merges or reports a conflict.
    scheduleSave(0);
  }

  async function applyStatus(status) {
    if (!status) return;
    if (status.is_restricted) {
      // Never retain workspace text in memory while restricted.
      clearSession();
      state.active = false;
      state.restricted = true;
      state.workspacePath = null;
      renderVisibility();
      resetReview();
      return;
    }
    state.restricted = false;
    state.workspacePath = status.workspace_path || null;
    state.roomCommand = status.room_command || state.roomCommand;
    const nextSession = status.is_active ? status.session_id || null : null;
    if (nextSession !== state.sessionId) {
      await flushOrphanedBuffer();
      clearSession();
      if (nextSession) {
        state.sessionId = nextSession;
        const content = status.notes_content || '';
        setEditorValue(content);
        adoptBase(content, status.notes_hash || '');
        setPill('synced', SYNCED_TEXT);
      }
    } else if (nextSession) {
      reconcileWithDisk(status.notes_content || '', status.notes_hash);
    }
    state.active = Boolean(nextSession);
    renderVisibility();
    if (state.active) {
      void refreshReview();
    } else {
      resetReview();
    }
  }

  async function refreshStatus() {
    const epoch = state.epoch;
    try {
      const status = await invoke('cmd_workspace_status');
      const stale = epoch !== state.epoch || state.saving;
      if (stale && status?.is_active && status.session_id === state.sessionId) return;
      await applyStatus(status);
    } catch {
      // Workspace sync is optional; capture and the rest of the panel continue.
    }
  }

  async function refreshNotes() {
    if (!state.sessionId) return refreshStatus();
    const epoch = state.epoch;
    try {
      const notes = await invoke('cmd_workspace_read_notes');
      if (!notes || notes.session_id !== state.sessionId) return refreshStatus();
      if (epoch !== state.epoch || state.saving) return;
      if (notes.exists) reconcileWithDisk(notes.content, notes.hash);
    } catch {
      // Periodic reconciliation retries.
    }
  }

  function scheduleSave(delay = SAVE_DEBOUNCE_MS) {
    if (saveTimer) clearTimeout(saveTimer);
    saveTimer = setTimeout(() => {
      saveTimer = null;
      void saveNow();
    }, delay);
  }

  /** Base revision after a save while the user may have kept typing. */
  async function settleBase(res, sent) {
    const ed = editor();
    const typedSince = Boolean(ed && ed.value !== sent);
    if (!typedSince) {
      setEditorValue(res.content);
      adoptBase(res.content, res.hash);
      return false;
    }
    // The buffer moved on from `sent`; `sent` is the common ancestor of the
    // buffer and the file, so the next save merges instead of clobbering.
    if (res.content === sent) {
      adoptBase(sent, res.hash);
    } else {
      const hash = await sha256Hex(sent);
      if (hash) adoptBase(sent, hash);
    }
    return true;
  }

  async function handleSessionChanged(res) {
    hideConflict();
    if (res?.recovery_path) {
      setPanelStatus(`Call changed before your last notes synced. They are saved in ${res.recovery_path}`);
    }
    // The orphaned buffer is preserved; do not save it again into a new session.
    adoptBase(editor()?.value ?? '', state.baseHash);
    state.sessionId = null;
    await refreshStatus();
  }

  async function applySaveResponse(res, sent) {
    switch (res?.outcome) {
      case 'saved':
      case 'unchanged':
      case 'reloaded':
      case 'merged': {
        const typedSince = await settleBase(res, sent);
        if (res.outcome === 'merged') {
          setPill('merged', 'Merged external edit', { flash: true });
        } else if (res.outcome === 'reloaded') {
          setPill('synced', SYNCED_TEXT, { flash: true });
        } else {
          setPill('synced', 'Saved to live/notes.md', { flash: true });
        }
        if (typedSince) scheduleSave();
        return;
      }
      case 'conflict':
        showConflict(res);
        return;
      case 'session_changed':
        await handleSessionChanged(res);
        return;
      default:
        setPill('error', 'Notes not saved');
    }
  }

  async function saveNow() {
    if (!state.sessionId || state.conflict || state.restricted) return;
    if (state.saving) {
      state.saveQueued = true;
      return;
    }
    const ed = editor();
    if (!ed || ed.value === state.baseContent) return;
    const sent = ed.value;
    state.saving = true;
    setPill('saving', 'Saving…');
    try {
      const res = await invoke('cmd_workspace_save_notes', {
        request: {
          session_id: state.sessionId,
          base_hash: state.baseHash,
          base_content: state.baseContent,
          local_content: sent,
        },
      });
      await applySaveResponse(res, sent);
    } catch (err) {
      setPill('error', `Not saved: ${String(err)}`);
    } finally {
      state.saving = false;
      if (state.saveQueued) {
        state.saveQueued = false;
        scheduleSave(0);
      }
    }
  }

  async function resolveConflict(resolution) {
    if (!state.conflict || !state.sessionId) return;
    const ed = editor();
    const sent = ed?.value ?? '';
    try {
      const res = await invoke('cmd_workspace_resolve_conflict', {
        request: {
          session_id: state.sessionId,
          resolution,
          external_hash: state.conflict.externalHash,
          local_content: sent,
        },
      });
      if (res?.outcome === 'conflict') {
        showConflict(res);
        return;
      }
      if (res?.outcome === 'session_changed') {
        await handleSessionChanged(res);
        return;
      }
      hideConflict();
      if (res?.outcome === 'reloaded') {
        setEditorValue(res.content);
        adoptBase(res.content, res.hash);
        setPill('synced', 'Using file version', { flash: true });
        return;
      }
      const typedSince = await settleBase(res, sent);
      setPill('synced', 'Kept your version', { flash: true });
      if (typedSince) scheduleSave();
    } catch (err) {
      setPill('error', `Not resolved: ${String(err)}`);
    }
  }

  async function copyText(text, label) {
    if (!text) return;
    try {
      await invoke('cmd_copy_path', { path: text });
      setPill(state.conflict ? 'conflict' : 'synced', `${label} copied`, { flash: true });
    } catch (err) {
      setPill('error', `Copy failed: ${String(err)}`);
    }
  }

  // ── Speaker proposals (live/corrections/) and artifacts (live/artifacts/) ──

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }

  function button(label, kind, onClick, ariaLabel) {
    const node = el('button', `btn btn-${kind} btn-sm`, label);
    node.type = 'button';
    if (ariaLabel) node.setAttribute('aria-label', ariaLabel);
    node.addEventListener('click', onClick);
    return node;
  }

  function formatBytes(bytes) {
    const n = Number(bytes) || 0;
    if (n < 1024) return `${n} B`;
    const units = ['KB', 'MB', 'GB'];
    let value = n / 1024;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) {
      value /= 1024;
      unit += 1;
    }
    return `${value >= 10 ? Math.round(value) : value.toFixed(1)} ${units[unit]}`;
  }

  function confidenceLabel(confidence) {
    if (typeof confidence === 'number' && Number.isFinite(confidence)) {
      return `${Math.round(confidence * 100)}% confidence`;
    }
    if (typeof confidence === 'string' && confidence) {
      return `${confidence.charAt(0).toUpperCase()}${confidence.slice(1)} confidence`;
    }
    return null;
  }

  /** One proposal, stacked top to bottom for the narrow docked panel. All
   * proposal text is harness-written, so it is only ever set as text. */
  function correctionCard(item) {
    const status = STATUS_LABELS[item.status] ? item.status : 'pending';
    const card = el('div', 'live-doc-card live-doc-review-card');
    card.dataset.id = item.id;

    const mapping = el('div', 'live-doc-review-mapping');
    mapping.append(
      el('code', 'live-doc-review-label', item.speaker_label),
      el('span', '', ' → '),
      el('strong', '', item.proposed_name),
    );
    card.append(mapping);

    const meta = el('div', 'live-doc-review-meta');
    const pill = el('span', 'live-doc-pill', STATUS_LABELS[status]);
    pill.dataset.kind = status;
    meta.append(pill);
    const confidence = confidenceLabel(item.confidence);
    if (confidence) meta.append(el('span', 'live-doc-pill', confidence));
    if (item.proposed_by) meta.append(el('span', '', `Proposed by ${item.proposed_by}`));
    card.append(meta);

    if (item.evidence) card.append(el('blockquote', 'live-doc-review-evidence', item.evidence));
    if (item.unverified_status_claim) {
      card.append(el('div', 'live-doc-card-meta', 'The file claimed a decision you did not make; treated as pending.'));
    }
    if (status === 'pending') {
      const busy = review.deciding.has(item.id);
      const who = `${item.speaker_label} as ${item.proposed_name}`;
      const actions = el('div', 'live-doc-inline-actions live-doc-review-actions');
      const confirm = button('Confirm', 'primary', () => decideCorrection(item.id, 'confirm'), `Confirm ${who}`);
      const dismiss = button('Dismiss', 'secondary', () => decideCorrection(item.id, 'dismiss'), `Dismiss ${who}`);
      confirm.disabled = busy;
      dismiss.disabled = busy;
      actions.append(confirm, dismiss);
      card.append(actions);
    }
    return card;
  }

  function renderInvalid(invalid) {
    const box = $('live-doc-workspace-corrections-invalid');
    if (!box) return;
    box.hidden = invalid.length === 0;
    if (!invalid.length) {
      box.replaceChildren();
      return;
    }
    const noun = invalid.length === 1 ? 'proposal file was' : 'proposal files were';
    const list = el('ul');
    for (const entry of invalid.slice(0, INVALID_PREVIEW_LIMIT)) {
      list.append(el('li', '', `${entry.file}: ${entry.reason}`));
    }
    if (invalid.length > INVALID_PREVIEW_LIMIT) {
      list.append(el('li', '', `… ${invalid.length - INVALID_PREVIEW_LIMIT} more`));
    }
    box.replaceChildren(
      el('div', '', `${invalid.length} ${noun} ignored (malformed, from another call, or a symlink).`),
      list,
    );
  }

  function renderCorrections() {
    const section = $('live-doc-workspace-corrections-section');
    const list = $('live-doc-workspace-corrections-list');
    const data = review.corrections;
    const items = data?.corrections || [];
    const invalid = data?.invalid || [];
    const visible = Boolean(
      data?.is_active && !data.is_restricted && !state.restricted && (items.length || invalid.length),
    );
    if (section) section.hidden = !visible;
    const errorBox = $('live-doc-workspace-corrections-error');
    if (!visible) {
      list?.replaceChildren();
      renderInvalid([]);
      if (errorBox) errorBox.hidden = true;
      return;
    }
    const pending = items.filter((item) => item.status === 'pending').length;
    const count = $('live-doc-workspace-corrections-count');
    if (count) count.textContent = pending ? `${pending} pending` : `${items.length} decided`;
    renderInvalid(invalid);
    if (errorBox) {
      errorBox.hidden = !review.error;
      errorBox.textContent = review.error || '';
    }
    list?.replaceChildren(...items.map(correctionCard));
  }

  async function copyArtifactPath(artifact, node) {
    try {
      await invoke('cmd_copy_path', { path: artifact.absolute_path });
      node.textContent = 'Copied';
    } catch {
      node.textContent = 'Copy failed';
    }
    setTimeout(() => {
      node.textContent = 'Copy path';
    }, FLASH_MS);
  }

  function artifactCard(artifact) {
    const card = el('div', 'live-doc-card live-doc-review-card');
    const name = el('div', 'live-doc-artifact-name', artifact.name);
    name.title = artifact.relative_path;
    card.append(name);
    const meta = el('div', 'live-doc-artifact-meta');
    const folder = artifact.relative_path.slice(0, -artifact.name.length).replace(/\/$/, '');
    if (folder) meta.append(el('span', '', `in ${folder}/`));
    meta.append(el('span', '', formatBytes(artifact.bytes)));
    if (artifact.is_wav) meta.append(el('span', 'live-doc-pill', '.wav'));
    const copy = button('Copy path', 'secondary', () => copyArtifactPath(artifact, copy), `Copy path of ${artifact.name}`);
    meta.append(copy);
    card.append(meta);
    return card;
  }

  function renderArtifacts() {
    const section = $('live-doc-workspace-artifacts-section');
    const list = $('live-doc-workspace-artifacts-list');
    const data = review.artifacts;
    const items = data?.artifacts || [];
    const visible = Boolean(data?.is_active && !data.is_restricted && !state.restricted && items.length);
    if (section) section.hidden = !visible;
    if (!visible) {
      list?.replaceChildren();
      return;
    }
    const count = $('live-doc-workspace-artifacts-count');
    if (count) count.textContent = items.length === 1 ? '1 file' : `${items.length} files`;
    list?.replaceChildren(...items.map(artifactCard));
  }

  /** Hide both review cards and drop their contents (stopped or restricted). */
  function resetReview() {
    review.corrections = null;
    review.artifacts = null;
    review.error = null;
    renderCorrections();
    renderArtifacts();
  }

  async function refreshCorrections() {
    if (!state.active || state.restricted) return resetReview();
    try {
      const data = await invoke('cmd_workspace_list_corrections');
      if (data?.session_id !== review.corrections?.session_id) review.error = null;
      review.corrections = data || null;
    } catch {
      // Periodic reconciliation retries; keep what is shown.
    }
    renderCorrections();
  }

  async function refreshArtifacts() {
    if (!state.active || state.restricted) return resetReview();
    try {
      review.artifacts = (await invoke('cmd_workspace_list_artifacts')) || null;
    } catch {
      // Periodic reconciliation retries; keep what is shown.
    }
    renderArtifacts();
  }

  function refreshReview() {
    return Promise.all([refreshCorrections(), refreshArtifacts()]);
  }

  async function decideCorrection(id, decision) {
    const sessionId = review.corrections?.session_id;
    if (!sessionId || review.deciding.has(id)) return;
    review.deciding.add(id);
    review.error = null;
    renderCorrections();
    try {
      await invoke('cmd_workspace_decide_correction', {
        request: { session_id: sessionId, id, decision },
      });
    } catch (err) {
      review.error = `Could not ${decision} this proposal: ${String(err)}`;
    } finally {
      review.deciding.delete(id);
    }
    await refreshCorrections();
  }

  function onInput() {
    if (state.conflict || !state.sessionId) return;
    if (isDirty()) {
      setPill('editing', 'Editing…');
      scheduleSave();
    }
  }

  function wire() {
    const ed = editor();
    ed?.addEventListener('input', onInput);
    ed?.addEventListener('blur', () => {
      if (isDirty()) scheduleSave(0);
    });
    $('live-doc-workspace-keep-mine')?.addEventListener('click', () => resolveConflict('keep_mine'));
    $('live-doc-workspace-use-file')?.addEventListener('click', () => resolveConflict('use_external'));
    $('live-doc-workspace-copy-cmd')?.addEventListener('click', () =>
      copyText(state.roomCommand || $('live-doc-workspace-cmd')?.textContent, 'Command'));
    $('live-doc-workspace-copy-path')?.addEventListener('click', () =>
      copyText(state.workspacePath, 'Path'));

    const listen = tauri().event?.listen;
    if (typeof listen === 'function') {
      Promise.resolve(listen('workspace:notes-changed', () => refreshNotes())).catch(() => {});
      Promise.resolve(listen('workspace:session-changed', () => refreshStatus())).catch(() => {});
      Promise.resolve(listen('workspace:corrections-changed', () => refreshCorrections())).catch(() => {});
      Promise.resolve(listen('workspace:artifacts-changed', () => refreshArtifacts())).catch(() => {});
    }
    void refreshStatus();
    // Fallback for missed OS events; cheap and failure-isolated.
    pollTimer = setInterval(() => {
      if (!state.saving) void refreshStatus();
    }, POLL_MS);
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', wire);
  } else {
    wire();
  }

  window.MinutesWorkspaceNotes = {
    refresh: refreshStatus,
    refreshReview,
    saveNow,
    state: () => ({ ...state, dirty: isDirty(), pollActive: Boolean(pollTimer) }),
  };
})();
