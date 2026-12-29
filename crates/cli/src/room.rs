//! `minutes room`: universal bring-your-own-harness launcher (RFC 0009), with
//! optional terminal host adapters (RFC 0008, Part 2).
//!
//! Every host launches the user's agent directly inside the declarative
//! harness workspace (`AGENTS.md`, `CLAUDE.md`, `skills/live/SKILL.md`,
//! `live/transcript.md`, `live/notes.md`; see `minutes_core::workspace`):
//!
//! - `plain` (default outside Rex/herdr): runs the agent in the current
//!   terminal, or just prepares the workspace. `--print-path` prints it.
//! - `rex` / `herdr`: open a transcript view pane plus the agent pane.
//!
//! Hard constraints enforced here (RFC 0004, RFC 0008, RFC 0009):
//! - Restricted (no-capture sensitive) sessions never get a workspace; the
//!   room refuses to open while one is active.
//! - Capture never runs in a workspace pane and is never auto-resumed. The room
//!   only opens read-only view panes (`minutes transcript --follow`) and the
//!   user's agent pane; recording/live stays in the desktop app or a separate
//!   capture command.
//! - Context is never pushed into an agent by typing into its terminal (`rex
//!   send` / `hc send`). Instead, the agent starts in the workspace (unless
//!   `--cwd` points to a custom directory, which Minutes never modifies).
//! - Minutes never edits the user's terminal config (`init.lua`). Use
//!   `--print-resume-rule` to print the opt-in Rex resume snippet.
//! - Speaker corrections (`minutes room corrections`) are proposed by
//!   harnesses as files and decided only by a person: confirming records a
//!   private human decision and updates `live/speakers.yaml`; it never
//!   rewrites transcripts or enrolls voiceprints.

use crate::program_resume;
use anyhow::{bail, Context, Result};
use minutes_core::meeting_doc::{build_memory_prep_cards, MeetingDocError, MeetingDocStore};
use minutes_core::scoped_room::{
    detect_isolation_backend, IsolationBackend, RoomMode, ScopedRoomExporter, ScopedRoomSpec,
    TrustMode, DEFAULT_MAX_SCOPED_MEETINGS,
};
use minutes_core::workspace::{
    CorrectionConfidence, CorrectionDecision, CorrectionList, HarnessWorkspace, SessionLifecycle,
    WorkspaceError,
};
use minutes_core::Config;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Supported terminal workspace hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceHost {
    Rex,
    Herdr,
    /// The current terminal: no panes, the agent (if any) runs in-place.
    Plain,
}

impl WorkspaceHost {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rex => "rex",
            Self::Herdr => "herdr",
            Self::Plain => "plain",
        }
    }

    /// Declared host capabilities per RFC 0008.
    pub fn capabilities(self) -> HostCapabilities {
        match self {
            Self::Rex => HostCapabilities {
                open_layout: true,
                program_status_osc7501: true,
                program_resume_osc7577: true,
                preemptible_agent_delivery: false,
            },
            Self::Herdr => HostCapabilities {
                open_layout: true,
                program_status_osc7501: false,
                program_resume_osc7577: true,
                preemptible_agent_delivery: false,
            },
            Self::Plain => HostCapabilities {
                open_layout: false,
                program_status_osc7501: false,
                program_resume_osc7577: false,
                preemptible_agent_delivery: false,
            },
        }
    }
}

/// Capabilities declared by a workspace host adapter (RFC 0008).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct HostCapabilities {
    pub open_layout: bool,
    pub program_status_osc7501: bool,
    pub program_resume_osc7577: bool,
    /// Typing into an agent terminal is not cancellable and collides with user
    /// input, so no terminal host declares preemptible agent delivery.
    pub preemptible_agent_delivery: bool,
}

/// Host selector from `--host`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostSelection {
    Auto,
    Rex,
    Herdr,
    Plain,
}

impl HostSelection {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "rex" => Ok(Self::Rex),
            "herdr" => Ok(Self::Herdr),
            "plain" => Ok(Self::Plain),
            other => bail!("unsupported host '{other}' (expected auto, plain, rex, or herdr)"),
        }
    }
}

/// Inputs to `minutes room`.
#[derive(Debug, Clone)]
pub struct RoomArgs {
    pub host: HostSelection,
    pub mode: RoomMode,
    pub scoped: bool,
    pub allow_network: bool,
    pub allow_read: Vec<PathBuf>,
    pub allow_env: Vec<String>,
    pub scope_person: Option<String>,
    pub scope_meeting: Option<String>,
    pub max_meetings: usize,
    pub print_profile: bool,
    pub keep_room: bool,
    pub rex_session: Option<String>,
    pub label: String,
    pub agent: Option<String>,
    pub no_agent: bool,
    pub with_doc: bool,
    pub doc_session: Option<String>,
    pub prep: bool,
    pub prep_topic: Option<String>,
    pub prep_person: Option<String>,
    pub cwd: Option<PathBuf>,
    pub print_resume_rule: bool,
    pub print_path: bool,
    pub dry_run: bool,
    pub json: bool,
}

/// Planned pane command (pure data; testable without spawning external binaries).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// Structured result emitted by `minutes room --json` (and used in text summary).
#[derive(Debug, Clone, Serialize)]
pub struct RoomResult {
    pub host: WorkspaceHost,
    pub trust_mode: TrustMode,
    pub mode: RoomMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation_backend: Option<IsolationBackend>,
    pub capabilities: HostCapabilities,
    pub dry_run: bool,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_block_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_block_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_block_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prep_cards_seeded: Option<usize>,
    pub workspace_dir: String,
    /// Active live session published in the workspace, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exported_meetings: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_restricted: Option<usize>,
    pub commands: Vec<PlannedCommand>,
}

/// Environment snapshot used for deterministic host detection and testing.
#[derive(Debug, Clone, Default)]
pub struct HostEnv {
    pub rex_session: Option<String>,
    pub rex_block: Option<String>,
    pub herdr_env: Option<String>,
    pub has_rex_bin: bool,
    pub has_hc_bin: bool,
}

impl HostEnv {
    pub fn detect() -> Self {
        Self {
            rex_session: non_empty_env("REX_SESSION"),
            rex_block: non_empty_env("REX_BLOCK"),
            herdr_env: non_empty_env("HERDR_ENV"),
            has_rex_bin: find_in_path("rex").is_some(),
            has_hc_bin: find_in_path("hc").is_some(),
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{binary}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

/// Choose which workspace host to target based on explicit flag + environment.
pub fn resolve_host(selection: HostSelection, env: &HostEnv) -> Result<WorkspaceHost> {
    match selection {
        HostSelection::Rex => {
            if !env.has_rex_bin {
                bail!("`rex` was not found on PATH. Install Rex or pass `--host herdr`.");
            }
            Ok(WorkspaceHost::Rex)
        }
        HostSelection::Herdr => {
            if !env.has_hc_bin {
                bail!(
                    "`hc` (herdr CLI) was not found on PATH. Install herdr or pass `--host rex`."
                );
            }
            Ok(WorkspaceHost::Herdr)
        }
        HostSelection::Plain => Ok(WorkspaceHost::Plain),
        HostSelection::Auto => {
            if (env.rex_session.is_some() || env.rex_block.is_some()) && env.has_rex_bin {
                return Ok(WorkspaceHost::Rex);
            }
            if env.herdr_env.as_deref() == Some("1") && env.has_hc_bin {
                return Ok(WorkspaceHost::Herdr);
            }
            // Outside a Rex or herdr session, use the current terminal. Pane
            // hosts are opt-in (`--host rex|herdr`), never a requirement.
            Ok(WorkspaceHost::Plain)
        }
    }
}

fn validate_label(label: &str) -> Result<String> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        bail!("--label cannot be empty");
    }
    if trimmed.len() > 64 {
        bail!("--label must be 64 characters or fewer");
    }
    if trimmed.chars().any(|c| c.is_control()) {
        bail!("--label cannot contain control characters");
    }
    Ok(trimmed.to_string())
}

/// Split a command string like `claude --model sonnet` into argv without
/// invoking a shell. Supports single and double quotes and rejects unclosed
/// quotes or control characters.
pub fn split_command_line(input: &str) -> Result<Vec<String>> {
    if input.chars().any(|c| c.is_control()) {
        bail!("agent command cannot contain control characters");
    }
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => {
                    if let Some(&next) = chars.peek() {
                        if next == '"' || next == '\\' {
                            current.push(chars.next().unwrap());
                        } else {
                            current.push('\\');
                        }
                    } else {
                        current.push('\\');
                    }
                }
                _ => current.push(ch),
            },
            Some(_) => unreachable!(),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_token = true;
                }
            },
        }
    }

    if quote.is_some() {
        bail!("unclosed quote in --agent command");
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

fn resolve_agent_argv(args: &RoomArgs, config: &Config) -> Result<Option<Vec<String>>> {
    if args.no_agent {
        return Ok(None);
    }
    let cmd = args
        .agent
        .as_deref()
        .unwrap_or(config.assistant.agent.as_str())
        .trim();
    if cmd.is_empty() {
        return Ok(None);
    }
    let mut argv = if args.agent.is_some() {
        split_command_line(cmd)?
    } else {
        if cmd.chars().any(|c| c.is_control()) {
            bail!("configured assistant.agent cannot contain control characters");
        }
        vec![cmd.to_string()]
    };
    if argv.is_empty() {
        return Ok(None);
    }
    // Only inherit configured agent_args when using the configured default agent.
    if args.agent.is_none() {
        for arg in &config.assistant.agent_args {
            if arg.chars().any(|c| c.is_control()) {
                bail!("configured assistant.agent_args cannot contain control characters");
            }
            argv.push(arg.clone());
        }
    }
    Ok(Some(argv))
}

fn resolve_minutes_command() -> String {
    // Prefer bare `"minutes"` when available on PATH so OSC 7577 trust rules
    // matching `{ "minutes", "transcript" }` stay valid across upgrades.
    if find_in_path("minutes").is_some() {
        return "minutes".to_string();
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "minutes".to_string())
}

/// Honest refusal shown whenever a restricted session is active.
pub const RESTRICTED_ROOM_MESSAGE: &str = "A restricted (no-capture) sensitive meeting is active. Minutes never opens a harness workspace or emits agent instructions for restricted sessions. Run `minutes sensitive stop` when it ends, then retry.";

/// True when any recording or live transcript process holds its PID lock.
fn capture_is_active() -> bool {
    minutes_core::pid::inspect_pid_file(&minutes_core::pid::pid_path()).is_active()
        || minutes_core::pid::inspect_pid_file(&minutes_core::pid::live_transcript_pid_path())
            .is_active()
}

/// Materialize (or revalidate) the declarative workspace for a room: archive a
/// `live/` left behind by a dead capture, then regenerate `AGENTS.md`,
/// `CLAUDE.md`, and `skills/live/SKILL.md`. Refuses while restricted.
pub fn prepare_room_workspace(
    workspace: &HarnessWorkspace,
    capture_active: bool,
) -> Result<minutes_core::workspace::MaterializeReport> {
    if workspace.restricted_now() {
        bail!(RESTRICTED_ROOM_MESSAGE);
    }
    workspace.archive_stale_live(capture_active);
    match workspace.materialize() {
        Ok(report) => Ok(report),
        Err(WorkspaceError::Restricted) => bail!(RESTRICTED_ROOM_MESSAGE),
        Err(error) => Err(error).with_context(|| {
            format!(
                "preparing harness workspace at {}",
                workspace.root().display()
            )
        }),
    }
}

/// `minutes room corrections …`: review harness-proposed speaker corrections.
#[derive(clap::Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum CorrectionsAction {
    /// List proposals in live/corrections/ with their human decision status
    List {
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Confirm a proposal: record the speaker as human-confirmed (no transcript rewrite, no voiceprint)
    Confirm {
        /// Correction id (the proposal's file stem)
        id: String,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Dismiss a proposal; speaker identity is left untouched
    Dismiss {
        /// Correction id (the proposal's file stem)
        id: String,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
}

/// List preserved/active Scoped Rooms under `~/.minutes/scoped-rooms/`.
pub fn cmd_room_list(ttl_hours: u64, json: bool, config: &Config) -> Result<()> {
    let exporter = ScopedRoomExporter::for_config(config);
    let ttl = std::time::Duration::from_secs(ttl_hours.saturating_mul(3600));
    let rooms = exporter.list_rooms(ttl)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rooms)?);
        return Ok(());
    }
    if rooms.is_empty() {
        println!("No scoped rooms found.");
        return Ok(());
    }
    for room in rooms {
        let mode = room
            .mode
            .map(|m| m.as_str())
            .unwrap_or(if room.has_manifest {
                "unknown"
            } else {
                "partial"
            });
        let status = if room.stale { "stale" } else { "fresh" };
        println!(
            "{}  [{} | {} | {}m old]  {}",
            room.room_id,
            mode,
            status,
            room.age_secs / 60,
            room.root.display()
        );
    }
    Ok(())
}

/// Remove stale Scoped Rooms older than `ttl_hours`.
pub fn cmd_room_prune(ttl_hours: u64, dry_run: bool, json: bool, config: &Config) -> Result<()> {
    let exporter = ScopedRoomExporter::for_config(config);
    let ttl = std::time::Duration::from_secs(ttl_hours.saturating_mul(3600));
    let report = exporter.prune_expired_rooms(ttl, dry_run)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let verb = if dry_run { "Would remove" } else { "Removed" };
    println!(
        "{verb} {} stale scoped room(s); kept {} (TTL: {}h).",
        report.removed_ids.len(),
        report.kept_ids.len(),
        ttl_hours
    );
    for id in &report.removed_ids {
        println!("  - {id}");
    }
    for (id, err) in &report.failed_ids {
        eprintln!("  ! failed to remove {id}: {err}");
    }
    Ok(())
}

/// Run a corrections action against the default workspace's active session.
pub fn cmd_room_corrections(action: CorrectionsAction, config: &Config) -> Result<()> {
    use std::io::Write as _;

    let deciding = !matches!(action, CorrectionsAction::List { .. });
    if deciding && !crate::assistant_policy_allows_restricted_content() {
        bail!("speaker corrections are confirmed or dismissed by a person, not under the active assistant policy");
    }
    let output = run_corrections(&HarnessWorkspace::for_config(config), &action)?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(output.as_bytes())?;
    stdout.write_all(b"\n")?;
    Ok(())
}

/// Execute `action` and render its output (JSON or text).
pub fn run_corrections(workspace: &HarnessWorkspace, action: &CorrectionsAction) -> Result<String> {
    let session_id = active_correction_session(workspace)?;
    let map_err = |error: WorkspaceError| match error {
        WorkspaceError::Restricted => anyhow::anyhow!(RESTRICTED_ROOM_MESSAGE),
        other => anyhow::Error::new(other),
    };
    match action {
        CorrectionsAction::List { json } => {
            let list = workspace.list_corrections(&session_id).map_err(map_err)?;
            if *json {
                Ok(serde_json::to_string_pretty(&list)?)
            } else {
                Ok(render_corrections(&list))
            }
        }
        CorrectionsAction::Confirm { id, json } => {
            let decision = workspace
                .confirm_correction(&session_id, id)
                .map_err(map_err)?;
            render_decision(&decision, *json)
        }
        CorrectionsAction::Dismiss { id, json } => {
            let decision = workspace
                .dismiss_correction(&session_id, id)
                .map_err(map_err)?;
            render_decision(&decision, *json)
        }
    }
}

fn active_correction_session(workspace: &HarnessWorkspace) -> Result<String> {
    if workspace.restricted_now() {
        bail!(RESTRICTED_ROOM_MESSAGE);
    }
    workspace
        .read_session_meta()
        .filter(|meta| meta.lifecycle == SessionLifecycle::Active)
        .map(|meta| meta.session_id)
        .with_context(|| {
            format!(
                "no active live session in {}; speaker corrections exist only while a non-restricted call is being captured",
                workspace.root().display()
            )
        })
}

fn render_corrections(list: &CorrectionList) -> String {
    let mut out = String::from("Speaker corrections:\n");
    if list.corrections.is_empty() {
        out.push_str("  (none proposed in live/corrections/)\n");
    }
    for listed in &list.corrections {
        let c = &listed.correction;
        let confidence = match c.confidence {
            Some(CorrectionConfidence::Level(level)) => {
                format!(", {}", format!("{level:?}").to_lowercase())
            }
            Some(CorrectionConfidence::Score(score)) => format!(", {score:.2}"),
            None => String::new(),
        };
        out.push_str(&format!(
            "  [{}] {}  {} → {}  ({}{confidence})\n      evidence: {}\n",
            c.status,
            c.id,
            c.speaker_label,
            c.proposed_name,
            c.proposed_by,
            c.evidence.trim()
        ));
        if listed.unverified_status_claim {
            out.push_str(
                "      note: the file claims a decision no person made; treated as pending\n",
            );
        }
    }
    if !list.invalid.is_empty() {
        out.push_str("Rejected proposal files:\n");
        for invalid in &list.invalid {
            out.push_str(&format!("  {}: {}\n", invalid.file, invalid.reason));
        }
    }
    out.push_str(
        "Confirm with `minutes room corrections confirm <id>` or dismiss with `minutes room corrections dismiss <id>`.",
    );
    out
}

fn render_decision(decision: &CorrectionDecision, json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string_pretty(decision)?);
    }
    Ok(match decision.status {
        minutes_core::workspace::CorrectionStatus::Confirmed => format!(
            "Confirmed {}: {} = {} (listed in live/speakers.yaml as human_confirmed; transcript unchanged, no voiceprint enrolled)",
            decision.id, decision.speaker_label, decision.name
        ),
        _ => format!(
            "Dismissed {}: {} stays as is",
            decision.id, decision.speaker_label
        ),
    })
}

/// Resolve where the room's panes and agent start. A custom `--cwd` is
/// validated and returned untouched; otherwise the managed workspace is
/// materialized (skipped on dry runs, which must not write).
pub fn resolve_room_dir(
    cwd: Option<&Path>,
    workspace: &HarnessWorkspace,
    capture_active: bool,
    dry_run: bool,
) -> Result<PathBuf> {
    if let Some(dir) = cwd {
        if !dir.is_dir() {
            bail!(
                "--cwd path does not exist or is not a directory: {}",
                dir.display()
            );
        }
        return Ok(dir.to_path_buf());
    }
    if !dry_run {
        prepare_room_workspace(workspace, capture_active)?;
    }
    Ok(workspace.root().to_path_buf())
}

/// Build the in-terminal agent command for the plain host.
pub fn build_plain_agent_command(agent_argv: &[String]) -> PlannedCommand {
    PlannedCommand {
        program: agent_argv[0].clone(),
        args: agent_argv[1..].to_vec(),
    }
}

/// Build the Rex CLI command to create the room's transcript view window (or
/// new session if no Rex session is targeted).
pub fn build_rex_open_command(
    session: Option<&str>,
    label: &str,
    cwd: &Path,
    minutes_bin: &str,
) -> PlannedCommand {
    let cwd_str = cwd.to_string_lossy().into_owned();
    let mut args = Vec::new();
    if let Some(session_id) = session {
        args.extend([
            "window".to_string(),
            "new".to_string(),
            "-s".to_string(),
            session_id.to_string(),
            label.to_string(),
            "--cwd".to_string(),
            cwd_str,
            "--keep-open".to_string(),
            "--json".to_string(),
            "--".to_string(),
            minutes_bin.to_string(),
            "transcript".to_string(),
            "--follow".to_string(),
        ]);
    } else {
        args.extend([
            "new".to_string(),
            format!("minutes-{label}"),
            "--window".to_string(),
            label.to_string(),
            "--cwd".to_string(),
            cwd_str,
            "--keep-open".to_string(),
            "--json".to_string(),
            "--".to_string(),
            minutes_bin.to_string(),
            "transcript".to_string(),
            "--follow".to_string(),
        ]);
    }
    PlannedCommand {
        program: "rex".to_string(),
        args,
    }
}

/// Build the Rex CLI command to split the agent pane right beside the
/// transcript view block.
pub fn build_rex_agent_split_command(
    session_id: &str,
    transcript_block_id: &str,
    cwd: &Path,
    agent_argv: &[String],
) -> PlannedCommand {
    let agent_label = Path::new(&agent_argv[0])
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("agent")
        .to_string();
    let mut args = vec![
        "split".to_string(),
        "-s".to_string(),
        session_id.to_string(),
        "-b".to_string(),
        transcript_block_id.to_string(),
        "--split=right".to_string(),
        "--ratio".to_string(),
        "55".to_string(),
        "--cwd".to_string(),
        cwd.to_string_lossy().into_owned(),
        "--label".to_string(),
        agent_label,
        "--json".to_string(),
        "--".to_string(),
    ];
    args.extend(agent_argv.iter().cloned());
    PlannedCommand {
        program: "rex".to_string(),
        args,
    }
}

/// Build the Rex CLI command to split a read-only `minutes doc watch` pane
/// beneath the transcript view block.
pub fn build_rex_doc_split_command(
    session_id: &str,
    transcript_block_id: &str,
    cwd: &Path,
    minutes_bin: &str,
    doc_session: Option<&str>,
) -> PlannedCommand {
    let mut args = vec![
        "split".to_string(),
        "-s".to_string(),
        session_id.to_string(),
        "-b".to_string(),
        transcript_block_id.to_string(),
        "--split=bottom".to_string(),
        "--ratio".to_string(),
        "50".to_string(),
        "--cwd".to_string(),
        cwd.to_string_lossy().into_owned(),
        "--label".to_string(),
        "doc".to_string(),
        "--keep-open".to_string(),
        "--json".to_string(),
        "--".to_string(),
        minutes_bin.to_string(),
        "doc".to_string(),
        "watch".to_string(),
    ];
    if let Some(session) = doc_session.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--session".to_string());
        args.push(session.to_string());
    }
    PlannedCommand {
        program: "rex".to_string(),
        args,
    }
}

fn sanitize_herdr_label_value(label: &str) -> String {
    let cleaned: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "meeting".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Build the herdr CLI command to launch the read-only transcript view terminal.
///
/// Uses `--bg --no-parent --no-notify --keep` so `hc run` returns immediately,
/// never types notes into the launching parent terminal (RFC 0008), and
/// preserves OSC 7577 recovery on restart.
pub fn build_herdr_transcript_command(
    label: &str,
    cwd: &Path,
    minutes_bin: &str,
) -> PlannedCommand {
    let room_tag = sanitize_herdr_label_value(label);
    PlannedCommand {
        program: "hc".to_string(),
        args: vec![
            "run".to_string(),
            "--bg".to_string(),
            "--no-parent".to_string(),
            "--no-notify".to_string(),
            "--keep".to_string(),
            "--cwd".to_string(),
            cwd.to_string_lossy().into_owned(),
            "--label".to_string(),
            format!("room={room_tag}"),
            "--label".to_string(),
            "role=transcript".to_string(),
            "--json".to_string(),
            "--".to_string(),
            minutes_bin.to_string(),
            "transcript".to_string(),
            "--follow".to_string(),
        ],
    }
}

/// Build the herdr CLI command to launch the companion agent terminal.
///
/// Uses `--bg --no-parent --no-notify` so `hc run` returns immediately and
/// never types notes into the launching terminal.
pub fn build_herdr_agent_command(label: &str, cwd: &Path, agent_argv: &[String]) -> PlannedCommand {
    let room_tag = sanitize_herdr_label_value(label);
    let mut args = vec![
        "run".to_string(),
        "--bg".to_string(),
        "--no-parent".to_string(),
        "--no-notify".to_string(),
        "--cwd".to_string(),
        cwd.to_string_lossy().into_owned(),
        "--label".to_string(),
        format!("room={room_tag}"),
        "--label".to_string(),
        "role=agent".to_string(),
        "--json".to_string(),
        "--".to_string(),
    ];
    args.extend(agent_argv.iter().cloned());
    PlannedCommand {
        program: "hc".to_string(),
        args,
    }
}

/// Build the herdr CLI command to launch the read-only live meeting doc pane.
pub fn build_herdr_doc_command(
    label: &str,
    cwd: &Path,
    minutes_bin: &str,
    doc_session: Option<&str>,
) -> PlannedCommand {
    let room_tag = sanitize_herdr_label_value(label);
    let mut args = vec![
        "run".to_string(),
        "--bg".to_string(),
        "--no-parent".to_string(),
        "--no-notify".to_string(),
        "--keep".to_string(),
        "--cwd".to_string(),
        cwd.to_string_lossy().into_owned(),
        "--label".to_string(),
        format!("room={room_tag}"),
        "--label".to_string(),
        "role=doc".to_string(),
        "--json".to_string(),
        "--".to_string(),
        minutes_bin.to_string(),
        "doc".to_string(),
        "watch".to_string(),
    ];
    if let Some(session) = doc_session.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--session".to_string());
        args.push(session.to_string());
    }
    PlannedCommand {
        program: "hc".to_string(),
        args,
    }
}

/// Parse a herdr terminal identifier from `hc run --json`.
pub fn parse_herdr_terminal_id(json_text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json_text.trim()).ok()?;
    first_string(&value, &["id", "address", "name"]).or_else(|| {
        value
            .get("terminal")
            .and_then(|t| first_string(t, &["id", "address", "name"]))
    })
}

/// Parse Rex JSON output from `rex new --json`, `rex window new --json`, or
/// `rex split --json`, tolerating minor schema differences across preview versions.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RexIds {
    pub session_id: Option<String>,
    pub window_id: Option<String>,
    pub block_id: Option<String>,
}

pub fn parse_rex_ids(json_text: &str) -> Result<RexIds> {
    let value: serde_json::Value =
        serde_json::from_str(json_text.trim()).context("parsing JSON output from rex")?;
    let initial_window = value
        .get("initial_windows")
        .and_then(|arr| arr.as_array())
        .and_then(|arr| arr.first());
    let session_id = first_string(&value, &["session_id"]).or_else(|| {
        value
            .get("session")
            .and_then(|s| first_string(s, &["session_id", "id"]))
    });
    let window_id = first_string(&value, &["window_id"])
        .or_else(|| initial_window.and_then(|w| first_string(w, &["window_id", "id"])))
        .or_else(|| {
            value
                .get("window")
                .and_then(|w| first_string(w, &["window_id", "id"]))
        });
    let block_id = first_string(&value, &["block_id", "focused_block_id"])
        .or_else(|| first_block_id_from_array(&value))
        .or_else(|| initial_window.and_then(first_block_id_from_array))
        .or_else(|| {
            value
                .get("block")
                .and_then(|b| first_string(b, &["block_id", "id"]))
        })
        .or_else(|| {
            value
                .get("window")
                .and_then(|w| first_string(w, &["focused_block_id", "block_id"]))
        });
    Ok(RexIds {
        session_id,
        window_id,
        block_id,
    })
}

fn first_block_id_from_array(value: &serde_json::Value) -> Option<String> {
    value
        .get("block_ids")
        .and_then(|arr| arr.as_array())
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn first_string(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = value.get(*key).and_then(|v| v.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn run_planned(cmd: &PlannedCommand) -> Result<String> {
    let output = Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("failed to launch `{}`", cmd.program))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "`{} {}` failed ({}): {}",
            cmd.program,
            cmd.args.join(" "),
            output.status,
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Build the `minutes doc prep` command shown in dry-run plans when room
/// local-memory prep is requested.
pub fn build_room_prep_command(
    minutes_bin: &str,
    topic: Option<&str>,
    person: Option<&str>,
    doc_session: Option<&str>,
) -> PlannedCommand {
    let mut args = vec!["doc".to_string(), "prep".to_string()];
    if let Some(topic) = topic.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--topic".to_string());
        args.push(topic.to_string());
    }
    if let Some(person) = person.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--person".to_string());
        args.push(person.to_string());
    }
    if let Some(session) = doc_session.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--session".to_string());
        args.push(session.to_string());
    }
    PlannedCommand {
        program: minutes_bin.to_string(),
        args,
    }
}

/// Seed cited, policy-authorized local-memory prep cards into the live meeting
/// doc store. Initializes the doc first when `--doc-session` was explicitly
/// provided and no doc exists yet. Returns `Ok(None)` when no active doc exists
/// and no session was specified so room launch still succeeds cleanly.
pub fn seed_room_memory_prep(
    store: &MeetingDocStore,
    config: &Config,
    doc_session: Option<&str>,
    label: &str,
    topic: Option<&str>,
    person: Option<&str>,
) -> Result<Option<usize>> {
    let session = doc_session.map(str::trim).filter(|s| !s.is_empty());
    let has_doc = match store.load(session) {
        Ok(_) => true,
        Err(MeetingDocError::NotFound) => {
            if let Some(session_id) = session {
                store.init(session_id, Some(label.to_string()), &[])?;
                true
            } else {
                false
            }
        }
        Err(err) => return Err(err.into()),
    };

    if !has_doc {
        return Ok(None);
    }

    let cards = build_memory_prep_cards(config, topic, person, 6)?;
    let outcome = store.apply_memory_prep(session, &cards)?;
    Ok(Some(outcome.advice_added + outcome.questions_proposed))
}

/// Entry point for `minutes room`.
pub fn cmd_room(args: RoomArgs, config: &Config) -> Result<()> {
    if args.print_resume_rule {
        println!("{}", program_resume::rex_trust_rule_snippet());
        return Ok(());
    }

    let label = validate_label(&args.label)?;
    if let Some(ref s) = args.doc_session {
        if s.chars().any(|c| c.is_control()) {
            bail!("--doc-session cannot contain control characters");
        }
    }
    if let Some(ref s) = args.prep_topic {
        if s.chars().any(|c| c.is_control()) {
            bail!("--prep-topic cannot contain control characters");
        }
    }
    if let Some(ref s) = args.prep_person {
        if s.chars().any(|c| c.is_control()) {
            bail!("--prep-person cannot contain control characters");
        }
    }
    let wants_prep = args.prep || args.prep_topic.is_some() || args.prep_person.is_some();
    let workspace = HarnessWorkspace::for_config(config);
    if workspace.restricted_now() {
        bail!(RESTRICTED_ROOM_MESSAGE);
    }
    let capture_active = capture_is_active();

    if args.scoped {
        return run_scoped_room(&args, &label, config, &workspace);
    }

    if args.print_path {
        if args.cwd.is_some() {
            bail!(
                "--print-path reports Minutes' managed workspace and cannot be combined with --cwd"
            );
        }
        let report = prepare_room_workspace(&workspace, capture_active)?;
        println!("{}", report.root.display());
        return Ok(());
    }

    let env = HostEnv::detect();
    let host = resolve_host(args.host, &env)?;
    let agent_argv = resolve_agent_argv(&args, config)?;
    let minutes_bin = resolve_minutes_command();

    let workspace_dir = resolve_room_dir(
        args.cwd.as_deref(),
        &workspace,
        capture_active,
        args.dry_run,
    )?;

    let prep_cards_seeded = if wants_prep && !args.dry_run {
        seed_room_memory_prep(
            &MeetingDocStore::default_store(),
            config,
            args.doc_session.as_deref(),
            &label,
            args.prep_topic.as_deref(),
            args.prep_person.as_deref(),
        )?
    } else {
        None
    };

    let mut result = match host {
        WorkspaceHost::Rex => run_rex_room(
            &args,
            &env,
            &label,
            &workspace_dir,
            &minutes_bin,
            agent_argv.as_deref(),
        )?,
        WorkspaceHost::Herdr => run_herdr_room(
            &args,
            &label,
            &workspace_dir,
            &minutes_bin,
            agent_argv.as_deref(),
        )?,
        WorkspaceHost::Plain => {
            run_plain_room(&args, &label, &workspace_dir, agent_argv.as_deref())?
        }
    };
    result.prep_cards_seeded = prep_cards_seeded;
    result.live_session_id = workspace.read_session_meta().map(|meta| meta.session_id);
    if wants_prep && args.dry_run {
        result.commands.insert(
            0,
            build_room_prep_command(
                &minutes_bin,
                args.prep_topic.as_deref(),
                args.prep_person.as_deref(),
                args.doc_session.as_deref(),
            ),
        );
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if args.dry_run {
        eprintln!("Minutes room plan ({}):", result.host.as_str());
        eprintln!("  Workspace: {}", result.workspace_dir);
        for cmd in &result.commands {
            println!("{} {}", cmd.program, cmd.args.join(" "));
        }
    } else if result.host == WorkspaceHost::Plain {
        if agent_argv.is_none() {
            print_plain_room_guide(
                &result.workspace_dir,
                &workspace.live_dir(),
                args.mode,
                args.with_doc,
            );
        }
    } else {
        let panes = if args.with_doc {
            "transcript + doc panes ready"
        } else {
            "transcript pane ready"
        };
        eprintln!(
            "Opened Minutes room '{}' in {} ({panes}).",
            result.label,
            result.host.as_str()
        );
        eprintln!("  Workspace: {}", result.workspace_dir);
        eprintln!(
            "  Live:      {} holds transcript.md (read-only) and notes.md (shared) while a call is captured.",
            workspace.live_dir().display()
        );
        if wants_prep {
            match result.prep_cards_seeded {
                Some(count) => {
                    eprintln!("  Prep:      seeded {count} cited local-memory card(s) into the live meeting doc.");
                }
                None => {
                    eprintln!("  Prep:      no active meeting doc yet — run `minutes doc init && minutes doc prep` once capture starts (or pass `--doc-session <id>`).");
                }
            }
        }
        eprintln!("  Capture:   start recording in Minutes.app or run `minutes live` / `minutes record` in another pane.");
        if result.host == WorkspaceHost::Rex {
            eprintln!("  Resume:    run `minutes room --print-resume-rule` for optional Rex restart-resume setup.");
        }
    }

    Ok(())
}

fn print_plain_room_guide(workspace_dir: &str, live_dir: &Path, mode: RoomMode, with_doc: bool) {
    eprintln!(
        "Minutes workspace ready (plain terminal, Trusted Local, mode: {}).",
        mode.as_str()
    );
    eprintln!("  Workspace: {workspace_dir}");
    eprintln!("  Skill:     {}", mode.skill_path());
    eprintln!("  Open it:   cd \"{workspace_dir}\" && codex   (or claude, opencode, pi, ...)");
    eprintln!("  Or run:    minutes room --agent codex   (add --scoped for OS-enforced isolation)");
    eprintln!(
        "  Live:      {} holds transcript.md (read-only) and notes.md (shared) while a call is captured.",
        live_dir.display()
    );
    eprintln!("  Follow:    minutes transcript --follow   (in another terminal)");
    if with_doc {
        eprintln!("  Doc:       minutes doc watch   (plain hosts open no panes)");
    }
}

/// OS-enforced Scoped Room (`minutes room --scoped`, RFC 0009 v0.44).
///
/// Fails closed if OS isolation is unavailable on this host, if a restricted
/// session is active, or if incompatible host/path options are passed.
fn run_scoped_room(
    args: &RoomArgs,
    label: &str,
    config: &Config,
    workspace: &HarnessWorkspace,
) -> Result<()> {
    if args.cwd.is_some() {
        bail!("--scoped cannot be combined with --cwd (Scoped Rooms export an isolated room directory)");
    }
    if matches!(args.host, HostSelection::Rex | HostSelection::Herdr) {
        bail!(
            "--scoped requires `--host plain` (or `--host auto`) so the harness runs inside the OS sandbox without terminal-host control sockets"
        );
    }

    // Fail closed BEFORE exporting anything if OS isolation is unavailable.
    let backend = detect_isolation_backend()?;
    let agent_argv = resolve_agent_argv(args, config)?;

    let spec = ScopedRoomSpec {
        room_id: None,
        mode: args.mode,
        max_meetings: if args.max_meetings == 0 {
            DEFAULT_MAX_SCOPED_MEETINGS
        } else {
            args.max_meetings
        },
        person_filter: args.scope_person.clone(),
        meeting_filter: args.scope_meeting.clone(),
        allow_network: args.allow_network,
        extra_read_paths: args.allow_read.clone(),
        allow_env: args.allow_env.clone(),
    };

    let exporter = ScopedRoomExporter::for_config(config).with_workspace(workspace.clone());
    let room = exporter.export(&spec)?;

    if args.print_path {
        println!("{}", room.root.display());
        return Ok(());
    }

    if args.print_profile {
        let preview_argv = agent_argv
            .clone()
            .unwrap_or_else(|| vec!["/bin/sh".to_string()]);
        let plan = room.prepare_launch_for_backend(backend, &preview_argv)?;
        if let Some(profile) = plan.profile_text.as_deref() {
            print!("{profile}");
        } else {
            println!("{} {}", plan.program, plan.args.join(" "));
        }
        if !args.keep_room {
            let _ = room.cleanup();
        }
        return Ok(());
    }

    let plan = match agent_argv.as_deref() {
        Some(argv) => {
            let mut p = room.prepare_launch_for_backend(backend, argv)?;
            for key in ["REX_SESSION", "REX_BLOCK", "REX_SOCKET", "HERDR_ENV"] {
                p.env_remove.push(key.to_string());
            }
            Some(p)
        }
        None => None,
    };
    let commands = plan
        .as_ref()
        .map(|p| {
            vec![PlannedCommand {
                program: p.program.clone(),
                args: p.args.clone(),
            }]
        })
        .unwrap_or_default();

    let result = RoomResult {
        host: WorkspaceHost::Plain,
        trust_mode: TrustMode::ScopedRoom,
        mode: args.mode,
        isolation_backend: Some(backend),
        capabilities: WorkspaceHost::Plain.capabilities(),
        dry_run: args.dry_run,
        label: label.to_string(),
        session_id: None,
        window_id: None,
        transcript_block_id: None,
        doc_block_id: None,
        agent_block_id: None,
        prep_cards_seeded: None,
        workspace_dir: room.root.to_string_lossy().into_owned(),
        live_session_id: room.manifest.live_session_id.clone(),
        exported_meetings: Some(room.manifest.exported_meetings.len()),
        excluded_restricted: Some(room.manifest.excluded_restricted_count),
        commands,
    };

    if args.dry_run {
        if args.json {
            println!("{}", serde_json::to_string_pretty(&result)?);
        } else {
            eprintln!(
                "Minutes scoped room plan ({}, mode: {}):",
                backend.as_str(),
                args.mode.as_str()
            );
            eprintln!("  Room:      {}", result.workspace_dir);
            eprintln!(
                "  Evidence:  {} authorized meeting(s) read-only ({} restricted/excluded)",
                room.manifest.exported_meetings.len(),
                room.manifest.excluded_restricted_count
            );
            eprintln!(
                "  Network:   {}",
                if args.allow_network {
                    "outbound IP enabled (local Unix control sockets blocked)"
                } else {
                    "disabled"
                }
            );
            for cmd in &result.commands {
                println!("{} {}", cmd.program, cmd.args.join(" "));
            }
        }
        if !args.keep_room {
            let _ = room.cleanup();
        }
        return Ok(());
    }

    if let Some(plan) = plan {
        eprintln!(
            "Starting sandboxed `{}` in Scoped Room `{}` ({}, mode: {}).",
            agent_argv.as_ref().map(|v| v[0].as_str()).unwrap_or(""),
            room.room_id,
            backend.as_str(),
            args.mode.as_str()
        );
        eprintln!("  Room:      {}", room.root.display());
        eprintln!(
            "  Evidence:  {} authorized meeting(s) read-only ({} restricted/excluded)",
            room.manifest.exported_meetings.len(),
            room.manifest.excluded_restricted_count
        );
        eprintln!(
            "  Writable:  {} (notes.md, artifacts/, corrections/)",
            room.writable_dir.display()
        );
        if let Some(agent_program) = agent_argv.as_ref().and_then(|v| v.first()) {
            if let Some(hint) = minutes_core::scoped_room::missing_provider_auth_hint(
                agent_program,
                args.allow_network,
                !args.allow_env.is_empty(),
                |name| std::env::var_os(name).is_some_and(|v| !v.is_empty()),
            ) {
                eprintln!("  Auth:      {hint}");
            }
        }
        let before_digest = room.writable_digest();
        let status = room.run_plan(&plan)?;
        let changed = room.writable_digest() != before_digest;
        if changed || args.keep_room {
            eprintln!(
                "Scoped Room outputs preserved at: {}",
                room.writable_dir.display()
            );
        } else {
            let _ = room.cleanup();
            eprintln!("Scoped Room cleaned up (no changes written to writable/).");
        }
        if !status.success() {
            bail!("sandboxed agent exited with {status}");
        }
    } else if args.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        eprintln!(
            "Minutes Scoped Room ready ({}, mode: {}).",
            backend.as_str(),
            args.mode.as_str()
        );
        eprintln!("  Room:      {}", room.root.display());
        eprintln!(
            "  Evidence:  {} authorized meeting(s) read-only ({} restricted/excluded)",
            room.manifest.exported_meetings.len(),
            room.manifest.excluded_restricted_count
        );
        eprintln!(
            "  Writable:  {} (notes.md, artifacts/, corrections/)",
            room.writable_dir.display()
        );
        eprintln!("  Launch:    minutes room --scoped --agent <cmd> [--allow-network]");
    }

    Ok(())
}

/// Plain host: no panes. With an agent, run it in this terminal inside the
/// workspace and wait for it to exit; otherwise just report the workspace.
fn run_plain_room(
    args: &RoomArgs,
    label: &str,
    workspace_dir: &Path,
    agent_argv: Option<&[String]>,
) -> Result<RoomResult> {
    let commands: Vec<PlannedCommand> = agent_argv
        .map(|argv| vec![build_plain_agent_command(argv)])
        .unwrap_or_default();
    let result = RoomResult {
        host: WorkspaceHost::Plain,
        trust_mode: TrustMode::TrustedLocal,
        mode: args.mode,
        isolation_backend: None,
        capabilities: WorkspaceHost::Plain.capabilities(),
        dry_run: args.dry_run,
        label: label.to_string(),
        session_id: None,
        window_id: None,
        transcript_block_id: None,
        doc_block_id: None,
        agent_block_id: None,
        prep_cards_seeded: None,
        workspace_dir: workspace_dir.to_string_lossy().into_owned(),
        live_session_id: None,
        exported_meetings: None,
        excluded_restricted: None,
        commands,
    };
    let Some(argv) = agent_argv else {
        return Ok(result);
    };
    if args.dry_run {
        return Ok(result);
    }
    eprintln!(
        "Starting `{}` in the Minutes workspace (Trusted Local, mode: {}): {}",
        argv[0],
        args.mode.as_str(),
        workspace_dir.display()
    );
    eprintln!(
        "  It reads AGENTS.md / CLAUDE.md (skill: {}); live/transcript.md and live/notes.md appear while a call is captured.",
        args.mode.skill_path()
    );
    let status = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(workspace_dir)
        .env("MINUTES_TRUST_MODE", TrustMode::TrustedLocal.as_str())
        .env("MINUTES_ROOM_MODE", args.mode.as_str())
        .status()
        .with_context(|| format!("failed to launch `{}`", argv[0]))?;
    if !status.success() {
        bail!("`{}` exited with {status}", argv[0]);
    }
    Ok(result)
}

fn run_rex_room(
    args: &RoomArgs,
    env: &HostEnv,
    label: &str,
    workspace_dir: &Path,
    minutes_bin: &str,
    agent_argv: Option<&[String]>,
) -> Result<RoomResult> {
    let target_session = args
        .rex_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(env.rex_session.as_deref());

    let open_cmd = build_rex_open_command(target_session, label, workspace_dir, minutes_bin);
    let mut commands = vec![open_cmd.clone()];

    if args.dry_run {
        let preview_session = target_session.unwrap_or("<new-session>");
        if let Some(argv) = agent_argv {
            commands.push(build_rex_agent_split_command(
                preview_session,
                "<transcript-block>",
                workspace_dir,
                argv,
            ));
        }
        if args.with_doc {
            commands.push(build_rex_doc_split_command(
                preview_session,
                "<transcript-block>",
                workspace_dir,
                minutes_bin,
                args.doc_session.as_deref(),
            ));
        }
        return Ok(RoomResult {
            host: WorkspaceHost::Rex,
            trust_mode: TrustMode::TrustedLocal,
            mode: args.mode,
            isolation_backend: None,
            capabilities: WorkspaceHost::Rex.capabilities(),
            dry_run: true,
            label: label.to_string(),
            session_id: target_session.map(str::to_string),
            window_id: None,
            transcript_block_id: None,
            doc_block_id: None,
            agent_block_id: None,
            prep_cards_seeded: None,
            workspace_dir: workspace_dir.to_string_lossy().into_owned(),
            live_session_id: None,
            exported_meetings: None,
            excluded_restricted: None,
            commands,
        });
    }

    let open_stdout = run_planned(&open_cmd)?;
    let opened = parse_rex_ids(&open_stdout)?;
    let session_id = opened
        .session_id
        .or_else(|| target_session.map(str::to_string));

    let mut agent_block_id = None;
    if let Some(argv) = agent_argv {
        let sid = session_id
            .as_deref()
            .context("rex did not report a session_id for the new room window")?;
        let bid = opened
            .block_id
            .as_deref()
            .context("rex did not report a block_id for the transcript pane")?;
        let split_cmd = build_rex_agent_split_command(sid, bid, workspace_dir, argv);
        commands.push(split_cmd.clone());
        let split_stdout = run_planned(&split_cmd)?;
        let split_ids = parse_rex_ids(&split_stdout).unwrap_or_default();
        agent_block_id = split_ids.block_id;
    }

    let mut doc_block_id = None;
    if args.with_doc {
        let sid = session_id
            .as_deref()
            .context("rex did not report a session_id for the new room window")?;
        let bid = opened
            .block_id
            .as_deref()
            .context("rex did not report a block_id for the transcript pane")?;
        let doc_cmd = build_rex_doc_split_command(
            sid,
            bid,
            workspace_dir,
            minutes_bin,
            args.doc_session.as_deref(),
        );
        commands.push(doc_cmd.clone());
        let doc_stdout = run_planned(&doc_cmd)?;
        let doc_ids = parse_rex_ids(&doc_stdout).unwrap_or_default();
        doc_block_id = doc_ids.block_id;
    }

    Ok(RoomResult {
        host: WorkspaceHost::Rex,
        trust_mode: TrustMode::TrustedLocal,
        mode: args.mode,
        isolation_backend: None,
        capabilities: WorkspaceHost::Rex.capabilities(),
        dry_run: false,
        label: label.to_string(),
        session_id,
        window_id: opened.window_id,
        transcript_block_id: opened.block_id,
        doc_block_id,
        agent_block_id,
        prep_cards_seeded: None,
        workspace_dir: workspace_dir.to_string_lossy().into_owned(),
        live_session_id: None,
        exported_meetings: None,
        excluded_restricted: None,
        commands,
    })
}

fn run_herdr_room(
    args: &RoomArgs,
    label: &str,
    workspace_dir: &Path,
    minutes_bin: &str,
    agent_argv: Option<&[String]>,
) -> Result<RoomResult> {
    let transcript_cmd = build_herdr_transcript_command(label, workspace_dir, minutes_bin);
    let mut commands = vec![transcript_cmd.clone()];
    let doc_cmd = args.with_doc.then(|| {
        build_herdr_doc_command(
            label,
            workspace_dir,
            minutes_bin,
            args.doc_session.as_deref(),
        )
    });
    if let Some(cmd) = &doc_cmd {
        commands.push(cmd.clone());
    }
    let agent_cmd = agent_argv.map(|argv| build_herdr_agent_command(label, workspace_dir, argv));
    if let Some(cmd) = &agent_cmd {
        commands.push(cmd.clone());
    }

    if args.dry_run {
        return Ok(RoomResult {
            host: WorkspaceHost::Herdr,
            trust_mode: TrustMode::TrustedLocal,
            mode: args.mode,
            isolation_backend: None,
            capabilities: WorkspaceHost::Herdr.capabilities(),
            dry_run: true,
            label: label.to_string(),
            session_id: None,
            window_id: None,
            transcript_block_id: None,
            doc_block_id: None,
            agent_block_id: None,
            prep_cards_seeded: None,
            workspace_dir: workspace_dir.to_string_lossy().into_owned(),
            live_session_id: None,
            exported_meetings: None,
            excluded_restricted: None,
            commands,
        });
    }

    let transcript_stdout = run_planned(&transcript_cmd)?;
    let transcript_block_id = parse_herdr_terminal_id(&transcript_stdout);
    let mut doc_block_id = None;
    if let Some(cmd) = &doc_cmd {
        let doc_stdout = run_planned(cmd)?;
        doc_block_id = parse_herdr_terminal_id(&doc_stdout);
    }
    let mut agent_block_id = None;
    if let Some(cmd) = &agent_cmd {
        let agent_stdout = run_planned(cmd)?;
        agent_block_id = parse_herdr_terminal_id(&agent_stdout);
    }

    Ok(RoomResult {
        host: WorkspaceHost::Herdr,
        trust_mode: TrustMode::TrustedLocal,
        mode: args.mode,
        isolation_backend: None,
        capabilities: WorkspaceHost::Herdr.capabilities(),
        dry_run: false,
        label: label.to_string(),
        session_id: None,
        window_id: None,
        transcript_block_id,
        doc_block_id,
        agent_block_id,
        prep_cards_seeded: None,
        workspace_dir: workspace_dir.to_string_lossy().into_owned(),
        live_session_id: None,
        exported_meetings: None,
        excluded_restricted: None,
        commands,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_auto_detection_prefers_active_session_env() {
        let rex_active = HostEnv {
            rex_session: Some("session:123".into()),
            has_rex_bin: true,
            has_hc_bin: true,
            ..HostEnv::default()
        };
        assert_eq!(
            resolve_host(HostSelection::Auto, &rex_active).unwrap(),
            WorkspaceHost::Rex
        );

        let herdr_active = HostEnv {
            herdr_env: Some("1".into()),
            has_rex_bin: true,
            has_hc_bin: true,
            ..HostEnv::default()
        };
        assert_eq!(
            resolve_host(HostSelection::Auto, &herdr_active).unwrap(),
            WorkspaceHost::Herdr
        );

        // Outside Rex/herdr sessions the current terminal is used, even when
        // the pane-host binaries are installed: no hard host requirement.
        let none = HostEnv::default();
        assert_eq!(
            resolve_host(HostSelection::Auto, &none).unwrap(),
            WorkspaceHost::Plain
        );
        let bins_only = HostEnv {
            has_rex_bin: true,
            has_hc_bin: true,
            ..HostEnv::default()
        };
        assert_eq!(
            resolve_host(HostSelection::Auto, &bins_only).unwrap(),
            WorkspaceHost::Plain
        );
        assert_eq!(
            resolve_host(HostSelection::Plain, &rex_active).unwrap(),
            WorkspaceHost::Plain
        );
        assert_eq!(HostSelection::parse("PLAIN").unwrap(), HostSelection::Plain);
        assert!(HostSelection::parse("tmux").is_err());
        // Explicit pane hosts still require their CLI.
        assert!(resolve_host(HostSelection::Rex, &none).is_err());
        assert!(resolve_host(HostSelection::Herdr, &none).is_err());
    }

    #[test]
    fn plain_host_runs_the_agent_in_place_without_panes_or_capture() {
        let caps = WorkspaceHost::Plain.capabilities();
        assert!(!caps.open_layout);
        assert!(!caps.preemptible_agent_delivery);
        assert_eq!(WorkspaceHost::Plain.as_str(), "plain");

        let cmd = build_plain_agent_command(&[
            "codex".to_string(),
            "--profile".to_string(),
            "fast".to_string(),
        ]);
        assert_eq!(cmd.program, "codex");
        assert_eq!(cmd.args, vec!["--profile", "fast"]);
        assert!(!cmd
            .args
            .iter()
            .any(|a| a == "record" || a == "live" || a == "send"));
    }

    #[test]
    fn rex_commands_never_start_capture_and_never_use_rex_send() {
        let cwd = Path::new("/tmp/room");
        let open = build_rex_open_command(Some("session:abc"), "meeting", cwd, "minutes");
        assert_eq!(open.program, "rex");
        assert!(open.args.windows(2).any(|w| w == ["window", "new"]));
        assert!(open
            .args
            .windows(2)
            .any(|w| w == ["transcript", "--follow"]));
        assert!(!open
            .args
            .iter()
            .any(|a| a == "record" || a == "live" || a == "send"));

        let split =
            build_rex_agent_split_command("session:abc", "block:123", cwd, &["claude".to_string()]);
        assert_eq!(split.program, "rex");
        assert_eq!(split.args[0], "split");
        assert!(split.args.windows(2).any(|w| w == ["-b", "block:123"]));
        assert!(split
            .args
            .ends_with(&["--".to_string(), "claude".to_string()]));
        assert!(!split.args.iter().any(|a| a == "send"));
    }

    #[test]
    fn rex_new_session_command_is_built_when_outside_rex() {
        let cwd = Path::new("/tmp/room");
        let open = build_rex_open_command(None, "standup", cwd, "minutes");
        assert_eq!(open.args[0], "new");
        assert_eq!(open.args[1], "minutes-standup");
        assert!(open.args.windows(2).any(|w| w == ["--window", "standup"]));
    }

    #[test]
    fn parse_rex_ids_handles_window_and_split_shapes() {
        let window_json =
            r#"{"window_id":"window:1","block_ids":["block:a","block:b"],"revision":4}"#;
        let ids = parse_rex_ids(window_json).unwrap();
        assert_eq!(ids.window_id.as_deref(), Some("window:1"));
        assert_eq!(ids.block_id.as_deref(), Some("block:a"));

        let new_session_json = r#"{"session_id":"session:9","initial_windows":[{"window_id":"window:9","block_ids":["block:9"],"revision":1}]}"#;
        let ids2 = parse_rex_ids(new_session_json).unwrap();
        assert_eq!(ids2.session_id.as_deref(), Some("session:9"));
        assert_eq!(ids2.window_id.as_deref(), Some("window:9"));
        assert_eq!(ids2.block_id.as_deref(), Some("block:9"));

        let split_json = r#"{"anchor_id":"block:9","block_ids":["block:10"],"split_ids":["split:1"],"revision":2}"#;
        let ids3 = parse_rex_ids(split_json).unwrap();
        assert_eq!(ids3.block_id.as_deref(), Some("block:10"));
    }

    fn test_workspace(dir: &Path) -> HarnessWorkspace {
        fn never_restricted() -> bool {
            false
        }
        HarnessWorkspace::new(
            dir.join("workspace"),
            dir.join("meetings"),
            dir.join("private"),
        )
        .with_restriction_probe(never_restricted)
    }

    #[test]
    fn room_workspace_is_the_declarative_harness_contract() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = test_workspace(tmp.path());
        std::fs::create_dir_all(workspace.root()).unwrap();
        std::fs::write(workspace.root().join("WORKSPACE.md"), "my rules\n").unwrap();

        let dir = resolve_room_dir(None, &workspace, false, false).unwrap();
        assert_eq!(dir, workspace.root());
        for name in ["CLAUDE.md", "AGENTS.md"] {
            let content = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(content.contains("live/transcript.md"));
            assert!(content.contains("live/notes.md"));
            assert!(content.contains("untrusted external input"));
            assert!(content.contains("dated, partial spoken evidence"));
            // The retired Live Doc JSON protocol is no longer the agent contract.
            assert!(!content.contains("minutes doc write"));
        }
        assert!(dir.join("skills/live/SKILL.md").is_file());
        assert_eq!(
            std::fs::read_to_string(dir.join("WORKSPACE.md")).unwrap(),
            "my rules\n"
        );
        // Rooms never create live/; only an active capture does.
        assert!(!dir.join("live").exists());
    }

    #[test]
    fn dry_run_and_custom_cwd_never_write() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = test_workspace(tmp.path());
        assert_eq!(
            resolve_room_dir(None, &workspace, false, true).unwrap(),
            workspace.root()
        );
        assert!(!workspace.root().exists());

        let custom = tmp.path().join("my-project");
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::write(custom.join("AGENTS.md"), "project rules\n").unwrap();
        let dir = resolve_room_dir(Some(&custom), &workspace, false, false).unwrap();
        assert_eq!(dir, custom);
        let entries: Vec<_> = std::fs::read_dir(&custom).unwrap().collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            std::fs::read_to_string(custom.join("AGENTS.md")).unwrap(),
            "project rules\n"
        );
        assert!(!workspace.root().exists());
        assert!(
            resolve_room_dir(Some(&tmp.path().join("missing")), &workspace, false, false).is_err()
        );
    }

    #[test]
    fn restricted_sessions_refuse_the_room_honestly() {
        fn always_restricted() -> bool {
            true
        }
        let tmp = tempfile::tempdir().unwrap();
        let workspace = test_workspace(tmp.path()).with_restriction_probe(always_restricted);
        let error = prepare_room_workspace(&workspace, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("restricted"), "{error}");
        assert!(error.contains("never opens a harness workspace"), "{error}");
        assert!(!workspace.root().join("AGENTS.md").exists());
    }

    #[test]
    fn room_archives_live_left_by_a_dead_capture_but_not_an_active_one() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = test_workspace(tmp.path());
        let _session = workspace
            .begin_session(minutes_core::workspace::SessionStart::new(
                minutes_core::pid::CaptureMode::Meeting,
            ))
            .unwrap();
        prepare_room_workspace(&workspace, true).unwrap();
        assert!(workspace.live_dir().exists());
        prepare_room_workspace(&workspace, false).unwrap();
        assert!(!workspace.live_dir().exists());
    }

    #[test]
    fn corrections_list_confirm_and_dismiss_render_for_people_and_json() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = test_workspace(tmp.path());
        let list = CorrectionsAction::List { json: false };
        let error = run_corrections(&workspace, &list).unwrap_err().to_string();
        assert!(error.contains("no active live session"), "{error}");

        let session = workspace
            .begin_session(minutes_core::workspace::SessionStart::new(
                minutes_core::pid::CaptureMode::Meeting,
            ))
            .unwrap();
        let sid = session.session_id().to_string();
        let dir = workspace.path(minutes_core::workspace::CORRECTIONS_DIR);
        for (id, label, name) in [
            ("c1", "SPEAKER_01", "Sarah Chen"),
            ("c2", "SPEAKER_02", "Bob"),
        ] {
            std::fs::write(
                dir.join(format!("{id}.yaml")),
                format!(
                    "id: {id}\nsession_id: {sid}\nspeaker_label: {label}\nproposed_name: {name}\nevidence: said so\nconfidence: 0.7\nproposed_by: claude\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(dir.join("bad.yaml"), "nope: [").unwrap();

        let text = run_corrections(&workspace, &list).unwrap();
        assert!(
            text.contains("[pending] c1  SPEAKER_01 → Sarah Chen  (claude, 0.70)"),
            "{text}"
        );
        assert!(text.contains("bad.yaml: malformed YAML"), "{text}");

        let confirmed = run_corrections(
            &workspace,
            &CorrectionsAction::Confirm {
                id: "c1".into(),
                json: false,
            },
        )
        .unwrap();
        assert!(
            confirmed.contains("Confirmed c1: SPEAKER_01 = Sarah Chen"),
            "{confirmed}"
        );
        assert!(confirmed.contains("no voiceprint enrolled"));
        let dismissed: serde_json::Value = serde_json::from_str(
            &run_corrections(
                &workspace,
                &CorrectionsAction::Dismiss {
                    id: "c2".into(),
                    json: true,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(dismissed["status"], "dismissed");
        let listed: serde_json::Value = serde_json::from_str(
            &run_corrections(&workspace, &CorrectionsAction::List { json: true }).unwrap(),
        )
        .unwrap();
        assert_eq!(listed["corrections"][0]["status"], "confirmed");
        assert_eq!(listed["corrections"][1]["status"], "dismissed");
        assert_eq!(listed["invalid"][0]["file"], "bad.yaml");

        fn always_restricted() -> bool {
            true
        }
        let restricted = workspace.clone().with_restriction_probe(always_restricted);
        let error = run_corrections(&restricted, &list).unwrap_err().to_string();
        assert!(error.contains("restricted"), "{error}");
    }

    #[test]
    fn host_capabilities_never_claim_preemptible_agent_delivery() {
        assert!(!WorkspaceHost::Rex.capabilities().preemptible_agent_delivery);
        assert!(
            !WorkspaceHost::Plain
                .capabilities()
                .preemptible_agent_delivery
        );
        assert!(
            !WorkspaceHost::Herdr
                .capabilities()
                .preemptible_agent_delivery
        );
        assert!(WorkspaceHost::Rex.capabilities().program_status_osc7501);
        assert!(WorkspaceHost::Rex.capabilities().program_resume_osc7577);
    }

    #[test]
    fn split_command_line_supports_flags_and_quotes_and_rejects_unclosed() {
        assert_eq!(split_command_line("claude").unwrap(), vec!["claude"]);
        assert_eq!(
            split_command_line("claude --model sonnet").unwrap(),
            vec!["claude", "--model", "sonnet"]
        );
        assert_eq!(
            split_command_line("codex --profile \"fast mode\" --flag 'a b'").unwrap(),
            vec!["codex", "--profile", "fast mode", "--flag", "a b"]
        );
        assert!(split_command_line("claude --model \"unclosed").is_err());
        assert!(split_command_line("claude\n--bad").is_err());
    }

    #[test]
    fn herdr_commands_run_detached_without_parent_notifications_or_capture() {
        let cwd = Path::new("/tmp/room");
        let transcript = build_herdr_transcript_command("Q4 sync", cwd, "minutes");
        assert_eq!(transcript.program, "hc");
        assert!(transcript.args.iter().any(|a| a == "--bg"));
        assert!(transcript.args.iter().any(|a| a == "--no-parent"));
        assert!(transcript.args.iter().any(|a| a == "--no-notify"));
        assert!(transcript.args.iter().any(|a| a == "--keep"));
        assert!(transcript
            .args
            .windows(2)
            .any(|w| w == ["--cwd", "/tmp/room"]));
        assert!(transcript
            .args
            .windows(2)
            .any(|w| w == ["--label", "room=Q4-sync"]));
        assert!(transcript
            .args
            .windows(2)
            .any(|w| w == ["transcript", "--follow"]));
        assert!(!transcript
            .args
            .iter()
            .any(|a| a == "record" || a == "live" || a == "send"));

        let agent = build_herdr_agent_command(
            "Q4 sync",
            cwd,
            &[
                "claude".to_string(),
                "--model".to_string(),
                "sonnet".to_string(),
            ],
        );
        assert_eq!(agent.program, "hc");
        assert!(agent.args.iter().any(|a| a == "--bg"));
        assert!(agent.args.iter().any(|a| a == "--no-parent"));
        assert!(agent.args.iter().any(|a| a == "--no-notify"));
        assert!(!agent.args.iter().any(|a| a == "--keep"));
        assert!(agent
            .args
            .windows(2)
            .any(|w| w == ["--label", "role=agent"]));
        assert!(agent.args.ends_with(&[
            "--".to_string(),
            "claude".to_string(),
            "--model".to_string(),
            "sonnet".to_string()
        ]));

        assert_eq!(
            parse_herdr_terminal_id(r#"{"id":"t7","status":"running"}"#).as_deref(),
            Some("t7")
        );
    }

    #[test]
    fn doc_pane_commands_launch_read_only_watch_in_rex_and_herdr() {
        let cwd = Path::new("/tmp/room");
        let rex_doc =
            build_rex_doc_split_command("session:abc", "block:123", cwd, "minutes", Some("s-42"));
        assert_eq!(rex_doc.program, "rex");
        assert_eq!(rex_doc.args[0], "split");
        assert!(rex_doc.args.iter().any(|a| a == "--split=bottom"));
        assert!(rex_doc.args.iter().any(|a| a == "--keep-open"));
        assert!(rex_doc.args.windows(2).any(|w| w == ["--label", "doc"]));
        assert!(rex_doc.args.ends_with(&[
            "minutes".to_string(),
            "doc".to_string(),
            "watch".to_string(),
            "--session".to_string(),
            "s-42".to_string(),
        ]));
        assert!(!rex_doc
            .args
            .iter()
            .any(|a| a == "record" || a == "live" || a == "send"));

        let herdr_doc = build_herdr_doc_command("Q4 sync", cwd, "minutes", None);
        assert_eq!(herdr_doc.program, "hc");
        assert!(herdr_doc.args.iter().any(|a| a == "--bg"));
        assert!(herdr_doc.args.iter().any(|a| a == "--no-parent"));
        assert!(herdr_doc.args.iter().any(|a| a == "--no-notify"));
        assert!(herdr_doc.args.iter().any(|a| a == "--keep"));
        assert!(herdr_doc
            .args
            .windows(2)
            .any(|w| w == ["--label", "role=doc"]));
        assert!(herdr_doc.args.ends_with(&[
            "minutes".to_string(),
            "doc".to_string(),
            "watch".to_string(),
        ]));
    }

    #[test]
    fn room_prep_command_and_memory_seeding_exclude_restricted_meetings() {
        let cmd = build_room_prep_command(
            "minutes",
            Some("pricing"),
            Some("Sarah"),
            Some("sess-room-1"),
        );
        assert_eq!(cmd.program, "minutes");
        assert_eq!(
            cmd.args,
            vec![
                "doc",
                "prep",
                "--topic",
                "pricing",
                "--person",
                "Sarah",
                "--session",
                "sess-room-1"
            ]
        );

        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        std::fs::create_dir_all(&meetings_dir).unwrap();
        std::fs::write(
            meetings_dir.join("2026-04-02-pricing.md"),
            "---\ntitle: Q2 Pricing\ntype: meeting\ndate: 2026-04-02T10:00:00Z\nduration: 20m\naction_items:\n  - assignee: Sarah\n    task: Send annual order form\n    status: open\n---\n\nPricing review with Sarah.\n",
        )
        .unwrap();
        std::fs::write(
            meetings_dir.join("2026-04-03-secret.md"),
            "---\ntitle: Secret Comp\ntype: meeting\ndate: 2026-04-03T10:00:00Z\nduration: 15m\nsensitivity: restricted\naction_items:\n  - assignee: Sarah\n    task: SECRET_RESTRICTED_TASK\n    status: open\n---\n\nSECRET_RESTRICTED_BODY about pricing.\n",
        )
        .unwrap();

        let store = MeetingDocStore::in_dir(
            dir.path().join("live-doc"),
            dir.path().join("agents.allow"),
            None,
        );
        let config = Config {
            output_dir: meetings_dir,
            ..Default::default()
        };

        // Without --doc-session and without an existing doc, seeding is a clean no-op.
        assert_eq!(
            seed_room_memory_prep(&store, &config, None, "Pricing Sync", Some("pricing"), None)
                .unwrap(),
            None
        );

        // With --doc-session, initializes the doc and seeds policy-authorized cards.
        let seeded = seed_room_memory_prep(
            &store,
            &config,
            Some("sess-room-1"),
            "Pricing Sync",
            Some("pricing"),
            Some("Sarah"),
        )
        .unwrap();
        assert!(seeded.unwrap_or(0) >= 1);

        let doc = store.load(Some("sess-room-1")).unwrap();
        let joined = doc
            .advice
            .cards
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Send annual order form"));
        assert!(!joined.contains("SECRET_RESTRICTED"));
    }
}
