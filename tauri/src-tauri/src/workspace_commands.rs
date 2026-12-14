//! Desktop two-way live sync for the harness workspace (RFC 0009, Week 2).
//!
//! Minutes Desktop and any terminal harness (Codex, Claude Code, OpenCode,
//! custom agents) are peer editors of the same `live/notes.md`. This module
//! binds the docked Live Doc panel to that file:
//!
//! - status / read / save / conflict-resolve commands built on the
//!   `minutes_core::workspace` primitives (content hash, atomic write,
//!   deterministic 3-way merge, recovery snapshots);
//! - a failure-isolated directory watcher that emits `workspace:notes-changed`
//!   and `workspace:session-changed` (the frontend also reconciles
//!   periodically in case an OS event is missed);
//! - the desktop capture lifecycle hook that opens a session for meeting
//!   recordings and folds stop-time notes into post-call processing.
//!
//! Hard rules (shared with core):
//! - Workspace I/O never degrades or blocks recording or WAV preservation
//!   (RFC 0004). Every capture-facing entry point is infallible.
//! - Restricted sessions never get a workspace: no `live/`, no content, and
//!   no paths in any response.
//! - Nothing is silently clobbered: overlapping edits become an explicit
//!   conflict with recovery snapshots under `~/.minutes/recovery/<session>/`.

use chrono::Local;
use minutes_core::pid::CaptureMode;
use minutes_core::workspace::{
    content_hash, merge_with_current_notes, write_atomic, CaptureWorkspaceGuard, HarnessWorkspace,
    NotesReconciler, NotesSyncResult, SessionLifecycle, SessionMeta, SessionStart, LIVE_DIR,
    NOTES_FILE, SESSION_FILE, TRANSCRIPT_MD_FILE,
};
use minutes_core::Config;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tauri::Emitter;

/// Event emitted when `live/notes.md` may have changed on disk.
pub const NOTES_CHANGED_EVENT: &str = "workspace:notes-changed";
/// Event emitted when a workspace session opened, stopped, or rolled over.
pub const SESSION_CHANGED_EVENT: &str = "workspace:session-changed";
/// Harness launch command shown in the desktop workspace bar.
pub const ROOM_COMMAND: &str = "minutes room --agent codex";
/// Honest notice shown while a restricted session is active.
pub const RESTRICTED_NOTICE: &str = "Restricted session — harness workspace disabled";

/// How many times a save re-reads the file when a harness writes between the
/// read and the atomic replace. Narrows the race; does not claim locking.
const SAVE_ATTEMPTS: usize = 3;
const WATCH_DEBOUNCE: Duration = Duration::from_millis(150);
const WATCH_IDLE_TICK: Duration = Duration::from_secs(2);

/// Serializes desktop writes to `live/notes.md` within this process.
static NOTES_WRITE_LOCK: Mutex<()> = Mutex::new(());

// ── Responses ─────────────────────────────────────────────────────────────

/// Active workspace status for the desktop panel. Every content or path field
/// is `None` while restricted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WorkspaceStatus {
    /// True while a non-restricted session is published and capture is live.
    pub is_active: bool,
    /// True while a restricted / no-capture sensitive session is active.
    pub is_restricted: bool,
    /// Bound session id.
    pub session_id: Option<String>,
    /// Requested meeting title.
    pub title: Option<String>,
    /// Workspace root (to attach a harness).
    pub workspace_path: Option<String>,
    /// Absolute path of `live/notes.md`.
    pub notes_path: Option<String>,
    /// Absolute path of `live/transcript.md`.
    pub transcript_md_path: Option<String>,
    /// Current notes content.
    pub notes_content: Option<String>,
    /// SHA-256 of the current notes content.
    pub notes_hash: Option<String>,
    /// Session lifecycle (`active` / `stopped`).
    pub lifecycle: Option<String>,
    /// Command that attaches a harness to this workspace.
    pub room_command: Option<String>,
    /// User-facing notice (set while restricted).
    pub notice: Option<String>,
}

/// Contents of `live/notes.md` for one session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WorkspaceNotes {
    /// Session the notes belong to.
    pub session_id: Option<String>,
    /// Notes text (empty when absent).
    pub content: String,
    /// SHA-256 of `content`.
    pub hash: String,
    /// True when an active session's notes file exists.
    pub exists: bool,
}

/// Desktop save request: the editor buffer plus the revision it was based on.
#[derive(Debug, Clone, Deserialize)]
pub struct NotesSaveRequest {
    /// Session the buffer was loaded from.
    pub session_id: String,
    /// Hash of `base_content`.
    pub base_hash: String,
    /// Last content loaded from or written to disk.
    pub base_content: String,
    /// Current desktop buffer.
    pub local_content: String,
}

/// How the user resolved a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolution {
    /// Write the desktop version.
    KeepMine,
    /// Adopt the on-disk (harness/editor) version.
    UseExternal,
    /// Write a user-edited combination.
    SaveCustom,
}

/// Explicit conflict resolution request.
#[derive(Debug, Clone, Deserialize)]
pub struct ConflictResolveRequest {
    /// Session the conflict belongs to.
    pub session_id: String,
    /// Chosen resolution.
    pub resolution: ConflictResolution,
    /// Hash of the external version the user saw. If the file changed again
    /// since, the user is shown a fresh conflict instead of clobbering it.
    pub external_hash: String,
    /// Desktop version (used by `keep_mine`).
    #[serde(default)]
    pub local_content: Option<String>,
    /// Custom content (used by `save_custom`).
    #[serde(default)]
    pub custom_content: Option<String>,
}

/// Result of a save or conflict resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum NotesSaveResponse {
    /// The desktop buffer was written.
    Saved {
        /// Bound session.
        session_id: String,
        /// Content now on disk.
        content: String,
        /// Hash of `content`.
        hash: String,
    },
    /// Buffer and file already matched; nothing was written.
    Unchanged {
        /// Bound session.
        session_id: String,
        /// Content on disk.
        content: String,
        /// Hash of `content`.
        hash: String,
    },
    /// No local edits; the external version should be shown.
    Reloaded {
        /// Bound session.
        session_id: String,
        /// Content on disk.
        content: String,
        /// Hash of `content`.
        hash: String,
    },
    /// Disjoint edits were merged and written.
    Merged {
        /// Bound session.
        session_id: String,
        /// Merged content now on disk.
        content: String,
        /// Hash of `content`.
        hash: String,
    },
    /// Overlapping edits. Nothing was written; both sides are preserved.
    Conflict {
        /// Bound session.
        session_id: String,
        /// Desktop version.
        local_content: String,
        /// On-disk version.
        external_content: String,
        /// Hash of `external_content`.
        external_hash: String,
        /// Private recovery snapshot directory, when one was written.
        recovery_path: Option<String>,
    },
    /// The buffer belongs to a session that is no longer active (capture
    /// stopped or rolled over). Nothing was written to the new session; any
    /// unsaved desktop text was preserved privately.
    SessionChanged {
        /// The currently active session, if any.
        session_id: Option<String>,
        /// Private copy of the unsaved desktop buffer, when one was written.
        recovery_path: Option<String>,
    },
}

// ── Core logic (pure over a workspace; unit-tested) ───────────────────────

fn path_string(path: &Path) -> String {
    path.display().to_string()
}

fn active_meta(workspace: &HarnessWorkspace) -> Option<SessionMeta> {
    workspace
        .read_session_meta()
        .filter(|meta| meta.lifecycle == SessionLifecycle::Active)
}

fn lifecycle_label(lifecycle: SessionLifecycle) -> &'static str {
    match lifecycle {
        SessionLifecycle::Active => "active",
        SessionLifecycle::Stopped => "stopped",
    }
}

fn read_notes_file(workspace: &HarnessWorkspace) -> Option<String> {
    std::fs::read_to_string(workspace.path(NOTES_FILE)).ok()
}

/// Status for `workspace`. `capture_active` reflects whether a recording or
/// live transcript process currently holds its PID lock, so a `live/` left by
/// a crashed process is not presented as an active call.
pub fn workspace_status(workspace: &HarnessWorkspace, capture_active: bool) -> WorkspaceStatus {
    if workspace.restricted_now() {
        return WorkspaceStatus {
            is_restricted: true,
            notice: Some(RESTRICTED_NOTICE.to_string()),
            ..WorkspaceStatus::default()
        };
    }
    let workspace_path = Some(path_string(workspace.root()));
    let meta = match workspace.read_session_meta() {
        Some(meta) if capture_active => meta,
        _ => {
            return WorkspaceStatus {
                workspace_path,
                room_command: Some(ROOM_COMMAND.to_string()),
                ..WorkspaceStatus::default()
            };
        }
    };
    let is_active = meta.lifecycle == SessionLifecycle::Active;
    let notes = is_active.then(|| read_notes_file(workspace)).flatten();
    WorkspaceStatus {
        is_active,
        is_restricted: false,
        notes_hash: notes.as_deref().map(|text| content_hash(text.as_bytes())),
        notes_content: notes,
        session_id: Some(meta.session_id),
        title: meta.title,
        workspace_path,
        notes_path: Some(path_string(&workspace.path(NOTES_FILE))),
        transcript_md_path: Some(path_string(&workspace.path(TRANSCRIPT_MD_FILE))),
        lifecycle: Some(lifecycle_label(meta.lifecycle).to_string()),
        room_command: Some(ROOM_COMMAND.to_string()),
        notice: None,
    }
}

/// Read `live/notes.md` of the active, non-restricted session.
pub fn read_workspace_notes(workspace: &HarnessWorkspace) -> WorkspaceNotes {
    let empty = WorkspaceNotes {
        hash: content_hash(b""),
        ..WorkspaceNotes::default()
    };
    if workspace.restricted_now() {
        return empty;
    }
    let Some(meta) = active_meta(workspace) else {
        return empty;
    };
    match read_notes_file(workspace) {
        Some(content) => WorkspaceNotes {
            session_id: Some(meta.session_id),
            hash: content_hash(content.as_bytes()),
            content,
            exists: true,
        },
        None => WorkspaceNotes {
            session_id: Some(meta.session_id),
            ..empty
        },
    }
}

/// Write `files` into a fresh `<recovery>/<session>/<label>-<timestamp>/`
/// directory (private, outside the harness workspace). Best-effort.
fn write_recovery_snapshot(
    workspace: &HarnessWorkspace,
    session_id: &str,
    label: &str,
    files: &[(&str, &str)],
) -> Option<String> {
    let dir = workspace.recovery_dir(session_id).join(format!(
        "{label}-{}",
        Local::now().format("%Y%m%d-%H%M%S%3f")
    ));
    let result = create_private_dir(&dir).and_then(|()| {
        files.iter().try_for_each(|(name, text)| {
            write_atomic(&dir.join(name), text.as_bytes()).map_err(|error| error.to_string())
        })
    });
    match result {
        Ok(()) => Some(path_string(&dir)),
        Err(error) => {
            tracing::warn!(%error, "could not write notes recovery snapshot");
            None
        }
    }
}

/// Preserve an unsaved desktop buffer for a session that is no longer active.
fn preserve_orphaned_buffer(
    workspace: &HarnessWorkspace,
    session_id: &str,
    base: &str,
    local: &str,
) -> Option<String> {
    if local == base || local.trim().is_empty() {
        return None;
    }
    write_recovery_snapshot(
        workspace,
        session_id,
        "desktop-unsaved",
        &[("local.md", local)],
    )
}

fn create_private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// The active session must be `session_id`; otherwise report the rollover.
fn check_bound(workspace: &HarnessWorkspace, session_id: &str) -> Result<(), Option<String>> {
    match active_meta(workspace) {
        Some(meta) if meta.session_id == session_id => Ok(()),
        Some(meta) => Err(Some(meta.session_id)),
        None => Err(None),
    }
}

fn session_changed(
    workspace: &HarnessWorkspace,
    stale_session: &str,
    current: Option<String>,
    base: &str,
    local: &str,
) -> NotesSaveResponse {
    NotesSaveResponse::SessionChanged {
        session_id: current,
        recovery_path: preserve_orphaned_buffer(workspace, stale_session, base, local),
    }
}

/// Write `content` to the bound session's notes only if the file still has
/// `expected_hash` and the session is still `session_id`. Returns
/// `Ok(false)` when the file changed underneath (caller re-reconciles).
fn write_if_unchanged(
    workspace: &HarnessWorkspace,
    session_id: &str,
    expected_hash: &str,
    content: &str,
) -> Result<bool, String> {
    if check_bound(workspace, session_id).is_err() {
        return Ok(false);
    }
    let current = read_notes_file(workspace).unwrap_or_default();
    if content_hash(current.as_bytes()) != expected_hash {
        return Ok(false);
    }
    write_atomic(&workspace.path(NOTES_FILE), content.as_bytes())
        .map(|()| true)
        .map_err(|error| error.to_string())
}

/// Save the desktop buffer against its base revision: clean save, clean
/// reload, disjoint merge, or an honest conflict with recovery snapshots.
/// A stale `session_id` can never write into a newer session's notes.
pub fn save_workspace_notes(
    workspace: &HarnessWorkspace,
    request: &NotesSaveRequest,
) -> Result<NotesSaveResponse, String> {
    if workspace.restricted_now() {
        return Err(RESTRICTED_NOTICE.to_string());
    }
    if content_hash(request.base_content.as_bytes()) != request.base_hash {
        return Err("Notes base revision does not match its hash; reload the notes.".into());
    }
    let _write = NOTES_WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let session_id = request.session_id.as_str();
    let reconciler = NotesReconciler::new(workspace, session_id);
    for _ in 0..SAVE_ATTEMPTS {
        if let Err(current) = check_bound(workspace, session_id) {
            return Ok(session_changed(
                workspace,
                session_id,
                current,
                &request.base_content,
                &request.local_content,
            ));
        }
        let external = read_notes_file(workspace).unwrap_or_default();
        let external_hash = content_hash(external.as_bytes());
        let session_id_owned = session_id.to_string();
        let (content, merged) =
            match reconciler.reconcile(&request.base_content, &request.local_content, &external) {
                NotesSyncResult::Unchanged => {
                    return Ok(NotesSaveResponse::Unchanged {
                        session_id: session_id_owned,
                        content: external,
                        hash: external_hash,
                    });
                }
                NotesSyncResult::Reload { content } => {
                    return Ok(NotesSaveResponse::Reloaded {
                        session_id: session_id_owned,
                        hash: content_hash(content.as_bytes()),
                        content,
                    });
                }
                NotesSyncResult::Conflict {
                    local,
                    external,
                    recovery_dir,
                } => {
                    return Ok(NotesSaveResponse::Conflict {
                        session_id: session_id_owned,
                        external_hash: content_hash(external.as_bytes()),
                        local_content: local,
                        external_content: external,
                        recovery_path: recovery_dir.as_deref().map(path_string),
                    });
                }
                NotesSyncResult::Save { content } => (content, false),
                NotesSyncResult::Merged { content } => (content, true),
            };
        if write_if_unchanged(workspace, session_id, &external_hash, &content)? {
            let hash = content_hash(content.as_bytes());
            return Ok(if merged {
                NotesSaveResponse::Merged {
                    session_id: session_id_owned,
                    content,
                    hash,
                }
            } else {
                NotesSaveResponse::Saved {
                    session_id: session_id_owned,
                    content,
                    hash,
                }
            });
        }
        // The file (or session) changed between read and write: re-reconcile.
    }
    Err("Notes kept changing while saving; your edits are still in the editor.".into())
}

/// Apply an explicit user resolution of a conflict. If the file changed again
/// after the conflict was shown, a fresh conflict is returned instead.
pub fn resolve_workspace_conflict(
    workspace: &HarnessWorkspace,
    request: &ConflictResolveRequest,
) -> Result<NotesSaveResponse, String> {
    if workspace.restricted_now() {
        return Err(RESTRICTED_NOTICE.to_string());
    }
    let _write = NOTES_WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let session_id = request.session_id.as_str();
    let mine = request.local_content.clone().unwrap_or_default();
    if let Err(current) = check_bound(workspace, session_id) {
        return Ok(session_changed(workspace, session_id, current, "", &mine));
    }
    let external = read_notes_file(workspace).unwrap_or_default();
    let external_hash = content_hash(external.as_bytes());
    let content = match request.resolution {
        ConflictResolution::UseExternal => {
            return Ok(NotesSaveResponse::Reloaded {
                session_id: session_id.to_string(),
                content: external,
                hash: external_hash,
            });
        }
        ConflictResolution::KeepMine => request
            .local_content
            .clone()
            .ok_or("keep_mine requires local_content")?,
        ConflictResolution::SaveCustom => request
            .custom_content
            .clone()
            .ok_or("save_custom requires custom_content")?,
    };
    if external_hash != request.external_hash {
        // Someone wrote again after the conflict was shown: never clobber
        // that unseen edit. Re-present it with a fresh recovery snapshot.
        let recovery_path = write_recovery_snapshot(
            workspace,
            session_id,
            "conflict-resolve",
            &[("local.md", &content), ("external.md", &external)],
        );
        return Ok(NotesSaveResponse::Conflict {
            session_id: session_id.to_string(),
            local_content: content,
            external_content: external,
            external_hash,
            recovery_path,
        });
    }
    if !write_if_unchanged(workspace, session_id, &external_hash, &content)? {
        return Err("Notes changed while resolving; try again.".into());
    }
    Ok(NotesSaveResponse::Saved {
        session_id: session_id.to_string(),
        hash: content_hash(content.as_bytes()),
        content,
    })
}

// ── Tauri commands ────────────────────────────────────────────────────────

fn desktop_workspace() -> HarnessWorkspace {
    HarnessWorkspace::for_config(&Config::load())
}

fn capture_is_active() -> bool {
    minutes_core::pid::inspect_pid_file(&minutes_core::pid::pid_path()).is_active()
        || minutes_core::pid::inspect_pid_file(&minutes_core::pid::live_transcript_pid_path())
            .is_active()
}

/// Active harness workspace status for the docked Live Doc panel.
#[tauri::command]
pub fn cmd_workspace_status() -> WorkspaceStatus {
    workspace_status(&desktop_workspace(), capture_is_active())
}

/// Read `live/notes.md` of the active session.
#[tauri::command]
pub fn cmd_workspace_read_notes() -> WorkspaceNotes {
    read_workspace_notes(&desktop_workspace())
}

/// Save the desktop notes buffer (reconciled against external edits).
#[tauri::command]
pub fn cmd_workspace_save_notes(request: NotesSaveRequest) -> Result<NotesSaveResponse, String> {
    save_workspace_notes(&desktop_workspace(), &request)
}

/// Resolve a notes conflict explicitly (`keep_mine`, `use_external`, `save_custom`).
#[tauri::command]
pub fn cmd_workspace_resolve_conflict(
    request: ConflictResolveRequest,
) -> Result<NotesSaveResponse, String> {
    resolve_workspace_conflict(&desktop_workspace(), &request)
}

// ── Desktop capture lifecycle ─────────────────────────────────────────────

/// Desktop owner of a meeting capture's workspace session.
///
/// Opening, finishing, and dropping never fail or block capture. Only
/// `CaptureMode::Meeting` opens a session (same rule as the CLI); restricted
/// sessions are refused inside [`CaptureWorkspaceGuard`].
pub(crate) struct DesktopCaptureWorkspace {
    guard: Option<CaptureWorkspaceGuard>,
    notes: Option<String>,
    app: tauri::AppHandle,
}

impl DesktopCaptureWorkspace {
    /// Open the workspace session for a desktop capture. Call before the
    /// live transcript writer starts so finalized lines are mirrored.
    pub(crate) fn begin(
        app: &tauri::AppHandle,
        config: &Config,
        mode: CaptureMode,
        session_id: Option<String>,
        title: Option<String>,
    ) -> Self {
        let guard = (mode == CaptureMode::Meeting).then(|| {
            CaptureWorkspaceGuard::begin(
                config,
                SessionStart {
                    session_id,
                    title,
                    language: config.transcription.language.clone(),
                    context: minutes_core::notes::read_context(),
                    ..SessionStart::new(mode)
                },
            )
        });
        if guard.as_ref().and_then(|g| g.session_id()).is_some() {
            let _ = app.emit(SESSION_CHANGED_EVENT, ());
        }
        Self {
            guard,
            notes: None,
            app: app.clone(),
        }
    }

    /// Finish the session as soon as capture stops: snapshot `live/notes.md`
    /// privately and archive `live/` out of the harness workspace. Idempotent.
    pub(crate) fn finish(&mut self) {
        let Some(guard) = self.guard.take() else {
            return;
        };
        let had_session = guard.session_id().is_some();
        // Notes plus the preserved-artifact list and human-confirmed speakers.
        self.notes = guard
            .finish()
            .and_then(|snapshot| snapshot.processing_notes());
        if had_session {
            let _ = self.app.emit(SESSION_CHANGED_EVENT, ());
        }
    }

    /// Stop-time notes for post-call processing: `current-notes.md` merged
    /// with the session's `live/notes.md` snapshot. Finishes the session if
    /// it is still open.
    pub(crate) fn stop_user_notes(&mut self) -> Option<String> {
        self.finish();
        merge_with_current_notes(minutes_core::notes::read_notes(), self.notes.as_deref())
    }
}

impl Drop for DesktopCaptureWorkspace {
    fn drop(&mut self) {
        // Error/discard paths: still archive `live/` and notify the panel.
        self.finish();
    }
}

// ── Watcher ───────────────────────────────────────────────────────────────

/// What a batch of filesystem events touched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkspaceChange {
    /// `live/notes.md` (or an editor temp/backup of it) changed.
    pub notes: bool,
    /// The session opened, stopped, or `live/` itself moved.
    pub session: bool,
}

impl WorkspaceChange {
    fn any(self) -> bool {
        self.notes || self.session
    }

    fn absorb(&mut self, other: WorkspaceChange) {
        self.notes |= other.notes;
        self.session |= other.session;
    }
}

/// Classify event paths relative to the workspace `root`. Editors and
/// harnesses save by writing a sibling temp file and renaming it over
/// `notes.md`, so any `live/` entry whose name mentions `notes.md` counts.
pub fn classify_workspace_paths(root: &Path, paths: &[PathBuf]) -> WorkspaceChange {
    let live = root.join(LIVE_DIR);
    let session_file = root.join(SESSION_FILE);
    let mut change = WorkspaceChange::default();
    for path in paths {
        if path == &live || path == &session_file {
            change.session = true;
            continue;
        }
        if path.parent() != Some(live.as_path()) {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if name.contains("notes.md") {
            change.notes = true;
        } else if name.contains("session.json") {
            change.session = true;
        }
    }
    change
}

fn is_content_event(kind: &notify::EventKind) -> bool {
    !matches!(
        kind,
        notify::EventKind::Access(_)
            | notify::EventKind::Modify(notify::event::ModifyKind::Metadata(_))
    )
}

fn classify_event(root: &Path, event: &notify::Result<notify::Event>) -> WorkspaceChange {
    match event {
        Ok(event) if is_content_event(&event.kind) => classify_workspace_paths(root, &event.paths),
        Ok(_) => WorkspaceChange::default(),
        Err(error) => {
            tracing::debug!(%error, "workspace watcher event error");
            WorkspaceChange::default()
        }
    }
}

/// Watch the workspace root recursively (so atomic save-and-rename of
/// `live/notes.md` and the creation/archival of `live/` are both seen) and
/// emit debounced change events. Runs on its own thread; every error is
/// logged and ignored, never touching capture.
pub(crate) fn spawn_workspace_watcher(app: &tauri::AppHandle) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("workspace-watcher".into())
        .spawn(move || {
            use notify::{RecursiveMode, Watcher};
            let root = HarnessWorkspace::default_root();
            let (tx, rx) = std::sync::mpsc::channel();
            let mut watcher = match notify::recommended_watcher(move |event| {
                let _ = tx.send(event);
            }) {
                Ok(watcher) => watcher,
                Err(error) => {
                    tracing::warn!(%error, "workspace watcher unavailable; frontend polling covers sync");
                    return;
                }
            };
            let mut watching = false;
            loop {
                // The root appears on the first capture; inotify watches also
                // die if it is removed. Re-attach whenever needed.
                if !watching && root.is_dir() {
                    match watcher.watch(&root, RecursiveMode::Recursive) {
                        Ok(()) => {
                            watching = true;
                            let _ = app.emit(SESSION_CHANGED_EVENT, ());
                        }
                        Err(error) => {
                            tracing::debug!(%error, "workspace watcher could not attach yet");
                        }
                    }
                } else if watching && !root.is_dir() {
                    let _ = watcher.unwatch(&root);
                    watching = false;
                    let _ = app.emit(SESSION_CHANGED_EVENT, ());
                }
                let first = match rx.recv_timeout(WATCH_IDLE_TICK) {
                    Ok(event) => event,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let mut change = classify_event(&root, &first);
                if !change.any() {
                    continue;
                }
                // Coalesce the burst a single save produces (write, rename,
                // chmod) into one emit per kind.
                while let Ok(event) = rx.recv_timeout(WATCH_DEBOUNCE) {
                    change.absorb(classify_event(&root, &event));
                }
                if change.session {
                    let _ = app.emit(SESSION_CHANGED_EVENT, ());
                }
                if change.notes {
                    let _ = app.emit(NOTES_CHANGED_EVENT, ());
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not start workspace watcher; frontend polling covers sync");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use minutes_core::workspace::{SessionPrivacy, TeardownReason};
    use tempfile::TempDir;

    struct Fixture {
        _dir: TempDir,
        workspace: HarnessWorkspace,
    }

    fn fixture() -> Fixture {
        fixture_with_probe(|| false)
    }

    fn fixture_with_probe(probe: fn() -> bool) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let workspace = HarnessWorkspace::new(
            dir.path().join("workspace"),
            dir.path().join("meetings"),
            dir.path().join("private"),
        )
        .with_restriction_probe(probe);
        Fixture {
            _dir: dir,
            workspace,
        }
    }

    fn open_session(workspace: &HarnessWorkspace, id: &str) {
        workspace
            .begin_session(SessionStart {
                session_id: Some(id.into()),
                title: Some("Design review".into()),
                ..SessionStart::new(CaptureMode::Meeting)
            })
            .unwrap();
    }

    /// Simulates a harness/editor save: write a sibling temp file, rename it over.
    fn external_atomic_replace(workspace: &HarnessWorkspace, content: &str) {
        let target = workspace.path(NOTES_FILE);
        let tmp = target.with_file_name(".notes.md.harness.tmp");
        std::fs::write(&tmp, content).unwrap();
        std::fs::rename(&tmp, &target).unwrap();
    }

    fn on_disk(workspace: &HarnessWorkspace) -> String {
        std::fs::read_to_string(workspace.path(NOTES_FILE)).unwrap()
    }

    fn save(
        workspace: &HarnessWorkspace,
        session: &str,
        base: &str,
        local: &str,
    ) -> NotesSaveResponse {
        save_workspace_notes(
            workspace,
            &NotesSaveRequest {
                session_id: session.into(),
                base_hash: content_hash(base.as_bytes()),
                base_content: base.into(),
                local_content: local.into(),
            },
        )
        .unwrap()
    }

    const BASE: &str =
        "# Notes\n\n## Risks\n- none yet\n\n## Decisions\n- pending\n\n## Follow-ups\n- tbd\n";

    #[test]
    fn status_inactive_without_session_still_offers_room_command() {
        let f = fixture();
        let status = workspace_status(&f.workspace, false);
        assert!(!status.is_active);
        assert!(!status.is_restricted);
        assert!(status.session_id.is_none());
        assert!(status.notes_content.is_none());
        assert_eq!(status.room_command.as_deref(), Some(ROOM_COMMAND));
        assert!(status.workspace_path.is_some());
    }

    #[test]
    fn status_active_reports_paths_content_and_hash() {
        let f = fixture();
        open_session(&f.workspace, "s-active");
        let status = workspace_status(&f.workspace, true);
        assert!(status.is_active);
        assert!(!status.is_restricted);
        assert_eq!(status.session_id.as_deref(), Some("s-active"));
        assert_eq!(status.title.as_deref(), Some("Design review"));
        assert_eq!(status.lifecycle.as_deref(), Some("active"));
        let content = status.notes_content.clone().unwrap();
        assert_eq!(status.notes_hash, Some(content_hash(content.as_bytes())));
        assert!(status.notes_path.unwrap().ends_with("notes.md"));
        assert!(status
            .transcript_md_path
            .unwrap()
            .ends_with("transcript.md"));
    }

    #[test]
    fn status_ignores_stale_live_dir_when_no_capture_holds_the_lock() {
        let f = fixture();
        open_session(&f.workspace, "s-stale");
        let status = workspace_status(&f.workspace, false);
        assert!(!status.is_active);
        assert!(status.session_id.is_none());
        assert!(status.notes_content.is_none());
    }

    #[test]
    fn status_restricted_never_leaks_content_or_paths() {
        let open = fixture();
        open_session(&open.workspace, "s-leak");
        // Same directories, but a restricted session became active.
        let restricted = HarnessWorkspace::new(
            open.workspace.root().to_path_buf(),
            open._dir.path().join("meetings"),
            open._dir.path().join("private"),
        )
        .with_restriction_probe(|| true);
        let status = workspace_status(&restricted, true);
        assert!(status.is_restricted);
        assert!(!status.is_active);
        assert_eq!(status.notice.as_deref(), Some(RESTRICTED_NOTICE));
        assert_eq!(
            status,
            WorkspaceStatus {
                is_restricted: true,
                notice: Some(RESTRICTED_NOTICE.into()),
                ..WorkspaceStatus::default()
            }
        );
        let notes = read_workspace_notes(&restricted);
        assert!(!notes.exists);
        assert!(notes.content.is_empty());
        assert!(notes.session_id.is_none());
        assert!(save_workspace_notes(
            &restricted,
            &NotesSaveRequest {
                session_id: "s-leak".into(),
                base_hash: content_hash(b""),
                base_content: String::new(),
                local_content: "secret".into(),
            }
        )
        .is_err());
    }

    #[test]
    fn restricted_capture_never_creates_live_dir() {
        let f = fixture();
        let guard = CaptureWorkspaceGuard::begin_in(
            f.workspace.clone(),
            SessionStart {
                privacy: SessionPrivacy {
                    capture_policy: Some(minutes_core::markdown::CapturePolicy::None),
                    sensitivity: None,
                },
                ..SessionStart::new(CaptureMode::Meeting)
            },
        );
        assert!(guard.session_id().is_none());
        assert!(!f.workspace.live_dir().exists());
        assert!(!f.workspace.root().join("AGENTS.md").exists());
        assert!(!workspace_status(&f.workspace, true).is_active);
    }

    #[test]
    fn read_notes_reports_session_content_and_hash() {
        let f = fixture();
        assert!(!read_workspace_notes(&f.workspace).exists);
        open_session(&f.workspace, "s-read");
        let notes = read_workspace_notes(&f.workspace);
        assert!(notes.exists);
        assert_eq!(notes.session_id.as_deref(), Some("s-read"));
        assert_eq!(notes.hash, content_hash(notes.content.as_bytes()));
    }

    #[test]
    fn clean_save_writes_atomically_and_returns_new_hash() {
        let f = fixture();
        open_session(&f.workspace, "s1");
        external_atomic_replace(&f.workspace, BASE);
        let local = BASE.replace("- none yet", "- vendor lock-in");
        match save(&f.workspace, "s1", BASE, &local) {
            NotesSaveResponse::Saved { content, hash, .. } => {
                assert_eq!(content, local);
                assert_eq!(hash, content_hash(local.as_bytes()));
            }
            other => panic!("expected saved, got {other:?}"),
        }
        assert_eq!(on_disk(&f.workspace), local);
        // No temp files left behind next to notes.md.
        let stray: Vec<_> = std::fs::read_dir(f.workspace.live_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(stray.is_empty());
    }

    #[test]
    fn unchanged_buffer_is_a_noop() {
        let f = fixture();
        open_session(&f.workspace, "s1");
        external_atomic_replace(&f.workspace, BASE);
        assert!(matches!(
            save(&f.workspace, "s1", BASE, BASE),
            NotesSaveResponse::Unchanged { .. }
        ));
    }

    #[test]
    fn external_atomic_replacement_reloads_when_desktop_is_clean() {
        let f = fixture();
        open_session(&f.workspace, "s1");
        external_atomic_replace(&f.workspace, BASE);
        let harness = format!("{BASE}\n## Codex\n- proposed fix: retry with backoff\n");
        external_atomic_replace(&f.workspace, &harness);
        match save(&f.workspace, "s1", BASE, BASE) {
            NotesSaveResponse::Reloaded { content, hash, .. } => {
                assert_eq!(content, harness);
                assert_eq!(hash, content_hash(harness.as_bytes()));
            }
            other => panic!("expected reloaded, got {other:?}"),
        }
        assert_eq!(on_disk(&f.workspace), harness, "reload never writes");
        assert_eq!(read_workspace_notes(&f.workspace).content, harness);
    }

    #[test]
    fn disjoint_edits_merge_and_write() {
        let f = fixture();
        open_session(&f.workspace, "s1");
        external_atomic_replace(&f.workspace, BASE);
        let harness = BASE.replace("- tbd", "- Codex: open PR for retry fix");
        external_atomic_replace(&f.workspace, &harness);
        let local = BASE.replace("- none yet", "- rate limits");
        let expected = BASE
            .replace("- none yet", "- rate limits")
            .replace("- tbd", "- Codex: open PR for retry fix");
        match save(&f.workspace, "s1", BASE, &local) {
            NotesSaveResponse::Merged { content, hash, .. } => {
                assert_eq!(content, expected);
                assert_eq!(hash, content_hash(expected.as_bytes()));
            }
            other => panic!("expected merged, got {other:?}"),
        }
        assert_eq!(on_disk(&f.workspace), expected);
    }

    fn make_conflict(f: &Fixture) -> (String, String, String, Option<String>) {
        open_session(&f.workspace, "s1");
        external_atomic_replace(&f.workspace, BASE);
        let harness = BASE.replace("- pending", "- ship Friday (Claude)");
        external_atomic_replace(&f.workspace, &harness);
        let local = BASE.replace("- pending", "- ship Monday (me)");
        match save(&f.workspace, "s1", BASE, &local) {
            NotesSaveResponse::Conflict {
                local_content,
                external_content,
                external_hash,
                recovery_path,
                ..
            } => {
                assert_eq!(local_content, local);
                assert_eq!(external_content, harness);
                assert_eq!(external_hash, content_hash(harness.as_bytes()));
                (local, harness, external_hash, recovery_path)
            }
            other => panic!("expected conflict, got {other:?}"),
        }
    }

    #[test]
    fn overlapping_edits_conflict_without_clobbering_and_snapshot_both() {
        let f = fixture();
        let (local, harness, _, recovery) = make_conflict(&f);
        assert_eq!(on_disk(&f.workspace), harness, "external edit untouched");
        let recovery = PathBuf::from(recovery.expect("recovery snapshot"));
        assert!(recovery.starts_with(f.workspace.recovery_dir("s1")));
        assert!(
            !recovery.starts_with(f.workspace.root()),
            "recovery stays private"
        );
        assert_eq!(
            std::fs::read_to_string(recovery.join("base.md")).unwrap(),
            BASE
        );
        assert_eq!(
            std::fs::read_to_string(recovery.join("local.md")).unwrap(),
            local
        );
        assert_eq!(
            std::fs::read_to_string(recovery.join("external.md")).unwrap(),
            harness
        );
    }

    fn resolve(
        f: &Fixture,
        resolution: ConflictResolution,
        external_hash: &str,
        local: Option<&str>,
        custom: Option<&str>,
    ) -> NotesSaveResponse {
        resolve_workspace_conflict(
            &f.workspace,
            &ConflictResolveRequest {
                session_id: "s1".into(),
                resolution,
                external_hash: external_hash.into(),
                local_content: local.map(str::to_string),
                custom_content: custom.map(str::to_string),
            },
        )
        .unwrap()
    }

    #[test]
    fn keep_mine_writes_local_version() {
        let f = fixture();
        let (local, _, external_hash, _) = make_conflict(&f);
        match resolve(
            &f,
            ConflictResolution::KeepMine,
            &external_hash,
            Some(&local),
            None,
        ) {
            NotesSaveResponse::Saved { content, hash, .. } => {
                assert_eq!(content, local);
                assert_eq!(hash, content_hash(local.as_bytes()));
            }
            other => panic!("expected saved, got {other:?}"),
        }
        assert_eq!(on_disk(&f.workspace), local);
    }

    #[test]
    fn use_external_adopts_file_version_without_writing() {
        let f = fixture();
        let (local, harness, external_hash, _) = make_conflict(&f);
        match resolve(
            &f,
            ConflictResolution::UseExternal,
            &external_hash,
            Some(&local),
            None,
        ) {
            NotesSaveResponse::Reloaded { content, hash, .. } => {
                assert_eq!(content, harness);
                assert_eq!(hash, external_hash);
            }
            other => panic!("expected reloaded, got {other:?}"),
        }
        assert_eq!(on_disk(&f.workspace), harness);
    }

    #[test]
    fn save_custom_writes_combined_text() {
        let f = fixture();
        let (_, _, external_hash, _) = make_conflict(&f);
        let custom = BASE.replace("- pending", "- ship Friday, demo Monday");
        assert!(matches!(
            resolve(
                &f,
                ConflictResolution::SaveCustom,
                &external_hash,
                None,
                Some(&custom)
            ),
            NotesSaveResponse::Saved { .. }
        ));
        assert_eq!(on_disk(&f.workspace), custom);
    }

    #[test]
    fn keep_mine_never_clobbers_a_newer_unseen_external_edit() {
        let f = fixture();
        let (local, _, external_hash, _) = make_conflict(&f);
        let newer = format!("{BASE}\n## Claude\n- another edit after the conflict\n");
        external_atomic_replace(&f.workspace, &newer);
        match resolve(
            &f,
            ConflictResolution::KeepMine,
            &external_hash,
            Some(&local),
            None,
        ) {
            NotesSaveResponse::Conflict {
                external_content,
                external_hash: fresh,
                recovery_path,
                ..
            } => {
                assert_eq!(external_content, newer);
                assert_eq!(fresh, content_hash(newer.as_bytes()));
                assert!(recovery_path.is_some());
            }
            other => panic!("expected fresh conflict, got {other:?}"),
        }
        assert_eq!(on_disk(&f.workspace), newer);
    }

    #[test]
    fn stale_session_cannot_overwrite_new_session_notes() {
        let f = fixture();
        open_session(&f.workspace, "old");
        external_atomic_replace(&f.workspace, BASE);
        // Capture rolls over: old session stops, a new one opens.
        f.workspace.finish_session("old").unwrap();
        open_session(&f.workspace, "new");
        let fresh = on_disk(&f.workspace);
        let local = BASE.replace("- tbd", "- typed during rollover");
        match save(&f.workspace, "old", BASE, &local) {
            NotesSaveResponse::SessionChanged {
                session_id,
                recovery_path,
            } => {
                assert_eq!(session_id.as_deref(), Some("new"));
                let dir = PathBuf::from(recovery_path.expect("unsaved buffer preserved"));
                assert!(dir.starts_with(f.workspace.recovery_dir("old")));
                assert_eq!(
                    std::fs::read_to_string(dir.join("local.md")).unwrap(),
                    local
                );
            }
            other => panic!("expected session_changed, got {other:?}"),
        }
        assert_eq!(on_disk(&f.workspace), fresh, "new session notes untouched");
        // Conflict resolution is bound to the session too.
        let resolved = resolve_workspace_conflict(
            &f.workspace,
            &ConflictResolveRequest {
                session_id: "old".into(),
                resolution: ConflictResolution::KeepMine,
                external_hash: content_hash(fresh.as_bytes()),
                local_content: Some(local),
                custom_content: None,
            },
        )
        .unwrap();
        assert!(matches!(resolved, NotesSaveResponse::SessionChanged { .. }));
        assert_eq!(on_disk(&f.workspace), fresh);
    }

    #[test]
    fn save_after_stop_reports_session_changed_and_never_recreates_live() {
        let f = fixture();
        open_session(&f.workspace, "s1");
        external_atomic_replace(&f.workspace, BASE);
        f.workspace.teardown_live(TeardownReason::Stopped).unwrap();
        let response = save(&f.workspace, "s1", BASE, BASE);
        assert_eq!(
            response,
            NotesSaveResponse::SessionChanged {
                session_id: None,
                recovery_path: None,
            }
        );
        assert!(!f.workspace.live_dir().exists());
    }

    #[test]
    fn mismatched_base_hash_is_rejected() {
        let f = fixture();
        open_session(&f.workspace, "s1");
        let result = save_workspace_notes(
            &f.workspace,
            &NotesSaveRequest {
                session_id: "s1".into(),
                base_hash: "not-a-hash".into(),
                base_content: BASE.into(),
                local_content: "x".into(),
            },
        );
        assert!(result.is_err());
    }

    #[test]
    fn save_response_serializes_with_outcome_tag() {
        let json = serde_json::to_value(NotesSaveResponse::Merged {
            session_id: "s".into(),
            content: "c".into(),
            hash: "h".into(),
        })
        .unwrap();
        assert_eq!(json["outcome"], "merged");
        assert_eq!(json["session_id"], "s");
        let json = serde_json::to_value(NotesSaveResponse::SessionChanged {
            session_id: None,
            recovery_path: None,
        })
        .unwrap();
        assert_eq!(json["outcome"], "session_changed");
        let resolution: ConflictResolution = serde_json::from_str("\"keep_mine\"").unwrap();
        assert_eq!(resolution, ConflictResolution::KeepMine);
    }

    #[test]
    fn watcher_classifies_atomic_saves_and_session_changes() {
        let root = PathBuf::from("/ws");
        let live = root.join("live");
        let notes = |paths: &[PathBuf]| classify_workspace_paths(&root, paths);
        assert_eq!(
            notes(&[live.join(".notes.md.1234.0.tmp"), live.join("notes.md")]),
            WorkspaceChange {
                notes: true,
                session: false
            }
        );
        assert!(notes(&[live.join("session.json")]).session);
        assert!(notes(&[live.join(".session.json.1.2.tmp")]).session);
        assert!(notes(std::slice::from_ref(&live)).session);
        assert!(!notes(&[live.join("transcript.md")]).any());
        assert!(!notes(&[live.join("transcript.jsonl")]).any());
        assert!(!notes(&[live.join("speakers.yaml")]).any());
        assert!(!notes(&[root.join("AGENTS.md")]).any());
        assert!(!notes(&[root.join("skills").join("notes.md")]).any());
    }
}
