/* Harness workspace notes (RFC 0009): two-way live sync between the docked
 * Live Doc panel and live/notes.md, the file terminal harnesses (Codex,
 * Claude Code, ...) edit during a call.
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
    saveNow,
    state: () => ({ ...state, dirty: isDirty(), pollActive: Boolean(pollTimer) }),
  };
})();
