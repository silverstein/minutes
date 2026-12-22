//! Recall tab metadata and Claude hook protocol. Optional consumers never block capture.
use minutes_core::assistant_workspace::AssistantWorkspace;
use serde::{Deserialize, Serialize};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use tauri::{Emitter, Manager};

pub const LIMIT: usize = 4;
const MANIFEST: &str = "recall-tabs.json";
const STATE: &str = ".recall-state.json";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Working,
    Waiting,
    #[default]
    Done,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tab {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub phase: Option<String>,
    pub meeting_path: Option<String>,
    pub claude_session_id: Option<String>,
    #[serde(default)]
    // Advisory hook hint: cross-project resume can report a nonexistent root
    // path. Always use transcript_available's tab/root fallbacks to validate it.
    pub claude_transcript_path: Option<PathBuf>,
    #[serde(default)]
    pub herdr_terminal: Option<String>,
    #[serde(default)]
    pub handed_off_at: Option<String>,
    #[serde(default, skip_deserializing)]
    pub process_exited: bool,
    #[serde(default)]
    pub shell: bool,
    #[serde(default)]
    pub claude_active: bool,
    #[serde(default)]
    pub capture_session_id: Option<String>,
    #[serde(default)]
    pub capture_job_id: Option<String>,
    #[serde(default)]
    pub capture_complete: bool,
    #[serde(default)]
    pub status: Status,
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TabStore {
    pub tabs: Vec<Tab>,
    pub active: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_live_id: Option<String>,
    #[serde(skip)]
    loaded: bool,
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 80 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub fn workspace_at(root: &Path, id: &str) -> Result<PathBuf, String> {
    if !valid_id(id) {
        return Err("Invalid Recall tab ID".into());
    }
    Ok(root.join("tabs").join(id))
}

pub fn workspace(id: &str) -> Result<PathBuf, String> {
    workspace_at(&crate::context::workspace_dir(), id)
}

pub const TAB_ENV: &str = "MINUTES_RECALL_TAB";

/// Shells also start at the root so a manually launched Claude shares history.
/// Other agents still discover their instructions from the tab's AGENTS.md.
pub(crate) fn launch_directory(root: &Path, workspace: &Path, agent: &str) -> PathBuf {
    if crate::commands::command_is_claude(agent) || crate::commands::is_shell_command(agent) {
        root.to_path_buf()
    } else {
        workspace.to_path_buf()
    }
}

fn hook_workspace(root: &Path, tab_id: Option<&str>) -> Option<PathBuf> {
    let dir = workspace_at(root, tab_id?).ok()?;
    // Reject absent tabs and symlink escapes before reading context or writing status.
    if !root.join(".recall-root").is_file()
        || [&root.join("tabs"), &dir, &dir.join(".recall-tab")]
            .iter()
            .any(|path| !fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink()))
        || !dir.join(".recall-tab").is_file()
    {
        return None;
    }
    Some(dir)
}

pub(crate) fn private_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("Missing parent")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    // Each writer owns its own file; hook process IDs keep staging names disjoint.
    let temp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    let mut file = options.open(&temp).map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    drop(file);
    fs::rename(temp, path).map_err(|e| e.to_string())
}

/// Bound optional consumer state reads even if a managed file was overwritten.
fn read_small(path: &Path) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(65_537)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 65_536 {
        return Err("Recall state file is too large".into());
    }
    Ok(bytes)
}

/// Locate legacy conversation metadata by filename, without reading transcripts.
fn legacy_session(root: &Path, home: &Path) -> Option<String> {
    let key: String = root
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    fs::read_dir(home.join(".claude/projects").join(key))
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let id = path.file_stem()?.to_str()?.to_string();
            if path.extension()?.to_str()? != "jsonl" || !valid_id(&id) {
                return None;
            }
            Some((entry.metadata().ok()?.modified().ok()?, id))
        })
        .max_by_key(|(time, _)| *time)
        .map(|(_, id)| id)
}

impl TabStore {
    pub fn ensure(&mut self, root: &Path) -> Result<(), String> {
        self.ensure_for(root, AssistantWorkspace::current())
    }

    fn ensure_for(&mut self, root: &Path, identity: AssistantWorkspace) -> Result<(), String> {
        if self.loaded {
            return Ok(());
        }
        if root.join(MANIFEST).exists() {
            *self = serde_json::from_slice(&read_small(&root.join(MANIFEST))?)
                .map_err(|e| format!("Recall tabs could not be restored: {e}"))?;
            let unique: std::collections::HashSet<_> = self.tabs.iter().map(|t| &t.id).collect();
            if self.tabs.len() > LIMIT
                || unique.len() != self.tabs.len()
                || self.tabs.iter().any(|t| !valid_id(&t.id))
            {
                return Err("Invalid saved Recall tabs".into());
            }
        } else {
            let legacy = match identity {
                AssistantWorkspace::Production => {
                    dirs::home_dir().and_then(|home| legacy_session(root, &home))
                }
                AssistantWorkspace::Dev => None,
            };
            if identity == AssistantWorkspace::Production
                && (root.join("CLAUDE.md").exists() || legacy.is_some())
            {
                let dir = workspace_at(root, "assistant")?;
                fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                for name in [
                    "CURRENT_MEETING.md",
                    "CURRENT_ARTIFACT.md",
                    "ASSISTANT_CONTEXT.md",
                    "CLAUDE.md",
                    "AGENTS.md",
                ] {
                    if root.join(name).is_file() && !dir.join(name).exists() {
                        fs::copy(root.join(name), dir.join(name)).map_err(|e| e.to_string())?;
                    }
                }
                self.tabs.push(Tab {
                    id: "assistant".into(),
                    title: "Chat".into(),
                    phase: None,
                    meeting_path: fs::read(
                        root.parent().unwrap_or(root).join("recall-workspace.json"),
                    )
                    .ok()
                    .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
                    .and_then(|value| {
                        value["currentMeetingPath"]
                            .as_str()
                            .or_else(|| value["current_meeting_path"].as_str())
                            .map(str::to_string)
                    }),
                    claude_session_id: legacy,
                    claude_transcript_path: None,
                    herdr_terminal: None,
                    handed_off_at: None,
                    process_exited: false,
                    shell: false,
                    claude_active: false,
                    capture_session_id: None,
                    capture_job_id: None,
                    capture_complete: false,
                    status: Status::Done,
                    live: false,
                    note: None,
                });
                if let Some(tab) = self.tabs.last_mut() {
                    if let Some(path) = &tab.meeting_path {
                        tab.title = Path::new(path)
                            .file_stem()
                            .and_then(|p| p.to_str())
                            .unwrap_or("Chat")
                            .replace('-', " ");
                    }
                }
                self.active = Some("assistant".into());
            }
            for name in [
                "CURRENT_MEETING.md",
                "CURRENT_ARTIFACT.md",
                "ASSISTANT_CONTEXT.md",
            ] {
                let _ = fs::remove_file(root.join(name));
            }
            self.save(root)?;
        }
        // Refresh neutral parent instructions on upgrade, too. Focus is supplied
        // only by a resolved tab hook (Claude) or the per-tab cwd (other agents).
        for name in crate::context::ASSISTANT_INSTRUCTION_FILES {
            private_write(&root.join(name), b"# Minutes Recall\n\nThis is the shared assistant root. It contains no meeting or live-call focus. If MINUTES_RECALL_TAB is set to a valid tab ID (1-80 ASCII letters, digits or hyphens), your tab folder is `tabs/$MINUTES_RECALL_TAB/` relative to this root. Read that folder's AGENTS.md before working, resolve relative paths there, and use only that tab's instructions and context. Save authored Documents in that tab folder. This also applies to Codex or other agents started by hand in a shell tab, and Claude without managed hooks. Claude's managed hooks identify the same folder. If the variable is unset or invalid, or that folder is absent, no tab focus is selected: stay neutral and never inspect other tabs to guess a focus.\n")?;
        }
        crate::context::ensure_workspace_repository(root)?;
        self.loaded = true;
        self.refresh(root)?;
        for tab in &mut self.tabs {
            tab.live = false;
            tab.status = Status::Done;
            tab.claude_active = false;
            let dir = workspace_at(root, &tab.id)?;
            let _ = fs::remove_file(dir.join(STATE));
            let _ = fs::remove_file(dir.join(".live-tab"));
            for name in crate::context::ASSISTANT_INSTRUCTION_FILES {
                if dir.join(name).exists() {
                    crate::commands::update_assistant_live_context_file(&dir.join(name), false);
                }
            }
            if tab
                .meeting_path
                .as_ref()
                .is_some_and(|p| !Path::new(p).is_file())
            {
                tab.meeting_path = None;
                tab.capture_session_id = None;
                tab.capture_job_id = None;
                tab.title = "Chat".into();
                tab.phase = None;
                tab.note = Some(
                    "The meeting for this tab was deleted. This conversation is now a plain chat."
                        .into(),
                );
                let dir = workspace_at(root, &tab.id)?;
                set_focus_target(&dir, None, false)?;
                crate::context::clear_active_meeting_context(&dir)?;
                crate::context::clear_general_assistant_context(&dir)?;
            }
        }
        if !self
            .tabs
            .iter()
            .any(|t| Some(&t.id) == self.active.as_ref())
        {
            self.active = self.tabs.first().map(|t| t.id.clone());
        }
        // Upgrade generic free-chat names once, retaining their identity on
        // subsequent restores and after other tabs are closed.
        for index in 0..self.tabs.len() {
            // "Recall" was the name of the one legacy conversation; the panel
            // itself is Recall, so a tab named that said nothing.
            if self.tabs[index].meeting_path.is_none()
                && matches!(self.tabs[index].title.as_str(), "Chat" | "Recall")
            {
                self.tabs[index].title = self.next_chat_title();
            }
        }
        self.save(root)
    }

    fn next_chat_title(&self) -> String {
        (1..=self.tabs.len() + 1)
            .map(|number| format!("Chat {number}"))
            .find(|title| self.tabs.iter().all(|tab| &tab.title != title))
            .expect("one more candidate than existing tabs")
    }

    fn set_presentation(&mut self, id: &str, title: Option<&str>, phase: Option<&str>) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            if tab.meeting_path.is_some() {
                if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
                    tab.title = title.chars().take(256).collect();
                }
                if let Some(phase) = phase.filter(|phase| matches!(*phase, "prep" | "debrief")) {
                    tab.phase = Some(phase.into());
                }
            }
        }
    }

    fn remove(&mut self, id: &str) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        self.tabs.remove(index);
        if self.active.as_deref() == Some(id) {
            self.active = self
                .tabs
                .get(index.saturating_sub(1))
                .map(|tab| tab.id.clone());
        }
    }

    pub fn save(&self, root: &Path) -> Result<(), String> {
        private_write(
            &root.join(MANIFEST),
            &serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?,
        )
    }

    pub fn open(
        &mut self,
        root: &Path,
        meeting: Option<&str>,
        fresh: bool,
    ) -> Result<String, String> {
        self.ensure(root)?;
        if !fresh {
            let existing = meeting
                .and_then(|p| {
                    self.tabs
                        .iter()
                        .find(|t| t.meeting_path.as_deref() == Some(p))
                })
                .or_else(|| {
                    if meeting.is_none() {
                        self.active
                            .as_ref()
                            .and_then(|id| self.tabs.iter().find(|t| &t.id == id))
                    } else {
                        None
                    }
                });
            if let Some(tab) = existing {
                let id = tab.id.clone();
                self.active = Some(id.clone());
                self.save(root)?;
                return Ok(id);
            }
        }
        if self.tabs.len() >= LIMIT {
            return Err("RECALL_TAB_LIMIT".into());
        }
        let id = format!(
            "tab-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        let title = meeting
            .and_then(|p| Path::new(p).file_stem())
            .and_then(|p| p.to_str())
            .map(|s| s.replace('-', " "))
            .unwrap_or_else(|| self.next_chat_title());
        self.tabs.push(Tab {
            id: id.clone(),
            title,
            phase: None,
            meeting_path: meeting.map(str::to_string),
            claude_session_id: None,
            claude_transcript_path: None,
            herdr_terminal: None,
            handed_off_at: None,
            process_exited: false,
            shell: false,
            claude_active: false,
            capture_session_id: None,
            capture_job_id: None,
            capture_complete: false,
            status: Status::Done,
            live: false,
            note: None,
        });
        self.active = Some(id.clone());
        self.save(root)?;
        Ok(id)
    }

    pub fn refresh(&mut self, root: &Path) -> Result<(), String> {
        for tab in &mut self.tabs {
            if let Ok(raw) = read_small(&workspace_at(root, &tab.id)?.join(STATE)) {
                if let Ok(state) = serde_json::from_slice::<HookState>(&raw) {
                    tab.status = state.status;
                    tab.claude_active = state.claude_active;
                    if let Some(id) = state.session_id.filter(|id| valid_id(id)) {
                        // SessionStart precedes the first persisted turn. Only
                        // promote an ID once Claude has actually saved its file.
                        if transcript_available(
                            root,
                            &tab.id,
                            &id,
                            state.transcript_path.as_deref(),
                        ) {
                            tab.claude_session_id = Some(id);
                            tab.claude_transcript_path = state.transcript_path;
                        }
                    }
                }
            }
            if tab.claude_session_id.as_deref().is_some_and(|id| {
                !transcript_available(root, &tab.id, id, tab.claude_transcript_path.as_deref())
            }) {
                tab.claude_session_id = None;
                tab.claude_transcript_path = None;
            }
            if tab.process_exited {
                tab.claude_active = false;
                tab.status = Status::Error;
            }
        }
        Ok(())
    }
}

fn transcript_file_exists(path: &Path, id: &str) -> bool {
    path.file_name()
        .is_some_and(|name| name == format!("{id}.jsonl").as_str())
        && path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
}

// Metadata only: never open or parse Claude's conversation contents. The hook's
// reported path also supports custom Claude config directories. Legacy singleton
// conversations still live under the parent workspace's project key.
pub(crate) fn transcript_available(
    root: &Path,
    tab_id: &str,
    id: &str,
    reported: Option<&Path>,
) -> bool {
    transcript_available_at(root, tab_id, id, reported, dirs::home_dir().as_deref())
}

fn transcript_available_at(
    root: &Path,
    tab_id: &str,
    id: &str,
    reported: Option<&Path>,
    home: Option<&Path>,
) -> bool {
    if !valid_id(id) {
        return false;
    }
    if reported.is_some_and(|path| transcript_file_exists(path, id)) {
        return true;
    }
    let Some(home) = home else {
        return false;
    };
    [workspace_at(root, tab_id).ok(), Some(root.to_path_buf())]
        .into_iter()
        .flatten()
        .any(|dir| {
            let key: String = dir
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            transcript_file_exists(
                &home
                    .join(".claude/projects")
                    .join(key)
                    .join(format!("{id}.jsonl")),
                id,
            )
        })
}

#[derive(Serialize, Deserialize)]
struct HookState {
    #[serde(default)]
    transcript_path: Option<PathBuf>,
    #[serde(default)]
    claude_active: bool,
    status: Status,
    session_id: Option<String>,
}

fn status_for_event(event: &str, input: &serde_json::Value) -> Option<Status> {
    match event {
        "PreToolUse" if input["tool_name"].as_str() == Some("AskUserQuestion") => {
            Some(Status::Waiting)
        }
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" => Some(Status::Working),
        "Notification"
            if matches!(
                input["notification_type"].as_str(),
                Some("permission_prompt" | "idle_prompt" | "elicitation_dialog")
            ) =>
        {
            Some(Status::Waiting)
        }
        "PermissionRequest" => Some(Status::Waiting),
        "Stop" | "SessionStart" | "SessionEnd" => Some(Status::Done),
        "StopFailure" => Some(Status::Error),
        _ => None,
    }
}

/// Run before GUI initialization, using the app's own executable on all platforms.
/// Claude's exec-form hook passes arguments directly, with no shell or Node dependency.
pub fn maybe_run_hook() -> Option<i32> {
    let args: Vec<_> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("--recall-hook") {
        return None;
    }
    let result = (|| -> Result<(), String> {
        let root = args.get(2).ok_or("Missing workspace")?;
        let event = args.get(3).ok_or("Missing event")?;
        let tab_id = std::env::var(TAB_ENV).ok();
        let Some(dir) = hook_workspace(Path::new(root), tab_id.as_deref()) else {
            return Ok(());
        };
        let mut input = String::new();
        std::io::stdin()
            .take(1_048_577)
            .read_to_string(&mut input)
            .map_err(|e| e.to_string())?;
        if input.len() > 1_048_576 {
            return Err("Hook input too large".into());
        }
        let input: serde_json::Value = serde_json::from_str(&input).map_err(|e| e.to_string())?;
        print!(
            "{}",
            run_tab_hook(&dir, event, &input, prepare_prompt_context)?
        );
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!("Recall hook: {error}");
    }
    // Optional status/focus hooks must never block the user's agent.
    Some(0)
}

const INJECTED_FOCUS: &str = ".recall-injected-focus.json";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct FocusInjection {
    session_id: Option<String>,
    fingerprint: String,
}

/// A bounded change token, not an authorization check. Hash complete generated
/// context files (up to 1 MiB each) so same-size edits and atomic rewrites are
/// handled without injecting unchanged content merely because its mtime changed.
fn focus_fingerprint(workspace: &Path) -> Result<String, String> {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    const MAX_BYTES: u64 = 1_048_576;
    for name in [
        "CLAUDE.md",
        "AGENTS.md",
        crate::context::ACTIVE_MEETING_FILE,
        crate::context::ASSISTANT_CONTEXT_FILE,
        crate::context::ACTIVE_ARTIFACT_FILE,
        ".live-tab",
        ".recall-focus.json",
    ] {
        name.hash(&mut hash);
        let file = match fs::File::open(workspace.join(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                false.hash(&mut hash);
                continue;
            }
            Err(error) => return Err(error.to_string()),
        };
        true.hash(&mut hash);
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        metadata.len().hash(&mut hash);
        // Oversized user-edited files still invalidate on a tail edit, while
        // this optional consumer's reads stay bounded.
        if metadata.len() > MAX_BYTES {
            metadata.modified().ok().hash(&mut hash);
        }
        let mut reader = file.take(MAX_BYTES);
        let mut buffer = [0; 4_096];
        loop {
            let size = reader.read(&mut buffer).map_err(|e| e.to_string())?;
            if size == 0 {
                break;
            }
            hash.write(&buffer[..size]);
        }
    }
    Ok(format!("v1-{:016x}", hash.finish()))
}

/// Both focus events use the same tab-local files. SessionStart never materializes
/// stored meetings; only a real authenticated prompt may cross that gate.
fn run_tab_hook(
    workspace: &Path,
    event: &str,
    input: &serde_json::Value,
    prepare: impl FnOnce(&Path, &serde_json::Value) -> Result<(), String>,
) -> Result<String, String> {
    if let Some(status) = status_for_event(event, input) {
        let state = HookState {
            transcript_path: input["transcript_path"].as_str().map(PathBuf::from),
            claude_active: event != "SessionEnd",
            status,
            session_id: input["session_id"]
                .as_str()
                .filter(|id| valid_id(id))
                .map(str::to_string),
        };
        private_write(
            &workspace.join(STATE),
            &serde_json::to_vec(&state).map_err(|e| e.to_string())?,
        )?;
    }
    if !matches!(event, "SessionStart" | "UserPromptSubmit") {
        return Ok(String::new());
    }
    if event == "UserPromptSubmit" {
        prepare(workspace, input)?;
    }
    let injection = focus_fingerprint(workspace)
        .ok()
        .map(|fingerprint| FocusInjection {
            session_id: input["session_id"].as_str().map(str::to_string),
            fingerprint,
        });
    // Missing/corrupt cache or an unreadable fingerprint conservatively sends
    // context again. SessionStart always injects, including resume/compact/clear.
    if event == "UserPromptSubmit"
        && !crate::context::assistant_skills::has_focus_notices(workspace)
        && injection.as_ref().is_some_and(|current| {
            read_small(&workspace.join(INJECTED_FOCUS))
                .ok()
                .and_then(|raw| serde_json::from_slice::<FocusInjection>(&raw).ok())
                .as_ref()
                == Some(current)
        })
    {
        return Ok(String::new());
    }
    let mut context = format!(
        "Minutes Recall tab folder: `{}`. Resolve all relative paths in the following tab instructions against this folder, even though Claude starts in the shared assistant root. Save authored Documents in this tab folder. Use only this tab's focus; never read another tab's context. Files absent from this snapshot are not selected.\n",
        workspace.display()
    );
    let instructions = workspace.join("CLAUDE.md");
    if instructions.is_file() {
        let content = String::from_utf8(read_small(&instructions)?).map_err(|e| e.to_string())?;
        // Keep hook context small enough to be delivered inline. The complete
        // files remain authoritative, including long (80k-character) meetings.
        let base = content
            .split("<!-- LIVE_TRANSCRIPT_START -->")
            .next()
            .unwrap_or("");
        append_focus_preview(&mut context, &instructions, base, 1_200);
        if workspace.join(".live-tab").is_file() {
            if let Some((_, live)) = content.split_once("<!-- LIVE_TRANSCRIPT_START -->") {
                if let Some((live, _)) = live.split_once("<!-- LIVE_TRANSCRIPT_END -->") {
                    context.push_str(live);
                }
            }
        }
    }
    for name in [
        crate::context::ACTIVE_MEETING_FILE,
        crate::context::ASSISTANT_CONTEXT_FILE,
        crate::context::ACTIVE_ARTIFACT_FILE,
    ] {
        let path = workspace.join(name);
        if path.is_file() {
            let mut prefix = Vec::new();
            fs::File::open(&path)
                .map_err(|e| e.to_string())?
                .take(2_048)
                .read_to_end(&mut prefix)
                .map_err(|e| e.to_string())?;
            append_focus_preview(&mut context, &path, &String::from_utf8_lossy(&prefix), 500);
        }
    }
    // Preserve #1308: one-shot notices are context, never typed turns.
    context.push_str(&crate::context::assistant_skills::take_focus_notices(
        workspace,
    )?);
    let output = serde_json::to_string(&serde_json::json!({
        "hookSpecificOutput": { "hookEventName": event, "additionalContext": context }
    }))
    .map_err(|e| e.to_string())?;
    if let Some(injection) = injection {
        // Deduplication is optional: a failed cache write must not suppress the
        // prepared context or block the user's agent.
        if let Ok(bytes) = serde_json::to_vec(&injection) {
            let _ = private_write(&workspace.join(INJECTED_FOCUS), &bytes);
        }
    }
    Ok(output)
}

fn append_focus_preview(context: &mut String, path: &Path, text: &str, limit: usize) {
    context.push_str(&format!(
        "\n--- Tab {} ---\nRead `{}` for the complete current tab context before answering. Preview:\n{}\n",
        path.file_name().unwrap_or_default().to_string_lossy(),
        path.display(),
        text.chars().take(limit).collect::<String>(),
    ));
}

fn path_symlink_status(path: &Path) -> Result<Option<bool>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta.file_type().is_symlink())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn write_settings(workspace: &Path) -> Result<Option<PathBuf>, String> {
    private_write(&workspace.join(".recall-root"), b"Minutes Recall root v1\n")?;
    let directory = workspace.join(".claude");
    // Installed once at the shared starting directory, never in individual tabs.
    // Existing tab-local settings remain user-owned and are not rewritten.
    let path = directory.join("settings.json");
    let path_exists = match path_symlink_status(&directory)? {
        Some(true) => return Ok(None),
        Some(false) => match path_symlink_status(&path)? {
            Some(true) => return Ok(None),
            Some(false) => true,
            None => false,
        },
        None => false,
    };
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut hooks = serde_json::Map::new();
    for event in [
        "SessionStart",
        "UserPromptSubmit",
        "PreToolUse",
        "PostToolUse",
        "PermissionRequest",
        "Notification",
        "Stop",
        "StopFailure",
        "SessionEnd",
    ] {
        hooks.insert(event.into(), serde_json::json!([{ "hooks": [{ "type": "command", "command": executable, "args": ["--recall-hook", workspace, event], "timeout": if event == "UserPromptSubmit" { 15 } else { 5 } }] }]));
    }
    fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    let mut settings: serde_json::Value = if path_exists {
        serde_json::from_slice(&read_small(&path)?).map_err(|e| e.to_string())?
    } else {
        serde_json::json!({})
    };
    if !settings.is_object() {
        return Err("Recall local settings must be an object".into());
    }
    if settings
        .get("hooks")
        .is_some_and(|value| !value.is_object())
    {
        return Err("Recall local hooks must be an object".into());
    }
    if settings.get("hooks").is_none() {
        settings["hooks"] = serde_json::json!({});
    }
    for (event, managed) in hooks {
        let entries = settings["hooks"]
            .as_object_mut()
            .unwrap()
            .entry(event)
            .or_insert_with(|| serde_json::json!([]));
        let entries = entries
            .as_array_mut()
            .ok_or("Recall hook entries must be an array")?;
        // Replace only our own commands, retaining custom hooks, matchers and settings.
        for entry in entries.iter_mut() {
            if let Some(commands) = entry["hooks"].as_array_mut() {
                commands.retain(|command| {
                    !command["args"].as_array().is_some_and(|args| {
                        args.first().and_then(|v| v.as_str()) == Some("--recall-hook")
                    })
                });
            }
        }
        entries.retain(|entry| !entry["hooks"].as_array().is_some_and(Vec::is_empty));
        entries.extend(managed.as_array().unwrap().iter().cloned());
    }
    private_write(
        &path,
        &serde_json::to_vec_pretty(&settings).map_err(|e| e.to_string())?,
    )?;
    Ok(Some(path))
}

#[cfg(test)]
pub fn settings(workspace: &Path) -> Result<PathBuf, String> {
    write_settings(workspace)?
        .ok_or_else(|| "Recall will not write through a .claude settings symlink".into())
}

/// Prepare Recall's root marker and project-local Claude hooks before launching
/// a Recall tab. Legacy layouts where `.claude` or `.claude/settings.json` is a
/// symlink to the user's global Claude config are never written through; launch
/// degrades cleanly to `Ok(None)` instead of blocking the tab from opening.
pub fn ensure_settings_for_launch(workspace: &Path) -> Result<Option<PathBuf>, String> {
    match write_settings(workspace)? {
        Some(path) => Ok(Some(path)),
        None => {
            eprintln!(
                "[recall] Skipping project-local Claude hooks: {}/.claude or settings.json is a symlink",
                workspace.display()
            );
            Ok(None)
        }
    }
}

#[derive(Serialize, Deserialize)]
struct FocusTarget {
    meeting_path: Option<String>,
    context_ready: bool,
}

pub(crate) fn set_focus_target(
    workspace: &Path,
    meeting: Option<&str>,
    ready: bool,
) -> Result<(), String> {
    private_write(
        &workspace.join(".recall-focus.json"),
        &serde_json::to_vec(&FocusTarget {
            meeting_path: meeting.map(str::to_string),
            context_ready: ready,
        })
        .map_err(|e| e.to_string())?,
    )
}

pub(crate) fn mark_context_ready(workspace: &Path) -> Result<(), String> {
    let path = workspace.join(".recall-focus.json");
    if !path.exists() {
        return Ok(());
    }
    let mut target: FocusTarget =
        serde_json::from_slice(&read_small(&path)?).map_err(|e| e.to_string())?;
    target.context_ready = true;
    private_write(
        &path,
        &serde_json::to_vec(&target).map_err(|e| e.to_string())?,
    )
}

fn prepare_prompt_context(workspace: &Path, input: &serde_json::Value) -> Result<(), String> {
    prepare_prompt_context_with(workspace, input, |meeting| {
        // Running from Claude's prompt hook proves the shell launched Claude.
        // Verify subscription auth before reading stored meeting contents.
        let binary =
            crate::commands::resolve_agent_binary("claude").map_err(|e| e.user_message())?;
        if !crate::commands::claude_terminal_is_authenticated(
            &binary.to_string_lossy(),
            Some(workspace),
        ) {
            return Err("Sign in to Claude before sharing meeting context".into());
        }
        let config = minutes_core::Config::load_strict()?;
        crate::commands::materialize_recall_terminal_context(workspace, &config, meeting)
    })
}

fn prepare_prompt_context_with(
    workspace: &Path,
    input: &serde_json::Value,
    prepare: impl FnOnce(Option<&str>) -> Result<(), String>,
) -> Result<(), String> {
    let prompt = input["prompt"].as_str().unwrap_or("").trim();
    if prompt.is_empty() || prompt.starts_with('/') {
        return Ok(());
    }
    let path = workspace.join(".recall-focus.json");
    if !path.exists() {
        return Ok(());
    }
    let target: FocusTarget =
        serde_json::from_slice(&read_small(&path)?).map_err(|e| e.to_string())?;
    if target.context_ready {
        return Ok(());
    }
    prepare(target.meeting_path.as_deref())?;
    mark_context_ready(workspace)
}

#[derive(Clone)]
struct ActiveCapture {
    id: String,
    title: String,
}

// The recording PID file is written once per capture and removed on stop.
// Its owner/version stays stable even after the optional transcript relay
// shuts down. This also supports microphone capture with context tracking off.
pub(crate) fn recording_capture_id() -> Option<String> {
    recording_capture_id_at(&minutes_core::pid::pid_path())
}

fn recording_capture_id_at(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let modified = file
        .metadata()
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let mut owner = String::new();
    file.take(128).read_to_string(&mut owner).ok()?;
    let pid = owner.trim().parse::<u32>().ok()?;
    Some(format!("recording:{pid}:{modified}"))
}

// The relay ID is a producer identity, not a guessed future Markdown path.
// Deserialize only identity fields; never copy the relay capability token.
pub(crate) fn relay_capture_id() -> Option<String> {
    #[derive(Deserialize)]
    struct Identity {
        session_id: String,
        owner_pid: u32,
        heartbeat_at: chrono::DateTime<chrono::Utc>,
    }
    let raw = read_small(&minutes_core::copilot::capture_relay_discovery_path()).ok()?;
    let identity: Identity = serde_json::from_slice(&raw).ok()?;
    (identity.owner_pid == std::process::id()
        && chrono::Utc::now()
            .signed_duration_since(identity.heartbeat_at)
            .num_seconds()
            <= 10)
        .then(|| format!("relay:{}", identity.session_id))
}

fn active_capture(
    live: &minutes_core::live_transcript::SessionStatus,
    recording: &minutes_core::pid::RecordingStatus,
) -> Option<ActiveCapture> {
    if !recording.recording
        && (!live.active
            || live.source
                == Some(minutes_core::live_transcript::TranscriptSource::RecordingSidecar))
    {
        return None;
    }
    let id = if recording.recording {
        minutes_core::pid::read_recording_metadata()
            .and_then(|meta| meta.context_session_id)
            .or_else(recording_capture_id)
    } else {
        live.session_id.clone()
    }
    .or_else(relay_capture_id)?;
    let title = id
        .starts_with("ctx-")
        .then(|| minutes_core::context_store::get_session(&id).ok().flatten())
        .flatten()
        .and_then(|session| session.title)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "Live call".into());
    Some(ActiveCapture { id, title })
}

impl TabStore {
    fn record_capture_completion(
        &mut self,
        root: &Path,
        capture_id: &str,
        job_id: Option<&str>,
        meeting: Option<&str>,
    ) -> Result<(), String> {
        for tab in &mut self.tabs {
            if tab.capture_session_id.as_deref() != Some(capture_id) {
                continue;
            }
            tab.capture_job_id = job_id.map(str::to_string);
            if let Some(path) = meeting {
                finish_tab_capture(root, tab, path, None)?;
            }
        }
        Ok(())
    }

    fn admit_capture(&mut self, root: &Path, capture: &ActiveCapture) -> Result<String, String> {
        if let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.capture_session_id.as_deref() == Some(&capture.id))
        {
            return Ok(tab.id.clone());
        }
        let previous = self.active.clone();
        let id = self.open(root, None, true)?;
        self.active = previous;
        let tab = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id == id)
            .ok_or("Recall tab not found")?;
        tab.capture_session_id = Some(capture.id.clone());
        tab.title = capture.title.chars().take(256).collect();
        self.pending_live_id = None;
        Ok(id)
    }

    fn sync_live_capture(
        &mut self,
        root: &Path,
        capture: Option<&ActiveCapture>,
    ) -> Result<(), String> {
        self.sync_live_capture_with(root, capture, completed_capture)
    }

    fn sync_live_capture_with(
        &mut self,
        root: &Path,
        capture: Option<&ActiveCapture>,
        completed: impl Fn(&Tab) -> Option<(String, Option<String>)>,
    ) -> Result<(), String> {
        self.pending_live_id = None;
        if let Some(capture) = capture {
            if let Err(error) = self.admit_capture(root, capture) {
                if error != "RECALL_TAB_LIMIT" {
                    return Err(error);
                }
                self.pending_live_id = Some(capture.id.clone());
            }
        }
        for tab in &mut self.tabs {
            let is_live = capture
                .is_some_and(|capture| tab.capture_session_id.as_deref() == Some(&capture.id));
            if is_live {
                tab.capture_complete = false;
            }
            if !is_live && !tab.capture_complete {
                if let Some((path, title)) = completed(tab) {
                    finish_tab_capture(root, tab, &path, title.as_deref())?;
                }
            }
            if tab.live != is_live {
                tab.live = is_live;
                let dir = workspace_at(root, &tab.id)?;
                if is_live {
                    private_write(&dir.join(".live-tab"), b"live\n")?;
                } else {
                    let _ = fs::remove_file(dir.join(".live-tab"));
                }
                for name in crate::context::ASSISTANT_INSTRUCTION_FILES {
                    crate::commands::update_assistant_live_context_file(&dir.join(name), is_live);
                }
            }
        }
        self.tabs.sort_by_key(|tab| !tab.live);
        Ok(())
    }
}

fn completed_capture(tab: &Tab) -> Option<(String, Option<String>)> {
    if let Some(job) = tab
        .capture_job_id
        .as_deref()
        .filter(|id| valid_id(id))
        .and_then(minutes_core::jobs::load_job)
    {
        if let Some(completed) = completed_job(&job) {
            return Some(completed);
        }
    }
    let id = tab
        .capture_session_id
        .as_deref()
        .filter(|id| id.starts_with("ctx-"))?;
    let links = minutes_core::context_store::list_links_for_session(id).ok()?;
    links
        .into_iter()
        .rev()
        .find(|link| {
            link.kind == minutes_core::context_store::ContextLinkKind::MarkdownArtifact
                && Path::new(&link.target).is_file()
        })
        .map(|link| (link.target, None))
}

fn completed_job(job: &minutes_core::jobs::ProcessingJob) -> Option<(String, Option<String>)> {
    if matches!(
        job.state,
        minutes_core::jobs::JobState::Complete | minutes_core::jobs::JobState::NeedsReview
    ) {
        if let Some(path) = job
            .output_path
            .as_ref()
            .filter(|path| Path::new(path).is_file())
        {
            return Some((path.clone(), job.title.clone()));
        }
    }
    None
}

fn finish_tab_capture(
    root: &Path,
    tab: &mut Tab,
    path: &str,
    title: Option<&str>,
) -> Result<(), String> {
    // Only a real completion receipt may turn live focus into a saved meeting.
    if !Path::new(path).is_file() {
        return Ok(());
    }
    let dir = workspace_at(root, &tab.id)?;
    set_focus_target(&dir, Some(path), false)?;
    crate::context::clear_active_meeting_context(&dir)?;
    crate::context::assistant_skills::queue_focus_notice(&dir, crate::context::assistant_skills::FocusNotice::Meeting,
        "Recording ended. This conversation is now the meeting debrief. Read the tab's CURRENT_MEETING.md if Minutes has shared it for this question.")?;
    tab.capture_complete = true;
    tab.phase = Some("debrief".into());
    tab.meeting_path = Some(path.into());
    tab.title = title.map(str::to_string).unwrap_or_else(|| {
        Path::new(path)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("Meeting")
            .replace('-', " ")
    });
    Ok(())
}

/// Capture has already been preserved/queued. Never wait for an optional Recall
/// lock or filesystem write on capture/Stop; this consumer owns its own worker.
pub(crate) fn capture_finished(
    app: &tauri::AppHandle,
    capture_id: Option<String>,
    job_id: Option<String>,
    meeting: Option<String>,
) {
    let Some(capture_id) = capture_id else {
        return;
    };
    let app = app.clone();
    let _ = std::thread::Builder::new()
        .name("recall-completion".into())
        .spawn(move || {
            let state = app.state::<crate::commands::AppState>();
            let Ok(mut manager) = state.pty_manager.lock() else {
                return;
            };
            if !manager.tabs.loaded {
                return;
            }
            let root = crate::context::workspace_dir();
            let _ = manager.tabs.record_capture_completion(
                &root,
                &capture_id,
                job_id.as_deref(),
                meeting.as_deref(),
            );
            let _ = manager.tabs.save(&root);
            let _ = app.emit_to("main", "recall:tabs-changed", &manager.tabs);
        });
}

/// Poll only tiny tab state files, on a failure-isolated optional worker. No
/// capture locks, channels, or Stop dependencies. UI can be closed while it runs.
pub fn start_observer(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(750));
        let state = app.state::<crate::commands::AppState>();
        let Ok(mut manager) = state.pty_manager.lock() else {
            continue;
        };
        if !manager.tabs.loaded {
            continue;
        }
        let root = crate::context::workspace_dir();
        let before = serde_json::to_vec(&manager.tabs).ok();
        let exited = manager.reap_exited();
        for id in &exited {
            if let Some(tab) = manager.tabs.tabs.iter_mut().find(|tab| &tab.id == id) {
                tab.process_exited = true;
            }
        }
        let _ = manager.tabs.refresh(&root);
        for id in exited {
            let _ = app.emit_to("main", &format!("pty:exit:{id}"), ());
        }
        // Read live state on this worker, never from capture or Stop.
        let live = minutes_core::live_transcript::session_status();
        let recording = minutes_core::pid::status();
        let capture = active_capture(&live, &recording);
        let _ = manager.tabs.sync_live_capture(&root, capture.as_ref());
        if before != serde_json::to_vec(&manager.tabs).ok() {
            let _ = manager.tabs.save(&root);
            let _ = app.emit_to("main", "recall:tabs-changed", &manager.tabs);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handoff_ownership_survives_relaunch_and_old_manifests_default_to_local() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TabStore::default();
        let id = store.open(dir.path(), None, true).unwrap();
        let tab = &mut store.tabs[0];
        assert!(tab.herdr_terminal.is_none());
        tab.herdr_terminal = Some("t42".into());
        tab.handed_off_at = Some("2026-11-17T00:00:00Z".into());
        store.save(dir.path()).unwrap();
        let mut restored = TabStore::default();
        restored.ensure(dir.path()).unwrap();
        assert_eq!(restored.tabs[0].id, id);
        assert_eq!(restored.tabs[0].herdr_terminal.as_deref(), Some("t42"));
        assert_eq!(restored.tabs[0].handed_off_at, store.tabs[0].handed_off_at);
        assert!(requires_close_confirmation(&restored.tabs[0]));
        let old: Tab = serde_json::from_value(serde_json::json!({"id":"old","title":"Chat","meeting_path":null,"claude_session_id":null})).unwrap();
        assert!(old.herdr_terminal.is_none());
        assert!(old.handed_off_at.is_none());
    }

    #[test]
    fn isolated_workspaces_cap_and_resume_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut store = TabStore::default();
        let a = store.open(root, Some("/a.md"), false).unwrap();
        let b = store.open(root, Some("/b.md"), false).unwrap();
        assert_eq!(store.open(root, Some("/a.md"), false).unwrap(), a);
        let wa = workspace_at(root, &a).unwrap();
        let wb = workspace_at(root, &b).unwrap();
        fs::create_dir_all(&wa).unwrap();
        fs::create_dir_all(&wb).unwrap();
        fs::write(wa.join("CURRENT_MEETING.md"), "a").unwrap();
        fs::write(wb.join("CURRENT_MEETING.md"), "b").unwrap();
        crate::context::assistant_skills::queue_focus_notice(
            &wa,
            crate::context::assistant_skills::FocusNotice::Meeting,
            "a focus",
        )
        .unwrap();
        assert_eq!(
            crate::context::assistant_skills::take_focus_notices(&wb).unwrap(),
            ""
        );
        assert!(crate::context::assistant_skills::take_focus_notices(&wa)
            .unwrap()
            .contains("a focus"));
        assert_eq!(
            fs::read_to_string(wb.join("CURRENT_MEETING.md")).unwrap(),
            "b"
        );
        store.open(root, None, true).unwrap();
        store.open(root, None, true).unwrap();
        assert_eq!(
            store.open(root, None, true).unwrap_err(),
            "RECALL_TAB_LIMIT"
        );
        let transcript = temp.path().join("session-a.jsonl");
        fs::write(&transcript, b"synthetic turn\n").unwrap();
        let hook = HookState {
            transcript_path: Some(transcript),
            claude_active: true,
            status: Status::Waiting,
            session_id: Some("session-a".into()),
        };
        private_write(&wa.join(STATE), &serde_json::to_vec(&hook).unwrap()).unwrap();
        store.refresh(root).unwrap();
        store.save(root).unwrap();
        let mut restored = TabStore::default();
        restored.ensure(root).unwrap();
        assert_eq!(
            restored.tabs[0].claude_session_id.as_deref(),
            Some("session-a")
        );
        assert!(restored.tabs[0].meeting_path.is_none());
        assert!(restored.tabs[0].note.as_ref().unwrap().contains("deleted"));
        assert!(workspace_at(root, "../other").is_err());
    }
    #[test]
    fn empty_session_start_never_becomes_a_resume_target_and_deleted_history_is_cleared() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut store = TabStore::default();
        let id = store.open(root, None, true).unwrap();
        let dir = workspace_at(root, &id).unwrap();
        let transcript = root.join("unused-session.jsonl");
        let hook = HookState {
            transcript_path: Some(transcript.clone()),
            claude_active: true,
            status: Status::Done,
            session_id: Some("unused-session".into()),
        };
        private_write(&dir.join(STATE), &serde_json::to_vec(&hook).unwrap()).unwrap();
        // An old build may already have persisted SessionStart's unusable ID.
        store.tabs[0].claude_session_id = Some("unused-session".into());
        store.refresh(root).unwrap();
        assert!(store.tabs[0].claude_session_id.is_none());
        fs::write(&transcript, b"").unwrap();
        store.refresh(root).unwrap();
        assert!(store.tabs[0].claude_session_id.is_none());
        fs::write(&transcript, b"synthetic saved turn\n").unwrap();
        store.refresh(root).unwrap();
        assert_eq!(
            store.tabs[0].claude_session_id.as_deref(),
            Some("unused-session")
        );
        store.tabs[0].shell = true;
        store.tabs[0].claude_active = false;
        assert!(shell_resume_command(&store.tabs[0])
            .unwrap()
            .contains("unused-session"));
        store.save(root).unwrap();
        let mut restored = TabStore::default();
        restored.ensure(root).unwrap();
        assert_eq!(
            restored.tabs[0].claude_session_id.as_deref(),
            Some("unused-session")
        );
        fs::remove_file(transcript).unwrap();
        restored.refresh(root).unwrap();
        assert!(restored.tabs[0].claude_session_id.is_none());
        assert!(shell_resume_command(&restored.tabs[0]).is_err());
    }

    #[test]
    fn exited_process_state_overrides_stale_hooks_but_does_not_survive_app_restart() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = TabStore::default();
        let id = store.open(temp.path(), None, true).unwrap();
        let hook = HookState {
            transcript_path: None,
            claude_active: true,
            status: Status::Working,
            session_id: None,
        };
        private_write(
            &workspace_at(temp.path(), &id).unwrap().join(STATE),
            &serde_json::to_vec(&hook).unwrap(),
        )
        .unwrap();
        store.tabs[0].process_exited = true;
        store.refresh(temp.path()).unwrap();
        assert!(!store.tabs[0].claude_active);
        assert_eq!(store.tabs[0].status, Status::Error);
        store.save(temp.path()).unwrap();
        let mut restored = TabStore::default();
        restored.ensure(temp.path()).unwrap();
        assert!(!restored.tabs[0].process_exited);
    }

    #[test]
    fn status_comes_only_from_hook_events() {
        assert_eq!(
            status_for_event("UserPromptSubmit", &serde_json::json!({})),
            Some(Status::Working)
        );
        assert_eq!(
            status_for_event(
                "Notification",
                &serde_json::json!({"notification_type":"permission_prompt"})
            ),
            Some(Status::Waiting)
        );
        assert_eq!(
            status_for_event(
                "Notification",
                &serde_json::json!({"notification_type":"auth_success"})
            ),
            None
        );
        assert_eq!(
            status_for_event("Stop", &serde_json::json!({})),
            Some(Status::Done)
        );
        assert_eq!(
            status_for_event("PreToolUse", &serde_json::json!({})),
            Some(Status::Working)
        );
    }
}

#[tauri::command]
pub fn cmd_recall_tabs(state: tauri::State<crate::commands::AppState>) -> Result<TabStore, String> {
    let mut manager = state.pty_manager.lock().map_err(|_| "Recall unavailable")?;
    let root = crate::context::workspace_dir();
    manager.tabs.ensure(&root)?;
    manager.tabs.refresh(&root)?;
    manager.tabs.save(&root)?;
    Ok(manager.tabs.clone())
}

#[tauri::command]
pub fn cmd_recall_tab_select(
    state: tauri::State<crate::commands::AppState>,
    tab_id: String,
    meeting_title: Option<String>,
    phase: Option<String>,
) -> Result<(), String> {
    let mut manager = state.pty_manager.lock().map_err(|_| "Recall unavailable")?;
    if !manager.tabs.tabs.iter().any(|t| t.id == tab_id) {
        return Err("Recall tab not found".into());
    }
    manager
        .tabs
        .set_presentation(&tab_id, meeting_title.as_deref(), phase.as_deref());
    manager.tabs.active = Some(tab_id);
    manager.tabs.save(&crate::context::workspace_dir())
}

/// Called only by the explicit in-panel action, never restoration or focus.
#[tauri::command]
pub fn cmd_recall_tab_resume(
    app: tauri::AppHandle,
    state: tauri::State<crate::commands::AppState>,
    tab_id: String,
) -> Result<(), String> {
    let mut manager = state.pty_manager.lock().map_err(|_| "Recall unavailable")?;
    let root = crate::context::workspace_dir();
    manager.tabs.refresh(&root)?;
    manager.tabs.save(&root)?;
    let _ = app.emit_to("main", "recall:tabs-changed", &manager.tabs);
    let tab = manager
        .tabs
        .tabs
        .iter()
        .find(|t| t.id == tab_id)
        .ok_or("Recall tab not found")?;
    let resume = shell_resume_command(tab)?;
    if !manager
        .session_command(&tab_id)
        .is_some_and(|command| crate::commands::is_shell_command(&command))
        || !manager.shell_is_foreground(&tab_id)
    {
        return Err(
            "Return to an idle shell before resuming. You can also run claude --resume yourself."
                .into(),
        );
    }
    manager.write_input(&tab_id, resume.as_bytes())
}

fn shell_resume_command(tab: &Tab) -> Result<String, String> {
    if tab.herdr_terminal.is_some() {
        return Err("Take this conversation back from Herdr before resuming".into());
    }
    if !tab.shell || tab.claude_active {
        return Err("Claude is already running in this tab".into());
    }
    let id = tab
        .claude_session_id
        .as_deref()
        .filter(|id| valid_id(id))
        .ok_or("No saved Claude conversation for this tab")?;
    Ok(format!("claude --resume {id}\r"))
}

#[tauri::command]
pub fn cmd_recall_tab_close(
    app: tauri::AppHandle,
    state: tauri::State<crate::commands::AppState>,
    tab_id: String,
    confirmed: Option<bool>,
) -> Result<TabStore, String> {
    let (session, tabs) = {
        let mut manager = state.pty_manager.lock().map_err(|_| "Recall unavailable")?;
        let root = crate::context::workspace_dir();
        manager.tabs.refresh(&root)?;
        let tab = manager
            .tabs
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .ok_or("Recall tab not found")?;
        if tab.herdr_terminal.is_some() {
            return Err("Take this conversation back from Herdr before closing its tab".into());
        }
        if requires_close_confirmation(tab) && !confirmed.unwrap_or(false) {
            return Err("RECALL_CLOSE_CONFIRM".into());
        }
        manager.tabs.remove(&tab_id);
        manager.tabs.save(&root)?;
        (manager.take_session(&tab_id), manager.tabs.clone())
    };
    if let Some(session) = session {
        crate::pty::kill_session(session);
    }
    let _ = app.emit_to("main", "recall:tabs-changed", &tabs);
    Ok(tabs)
}

#[tauri::command]
pub fn cmd_recall_tab_open(
    state: tauri::State<crate::commands::AppState>,
    meeting_path: Option<String>,
    new_tab: Option<bool>,
    meeting_title: Option<String>,
    phase: Option<String>,
    capture_id: Option<String>,
) -> Result<TabStore, String> {
    let mut manager = state.pty_manager.lock().map_err(|_| "Recall unavailable")?;
    let root = crate::context::workspace_dir();
    manager.tabs.ensure(&root)?;
    let id = if let Some(capture_id) = capture_id {
        if let Some(tab) = manager
            .tabs
            .tabs
            .iter()
            .find(|tab| tab.capture_session_id.as_deref() == Some(&capture_id))
        {
            tab.id.clone()
        } else {
            let capture = active_capture(
                &minutes_core::live_transcript::session_status(),
                &minutes_core::pid::status(),
            )
            .filter(|capture| capture.id == capture_id)
            .ok_or("The recording has ended; no live tab was opened.")?;
            let id = manager.tabs.admit_capture(&root, &capture)?;
            manager.tabs.sync_live_capture(&root, Some(&capture))?;
            id
        }
    } else {
        manager
            .tabs
            .open(&root, meeting_path.as_deref(), new_tab.unwrap_or(false))?
    };
    manager.tabs.active = Some(id.clone());
    manager
        .tabs
        .set_presentation(&id, meeting_title.as_deref(), phase.as_deref());
    manager.tabs.save(&crate::context::workspace_dir())?;
    Ok(manager.tabs.clone())
}

fn requires_close_confirmation(tab: &Tab) -> bool {
    tab.herdr_terminal.is_some()
        || tab.status == Status::Working
        || tab.live
        || tab.claude_active
        || tab.claude_session_id.is_some()
}

#[cfg(test)]
mod migration_tests {
    use super::*;
    #[test]
    fn legacy_migration_preserves_context_and_neutralizes_parent_once() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("assistant");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("CLAUDE.md"), "old instructions\n<!-- LIVE_TRANSCRIPT_START -->\nLive content\n<!-- LIVE_TRANSCRIPT_END -->").unwrap();
        fs::write(root.join("CURRENT_MEETING.md"), "legacy meeting").unwrap();
        let meeting = temp.path().join("board-prep.md");
        fs::write(&meeting, "authorized legacy meeting").unwrap();
        fs::write(
            temp.path().join("recall-workspace.json"),
            serde_json::to_vec(&serde_json::json!({"currentMeetingPath": meeting})).unwrap(),
        )
        .unwrap();
        let mut store = TabStore::default();
        store.ensure(&root).unwrap();
        assert_eq!(store.tabs.len(), 1);
        assert_eq!(store.tabs[0].id, "assistant");
        assert_eq!(store.tabs[0].meeting_path.as_deref(), meeting.to_str());
        assert_eq!(store.tabs[0].title, "board prep");
        assert_eq!(
            fs::read_to_string(root.join("tabs/assistant/CURRENT_MEETING.md")).unwrap(),
            "legacy meeting"
        );
        assert!(!fs::read_to_string(root.join("CLAUDE.md"))
            .unwrap()
            .contains("Live content"));
        assert!(!root.join("CURRENT_MEETING.md").exists());
        let mut restored = TabStore::default();
        restored.ensure(&root).unwrap();
        assert_eq!(restored.tabs.len(), 1);
    }
    #[test]
    fn dev_recall_ignores_production_tabs_and_legacy_focus() {
        let home = tempfile::tempdir().unwrap();
        let data_dir = home.path().join(".minutes");
        let production = AssistantWorkspace::Production.root(&data_dir);
        let dev = AssistantWorkspace::Dev.root(&data_dir);
        fs::create_dir_all(production.join("tabs/tab-production")).unwrap();
        // A read through TabStore::ensure would fail with this manifest.
        let production_manifest = b"production manifest, kept byte-for-byte";
        let production_focus = b"production meeting context";
        fs::write(production.join(MANIFEST), production_manifest).unwrap();
        fs::write(
            production.join("tabs/tab-production/CURRENT_MEETING.md"),
            production_focus,
        )
        .unwrap();
        let legacy = br#"{"currentMeetingPath":"/production/legacy.md"}"#;
        fs::write(data_dir.join("recall-workspace.json"), legacy).unwrap();

        // Startup can leave neutral root instructions even when there is no manifest.
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("CLAUDE.md"), "Dev root instructions").unwrap();
        let mut store = TabStore::default();
        store.ensure_for(&dev, AssistantWorkspace::Dev).unwrap();
        assert!(store.tabs.is_empty());
        assert_eq!(store.active, None);
        assert!(!dev.join("tabs/assistant").exists());

        let id = store.open(&dev, None, true).unwrap();
        let workspace = workspace_at(&dev, &id).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        crate::context::write_deferred_assistant_context(&workspace).unwrap();
        let settings_path = settings(&dev).unwrap();
        let settings: serde_json::Value =
            serde_json::from_slice(&fs::read(settings_path).unwrap()).unwrap();
        for hooks in settings["hooks"].as_object().unwrap().values() {
            assert_eq!(hooks[0]["hooks"][0]["args"][1].as_str(), dev.to_str(),);
        }
        assert!(workspace.join("CLAUDE.md").is_file());
        assert!(workspace.join("AGENTS.md").is_file());
        assert!(dev.join(MANIFEST).is_file());
        assert_eq!(
            fs::read(production.join(MANIFEST)).unwrap(),
            production_manifest
        );
        assert_eq!(
            fs::read(production.join("tabs/tab-production/CURRENT_MEETING.md")).unwrap(),
            production_focus,
        );
        assert_eq!(
            fs::read(data_dir.join("recall-workspace.json")).unwrap(),
            legacy
        );
    }

    #[test]
    fn legacy_conversation_uses_transcript_filename_without_reading_content() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("assistant with spaces");
        let key: String = root
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let project = temp.path().join(".claude/projects").join(key);
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("12345678-session.jsonl"),
            "not JSON, never parsed",
        )
        .unwrap();
        assert_eq!(
            legacy_session(&root, temp.path()).as_deref(),
            Some("12345678-session")
        );
    }
    #[test]
    fn only_live_tab_preserves_active_guidance_when_instructions_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("live");
        let prep = temp.path().join("prep");
        fs::create_dir_all(&live).unwrap();
        fs::create_dir_all(&prep).unwrap();
        fs::write(live.join(".live-tab"), "live").unwrap();
        for name in crate::context::ASSISTANT_INSTRUCTION_FILES {
            crate::commands::update_assistant_live_context_file(&live.join(name), true);
        }
        crate::context::write_deferred_assistant_context(&live).unwrap();
        crate::context::write_deferred_assistant_context(&prep).unwrap();
        for name in crate::context::ASSISTANT_INSTRUCTION_FILES {
            assert!(fs::read_to_string(live.join(name))
                .unwrap()
                .contains("## Live Transcript Active"));
            assert!(!fs::read_to_string(prep.join(name))
                .unwrap()
                .contains("## Live Transcript Active"));
        }
    }
    #[test]
    fn hook_settings_are_direct_arguments_with_shared_root_path() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("Mat's tab with spaces");
        let path = settings(&dir).unwrap();
        let settings: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(
            settings["hooks"]["UserPromptSubmit"][0]["hooks"][0]["args"][1],
            dir.to_string_lossy().as_ref()
        );
        assert_eq!(
            status_for_event(
                "PreToolUse",
                &serde_json::json!({"tool_name":"AskUserQuestion"})
            ),
            Some(Status::Waiting)
        );
        assert_eq!(
            status_for_event("StopFailure", &serde_json::json!({})),
            Some(Status::Error)
        );
    }
}

#[cfg(test)]
mod shared_cwd_tests {
    use super::*;

    fn tab(root: &Path, id: &str) -> PathBuf {
        let dir = workspace_at(root, id).unwrap();
        private_write(&dir.join(".recall-tab"), b"tab").unwrap();
        dir
    }

    #[test]
    fn hook_resolves_only_an_existing_valid_tab() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        settings(root).unwrap();
        let dir = tab(root, "tab-123");
        assert_eq!(hook_workspace(root, Some("tab-123")), Some(dir));
        for id in [
            None,
            Some(""),
            Some("missing"),
            Some("../tab-123"),
            Some("/tmp/tab-123"),
            Some("tab-123/../../other"),
            Some("tab_123"),
            Some("tab-123\\other"),
            Some("."),
            Some(".."),
        ] {
            assert_eq!(hook_workspace(root, id), None, "{id:?}");
        }
        assert!(!root.join(STATE).exists());
        assert!(!root.join("tabs/missing").exists());
    }

    #[cfg(unix)]
    #[test]
    fn hook_refuses_a_tab_symlink_escape() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        settings(temp.path()).unwrap();
        fs::create_dir(temp.path().join("tabs")).unwrap();
        fs::write(outside.path().join(".recall-tab"), "tab").unwrap();
        std::os::unix::fs::symlink(outside.path(), temp.path().join("tabs/tab-123")).unwrap();
        assert!(hook_workspace(temp.path(), Some("tab-123")).is_none());
        assert!(!outside.path().join(STATE).exists());
    }

    #[test]
    fn claude_and_shells_share_cwd_other_agents_keep_tab_instructions() {
        let root = Path::new("assistant");
        let dir = root.join("tabs/tab-123");
        for agent in [
            "claude",
            "/usr/local/bin/claude",
            "claude.cmd",
            "zsh",
            "/bin/bash",
            "fish",
        ] {
            assert_eq!(launch_directory(root, &dir, agent), root);
        }
        for agent in ["codex", "/usr/local/bin/codex", "gemini", "opencode"] {
            assert_eq!(launch_directory(root, &dir, agent), dir);
        }
    }

    #[test]
    fn both_focus_events_isolate_two_meetings_and_a_live_tab() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        settings(root).unwrap();
        let a = tab(root, "meeting-a");
        let b = tab(root, "meeting-b");
        let live = tab(root, "live-call");
        for (dir, text) in [(&a, "ALPHA meeting"), (&b, "BRAVO meeting")] {
            crate::context::write_deferred_assistant_context(dir).unwrap();
            fs::write(dir.join("CURRENT_MEETING.md"), text).unwrap();
            fs::write(dir.join("CURRENT_ARTIFACT.md"), format!("{text} artifact")).unwrap();
            crate::context::assistant_skills::queue_focus_notice(
                dir,
                crate::context::assistant_skills::FocusNotice::Meeting,
                &format!("{text} notice"),
            )
            .unwrap();
        }
        fs::write(live.join(".live-tab"), "live").unwrap();
        for name in crate::context::ASSISTANT_INSTRUCTION_FILES {
            crate::commands::update_assistant_live_context_file(&live.join(name), true);
        }
        crate::context::write_deferred_assistant_context(&live).unwrap();
        for event in ["SessionStart", "UserPromptSubmit"] {
            for (id, own, other) in [
                ("meeting-a", "ALPHA", "BRAVO"),
                ("meeting-b", "BRAVO", "ALPHA"),
            ] {
                let dir = hook_workspace(root, Some(id)).unwrap();
                if event == "UserPromptSubmit" {
                    // A changed focus is reinjected, still confined to this tab.
                    fs::write(
                        dir.join("CURRENT_ARTIFACT.md"),
                        format!("{own} meeting artifact updated"),
                    )
                    .unwrap();
                }
                let output = run_tab_hook(
                    &dir,
                    event,
                    &serde_json::json!({"session_id": id}),
                    |_, _| Ok(()),
                )
                .unwrap();
                let json: serde_json::Value = serde_json::from_str(&output).unwrap();
                let text = json["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .unwrap();
                assert_eq!(json["hookSpecificOutput"]["hookEventName"], event);
                assert!(text.contains(&format!("{own} meeting")));
                assert!(text.contains(&format!("{own} meeting artifact")));
                assert_eq!(
                    text.contains(&format!("{own} meeting notice")),
                    event == "SessionStart"
                );
                assert!(text.contains(&dir.display().to_string()));
                assert!(!text.contains(other));
                assert!(!text.contains("## Live Transcript Active"));
                let state: HookState =
                    serde_json::from_slice(&fs::read(dir.join(STATE)).unwrap()).unwrap();
                assert_eq!(state.session_id.as_deref(), Some(id));
                assert_eq!(
                    state.status,
                    if event == "SessionStart" {
                        Status::Done
                    } else {
                        Status::Working
                    }
                );
            }
            if event == "UserPromptSubmit" {
                fs::write(live.join(".live-tab"), "live marker updated").unwrap();
            }
            let text = run_tab_hook(&live, event, &serde_json::json!({}), |_, _| Ok(())).unwrap();
            assert!(text.contains("## Live Transcript Active"));
            assert!(!text.contains("ALPHA"));
            assert!(!text.contains("BRAVO"));
        }
        assert!(!root.join(STATE).exists());
        assert!(!root.join("CURRENT_MEETING.md").exists());
    }

    #[test]
    fn unchanged_prompts_are_silent_but_focus_edits_notices_and_new_sessions_reinject() {
        let temp = tempfile::tempdir().unwrap();
        let dir = tab(temp.path(), "tab-a");
        fs::write(dir.join("CLAUDE.md"), "tab instructions").unwrap();
        fs::write(dir.join("CURRENT_MEETING.md"), "ALPHA meeting").unwrap();
        let run = |event: &str, session: &str| {
            run_tab_hook(
                &dir,
                event,
                &serde_json::json!({"session_id": session}),
                |_, _| Ok(()),
            )
            .unwrap()
        };
        for source in ["startup", "resume", "compact", "clear"] {
            assert!(!run_tab_hook(
                &dir,
                "SessionStart",
                &serde_json::json!({"session_id":"session-a", "source":source}),
                |_, _| panic!()
            )
            .unwrap()
            .is_empty());
            assert!(run("UserPromptSubmit", "session-a").is_empty());
        }
        // Regenerating identical files is not a focus change.
        fs::write(dir.join("CURRENT_MEETING.md"), "ALPHA meeting").unwrap();
        assert!(run("UserPromptSubmit", "session-a").is_empty());
        // Same-length content edits must be detected, not just file sizes.
        fs::write(dir.join("CURRENT_MEETING.md"), "BRAVO meeting").unwrap();
        assert!(run("UserPromptSubmit", "session-a").contains("BRAVO meeting"));
        assert!(run("UserPromptSubmit", "session-a").is_empty());
        for name in [
            "CURRENT_ARTIFACT.md",
            "ASSISTANT_CONTEXT.md",
            "AGENTS.md",
            ".live-tab",
        ] {
            fs::write(dir.join(name), "new tab focus").unwrap();
            assert!(!run("UserPromptSubmit", "session-a").is_empty(), "{name}");
            assert!(run("UserPromptSubmit", "session-a").is_empty());
            fs::remove_file(dir.join(name)).unwrap();
            assert!(
                !run("UserPromptSubmit", "session-a").is_empty(),
                "removed {name}"
            );
        }
        crate::context::assistant_skills::queue_focus_notice(
            &dir,
            crate::context::assistant_skills::FocusNotice::Artifact,
            "one-shot notice",
        )
        .unwrap();
        assert!(run("UserPromptSubmit", "session-a").contains("one-shot notice"));
        assert!(run("UserPromptSubmit", "session-a").is_empty());
        assert!(!run("UserPromptSubmit", "session-b").is_empty());
        assert!(run("UserPromptSubmit", "session-b").is_empty());
        fs::write(dir.join(INJECTED_FOCUS), "corrupt cache").unwrap();
        assert!(!run("UserPromptSubmit", "session-b").is_empty());
        assert!(run("UserPromptSubmit", "session-b").is_empty());
        let state: HookState = serde_json::from_slice(&fs::read(dir.join(STATE)).unwrap()).unwrap();
        assert_eq!(
            state.status,
            Status::Working,
            "silent prompts still update status"
        );
    }

    #[test]
    fn first_question_materializes_before_comparing_the_last_focus_injection() {
        let temp = tempfile::tempdir().unwrap();
        let dir = tab(temp.path(), "tab-a");
        let input = serde_json::json!({"session_id":"session-a", "prompt":"a real question"});
        run_tab_hook(&dir, "SessionStart", &input, |_, _| panic!()).unwrap();
        let first = run_tab_hook(&dir, "UserPromptSubmit", &input, |workspace, _| {
            fs::write(
                workspace.join("CURRENT_MEETING.md"),
                "authenticated meeting focus",
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
        assert!(first.contains("authenticated meeting focus"));
        let second = run_tab_hook(&dir, "UserPromptSubmit", &input, |_, _| Ok(())).unwrap();
        assert!(second.is_empty());
    }

    #[test]
    fn long_meetings_use_bounded_previews_and_keep_complete_live_guidance() {
        let temp = tempfile::tempdir().unwrap();
        let dir = tab(temp.path(), "tab-long");
        fs::write(dir.join(".live-tab"), "live").unwrap();
        fs::write(
            dir.join("CLAUDE.md"),
            format!(
                "{}{}",
                "base instructions ".repeat(500),
                crate::context::live_transcript_section()
            ),
        )
        .unwrap();
        fs::write(
            dir.join("CURRENT_MEETING.md"),
            "Large meeting ".repeat(8_000),
        )
        .unwrap();
        let output = run_tab_hook(
            &dir,
            "SessionStart",
            &serde_json::json!({}),
            |_, _| panic!(),
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_str(&output).unwrap();
        let context = json["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.chars().count() < 10_000);
        assert!(context.contains(&dir.join("CURRENT_MEETING.md").display().to_string()));
        assert!(context.contains("Large meeting"));
        assert!(context.contains(crate::context::LIVE_TRANSCRIPT_GUIDANCE));
        // A stale live section cannot become guidance for a non-live tab.
        fs::remove_file(dir.join(".live-tab")).unwrap();
        let output = run_tab_hook(
            &dir,
            "SessionStart",
            &serde_json::json!({}),
            |_, _| panic!(),
        )
        .unwrap();
        assert!(!output.contains("## Live Transcript Active"));
    }

    #[test]
    fn session_start_never_materializes_stored_context() {
        let temp = tempfile::tempdir().unwrap();
        let dir = tab(temp.path(), "tab-123");
        set_focus_target(&dir, Some("unread-meeting.md"), false).unwrap();
        run_tab_hook(&dir, "SessionStart", &serde_json::json!({}), |_, _| {
            panic!("must remain deferred")
        })
        .unwrap();
        assert!(!dir.join("CURRENT_MEETING.md").exists());
        assert!(
            run_tab_hook(&dir, "Stop", &serde_json::json!({}), |_, _| panic!())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn upgrade_preserves_tab_settings_and_refreshes_neutral_parent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut store = TabStore::default();
        let id = store.open(root, None, true).unwrap();
        let dir = tab(root, &id);
        fs::create_dir_all(dir.join(".claude")).unwrap();
        let custom = br#"{"model":"custom","hooks":{"Stop":[{"hooks":[{"type":"command","command":"user-hook"}]}]}}"#;
        fs::write(dir.join(".claude/settings.json"), custom).unwrap();
        fs::write(root.join("CLAUDE.md"), "old neutral instructions").unwrap();
        let mut restored = TabStore::default();
        restored.ensure(root).unwrap();
        settings(root).unwrap();
        assert_eq!(fs::read(dir.join(".claude/settings.json")).unwrap(), custom);
        for name in crate::context::ASSISTANT_INSTRUCTION_FILES {
            let text = fs::read_to_string(root.join(name)).unwrap();
            assert!(text.contains("shared assistant root"));
            assert!(!text.contains("old neutral"));
            assert!(text.contains("tabs/$MINUTES_RECALL_TAB/"));
            assert!(text.contains("Read that folder's AGENTS.md"));
            assert!(text.contains("unset or invalid"));
        }
    }

    #[test]
    fn pre_change_tab_transcript_and_new_root_history_both_resume_without_migration() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("synthetic-home");
        let root = temp.path().join("assistant");
        let dir = workspace_at(&root, "tab-old").unwrap();
        for (cwd, id) in [(&dir, "old-session"), (&root, "new-session")] {
            let key: String = cwd
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let path = home
                .join(".claude/projects")
                .join(key)
                .join(format!("{id}.jsonl"));
            private_write(&path, b"synthetic saved turn").unwrap();
            assert!(transcript_available_at(
                &root,
                "tab-old",
                id,
                None,
                Some(&home)
            ));
            let nonexistent_hint = temp
                .path()
                .join("reported-root-project")
                .join(format!("{id}.jsonl"));
            assert!(!nonexistent_hint.exists());
            assert!(transcript_available_at(
                &root,
                "tab-old",
                id,
                Some(&nonexistent_hint),
                Some(&home)
            ));
            assert_eq!(
                crate::commands::recall_tab_claude_args(vec![], &dir, Some(id)),
                vec!["--resume", id]
            );
            fs::write(&path, "").unwrap();
            assert!(!transcript_available_at(
                &root,
                "tab-old",
                id,
                None,
                Some(&home)
            ));
        }
        let reported = temp.path().join("custom-claude/old-session.jsonl");
        private_write(&reported, b"synthetic custom config history").unwrap();
        assert!(transcript_available_at(
            &root,
            "tab-old",
            "old-session",
            Some(&reported),
            None
        ));
    }
}

#[cfg(test)]
mod shell_tests {
    use super::*;
    #[test]
    fn saved_or_active_idle_conversations_require_close_confirmation() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = TabStore::default();
        store.open(temp.path(), None, true).unwrap();
        let tab = &mut store.tabs[0];
        assert!(!requires_close_confirmation(tab));
        tab.claude_active = true;
        assert!(requires_close_confirmation(tab));
        tab.claude_active = false;
        tab.claude_session_id = Some("saved-session".into());
        assert!(requires_close_confirmation(tab));
    }
    #[test]
    fn selected_meeting_title_and_phase_survive_restore() {
        let temp = tempfile::tempdir().unwrap();
        let meeting = temp.path().join("2026-03-04-northwind-call.md");
        fs::write(
            &meeting,
            "not read: metadata was already authorized in the UI inventory",
        )
        .unwrap();
        let mut store = TabStore::default();
        let id = store.open(temp.path(), meeting.to_str(), false).unwrap();
        store.set_presentation(
            &id,
            Some("Northwind Customer Call — SSO Friction"),
            Some("prep"),
        );
        store.save(temp.path()).unwrap();
        let mut restored = TabStore::default();
        restored.ensure(temp.path()).unwrap();
        assert_eq!(
            restored.tabs[0].title,
            "Northwind Customer Call — SSO Friction"
        );
        assert_eq!(restored.tabs[0].phase.as_deref(), Some("prep"));
    }
    #[test]
    fn closing_active_tab_selects_its_neighbour_and_keeps_unrelated_focus() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = TabStore::default();
        let first = store.open(temp.path(), None, true).unwrap();
        let middle = store.open(temp.path(), None, true).unwrap();
        let last = store.open(temp.path(), None, true).unwrap();
        store.remove(&last);
        assert_eq!(store.active.as_deref(), Some(middle.as_str()));
        store.remove(&first);
        assert_eq!(store.active.as_deref(), Some(middle.as_str()));
        store.remove(&middle);
        assert_eq!(store.active, None);
    }
    #[test]
    fn free_chat_titles_are_distinct_and_survive_restore() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = TabStore::default();
        for _ in 0..3 {
            store.open(temp.path(), None, true).unwrap();
        }
        assert_eq!(
            store
                .tabs
                .iter()
                .map(|tab| tab.title.as_str())
                .collect::<Vec<_>>(),
            ["Chat 1", "Chat 2", "Chat 3"]
        );
        // Upgrade the generic titles saved by the first tabs implementation,
        // without changing a name that is already distinct.
        store.tabs[1].title = "Chat".into();
        store.tabs[2].title = "Chat".into();
        store.save(temp.path()).unwrap();
        let mut restored = TabStore::default();
        restored.ensure(temp.path()).unwrap();
        let titles: Vec<_> = restored.tabs.iter().map(|tab| tab.title.clone()).collect();
        assert_eq!(titles, ["Chat 1", "Chat 2", "Chat 3"]);
        let mut again = TabStore::default();
        again.ensure(temp.path()).unwrap();
        assert_eq!(
            again.tabs.iter().map(|tab| &tab.title).collect::<Vec<_>>(),
            titles.iter().collect::<Vec<_>>()
        );
    }
    #[test]
    fn project_hooks_are_idempotent_and_preserve_custom_settings() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::create_dir_all(dir.join(".claude")).unwrap();
        fs::write(dir.join(".claude/settings.json"), r#"{"model":"custom-model","hooks":{"UserPromptSubmit":[{"matcher":"custom","hooks":[{"type":"command","command":"custom-hook"}]}]}}"#).unwrap();
        settings(dir).unwrap();
        settings(dir).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join(".claude/settings.json")).unwrap()).unwrap();
        assert_eq!(value["model"], "custom-model");
        assert_eq!(
            value["hooks"]["UserPromptSubmit"].as_array().unwrap().len(),
            2
        );
        assert_eq!(
            value["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"],
            "custom-hook"
        );
        assert!(!dir.join(".claude/settings.local.json").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(dir.join(".claude/settings.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
    #[cfg(unix)]
    #[test]
    fn project_hooks_never_follow_global_settings_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().join("global");
        let tab = temp.path().join("tab");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&tab).unwrap();
        fs::write(global.join("settings.json"), "untouched").unwrap();
        std::os::unix::fs::symlink(&global, tab.join(".claude")).unwrap();
        assert!(settings(&tab).is_err());
        assert_eq!(
            fs::read_to_string(global.join("settings.json")).unwrap(),
            "untouched"
        );
    }
    #[cfg(unix)]
    #[test]
    fn launch_settings_skips_symlinked_claude_dir_and_settings_file_without_blocking() {
        // Case 1: .claude directory is a legacy symlink to global config.
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().join("global");
        let root_dir_link = temp.path().join("root-dir-link");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&root_dir_link).unwrap();
        fs::write(global.join("settings.json"), "untouched").unwrap();
        std::os::unix::fs::symlink(&global, root_dir_link.join(".claude")).unwrap();

        assert_eq!(ensure_settings_for_launch(&root_dir_link).unwrap(), None);
        assert!(root_dir_link.join(".recall-root").is_file());
        assert!(root_dir_link.join(".claude").is_symlink());
        assert_eq!(
            fs::read_to_string(global.join("settings.json")).unwrap(),
            "untouched"
        );

        // Case 2: .claude is a real directory, .claude/settings.json is a symlink.
        let root_file_link = temp.path().join("root-file-link");
        fs::create_dir_all(root_file_link.join(".claude")).unwrap();
        std::os::unix::fs::symlink(
            global.join("settings.json"),
            root_file_link.join(".claude/settings.json"),
        )
        .unwrap();

        assert_eq!(ensure_settings_for_launch(&root_file_link).unwrap(), None);
        assert!(root_file_link.join(".recall-root").is_file());
        assert_eq!(
            fs::read_to_string(global.join("settings.json")).unwrap(),
            "untouched"
        );

        // Case 3: dangling .claude symlink is also skipped cleanly without error.
        let root_dangling = temp.path().join("root-dangling");
        fs::create_dir_all(&root_dangling).unwrap();
        std::os::unix::fs::symlink(
            temp.path().join("nonexistent"),
            root_dangling.join(".claude"),
        )
        .unwrap();
        assert_eq!(ensure_settings_for_launch(&root_dangling).unwrap(), None);
        assert!(root_dangling.join(".recall-root").is_file());
    }
    #[test]
    fn launch_settings_writes_normal_dir_and_propagates_corrupt_json() {
        let temp = tempfile::tempdir().unwrap();
        let normal = temp.path().join("normal");
        fs::create_dir_all(&normal).unwrap();
        let path = ensure_settings_for_launch(&normal).unwrap().unwrap();
        assert_eq!(path, normal.join(".claude/settings.json"));
        assert!(path.is_file());

        let corrupt = temp.path().join("corrupt");
        fs::create_dir_all(corrupt.join(".claude")).unwrap();
        fs::write(corrupt.join(".claude/settings.json"), "{not-json").unwrap();
        assert!(ensure_settings_for_launch(&corrupt).is_err());
    }
    #[test]
    fn manual_claude_defers_context_until_real_authenticated_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        set_focus_target(dir, Some("/private/meeting.md"), false).unwrap();
        for prompt in ["", " /login", "/model opus"] {
            prepare_prompt_context_with(dir, &serde_json::json!({"prompt":prompt}), |_| {
                panic!("account command must not read context")
            })
            .unwrap();
        }
        assert!(prepare_prompt_context_with(
            dir,
            &serde_json::json!({"prompt":"What did we decide?"}),
            |_| Err("not authenticated".into())
        )
        .is_err());
        let target: FocusTarget =
            serde_json::from_slice(&read_small(&dir.join(".recall-focus.json")).unwrap()).unwrap();
        assert!(!target.context_ready);
        prepare_prompt_context_with(
            dir,
            &serde_json::json!({"prompt":"What did we decide?"}),
            |meeting| {
                assert_eq!(meeting, Some("/private/meeting.md"));
                Ok(())
            },
        )
        .unwrap();
        prepare_prompt_context_with(dir, &serde_json::json!({"prompt":"Next question"}), |_| {
            panic!("do not rematerialize dropped/ready context")
        })
        .unwrap();
    }
    #[test]
    fn explicit_shell_resume_validates_id_and_active_conversation() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = TabStore::default();
        store.open(temp.path(), None, true).unwrap();
        let tab = &mut store.tabs[0];
        tab.shell = true;
        assert!(shell_resume_command(tab).is_err());
        tab.claude_session_id = Some("saved-123".into());
        assert_eq!(
            shell_resume_command(tab).unwrap(),
            "claude --resume saved-123\r"
        );
        tab.claude_active = true;
        assert!(shell_resume_command(tab).is_err());
        tab.claude_active = false;
        tab.claude_session_id = Some("x;touch bad".into());
        assert!(shell_resume_command(tab).is_err());
    }
    #[test]
    fn hook_refresh_tracks_manual_claude_lifecycle_and_session() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = TabStore::default();
        let id = store.open(temp.path(), None, true).unwrap();
        let dir = workspace_at(temp.path(), &id).unwrap();
        let transcript = temp.path().join("manual-session.jsonl");
        fs::write(&transcript, b"synthetic turn\n").unwrap();
        for active in [true, false] {
            private_write(
                &dir.join(STATE),
                &serde_json::to_vec(&HookState {
                    transcript_path: Some(transcript.clone()),
                    status: Status::Done,
                    session_id: Some("manual-session".into()),
                    claude_active: active,
                })
                .unwrap(),
            )
            .unwrap();
            store.refresh(temp.path()).unwrap();
            assert_eq!(store.tabs[0].claude_active, active);
            assert_eq!(
                store.tabs[0].claude_session_id.as_deref(),
                Some("manual-session")
            );
        }
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    #[test]
    fn recording_identity_survives_relay_shutdown_without_guessing_an_artifact() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("recording.pid");
        assert!(recording_capture_id_at(&path).is_none());
        fs::write(&path, "42").unwrap();
        let first = recording_capture_id_at(&path).unwrap();
        assert!(first.starts_with("recording:42:"));
        assert_eq!(recording_capture_id_at(&path).as_ref(), Some(&first));
        fs::write(&path, "43").unwrap();
        assert_ne!(recording_capture_id_at(&path).as_ref(), Some(&first));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn live_without_a_saved_meeting_never_materializes_general_history() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("live");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(".live-tab"), "live").unwrap();
        fs::write(workspace.join("CURRENT_MEETING.md"), "stale meeting").unwrap();
        fs::write(workspace.join("ASSISTANT_CONTEXT.md"), "stale history").unwrap();
        let config = minutes_core::Config {
            output_dir: temp.path().join("missing-corpus-must-not-be-read"),
            ..Default::default()
        };
        crate::commands::materialize_recall_terminal_context(&workspace, &config, None).unwrap();
        assert!(!workspace.join("CURRENT_MEETING.md").exists());
        assert!(!workspace.join("ASSISTANT_CONTEXT.md").exists());
    }

    #[test]
    fn live_admission_at_cap_is_idempotent_and_has_no_invented_meeting() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut store = TabStore::default();
        for _ in 0..LIMIT {
            store.open(root, None, true).unwrap();
        }
        let capture = ActiveCapture {
            id: "relay:producer-a".into(),
            title: "Live call".into(),
        };
        store
            .sync_live_capture_with(root, Some(&capture), |_| None)
            .unwrap();
        assert_eq!(store.tabs.len(), LIMIT);
        assert_eq!(store.pending_live_id.as_deref(), Some("relay:producer-a"));
        let closed = store.tabs[0].id.clone();
        store.remove(&closed);
        store
            .sync_live_capture_with(root, Some(&capture), |_| None)
            .unwrap();
        let id = store.tabs[0].id.clone();
        assert!(store.tabs[0].live);
        assert_eq!(store.tabs[0].title, "Live call");
        assert!(store.tabs[0].meeting_path.is_none());
        assert!(store.pending_live_id.is_none());
        assert_eq!(store.admit_capture(root, &capture).unwrap(), id);
        assert_eq!(store.tabs.len(), LIMIT);
        store.sync_live_capture_with(root, None, |_| None).unwrap();
        assert!(!store.tabs[0].live);
        assert!(store.tabs[0].phase.is_none());
        assert!(store.tabs[0].meeting_path.is_none());
        assert!(!workspace_at(root, &id).unwrap().join(".live-tab").exists());
    }

    #[test]
    fn failed_then_retried_exact_job_moves_only_its_tab_and_focus_on_success() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("assistant");
        let meeting = temp.path().join("renamed-meeting.md");
        fs::write(
            &meeting,
            "synthetic artifact; never materialized by completion",
        )
        .unwrap();
        let mut store = TabStore::default();
        let prep = store.open(&root, None, true).unwrap();
        let capture = ActiveCapture {
            id: "relay:producer-a".into(),
            title: "Live call".into(),
        };
        store
            .sync_live_capture_with(&root, Some(&capture), |_| None)
            .unwrap();
        let id = store.tabs[0].id.clone();
        store
            .record_capture_completion(&root, "relay:other-producer", Some("wrong-job"), None)
            .unwrap();
        assert!(store.tabs[0].capture_job_id.is_none());
        store
            .record_capture_completion(&root, &capture.id, Some("job-a"), None)
            .unwrap();
        let mut job: minutes_core::jobs::ProcessingJob = serde_json::from_value(serde_json::json!({
            "id":"job-a", "mode":"live-transcript", "content_type":"meeting", "title":"Saved call",
            "audio_path":"synthetic.wav", "output_path":meeting, "state":"failed", "created_at":chrono::Local::now()
        })).unwrap();
        for state in [
            minutes_core::jobs::JobState::Failed,
            minutes_core::jobs::JobState::Queued,
            minutes_core::jobs::JobState::Saving,
        ] {
            job.state = state;
            store
                .sync_live_capture_with(&root, None, |tab| {
                    if tab.capture_job_id.as_deref() == Some(&job.id) {
                        completed_job(&job)
                    } else {
                        None
                    }
                })
                .unwrap();
            assert!(store.tabs[0].meeting_path.is_none());
            assert!(!store.tabs[0].capture_complete);
        }
        job.state = minutes_core::jobs::JobState::Complete;
        store
            .sync_live_capture_with(&root, None, |tab| {
                if tab.capture_job_id.as_deref() == Some(&job.id) {
                    completed_job(&job)
                } else {
                    None
                }
            })
            .unwrap();
        let tab = store.tabs.iter().find(|tab| tab.id == id).unwrap();
        assert!(tab.capture_complete);
        assert_eq!(tab.phase.as_deref(), Some("debrief"));
        assert_eq!(tab.title, "Saved call");
        assert_eq!(tab.meeting_path.as_deref(), meeting.to_str());
        let dir = workspace_at(&root, &id).unwrap();
        let focus: FocusTarget =
            serde_json::from_slice(&fs::read(dir.join(".recall-focus.json")).unwrap()).unwrap();
        assert_eq!(focus.meeting_path.as_deref(), meeting.to_str());
        assert!(!focus.context_ready);
        assert!(
            !dir.join("CURRENT_MEETING.md").exists(),
            "completion never reads the meeting into prompt context"
        );
        assert!(store
            .tabs
            .iter()
            .find(|tab| tab.id == prep)
            .unwrap()
            .meeting_path
            .is_none());
        store.save(&root).unwrap();
        fs::remove_file(&meeting).unwrap();
        let mut restored = TabStore::default();
        restored.ensure(&root).unwrap();
        let tab = restored.tabs.iter().find(|tab| tab.id == id).unwrap();
        assert!(tab.meeting_path.is_none());
        assert!(tab.note.as_ref().unwrap().contains("deleted"));
        let focus: FocusTarget =
            serde_json::from_slice(&fs::read(dir.join(".recall-focus.json")).unwrap()).unwrap();
        assert!(focus.meeting_path.is_none());
    }

    #[test]
    fn missing_artifact_or_failed_focus_write_cannot_mark_capture_complete() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("assistant");
        let mut store = TabStore::default();
        let id = store.open(&root, None, true).unwrap();
        let tab = store.tabs.iter_mut().find(|tab| tab.id == id).unwrap();
        finish_tab_capture(
            &root,
            tab,
            temp.path().join("missing.md").to_str().unwrap(),
            None,
        )
        .unwrap();
        assert!(!tab.capture_complete);
        let meeting = temp.path().join("saved.md");
        fs::write(&meeting, "synthetic").unwrap();
        let blocked = temp.path().join("not-a-directory");
        fs::write(&blocked, "blocked").unwrap();
        assert!(finish_tab_capture(&blocked, tab, meeting.to_str().unwrap(), None).is_err());
        assert!(
            !tab.capture_complete,
            "observer must be able to retry a focus-file failure"
        );
    }
}

#[cfg(test)]
mod manifest_tests {
    use super::*;

    fn hook_update(root: &Path, id: &str, event: &str) {
        let transcript = root.join("probe-session.jsonl");
        fs::write(&transcript, b"synthetic turn").unwrap();
        let state = HookState {
            transcript_path: Some(transcript),
            claude_active: true,
            status: status_for_event(event, &serde_json::json!({})).unwrap(),
            session_id: Some("probe-session".into()),
        };
        private_write(
            &workspace_at(root, id).unwrap().join(STATE),
            &serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn new_tab_survives_first_turn_hook_change_and_reload() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut authoritative = TabStore::default();
        let old = authoritative.open(root, None, true).unwrap();
        let meeting = root.join("meeting.md");
        fs::write(&meeting, "synthetic meeting").unwrap();
        let new = authoritative.open(root, meeting.to_str(), true).unwrap();
        for event in ["SessionStart", "UserPromptSubmit", "Stop"] {
            hook_update(root, &new, event);
            authoritative.refresh(root).unwrap();
            authoritative
                .sync_live_capture_with(root, None, |_| None)
                .unwrap();
            authoritative.save(root).unwrap();
            let persisted: TabStore =
                serde_json::from_slice(&fs::read(root.join(MANIFEST)).unwrap()).unwrap();
            assert_eq!(persisted.tabs.len(), 2);
            assert_eq!(persisted.active.as_deref(), Some(new.as_str()));
        }
        let mut restored = TabStore::default();
        restored.ensure(root).unwrap();
        assert!(restored.tabs.iter().any(|tab| tab.id == old));
        assert!(restored.tabs.iter().any(|tab| tab.id == new));
        assert_eq!(restored.active.as_deref(), Some(new.as_str()));
    }
}
