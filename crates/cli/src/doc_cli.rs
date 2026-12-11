//! `minutes doc`: the live meeting doc (RFC 0008, phase 2).
//!
//! A thin command-line layer over [`minutes_core::meeting_doc::MeetingDocStore`].
//! The store enforces section ownership, `agents.allow` grants, optimistic
//! revisions and citations; this module only parses arguments and prints.

use crate::program_resume;
use crate::program_status::{self, ProgramStatus};
use crate::transcript_follow::should_use_color;
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use minutes_core::live_strategist::{
    current_live_transcript_init_policy, is_live_transcript_allowed_for_doc, live_transcript_owner,
    read_transcript_lines_from_path, resolve_strategist_backend, run_strategist_pass,
    transcript_file_generation, IncrementalTranscriptCache, StrategistBackend, StrategistError,
    StrategistRunOptions,
};
use minutes_core::meeting_doc::{
    build_memory_prep_cards, AgendaStatus, AgentAgendaUpdate, AgentSectionWrite, Citation,
    MeetingDoc, MeetingDocError, MeetingDocStore, SectionKind, TranscriptInitPolicy,
    UserDecisionAction, WriteOutcome,
};
use minutes_core::ollama::CancelToken;
use minutes_core::Config;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Subcommands of `minutes doc`.
#[derive(Subcommand, Debug)]
pub enum DocAction {
    /// Create the meeting doc for the current (or given) capture session
    Init {
        /// Capture session ID (defaults to the active live transcript session)
        #[arg(long)]
        session: Option<String>,
        /// Meeting title shown at the top of the doc
        #[arg(long)]
        title: Option<String>,
        /// Agenda item (repeatable)
        #[arg(long = "agenda")]
        agenda: Vec<String>,
    },
    /// Print the meeting doc
    Show {
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
        /// Only this section (notes, agenda, outline, advice, questions, decisions); JSON only
        #[arg(long)]
        section: Option<String>,
        /// Output format: md (the projection) or json (the record, with section revisions)
        #[arg(long, default_value = "md", value_parser = ["md", "json"])]
        format: String,
    },
    /// Add your own note to the doc's notes section
    Note {
        /// The note text
        text: String,
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
    },
    /// Add your own agenda item
    AddAgenda {
        /// The agenda item text
        text: String,
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
    },
    /// Agent write to outline, advice, questions or decisions (needs an agents.allow grant)
    Write {
        /// Section: outline, advice, questions or decisions
        #[arg(long)]
        section: String,
        /// Section revision you read before writing (from `minutes doc show --format json`)
        #[arg(long)]
        rev: u64,
        /// Agent identifier, as granted in ~/.minutes/agents.allow
        #[arg(long)]
        agent: String,
        /// Citation as <source_kind>:<event_id>, e.g. transcript_final:line-12 (repeatable, at least one)
        #[arg(long = "cite", required = true)]
        cite: Vec<String>,
        /// Content text; use `-` or omit to read from stdin
        #[arg(long)]
        text: Option<String>,
        /// Expiry in seconds for an advice card
        #[arg(long)]
        ttl: Option<u64>,
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
    },
    /// Agent update of an agenda item's status (needs an agents.allow grant)
    Agenda {
        /// Agenda item ID (a1, a2, ...)
        #[arg(long)]
        item: String,
        /// New status: open, covered or skipped
        #[arg(long)]
        status: String,
        /// Agenda section revision you read before writing
        #[arg(long)]
        rev: u64,
        /// Agent identifier, as granted in ~/.minutes/agents.allow
        #[arg(long)]
        agent: String,
        /// Citation as <source_kind>:<event_id> (repeatable, at least one)
        #[arg(long = "cite", required = true)]
        cite: Vec<String>,
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
    },
    /// Accept a proposed question or decision
    Accept {
        /// Section: questions or decisions
        #[arg(long)]
        section: String,
        /// Item ID
        #[arg(long)]
        item: String,
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
    },
    /// Dismiss a proposed question, proposed decision, or advice card
    Dismiss {
        /// Section: questions, decisions, or advice
        #[arg(long)]
        section: String,
        /// Item or card ID
        #[arg(long)]
        item: String,
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
    },
    /// Freeze agent sections (capture has stopped); your notes and accept/dismiss still work
    Freeze {
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
    },
    /// Seed the live meeting doc with cited local-memory prep cards (open commitments, contradictions, prior meetings)
    Prep {
        /// Optional topic filter (e.g. "pricing" or "SOC2")
        #[arg(long)]
        topic: Option<String>,
        /// Optional person/assignee filter (e.g. "Sarah")
        #[arg(long)]
        person: Option<String>,
        /// Maximum number of memory cards to add (1-20)
        #[arg(long, default_value_t = 6)]
        limit: usize,
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
    },
    /// Promote ONLY your notes, agenda, and explicitly accepted decisions/questions into a saved meeting file
    Promote {
        /// Path to the saved meeting markdown file
        path: PathBuf,
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
        /// Print the human-approved block without modifying the meeting file
        #[arg(long)]
        dry_run: bool,
    },
    /// Watch live meeting doc updates until Ctrl-C (for interactive terminal viewing; agents should use `minutes doc show`)
    Watch {
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
    },
    /// Open a visual Live Meeting Doc review UI (auto-splits in terminal-browser / Rex, or opens system browser)
    Review {
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
        /// Browser target: auto (MINUTES_BROWSER -> Rex+terminal-browser -> terminal-browser -> Rex -> system), terminal, rex, system, or none
        #[arg(long, default_value = "auto", value_parser = ["auto", "terminal", "rex", "system", "none"])]
        browser: String,
        /// Split direction for terminal-browser or Rex (right, down, left, up)
        #[arg(long, default_value = "right", value_parser = ["right", "down", "left", "up"])]
        split: String,
        /// Print structured JSON review feedback on completion instead of Markdown
        #[arg(long)]
        json: bool,
        /// Do not open a browser automatically; print the localhost review URL and wait
        #[arg(long)]
        no_open: bool,
        /// Idle timeout in seconds before closing automatically (default 1800)
        #[arg(long, default_value_t = 1800)]
        timeout_secs: u64,
    },
    /// Run one citation-verified Live Autopilot Strategist synthesis pass over the live transcript
    Synthesize {
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
        /// Optional path to a live-transcript JSONL file (defaults to the active live transcript)
        #[arg(long)]
        transcript_file: Option<PathBuf>,
        /// Skip policy-safe local memory callbacks for topics raised in the call
        #[arg(long)]
        no_memory_callbacks: bool,
        /// Preview what would change without modifying the meeting doc
        #[arg(long)]
        dry_run: bool,
        /// Print the structured synthesis report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Continuously synthesize the live transcript into the Live Meeting Doc until frozen or Ctrl-C
    Autopilot {
        /// Require the doc to belong to this capture session
        #[arg(long)]
        session: Option<String>,
        /// Seconds to wait between checks for new transcript lines (5-300, default 30)
        #[arg(long, default_value_t = 30)]
        interval_secs: u64,
        /// Minimum new finalized utterances required before running another synthesis pass (default 4)
        #[arg(long, default_value_t = 4)]
        min_lines: usize,
        /// Skip policy-safe local memory callbacks for topics raised in the call
        #[arg(long)]
        no_memory_callbacks: bool,
        /// Run at most one pass and exit
        #[arg(long)]
        once: bool,
    },
}

/// Run a `minutes doc` subcommand against the default store.
pub fn cmd_doc(action: DocAction, config: &Config) -> Result<()> {
    let store = MeetingDocStore::default_store();
    match action {
        DocAction::Watch { session } => cmd_doc_watch(session.as_deref(), &store, config),
        DocAction::Review {
            session,
            browser,
            split,
            json,
            no_open,
            timeout_secs,
        } => crate::doc_review::cmd_doc_review(
            crate::doc_review::ReviewOptions {
                session,
                browser,
                split,
                json,
                no_open,
                timeout_secs,
            },
            &store,
            config,
            &mut std::io::stdout(),
        ),
        DocAction::Autopilot {
            session,
            interval_secs,
            min_lines,
            no_memory_callbacks,
            once,
        } => cmd_doc_autopilot(
            session.as_deref(),
            interval_secs,
            min_lines,
            !no_memory_callbacks,
            once,
            &store,
            config,
        ),
        other => run_with_config(other, &store, config, &mut std::io::stdout()),
    }
}

fn parse_citations(specs: &[String]) -> Result<Vec<Citation>> {
    specs
        .iter()
        .map(|spec| Citation::parse_spec(spec).map_err(anyhow::Error::from))
        .collect()
}

fn read_content(text: Option<String>) -> Result<String> {
    match text {
        Some(text) if text != "-" => Ok(text),
        _ => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("reading content from stdin")?;
            Ok(buf)
        }
    }
}

fn active_capture_session() -> Option<String> {
    live_transcript_owner().session_id
}

fn warn_allowlist_issues(store: &MeetingDocStore) {
    let default_store = MeetingDocStore::default_store();
    if store.store_path() != default_store.store_path() {
        return;
    }
    let path = minutes_core::events::agents_allowlist_path();
    let Ok(warnings) = minutes_core::events::validate_agents_allowlist(&path) else {
        return;
    };
    for w in warnings {
        let hint = w
            .suggestion
            .as_deref()
            .map(|s| format!(" — did you mean '{s}'?"))
            .unwrap_or_default();
        eprintln!(
            "[minutes] Warning: {} line {}: unknown capability '{}' for agent '{}'{}",
            path.display(),
            w.line,
            w.scope,
            w.agent,
            hint
        );
    }
}

fn report(outcome: &WriteOutcome, what: &str, out: &mut impl std::io::Write) -> Result<()> {
    writeln!(out, "{what} (doc revision {}).", outcome.doc.revision)?;
    if outcome.projection_tamper_detected {
        eprintln!(
            "[minutes] meeting-doc.md had been edited directly; it was rewritten from the record. Edit the doc with `minutes doc` instead."
        );
    }
    Ok(())
}

#[cfg(test)]
fn run(action: DocAction, store: &MeetingDocStore, out: &mut impl std::io::Write) -> Result<()> {
    run_with_config(action, store, &Config::default(), out)
}

fn run_with_config(
    action: DocAction,
    store: &MeetingDocStore,
    config: &Config,
    out: &mut impl std::io::Write,
) -> Result<()> {
    match action {
        DocAction::Init {
            session,
            title,
            agenda,
        } => {
            let is_default_store =
                store.store_path() == MeetingDocStore::default_store().store_path();
            let policy = if is_default_store {
                current_live_transcript_init_policy()
            } else {
                TranscriptInitPolicy::default()
            };
            let session = match session
                .or_else(|| policy.bound_live_session_id.clone())
                .or_else(|| is_default_store.then(active_capture_session).flatten())
            {
                Some(session) => session,
                None => bail!(
                    "no active capture session; start `minutes live` or `minutes record`, or pass --session"
                ),
            };
            let doc = store.init_with_transcript_policy(session, title, &agenda, policy)?;
            warn_allowlist_issues(store);
            writeln!(
                out,
                "Meeting doc created for session {} with {} agenda item(s): {}",
                doc.session_id,
                doc.agenda.items.len(),
                store.projection_path().display()
            )?;
        }
        DocAction::Show {
            session,
            section,
            format,
        } => {
            let doc = store.load(session.as_deref())?;
            match (format.as_str(), section) {
                ("json", None) => writeln!(out, "{}", serde_json::to_string_pretty(&doc)?)?,
                ("json", Some(section)) => {
                    let kind = SectionKind::parse(&section)?;
                    let value = serde_json::to_value(&doc)?;
                    let part = value
                        .get(kind.as_str())
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    writeln!(out, "{}", serde_json::to_string_pretty(&part)?)?;
                }
                (_, Some(_)) => bail!("--section needs --format json"),
                _ => write!(out, "{}", doc.render_markdown())?,
            }
        }
        DocAction::Note { text, session } => {
            let outcome = store.append_user_note(session.as_deref(), &text, None)?;
            report(&outcome, "Note added", out)?;
        }
        DocAction::AddAgenda { text, session } => {
            let outcome = store.add_agenda_item(session.as_deref(), &text)?;
            report(&outcome, "Agenda item added", out)?;
        }
        DocAction::Write {
            section,
            rev,
            agent,
            cite,
            text,
            ttl,
            session,
        } => {
            warn_allowlist_issues(store);
            let content = read_content(text)?;
            let outcome = store.apply_agent_write(AgentSectionWrite {
                session_id: session,
                section: SectionKind::parse(&section)?,
                expected_rev: rev,
                agent_id: agent,
                content,
                citations: parse_citations(&cite)?,
                ttl_secs: ttl,
            })?;
            report(&outcome, "Section written", out)?;
        }
        DocAction::Agenda {
            item,
            status,
            rev,
            agent,
            cite,
            session,
        } => {
            warn_allowlist_issues(store);
            let outcome = store.apply_agent_agenda_status(AgentAgendaUpdate {
                session_id: session,
                item_id: item,
                status: AgendaStatus::parse(&status)?,
                expected_rev: rev,
                agent_id: agent,
                citations: parse_citations(&cite)?,
            })?;
            report(&outcome, "Agenda status updated", out)?;
        }
        DocAction::Accept {
            section,
            item,
            session,
        } => decide(store, session, &section, &item, "accept", out)?,
        DocAction::Dismiss {
            section,
            item,
            session,
        } => decide(store, session, &section, &item, "dismiss", out)?,
        DocAction::Freeze { session } => {
            let outcome = store.freeze(session.as_deref())?;
            report(&outcome, "Agent sections frozen", out)?;
        }
        DocAction::Prep {
            topic,
            person,
            limit,
            session,
        } => {
            let cards =
                build_memory_prep_cards(config, topic.as_deref(), person.as_deref(), limit)?;
            if cards.is_empty() {
                match (
                    person.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    topic.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                ) {
                    (Some(p), Some(t)) => writeln!(
                        out,
                        "No prior history found for {p} on '{t}'; nothing seeded."
                    )?,
                    (Some(p), None) => {
                        writeln!(out, "No prior history found for {p}; nothing seeded.")?
                    }
                    (None, Some(t)) => {
                        writeln!(out, "No prior history found for '{t}'; nothing seeded.")?
                    }
                    (None, None) => {
                        writeln!(out, "No matching policy-authorized memory items found.")?
                    }
                }
            } else {
                let res = store.apply_memory_prep(session.as_deref(), &cards)?;
                report(
                    &res.outcome,
                    &format!(
                        "Seeded {} prep card(s) ({} proposed question(s), {} duplicate(s) skipped)",
                        res.advice_added, res.questions_proposed, res.skipped_duplicates
                    ),
                    out,
                )?;
            }
        }
        DocAction::Promote {
            path,
            session,
            dry_run,
        } => {
            let res = store.promote_into_meeting_file(session.as_deref(), &path, dry_run)?;
            match res.rendered {
                None => {
                    writeln!(
                        out,
                        "Nothing to promote (no user notes, agenda items, or accepted proposals)."
                    )?;
                }
                Some(ref block) if dry_run => {
                    writeln!(out, "{block}")?;
                }
                Some(_) => {
                    writeln!(
                        out,
                        "Promoted {} note(s), {} agenda item(s), {} accepted decision(s), and {} accepted question(s) into {}.",
                        res.promoted_notes,
                        res.promoted_agenda,
                        res.promoted_decisions,
                        res.promoted_questions,
                        path.display()
                    )?;
                }
            }
        }
        DocAction::Synthesize {
            session,
            transcript_file,
            no_memory_callbacks,
            dry_run,
            json,
        } => {
            let backend = resolve_strategist_backend(config)?;
            run_synthesize_with_backend(
                store,
                config,
                backend.as_ref(),
                session,
                transcript_file.as_deref(),
                !no_memory_callbacks,
                dry_run,
                json,
                out,
            )?;
        }
        DocAction::Autopilot { .. } => {
            bail!("`minutes doc autopilot` runs as a live loop via cmd_doc");
        }
        DocAction::Watch { .. } => {
            bail!("`minutes doc watch` runs as an interactive renderer via cmd_doc");
        }
        DocAction::Review { .. } => {
            bail!("`minutes doc review` runs as an interactive review server via cmd_doc");
        }
    }
    Ok(())
}

/// Display options for [`watch_doc`] and [`DocWatchState`].
#[derive(Debug, Clone, Copy)]
pub struct WatchOptions {
    pub poll_interval: Duration,
    pub is_tty: bool,
    pub use_color: bool,
}

impl WatchOptions {
    /// Build options for interactive CLI execution.
    pub fn for_cli() -> Self {
        let is_tty = io::stdout().is_terminal();
        let use_color = should_use_color(
            is_tty && io::stderr().is_terminal(),
            std::env::var_os("NO_COLOR").is_some(),
            std::env::var("TERM").ok().as_deref(),
        );
        Self {
            poll_interval: Duration::from_millis(250),
            is_tty,
            use_color,
        }
    }
}

/// Whether a Unicode scalar is a directional control character that can
/// visually reorder text in a terminal (trojan-source / bidi spoofing).
fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// Strip terminal escape/control and Unicode bidi-override characters from
/// multiline markdown before displaying in a terminal pane, preserving normal
/// line breaks so untrusted agent text cannot control or spoof the pane.
pub fn sanitize_terminal_multiline(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\r' => {}
            '\t' => out.push_str("  "),
            c if c.is_control() || is_bidi_control(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Build a compact text agenda progress strip when the doc has agenda items.
pub fn format_agenda_progress(doc: &MeetingDoc) -> Option<String> {
    let total = doc.agenda.items.len();
    if total == 0 {
        return None;
    }
    let covered = doc
        .agenda
        .items
        .iter()
        .filter(|i| i.status == AgendaStatus::Covered)
        .count();
    let skipped = doc
        .agenda
        .items
        .iter()
        .filter(|i| i.status == AgendaStatus::Skipped)
        .count();
    const BAR_WIDTH: usize = 12;
    let filled = (covered * BAR_WIDTH) / total;
    let empty = BAR_WIDTH.saturating_sub(filled);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(empty));
    if skipped > 0 {
        Some(format!(
            "Agenda: {covered}/{total} covered ({skipped} skipped) [{bar}]"
        ))
    } else {
        Some(format!("Agenda: {covered}/{total} covered [{bar}]"))
    }
}

/// Render one sanitized terminal frame for a [`MeetingDoc`].
pub fn render_watch_frame(doc: &MeetingDoc, options: WatchOptions, frame_index: usize) -> String {
    let sanitized = sanitize_terminal_multiline(&doc.render_markdown());
    let progress = format_agenda_progress(doc);
    let mut out = String::with_capacity(sanitized.len() + 192);

    if options.is_tty {
        // Clear viewport and home cursor for a clean repaint on TTYs.
        out.push_str("\x1b[2J\x1b[H");
    } else if frame_index > 0 {
        out.push_str("\n---\n");
    }

    let mut inserted_progress = false;
    for line in sanitized.lines() {
        if options.use_color {
            if line.starts_with("# ") {
                out.push_str("\x1b[1;36m");
                out.push_str(line);
                out.push_str("\x1b[0m\n");
            } else if line.starts_with("## ") {
                out.push_str("\x1b[1;33m");
                out.push_str(line);
                out.push_str("\x1b[0m\n");
            } else if line.starts_with("> ") {
                out.push_str("\x1b[2m");
                out.push_str(line);
                out.push_str("\x1b[0m\n");
            } else if line.starts_with("- [x] ") || line.contains("**[accepted by user]**") {
                out.push_str("\x1b[32m");
                out.push_str(line);
                out.push_str("\x1b[0m\n");
            } else {
                out.push_str(line);
                out.push('\n');
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }

        if !inserted_progress && line.starts_with("> ") {
            if let Some(ref strip) = progress {
                if options.use_color {
                    out.push_str("\x1b[36m");
                    out.push_str(strip);
                    out.push_str("\x1b[0m\n");
                } else {
                    out.push_str(strip);
                    out.push('\n');
                }
            }
            inserted_progress = true;
        }
    }

    if options.is_tty {
        let state = if doc.frozen { "frozen" } else { "live" };
        let footer = format!(
            "\nWatching meeting doc · rev {} · {} · Ctrl-C to exit\n",
            doc.revision, state
        );
        if options.use_color {
            out.push_str("\x1b[2m");
            out.push_str(&footer);
            out.push_str("\x1b[0m");
        } else {
            out.push_str(&footer);
        }
    }

    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileMetaStamp {
    modified: Option<SystemTime>,
    len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DocSnapshotId {
    session_id: String,
    revision: u64,
    frozen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeKind {
    None,
    WaitingForDoc,
    SessionMismatch,
    ReadError,
}

/// High-level doc watcher status reported to terminal workspaces (OSC 7501).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchDocStatus {
    /// Waiting for an active meeting doc (not created yet, deleted, or different session).
    Waiting,
    /// Actively watching an unfrozen meeting doc.
    Live,
    /// Watching a frozen meeting doc.
    Frozen,
}

/// Outcome of one [`DocWatchState::step`] poll tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchStep {
    /// Keep watching; `frozen` reports the current doc freeze state if rendered.
    Continue { frozen: Option<bool> },
    /// Stop cleanly (for example stdout pipe closed).
    Stop,
}

/// Stateful, metadata-gated watcher for a [`MeetingDocStore`].
///
/// Only checks `meeting-doc.json` file metadata on each tick; never reads the
/// file unless its size or mtime changed, and never polls the live transcript.
pub struct DocWatchState {
    options: WatchOptions,
    last_meta: Option<FileMetaStamp>,
    last_snapshot: Option<DocSnapshotId>,
    last_notice: NoticeKind,
    rendered_frames: usize,
}

impl DocWatchState {
    pub fn new(options: WatchOptions) -> Self {
        Self {
            options,
            last_meta: None,
            last_snapshot: None,
            last_notice: NoticeKind::None,
            rendered_frames: 0,
        }
    }

    /// Poll the store once, rendering a new frame only when the doc changes.
    pub fn step(
        &mut self,
        store: &MeetingDocStore,
        session: Option<&str>,
        out: &mut impl Write,
        err: &mut impl Write,
    ) -> Result<WatchStep> {
        let store_path = store.store_path();
        let meta = match std::fs::metadata(&store_path) {
            Ok(m) => FileMetaStamp {
                modified: m.modified().ok(),
                len: m.len(),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.last_meta = None;
                self.last_snapshot = None;
                if self.last_notice != NoticeKind::WaitingForDoc {
                    let _ = write_notice(
                        err,
                        self.options.use_color,
                        "[minutes] Waiting for active meeting doc... (run `minutes doc init` · Ctrl-C to exit)",
                    );
                    self.last_notice = NoticeKind::WaitingForDoc;
                }
                return Ok(WatchStep::Continue { frozen: None });
            }
            Err(_) => {
                if self.last_notice != NoticeKind::ReadError {
                    let _ = write_notice(
                        err,
                        self.options.use_color,
                        "[minutes] Unable to inspect meeting doc store; retrying...",
                    );
                    self.last_notice = NoticeKind::ReadError;
                }
                return Ok(WatchStep::Continue {
                    frozen: self.last_snapshot.as_ref().map(|s| s.frozen),
                });
            }
        };

        if self.last_meta.as_ref() == Some(&meta)
            && (self.last_snapshot.is_some() || self.last_notice == NoticeKind::SessionMismatch)
        {
            return Ok(WatchStep::Continue {
                frozen: self.last_snapshot.as_ref().map(|s| s.frozen),
            });
        }

        match store.load(session) {
            Ok(doc) => {
                self.last_meta = Some(meta);
                self.last_notice = NoticeKind::None;
                let snapshot = DocSnapshotId {
                    session_id: doc.session_id.clone(),
                    revision: doc.revision,
                    frozen: doc.frozen,
                };
                if self.last_snapshot.as_ref() == Some(&snapshot) {
                    return Ok(WatchStep::Continue {
                        frozen: Some(doc.frozen),
                    });
                }

                let frame = render_watch_frame(&doc, self.options, self.rendered_frames);
                if let Err(e) = out.write_all(frame.as_bytes()).and_then(|()| out.flush()) {
                    if e.kind() == io::ErrorKind::BrokenPipe {
                        return Ok(WatchStep::Stop);
                    }
                    return Err(e.into());
                }
                self.rendered_frames += 1;
                self.last_snapshot = Some(snapshot);
                Ok(WatchStep::Continue {
                    frozen: Some(doc.frozen),
                })
            }
            Err(MeetingDocError::NotFound) => {
                self.last_meta = None;
                self.last_snapshot = None;
                if self.last_notice != NoticeKind::WaitingForDoc {
                    let _ = write_notice(
                        err,
                        self.options.use_color,
                        "[minutes] Waiting for active meeting doc... (run `minutes doc init` · Ctrl-C to exit)",
                    );
                    self.last_notice = NoticeKind::WaitingForDoc;
                }
                Ok(WatchStep::Continue { frozen: None })
            }
            Err(MeetingDocError::SessionMismatch { .. }) => {
                self.last_meta = Some(meta);
                self.last_snapshot = None;
                if self.last_notice != NoticeKind::SessionMismatch {
                    let _ = write_notice(
                        err,
                        self.options.use_color,
                        "[minutes] Active meeting doc belongs to a different session; waiting...",
                    );
                    self.last_notice = NoticeKind::SessionMismatch;
                }
                Ok(WatchStep::Continue { frozen: None })
            }
            Err(_) => {
                // Transient parse/IO errors can occur if another tool is racing;
                // do not cache `last_meta` so the next tick retries cleanly.
                if self.last_notice != NoticeKind::ReadError {
                    let _ = write_notice(
                        err,
                        self.options.use_color,
                        "[minutes] Meeting doc is temporarily unreadable; retrying...",
                    );
                    self.last_notice = NoticeKind::ReadError;
                }
                Ok(WatchStep::Continue {
                    frozen: self.last_snapshot.as_ref().map(|s| s.frozen),
                })
            }
        }
    }
}

fn write_notice(err: &mut impl Write, use_color: bool, message: &str) -> io::Result<()> {
    if use_color {
        writeln!(err, "\x1b[2m{message}\x1b[0m")?;
    } else {
        writeln!(err, "{message}")?;
    }
    err.flush()
}

/// Watch a [`MeetingDocStore`] until `stop` becomes true or stdout closes.
pub fn watch_doc(
    store: &MeetingDocStore,
    session: Option<&str>,
    options: WatchOptions,
    stop: &AtomicBool,
    out: &mut impl Write,
    err: &mut impl Write,
    mut on_status_change: impl FnMut(WatchDocStatus),
) -> Result<()> {
    let mut state = DocWatchState::new(options);
    let mut last_reported: Option<WatchDocStatus> = None;

    while !stop.load(Ordering::Relaxed) {
        match state.step(store, session, out, err)? {
            WatchStep::Stop => break,
            WatchStep::Continue { frozen } => {
                let next_status = match frozen {
                    Some(true) => WatchDocStatus::Frozen,
                    Some(false) => WatchDocStatus::Live,
                    None => WatchDocStatus::Waiting,
                };
                if last_reported != Some(next_status) {
                    on_status_change(next_status);
                    last_reported = Some(next_status);
                }
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let mut remaining = options.poll_interval;
        let slice = Duration::from_millis(50);
        while !remaining.is_zero() && !stop.load(Ordering::Relaxed) {
            let nap = remaining.min(slice);
            std::thread::sleep(nap);
            remaining = remaining.saturating_sub(nap);
        }
    }
    Ok(())
}

fn cmd_doc_watch(session: Option<&str>, store: &MeetingDocStore, config: &Config) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let _ = ctrlc::set_handler(move || {
        stop_clone.store(true, Ordering::Relaxed);
    });
    // OSC 7577 resume safety: terminal restarts deliver SIGHUP/SIGTERM and
    // expect the process to die *without* emitting `clear=1`. Only user Ctrl-C
    // (SIGINT) exits cleanly and drops ResumeGuard.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_DFL);
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
    }

    let mut resume_argv: Vec<&str> = vec!["minutes", "doc", "watch"];
    if let Some(s) = session.map(str::trim).filter(|s| !s.is_empty()) {
        resume_argv.push("--session");
        resume_argv.push(s);
    }
    let _resume_guard = program_resume::ResumeGuard::register_view(&resume_argv);

    let status = ProgramStatus::from_config(config);
    status.report(program_status::State::Working, None, "Watching meeting doc");

    let options = WatchOptions::for_cli();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    watch_doc(
        store,
        session,
        options,
        &stop,
        &mut stdout,
        &mut stderr,
        |doc_status| match doc_status {
            WatchDocStatus::Frozen => {
                status.report(program_status::State::Done, None, "Meeting doc frozen");
            }
            WatchDocStatus::Live => {
                status.report(program_status::State::Working, None, "Watching meeting doc");
            }
            WatchDocStatus::Waiting => {
                status.report(
                    program_status::State::Working,
                    None,
                    "Waiting for meeting doc",
                );
            }
        },
    )
}

fn decide(
    store: &MeetingDocStore,
    session: Option<String>,
    section: &str,
    item: &str,
    action: &str,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let parsed_section = SectionKind::parse(section)?;
    let parsed_action = UserDecisionAction::parse(action)?;
    let outcome = match (parsed_section, parsed_action) {
        (SectionKind::Advice, UserDecisionAction::Dismiss) => {
            store.dismiss_advice(session.as_deref(), item)?
        }
        (SectionKind::Advice, UserDecisionAction::Accept) => {
            bail!("advice cards can be dismissed, not accepted; use `minutes doc dismiss --section advice --item {item}`");
        }
        _ => store.decide_proposal(session.as_deref(), parsed_section, item, parsed_action)?,
    };
    let what = if parsed_action == UserDecisionAction::Accept {
        "Accepted"
    } else {
        "Dismissed"
    };
    report(&outcome, what, out)
}

#[allow(clippy::too_many_arguments)]
fn run_synthesize_with_backend(
    store: &MeetingDocStore,
    config: &Config,
    backend: &dyn StrategistBackend,
    session: Option<String>,
    transcript_file: Option<&std::path::Path>,
    include_memory_callbacks: bool,
    dry_run: bool,
    json: bool,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let (resolved_path, is_live_default) = match transcript_file {
        Some(path) => (path.to_path_buf(), false),
        None => (minutes_core::pid::live_transcript_jsonl_path(), true),
    };
    let doc_before = store.load(session.as_deref())?;
    let pinned_session = session.unwrap_or_else(|| doc_before.session_id.clone());
    // Capture a consistent (generation, lines) snapshot: never pass populated
    // lines with `expected_transcript_generation == None`.
    let read_snapshot = || -> Result<(Option<u64>, Vec<minutes_core::live_strategist::StrategistUtterance>)> {
        let gen_before = transcript_file_generation(&resolved_path);
        let lines = read_transcript_lines_from_path(&resolved_path, 0).with_context(|| {
            if is_live_default {
                "reading live transcript JSONL".to_string()
            } else {
                format!("reading transcript JSONL at {}", resolved_path.display())
            }
        })?;
        let gen_after = transcript_file_generation(&resolved_path);
        if gen_before == gen_after {
            Ok((gen_before, lines))
        } else {
            Ok((None, lines))
        }
    };
    let (mut gen_before, mut lines) = read_snapshot()?;
    if !lines.is_empty() && gen_before.is_none() {
        (gen_before, lines) = read_snapshot()?;
    }
    if lines.is_empty() || gen_before.is_none() {
        return Err(StrategistError::NoTranscriptLines.into());
    }
    let owner = is_live_default.then(live_transcript_owner);
    let options = StrategistRunOptions {
        session_id: Some(pinned_session),
        include_memory_callbacks,
        dry_run,
        expected_transcript_generation: gen_before.map(|g| (resolved_path.clone(), g)),
        bind_transcript_generation: is_live_default,
        live_source_session_id: owner.as_ref().and_then(|o| o.session_id.clone()),
        live_source_active: owner.as_ref().map(|o| o.active),
        ..Default::default()
    };
    let report = run_strategist_pass(
        store,
        config,
        backend,
        &lines,
        &options,
        &CancelToken::new(),
    )?;
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    } else {
        let prefix = if report.dry_run {
            "Dry run"
        } else {
            "Synthesized"
        };
        writeln!(
            out,
            "{prefix} via {}/{} ({} lines): {} (doc rev {}, rejected {} ungrounded).",
            report.backend_provider,
            report.backend_model,
            report.lines_considered,
            report.concise_summary(),
            report.doc.revision,
            report.rejected_ungrounded
        )?;
    }
    Ok(())
}

fn cmd_doc_autopilot(
    session: Option<&str>,
    interval_secs: u64,
    min_lines: usize,
    include_memory_callbacks: bool,
    once: bool,
    store: &MeetingDocStore,
    config: &Config,
) -> Result<()> {
    let backend = resolve_strategist_backend(config)?;
    let _autopilot_lease = store.try_acquire_autopilot_lease("cli", session)?;
    warn_allowlist_issues(store);
    let info = backend.info();
    let poll = Duration::from_secs(interval_secs.clamp(5, 300));
    let min_new_lines = min_lines.max(1);

    let stop = Arc::new(AtomicBool::new(false));
    let cancel = CancelToken::from_shared(Arc::clone(&stop));
    let stop_clone = Arc::clone(&stop);
    let _ = ctrlc::set_handler(move || {
        stop_clone.store(true, Ordering::Release);
    });

    let status = ProgramStatus::from_config(config);
    let mut stderr = io::stderr().lock();
    let use_color = should_use_color(
        io::stderr().is_terminal(),
        std::env::var_os("NO_COLOR").is_some(),
        std::env::var("TERM").ok().as_deref(),
    );
    let _ = write_notice(
        &mut stderr,
        use_color,
        &format!(
            "[minutes] Live Autopilot started ({}/{}, checking every {}s, min {} new lines · Ctrl-C to stop)",
            info.provider,
            info.model,
            poll.as_secs(),
            min_new_lines
        ),
    );
    status.report(program_status::State::Working, None, "Autopilot watching");

    let transcript_path = minutes_core::pid::live_transcript_jsonl_path();
    let mut cache =
        IncrementalTranscriptCache::new(minutes_core::live_strategist::DEFAULT_MAX_WINDOW_LINES);
    let mut last_line_seen = 0usize;
    let mut last_generation: Option<u64> = None;
    let mut last_session_id: Option<String> = None;

    while !stop.load(Ordering::Acquire) {
        match store.load(session) {
            Ok(doc) if doc.frozen => {
                let _ = write_notice(
                    &mut stderr,
                    use_color,
                    "[minutes] Meeting doc is frozen; Live Autopilot stopping.",
                );
                status.report(program_status::State::Done, None, "Meeting doc frozen");
                break;
            }
            Ok(doc) => {
                let snap = cache.refresh(
                    &transcript_path,
                    minutes_core::live_strategist::DEFAULT_MAX_WINDOW_LINES,
                );
                let session_changed = last_session_id.as_deref() != Some(doc.session_id.as_str());
                let gen_changed = snap.generation.is_some() && last_generation != snap.generation;
                let rewound = snap.max_line < last_line_seen;
                if session_changed || gen_changed || rewound {
                    last_line_seen = 0;
                    last_session_id = Some(doc.session_id.clone());
                    last_generation = snap.generation;
                }
                let owner = live_transcript_owner();
                let new_count = snap.max_line.saturating_sub(last_line_seen);
                let allowed_for_doc = snap
                    .generation
                    .is_some_and(|g| is_live_transcript_allowed_for_doc(&doc, g, &owner));
                let should_run = allowed_for_doc
                    && (new_count >= min_new_lines || (once && snap.total_lines > 0));
                if should_run {
                    let Some(gen_before) = snap.generation else {
                        continue;
                    };
                    let options = StrategistRunOptions {
                        session_id: Some(doc.session_id.clone()),
                        include_memory_callbacks,
                        dry_run: false,
                        expected_transcript_generation: Some((transcript_path.clone(), gen_before)),
                        bind_transcript_generation: true,
                        live_source_session_id: owner.session_id.clone(),
                        live_source_active: Some(owner.active),
                        ..Default::default()
                    };
                    status.report(
                        program_status::State::Working,
                        None,
                        "Autopilot synthesizing",
                    );
                    match run_strategist_pass(
                        store,
                        config,
                        backend.as_ref(),
                        &snap.tail_lines,
                        &options,
                        &cancel,
                    ) {
                        Ok(report) => {
                            last_line_seen = report.max_line_seen;
                            let _ = write_notice(
                                &mut stderr,
                                use_color,
                                &format!(
                                    "[minutes] Autopilot: {} (doc rev {})",
                                    report.concise_summary(),
                                    report.doc.revision
                                ),
                            );
                            status.report(
                                program_status::State::Working,
                                None,
                                "Autopilot watching",
                            );
                        }
                        Err(StrategistError::Cancelled) => break,
                        Err(StrategistError::TranscriptRolledOver) => {
                            last_line_seen = 0;
                            last_generation = None;
                            let _ = write_notice(
                                &mut stderr,
                                use_color,
                                "[minutes] Transcript rolled over to a new meeting; resetting Autopilot cursor.",
                            );
                        }
                        Err(StrategistError::Doc(MeetingDocError::Frozen { .. })) => {
                            status.report(program_status::State::Done, None, "Meeting doc frozen");
                            break;
                        }
                        Err(err) => {
                            let _ = write_notice(
                                &mut stderr,
                                use_color,
                                &format!("[minutes] Autopilot pass skipped: {err}"),
                            );
                        }
                    }
                }
            }
            Err(MeetingDocError::NotFound) => {
                if once {
                    bail!("no active meeting doc; run `minutes doc init` first");
                }
            }
            Err(err) => {
                let _ = write_notice(
                    &mut stderr,
                    use_color,
                    &format!("[minutes] Autopilot waiting: {err}"),
                );
            }
        }

        if once || stop.load(Ordering::Acquire) {
            break;
        }
        let mut remaining = poll;
        let slice = Duration::from_millis(100);
        while !remaining.is_zero() && !stop.load(Ordering::Acquire) {
            let nap = remaining.min(slice);
            std::thread::sleep(nap);
            remaining = remaining.saturating_sub(nap);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use minutes_core::live_strategist::StrategistBackendInfo;

    struct StubStrategistBackend(String);

    impl StrategistBackend for StubStrategistBackend {
        fn info(&self) -> StrategistBackendInfo {
            StrategistBackendInfo {
                provider: "stub".into(),
                model: "stub-1".into(),
                available: true,
                detail: "stub".into(),
            }
        }

        fn synthesize(
            &self,
            _system_prompt: &str,
            _user_prompt: &str,
            _cancel: &CancelToken,
        ) -> std::result::Result<String, StrategistError> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn cli_synthesize_updates_doc_from_jsonl_file_and_prints_json() {
        let dir = tempfile::TempDir::new().unwrap();
        let s = store(dir.path());
        s.init("sess-cli-1", Some("Launch".into()), &["Ship date".into()])
            .unwrap();

        let jsonl = dir.path().join("live.jsonl");
        std::fs::write(
            &jsonl,
            "{\"line\":1,\"offset_ms\":1000,\"text\":\"We ship Tuesday.\",\"speaker\":\"SPEAKER_1\"}\n",
        )
        .unwrap();

        let backend = StubStrategistBackend(
            serde_json::json!({
                "outline": { "bullets": ["Launch locked for Tuesday."], "cite_lines": [1] },
                "agenda_updates": [{ "item_id": "a1", "status": "covered", "cite_lines": [1] }],
                "decisions": [{ "text": "Ship on Tuesday.", "cite_lines": [1] }],
                "questions": [],
                "advice": [],
                "callback_topics": []
            })
            .to_string(),
        );

        let mut out = Vec::new();
        run_synthesize_with_backend(
            &s,
            &Config::default(),
            &backend,
            Some("sess-cli-1".into()),
            Some(&jsonl),
            false,
            false,
            true,
            &mut out,
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["outlineUpdated"], true);
        assert_eq!(parsed["agendaUpdated"], 1);
        assert_eq!(parsed["decisionsProposed"], 1);
    }

    fn store(dir: &std::path::Path) -> MeetingDocStore {
        MeetingDocStore::in_dir(
            dir.join("live-doc"),
            dir.join("agents.allow"),
            Some(dir.join("current-notes.md")),
        )
    }

    fn run_ok(action: DocAction, store: &MeetingDocStore) -> String {
        let mut out = Vec::new();
        run(action, store, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn write(section: &str, rev: u64, text: &str) -> DocAction {
        DocAction::Write {
            section: section.into(),
            rev,
            agent: "claude".into(),
            cite: vec!["transcript_final:line-3".into()],
            text: Some(text.into()),
            ttl: None,
            session: None,
        }
    }

    #[test]
    fn doc_cli_round_trip_respects_grants_revisions_and_freeze() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        run_ok(
            DocAction::Init {
                session: Some("s-1".into()),
                title: Some("Pricing".into()),
                agenda: vec!["Q1 pricing".into()],
            },
            &store,
        );

        // Default deny: no agents.allow grant yet.
        let mut out = Vec::new();
        assert!(run(write("outline", 0, "1. Pricing"), &store, &mut out).is_err());

        std::fs::write(
            dir.path().join("agents.allow"),
            "claude: live_doc.outline\n",
        )
        .unwrap();
        assert!(run_ok(write("outline", 0, "1. Pricing"), &store).contains("Section written"));
        // Stale revision and an ungranted section are both refused.
        assert!(run(write("outline", 0, "x"), &store, &mut out).is_err());
        assert!(run(write("advice", 0, "x"), &store, &mut out).is_err());

        run_ok(
            DocAction::Note {
                text: "my note".into(),
                session: None,
            },
            &store,
        );
        let md = run_ok(
            DocAction::Show {
                session: None,
                section: None,
                format: "md".into(),
            },
            &store,
        );
        assert!(md.contains("1. Pricing") && md.contains("my note"));
        assert!(!md.contains("__"), "projection must not nest italics: {md}");

        let outline = run_ok(
            DocAction::Show {
                session: None,
                section: Some("outline".into()),
                format: "json".into(),
            },
            &store,
        );
        let outline: serde_json::Value = serde_json::from_str(&outline).unwrap();
        assert_eq!(outline["rev"], 1);

        // A doc for another session is refused.
        assert!(run(
            DocAction::Show {
                session: Some("other".into()),
                section: None,
                format: "md".into(),
            },
            &store,
            &mut out,
        )
        .is_err());

        run_ok(DocAction::Freeze { session: None }, &store);
        assert!(run(write("outline", 1, "late"), &store, &mut out).is_err());
        // The user can still add notes after the freeze.
        run_ok(
            DocAction::Note {
                text: "after".into(),
                session: None,
            },
            &store,
        );
    }

    #[test]
    fn show_section_requires_json() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        run_ok(
            DocAction::Init {
                session: Some("s-1".into()),
                title: None,
                agenda: Vec::new(),
            },
            &store,
        );
        let mut out = Vec::new();
        let err = run(
            DocAction::Show {
                session: None,
                section: Some("outline".into()),
                format: "md".into(),
            },
            &store,
            &mut out,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--format json"));
    }

    #[test]
    fn sanitize_terminal_multiline_strips_ansi_and_bidi_controls_preserving_newlines() {
        let raw = "# Safe\r\n\x1b[31mred\x07\n\tindented\u{202E}spoof\u{2066}text\u{200F}\n";
        let clean = sanitize_terminal_multiline(raw);
        assert_eq!(clean, "# Safe\n[31mred\n  indentedspooftext\n");
    }

    #[test]
    fn agenda_progress_formats_covered_and_skipped_counts() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let doc = store
            .init(
                "s-1",
                Some("Review".into()),
                &["A".into(), "B".into(), "C".into(), "D".into()],
            )
            .unwrap();
        assert_eq!(
            format_agenda_progress(&doc).as_deref(),
            Some("Agenda: 0/4 covered [░░░░░░░░░░░░]")
        );

        std::fs::write(dir.path().join("agents.allow"), "claude: live_doc.agenda\n").unwrap();
        let out1 = store
            .apply_agent_agenda_status(AgentAgendaUpdate {
                session_id: None,
                item_id: "a1".into(),
                status: AgendaStatus::Covered,
                expected_rev: 1,
                agent_id: "claude".into(),
                citations: vec![Citation::parse_spec("transcript_final:line-1").unwrap()],
            })
            .unwrap();
        let out2 = store
            .apply_agent_agenda_status(AgentAgendaUpdate {
                session_id: None,
                item_id: "a2".into(),
                status: AgendaStatus::Skipped,
                expected_rev: out1.doc.agenda.rev,
                agent_id: "claude".into(),
                citations: vec![Citation::parse_spec("transcript_final:line-2").unwrap()],
            })
            .unwrap();
        assert_eq!(
            format_agenda_progress(&out2.doc).as_deref(),
            Some("Agenda: 1/4 covered (1 skipped) [███░░░░░░░░░]")
        );
    }

    #[test]
    fn watch_state_waits_renders_deduplicates_updates_and_handles_freeze() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let opts = WatchOptions {
            poll_interval: Duration::from_millis(10),
            is_tty: false,
            use_color: false,
        };
        let mut state = DocWatchState::new(opts);
        let mut out = Vec::new();
        let mut err = Vec::new();

        // Waiting notice emitted once while no doc exists.
        assert_eq!(
            state.step(&store, None, &mut out, &mut err).unwrap(),
            WatchStep::Continue { frozen: None }
        );
        assert_eq!(
            state.step(&store, None, &mut out, &mut err).unwrap(),
            WatchStep::Continue { frozen: None }
        );
        let err_str = String::from_utf8(err.clone()).unwrap();
        assert_eq!(err_str.matches("Waiting for active meeting doc").count(), 1);
        assert!(out.is_empty());

        // Doc initialized -> first frame rendered.
        store
            .init("s-1", Some("Weekly Sync".into()), &["Roadmap".into()])
            .unwrap();
        assert_eq!(
            state.step(&store, None, &mut out, &mut err).unwrap(),
            WatchStep::Continue {
                frozen: Some(false)
            }
        );
        let first_len = out.len();
        let first_out = String::from_utf8(out.clone()).unwrap();
        assert!(first_out.contains("# Weekly Sync"));
        assert!(first_out.contains("Agenda: 0/1 covered"));

        // No change -> no redundant write.
        assert_eq!(
            state.step(&store, None, &mut out, &mut err).unwrap(),
            WatchStep::Continue {
                frozen: Some(false)
            }
        );
        assert_eq!(out.len(), first_len);

        // Agent write with hostile escape/bidi bytes -> rendered sanitized with frame separator.
        std::fs::write(
            dir.path().join("agents.allow"),
            "claude: live_doc.outline\n",
        )
        .unwrap();
        store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("s-1".into()),
                section: SectionKind::Outline,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "Point \x1b[31m\u{202E}one".into(),
                citations: vec![Citation::parse_spec("transcript_final:line-4").unwrap()],
                ttl_secs: None,
            })
            .unwrap();
        assert_eq!(
            state.step(&store, None, &mut out, &mut err).unwrap(),
            WatchStep::Continue {
                frozen: Some(false)
            }
        );
        let after_write = String::from_utf8(out.clone()).unwrap();
        assert!(after_write.contains("\n---\n"));
        assert!(!after_write.contains('\x1b'));
        assert!(!after_write.contains('\u{202E}'));
        assert!(after_write.contains("Point [31mone"));

        // Freeze -> emits frozen frame and reports frozen = true.
        store.freeze(None).unwrap();
        assert_eq!(
            state.step(&store, None, &mut out, &mut err).unwrap(),
            WatchStep::Continue { frozen: Some(true) }
        );
        let after_freeze = String::from_utf8(out).unwrap();
        assert!(after_freeze.contains("`frozen`"));
    }

    #[test]
    fn watch_state_session_mismatch_waits_without_leaking_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store.init("secret-session-42", None, &[]).unwrap();

        let opts = WatchOptions {
            poll_interval: Duration::from_millis(10),
            is_tty: false,
            use_color: false,
        };
        let mut state = DocWatchState::new(opts);
        let mut out = Vec::new();
        let mut err = Vec::new();

        assert_eq!(
            state
                .step(&store, Some("other-session"), &mut out, &mut err)
                .unwrap(),
            WatchStep::Continue { frozen: None }
        );
        assert!(out.is_empty());
        let err_str = String::from_utf8(err).unwrap();
        assert!(err_str.contains("belongs to a different session"));
        assert!(!err_str.contains("secret-session-42"));
        assert!(!err_str.contains("other-session"));
    }

    struct BrokenPipeWriter;
    impl Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn watch_state_exits_cleanly_on_broken_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store.init("s-1", None, &[]).unwrap();

        let opts = WatchOptions {
            poll_interval: Duration::from_millis(10),
            is_tty: false,
            use_color: false,
        };
        let mut state = DocWatchState::new(opts);
        let mut out = BrokenPipeWriter;
        let mut err = Vec::new();
        assert_eq!(
            state.step(&store, None, &mut out, &mut err).unwrap(),
            WatchStep::Stop
        );
    }

    #[test]
    fn watch_doc_resets_status_when_frozen_doc_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store.init("s-1", Some("Weekly".into()), &[]).unwrap();

        let opts = WatchOptions {
            poll_interval: Duration::from_millis(5),
            is_tty: false,
            use_color: false,
        };
        let stop = AtomicBool::new(false);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut transitions = Vec::new();

        watch_doc(&store, None, opts, &stop, &mut out, &mut err, |status| {
            transitions.push(status);
            match status {
                WatchDocStatus::Live => {
                    store.freeze(None).unwrap();
                }
                WatchDocStatus::Frozen => {
                    std::fs::remove_file(store.store_path()).unwrap();
                }
                WatchDocStatus::Waiting => {
                    stop.store(true, Ordering::Relaxed);
                }
            }
        })
        .unwrap();

        assert_eq!(
            transitions,
            vec![
                WatchDocStatus::Live,
                WatchDocStatus::Frozen,
                WatchDocStatus::Waiting,
            ]
        );
        let err_str = String::from_utf8(err).unwrap();
        assert!(err_str.contains("Waiting for active meeting doc"));
    }

    #[test]
    fn cli_prep_and_promote_support_dry_run_and_idempotent_merge() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        std::fs::create_dir_all(&meetings_dir).unwrap();

        std::fs::write(
            meetings_dir.join("2026-04-01-pricing.md"),
            "---\ntitle: Q2 Pricing Sync\ntype: meeting\ndate: 2026-04-01T10:00:00Z\nduration: 20m\naction_items:\n  - assignee: sarah\n    task: Share revised pricing deck\n    status: open\n---\n\nWe reviewed enterprise pricing tiers with Sarah.\n",
        )
        .unwrap();

        let target_meeting = meetings_dir.join("2026-04-10-pricing-followup.md");
        std::fs::write(
            &target_meeting,
            "---\ntitle: Pricing Followup\ntype: meeting\ndate: 2026-04-10T10:00:00Z\nduration: 15m\n---\n\n## Transcript\n\n[Mat 0:00] Let's lock the annual discount.\n",
        )
        .unwrap();

        let store = store(dir.path());
        store
            .init(
                "sess-cli-1",
                Some("Pricing Followup".into()),
                &["Annual discount".into()],
            )
            .unwrap();
        store
            .append_user_note(Some("sess-cli-1"), "Offer 15% for annual prepay", None)
            .unwrap();

        let config = Config {
            output_dir: meetings_dir.clone(),
            ..Default::default()
        };

        // Prep seeds cited cards from local memory into advice.
        let mut out = Vec::new();
        run_with_config(
            DocAction::Prep {
                topic: Some("pricing".into()),
                person: Some("sarah".into()),
                limit: 4,
                session: Some("sess-cli-1".into()),
            },
            &store,
            &config,
            &mut out,
        )
        .unwrap();
        let prep_out = String::from_utf8(out).unwrap();
        assert!(prep_out.contains("Seeded"), "got: {prep_out}");
        let doc = store.load(Some("sess-cli-1")).unwrap();
        assert!(!doc.advice.cards.is_empty());

        // Dry-run promote prints the approved block without touching disk.
        let before = std::fs::read_to_string(&target_meeting).unwrap();
        let mut dry_out = Vec::new();
        run_with_config(
            DocAction::Promote {
                path: target_meeting.clone(),
                session: Some("sess-cli-1".into()),
                dry_run: true,
            },
            &store,
            &config,
            &mut dry_out,
        )
        .unwrap();
        let dry_str = String::from_utf8(dry_out).unwrap();
        assert!(dry_str.contains("Offer 15% for annual prepay"));
        assert!(!dry_str.contains("Share revised pricing deck"));
        assert_eq!(std::fs::read_to_string(&target_meeting).unwrap(), before);

        // Real promote appends the approved block while keeping transcript intact.
        let mut promote_out = Vec::new();
        run_with_config(
            DocAction::Promote {
                path: target_meeting.clone(),
                session: Some("sess-cli-1".into()),
                dry_run: false,
            },
            &store,
            &config,
            &mut promote_out,
        )
        .unwrap();
        let after = std::fs::read_to_string(&target_meeting).unwrap();
        assert!(after.contains("[Mat 0:00] Let's lock the annual discount."));
        assert!(after.contains("Offer 15% for annual prepay"));
        assert!(after.contains("Annual discount"));
        assert!(!after.contains("Share revised pricing deck"));
    }
}
