//! Revisioned, section-owned live meeting document store (RFC 0008, Phase 2).
//!
//! One meeting doc exists per capture session, split into six fixed v1 sections
//! with explicit ownership:
//!
//! - `notes` — user-owned; agents may never write it; mirrored to
//!   `current-notes.md` so the post-meeting pipeline contract is unchanged.
//! - `agenda` — user owns items; agents may only update item status (`open`,
//!   `covered`, `skipped`) with citations, never add, remove, or reword items.
//! - `outline` — agent-owned; replaced atomically at a matching revision.
//! - `advice` — agent-owned; append-only droppable/expiring cards.
//! - `questions` — agent proposes with citations; user accepts or dismisses.
//! - `decisions` — agent proposes draft decisions with citations; user accepts
//!   or dismisses. Only user-accepted decisions are eligible for promotion into
//!   the canonical meeting record.
//!
//! Minutes owns the canonical JSON store and projects a read-only markdown file
//! on every accepted write. Direct agent edits to the projected markdown file
//! are detected via SHA-256 mismatch, logged, and overwritten on the next
//! projection.

use crate::config::Config;
use crate::events;
use crate::notes;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Canonical JSON store filename inside the meeting-doc directory.
pub const STORE_FILENAME: &str = "meeting-doc.json";
/// Read-only markdown projection filename inside the meeting-doc directory.
pub const PROJECTION_FILENAME: &str = "meeting-doc.md";

/// Maximum serialized size of a meeting doc record (512 KiB).
const MAX_DOC_BYTES: usize = 512 * 1024;
/// Maximum number of advice cards kept in the doc (older cards drop first).
const MAX_ADVICE_CARDS: usize = 32;

/// Fixed v1 section identifiers for a meeting doc (RFC 0008).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SectionKind {
    /// User-authored notes. Agents may never write this section.
    Notes,
    /// User-authored agenda items; agents may update status with citations.
    Agenda,
    /// Agent-maintained live outline (whole-section replacement).
    Outline,
    /// Agent-appended droppable/expiring advice cards.
    Advice,
    /// Open questions proposed by agents; accepted or dismissed by the user.
    Questions,
    /// Draft decisions proposed by agents; accepted or dismissed by the user.
    Decisions,
}

impl SectionKind {
    /// Parse a CLI/API section name.
    pub fn parse(raw: &str) -> Result<Self, MeetingDocError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "notes" => Ok(Self::Notes),
            "agenda" => Ok(Self::Agenda),
            "outline" => Ok(Self::Outline),
            "advice" => Ok(Self::Advice),
            "questions" => Ok(Self::Questions),
            "decisions" => Ok(Self::Decisions),
            other => Err(MeetingDocError::InvalidInput(format!(
                "unknown section '{other}' (expected notes, agenda, outline, advice, questions, or decisions)"
            ))),
        }
    }

    /// Stable lowercase wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Notes => "notes",
            Self::Agenda => "agenda",
            Self::Outline => "outline",
            Self::Advice => "advice",
            Self::Questions => "questions",
            Self::Decisions => "decisions",
        }
    }

    /// The `~/.minutes/agents.allow` scope required for an agent to write this
    /// section. Returns `None` for [`Self::Notes`] because agents may never
    /// write user notes.
    pub fn allowlist_scope(self) -> Option<&'static str> {
        match self {
            Self::Notes => None,
            Self::Agenda => Some("live_doc.agenda"),
            Self::Outline => Some("live_doc.outline"),
            Self::Advice => Some("live_doc.advice"),
            Self::Questions => Some("live_doc.questions"),
            Self::Decisions => Some("live_doc.decisions"),
        }
    }
}

/// Source kind for a mandatory agent citation (RFC 0006 & RFC 0008).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CitationSourceKind {
    /// Finalized live transcript utterance.
    TranscriptFinal,
    /// Stored meeting markdown artifact.
    MeetingArtifact,
    /// Direct user statement or note.
    UserStatement,
    /// Pre-meeting `.prep.md` or `.brief.md` artifact.
    PrepArtifact,
    /// Calendar event metadata.
    CalendarContext,
}

impl CitationSourceKind {
    /// Parse a snake_case citation source kind.
    pub fn parse(raw: &str) -> Result<Self, MeetingDocError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "transcript_final" => Ok(Self::TranscriptFinal),
            "meeting_artifact" => Ok(Self::MeetingArtifact),
            "user_statement" => Ok(Self::UserStatement),
            "prep_artifact" => Ok(Self::PrepArtifact),
            "calendar_context" => Ok(Self::CalendarContext),
            other => Err(MeetingDocError::InvalidInput(format!(
                "unknown citation source kind '{other}' (expected transcript_final, meeting_artifact, user_statement, prep_artifact, or calendar_context)"
            ))),
        }
    }

    /// Stable snake_case name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TranscriptFinal => "transcript_final",
            Self::MeetingArtifact => "meeting_artifact",
            Self::UserStatement => "user_statement",
            Self::PrepArtifact => "prep_artifact",
            Self::CalendarContext => "calendar_context",
        }
    }
}

/// Provenance citation required on every agent write to a meeting doc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Citation {
    /// Source event or line identifier (for example `line:14` or `evt-42`).
    pub event_id: String,
    /// Evidence kind from RFC 0006.
    pub source_kind: CitationSourceKind,
}

impl Citation {
    /// Parse a CLI citation token formatted as `<source_kind>:<event_id>`
    /// (for example `transcript_final:line-12`).
    pub fn parse_spec(spec: &str) -> Result<Self, MeetingDocError> {
        let Some((kind_raw, event_raw)) = spec.split_once(':') else {
            return Err(MeetingDocError::InvalidInput(format!(
                "invalid citation '{spec}' (expected <source_kind>:<event_id>, e.g. transcript_final:line-12)"
            )));
        };
        let source_kind = CitationSourceKind::parse(kind_raw)?;
        let event_id = event_raw.trim();
        if event_id.is_empty() || event_id.chars().any(|c| c.is_control()) {
            return Err(MeetingDocError::InvalidInput(format!(
                "invalid citation event_id in '{spec}'"
            )));
        }
        Ok(Self {
            event_id: event_id.to_string(),
            source_kind,
        })
    }

    fn validate(&self) -> Result<(), MeetingDocError> {
        if self.event_id.trim().is_empty() || self.event_id.chars().any(|c| c.is_control()) {
            return Err(MeetingDocError::InvalidInput(
                "citation event_id must be non-empty without control characters".into(),
            ));
        }
        Ok(())
    }

    fn format_inline(&self) -> String {
        format!("{}:{}", self.source_kind.as_str(), self.event_id)
    }
}

/// Status of an agenda item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgendaStatus {
    /// Not yet covered.
    Open,
    /// Covered during the meeting.
    Covered,
    /// Explicitly skipped.
    Skipped,
}

impl AgendaStatus {
    /// Parse an agenda status string.
    pub fn parse(raw: &str) -> Result<Self, MeetingDocError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Ok(Self::Open),
            "covered" => Ok(Self::Covered),
            "skipped" => Ok(Self::Skipped),
            other => Err(MeetingDocError::InvalidInput(format!(
                "unknown agenda status '{other}' (expected open, covered, or skipped)"
            ))),
        }
    }

    /// Stable wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Covered => "covered",
            Self::Skipped => "skipped",
        }
    }
}

/// Lifecycle state of an agent-proposed question or draft decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProposalStatus {
    /// Proposed by an agent; not yet confirmed by the user.
    Proposed,
    /// Explicitly accepted by the user.
    Accepted,
    /// Dismissed by the user.
    Dismissed,
}

/// User decision action on a proposed question or draft decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserDecisionAction {
    /// Accept the proposed item.
    Accept,
    /// Dismiss the proposed item.
    Dismiss,
}

impl UserDecisionAction {
    /// Parse `accept` or `dismiss`.
    pub fn parse(raw: &str) -> Result<Self, MeetingDocError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "accept" => Ok(Self::Accept),
            "dismiss" => Ok(Self::Dismiss),
            other => Err(MeetingDocError::InvalidInput(format!(
                "unknown action '{other}' (expected accept or dismiss)"
            ))),
        }
    }
}

/// One user-authored note entry in the `notes` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteEntry {
    /// Unique entry ID within the doc (`n1`, `n2`, ...).
    pub id: String,
    /// UTC timestamp when the note was recorded.
    pub created_at: DateTime<Utc>,
    /// Optional elapsed timestamp string (`[4:23]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed: Option<String>,
    /// Note text authored by the user.
    pub text: String,
}

/// User-owned `notes` section.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotesSection {
    /// Monotonic revision counter for this section.
    pub rev: u64,
    /// User-authored note entries.
    pub entries: Vec<NoteEntry>,
}

/// One user-owned agenda item whose status an allowlisted agent may update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaItem {
    /// Stable item ID (`a1`, `a2`, ...).
    pub id: String,
    /// User-owned wording (agents may never modify this).
    pub text: String,
    /// Current coverage status.
    pub status: AgendaStatus,
    /// Agent that last updated `status`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
    /// Provenance citations backing the latest status update.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<Citation>,
}

/// `agenda` section: user owns items, allowlisted agents may update statuses.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgendaSection {
    /// Monotonic revision counter for this section.
    pub rev: u64,
    /// Ordered agenda items.
    pub items: Vec<AgendaItem>,
}

/// Agent-owned `outline` section (replaced atomically on newer revisions).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OutlineSection {
    /// Monotonic revision counter for this section.
    pub rev: u64,
    /// Markdown body of the live outline (agent output).
    pub body: String,
    /// Agent that authored the current outline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
    /// UTC timestamp of last update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    /// Provenance citations supporting the current outline.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<Citation>,
}

/// One droppable, expiring advice card in the `advice` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdviceCard {
    /// Stable card ID (`c1`, `c2`, ...).
    pub id: String,
    /// Advice body text.
    pub text: String,
    /// Agent that proposed this advice card.
    pub author_agent: String,
    /// UTC timestamp when created.
    pub created_at: DateTime<Utc>,
    /// Optional expiration time after which the card drops from views.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Provenance citations supporting this advice card.
    pub citations: Vec<Citation>,
}

/// Agent-owned `advice` section.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdviceSection {
    /// Monotonic revision counter for this section.
    pub rev: u64,
    /// Appended advice cards (bounded to [`MAX_ADVICE_CARDS`]).
    pub cards: Vec<AdviceCard>,
}

/// One agent-proposed open question or draft decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedItem {
    /// Stable item ID (`q1` / `d1`, ...).
    pub id: String,
    /// Proposed question or decision text.
    pub text: String,
    /// Current lifecycle state (`proposed`, `accepted`, `dismissed`).
    pub status: ProposalStatus,
    /// Agent that proposed the item (or `"user"` if seeded from `.prep.md`).
    pub proposed_by: String,
    /// UTC timestamp when proposed.
    pub proposed_at: DateTime<Utc>,
    /// UTC timestamp when the user accepted or dismissed the item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<DateTime<Utc>>,
    /// Provenance citations supporting the proposal.
    pub citations: Vec<Citation>,
}

/// `questions` or `decisions` proposal section.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProposalSection {
    /// Monotonic revision counter for this section.
    pub rev: u64,
    /// Ordered proposals.
    pub items: Vec<ProposedItem>,
}

/// Revisioned, session-bound live meeting document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingDoc {
    /// Schema version (`1`).
    pub schema_version: u32,
    /// Exact capture session ID this document is bound to.
    pub session_id: String,
    /// Optional human-readable meeting title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Whole-document monotonic revision counter.
    pub revision: u64,
    /// Whether capture has stopped and agent sections are frozen.
    pub frozen: bool,
    /// UTC creation timestamp.
    pub created_at: DateTime<Utc>,
    /// UTC last-modification timestamp.
    pub updated_at: DateTime<Utc>,
    /// User-owned notes section.
    pub notes: NotesSection,
    /// User-owned agenda with agent status updates.
    pub agenda: AgendaSection,
    /// Agent-owned live outline.
    pub outline: OutlineSection,
    /// Agent-owned droppable/expiring advice cards.
    pub advice: AdviceSection,
    /// Agent-proposed open questions (user accepts/dismisses).
    pub questions: ProposalSection,
    /// Agent-proposed draft decisions (user accepts/dismisses).
    pub decisions: ProposalSection,
    /// SHA-256 hex digest of the last projected `meeting-doc.md` file for tamper detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_projection_sha256: Option<String>,
}

impl MeetingDoc {
    /// Create a new empty meeting doc bound to `session_id`.
    pub fn new(
        session_id: impl Into<String>,
        title: Option<String>,
    ) -> Result<Self, MeetingDocError> {
        let session_id = session_id.into().trim().to_string();
        if session_id.is_empty() || session_id.chars().any(|c| c.is_control()) {
            return Err(MeetingDocError::InvalidInput(
                "session_id must be non-empty without control characters".into(),
            ));
        }
        let now = Utc::now();
        Ok(Self {
            schema_version: 1,
            session_id,
            title: title
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()),
            revision: 1,
            frozen: false,
            created_at: now,
            updated_at: now,
            notes: NotesSection::default(),
            agenda: AgendaSection::default(),
            outline: OutlineSection::default(),
            advice: AdviceSection::default(),
            questions: ProposalSection::default(),
            decisions: ProposalSection::default(),
            last_projection_sha256: None,
        })
    }

    /// Current revision counter for a given section.
    pub fn section_rev(&self, section: SectionKind) -> u64 {
        match section {
            SectionKind::Notes => self.notes.rev,
            SectionKind::Agenda => self.agenda.rev,
            SectionKind::Outline => self.outline.rev,
            SectionKind::Advice => self.advice.rev,
            SectionKind::Questions => self.questions.rev,
            SectionKind::Decisions => self.decisions.rev,
        }
    }

    /// Return only the user-accepted draft decisions eligible for promotion
    /// into canonical meeting frontmatter.
    pub fn accepted_decisions(&self) -> Vec<&ProposedItem> {
        self.decisions
            .items
            .iter()
            .filter(|item| item.status == ProposalStatus::Accepted)
            .collect()
    }

    /// Return non-expired advice cards as of `now`.
    pub fn active_advice(&self, now: DateTime<Utc>) -> Vec<&AdviceCard> {
        self.advice
            .cards
            .iter()
            .filter(|card| card.expires_at.is_none_or(|exp| exp > now))
            .collect()
    }

    /// Render the `notes` section in `current-notes.md` format so the existing
    /// pipeline consumes user notes unchanged.
    pub fn render_current_notes(&self) -> String {
        let mut out = String::new();
        for entry in &self.notes.entries {
            if let Some(elapsed) = &entry.elapsed {
                out.push_str(&format!("- {elapsed} {}\n", entry.text));
            } else {
                out.push_str(&format!("- {}\n", entry.text));
            }
        }
        out
    }

    /// Render the read-only markdown projection for display in terminals,
    /// editors, or the desktop viewer.
    pub fn render_markdown(&self) -> String {
        self.render_markdown_at(Utc::now())
    }

    /// Render the markdown projection using a deterministic timestamp (for tests).
    pub fn render_markdown_at(&self, now: DateTime<Utc>) -> String {
        let mut md = String::new();
        let heading = self.title.as_deref().unwrap_or("Live Meeting Doc");
        let state_label = if self.frozen { "frozen" } else { "live" };
        md.push_str(&format!("# {heading}\n\n"));
        md.push_str(&format!(
            "> Meeting doc (`{state_label}` · session `{}` · rev `{}`). Read-only projection — Minutes owns the store.\n\n",
            self.session_id, self.revision
        ));

        // 1. User notes
        md.push_str(&format!("## Notes (user · rev {})\n\n", self.notes.rev));
        if self.notes.entries.is_empty() {
            md.push_str("_No notes yet._\n\n");
        } else {
            for entry in &self.notes.entries {
                if let Some(elapsed) = &entry.elapsed {
                    md.push_str(&format!("- {elapsed} {}\n", entry.text));
                } else {
                    md.push_str(&format!("- {}\n", entry.text));
                }
            }
            md.push('\n');
        }

        // 2. Agenda
        md.push_str(&format!("## Agenda (rev {})\n\n", self.agenda.rev));
        if self.agenda.items.is_empty() {
            md.push_str("_No agenda items._\n\n");
        } else {
            for item in &self.agenda.items {
                let mark = match item.status {
                    AgendaStatus::Open => " ",
                    AgendaStatus::Covered => "x",
                    AgendaStatus::Skipped => "-",
                };
                let cite_suffix = format_citations_suffix(&item.citations);
                md.push_str(&format!(
                    "- [{mark}] `{}` {} ({}){cite_suffix}\n",
                    item.id,
                    item.text,
                    item.status.as_str()
                ));
            }
            md.push('\n');
        }

        // 3. Outline (agent output)
        md.push_str(&format!(
            "## Outline (agent output · rev {})\n\n",
            self.outline.rev
        ));
        if self.outline.body.trim().is_empty() {
            md.push_str("_No outline yet._\n\n");
        } else {
            md.push_str(self.outline.body.trim());
            md.push('\n');
            if let Some(agent) = &self.outline.updated_by {
                let cite_suffix = format_citations_suffix(&self.outline.citations);
                md.push_str(&format!("\nUpdated by `{agent}`{cite_suffix}\n"));
            }
            md.push('\n');
        }

        // 4. Advice (agent output)
        md.push_str(&format!(
            "## Advice (agent output · rev {})\n\n",
            self.advice.rev
        ));
        let active = self.active_advice(now);
        if active.is_empty() {
            md.push_str("_No active advice._\n\n");
        } else {
            for card in active {
                let cite_suffix = format_citations_suffix(&card.citations);
                md.push_str(&format!(
                    "- `{}` ({}) {}{cite_suffix}\n",
                    card.id, card.author_agent, card.text
                ));
            }
            md.push('\n');
        }

        // 5. Open questions
        md.push_str(&format!(
            "## Open Questions (agent proposed · rev {})\n\n",
            self.questions.rev
        ));
        render_proposals(&mut md, &self.questions.items);

        // 6. Draft decisions
        md.push_str(&format!(
            "## Draft Decisions (agent proposed · rev {})\n\n",
            self.decisions.rev
        ));
        render_proposals(&mut md, &self.decisions.items);

        md
    }

    /// Render one single section as markdown.
    pub fn render_section_markdown(&self, section: SectionKind) -> String {
        let now = Utc::now();
        let mut md = String::new();
        match section {
            SectionKind::Notes => {
                md.push_str(&format!("## Notes (user · rev {})\n\n", self.notes.rev));
                if self.notes.entries.is_empty() {
                    md.push_str("_No notes yet._\n");
                } else {
                    md.push_str(&self.render_current_notes());
                }
            }
            SectionKind::Agenda => {
                md.push_str(&format!("## Agenda (rev {})\n\n", self.agenda.rev));
                if self.agenda.items.is_empty() {
                    md.push_str("_No agenda items._\n");
                } else {
                    for item in &self.agenda.items {
                        let mark = match item.status {
                            AgendaStatus::Open => " ",
                            AgendaStatus::Covered => "x",
                            AgendaStatus::Skipped => "-",
                        };
                        let cite_suffix = format_citations_suffix(&item.citations);
                        md.push_str(&format!(
                            "- [{mark}] `{}` {} ({}){cite_suffix}\n",
                            item.id,
                            item.text,
                            item.status.as_str()
                        ));
                    }
                }
            }
            SectionKind::Outline => {
                md.push_str(&format!(
                    "## Outline (agent output · rev {})\n\n",
                    self.outline.rev
                ));
                if self.outline.body.trim().is_empty() {
                    md.push_str("_No outline yet._\n");
                } else {
                    md.push_str(self.outline.body.trim());
                    md.push('\n');
                }
            }
            SectionKind::Advice => {
                md.push_str(&format!(
                    "## Advice (agent output · rev {})\n\n",
                    self.advice.rev
                ));
                let active = self.active_advice(now);
                if active.is_empty() {
                    md.push_str("_No active advice._\n");
                } else {
                    for card in active {
                        let cite_suffix = format_citations_suffix(&card.citations);
                        md.push_str(&format!(
                            "- `{}` ({}) {}{cite_suffix}\n",
                            card.id, card.author_agent, card.text
                        ));
                    }
                }
            }
            SectionKind::Questions => {
                md.push_str(&format!(
                    "## Open Questions (agent proposed · rev {})\n\n",
                    self.questions.rev
                ));
                render_proposals(&mut md, &self.questions.items);
            }
            SectionKind::Decisions => {
                md.push_str(&format!(
                    "## Draft Decisions (agent proposed · rev {})\n\n",
                    self.decisions.rev
                ));
                render_proposals(&mut md, &self.decisions.items);
            }
        }
        md
    }
}

fn format_citations_suffix(citations: &[Citation]) -> String {
    if citations.is_empty() {
        return String::new();
    }
    let joined: Vec<String> = citations.iter().map(Citation::format_inline).collect();
    format!(" _[cites: {}]_", joined.join(", "))
}

fn render_proposals(md: &mut String, items: &[ProposedItem]) {
    let visible: Vec<&ProposedItem> = items
        .iter()
        .filter(|i| i.status != ProposalStatus::Dismissed)
        .collect();
    if visible.is_empty() {
        md.push_str("_None._\n\n");
        return;
    }
    for item in visible {
        let badge = match item.status {
            ProposalStatus::Proposed => "draft",
            ProposalStatus::Accepted => "accepted by user",
            ProposalStatus::Dismissed => "dismissed",
        };
        let cite_suffix = format_citations_suffix(&item.citations);
        md.push_str(&format!(
            "- `{}` **[{badge}]** {} _(by `{}`)_{cite_suffix}\n",
            item.id, item.text, item.proposed_by
        ));
    }
    md.push('\n');
}

/// Structured rejection errors for meeting doc operations (RFC 0008).
#[derive(Debug, Error)]
pub enum MeetingDocError {
    /// No active meeting doc exists yet.
    #[error("no meeting doc found; initialize one with `minutes doc init`")]
    NotFound,
    /// Caller specified a different capture session than the active doc.
    #[error("session mismatch: meeting doc is bound to '{expected}', got '{got}'")]
    SessionMismatch {
        /// Session ID owning the meeting doc.
        expected: String,
        /// Session ID supplied by the caller.
        got: String,
    },
    /// Agent tried to write after capture stopped and agent sections froze.
    #[error(
        "meeting doc is frozen after capture stopped; agent writes to '{section}' are rejected"
    )]
    Frozen {
        /// Section name rejected.
        section: String,
    },
    /// Agent tried to write a strictly user-owned section (`notes`).
    #[error("section '{section}' is user-owned and cannot be written by an agent")]
    UserOwnedSection {
        /// Section name rejected.
        section: String,
    },
    /// Agent is not explicitly allowlisted for this section in `agents.allow`.
    #[error("agent '{agent_id}' is not allowlisted for '{scope}' in {}", allowlist_path.display())]
    NotAllowlisted {
        /// Stable agent identifier.
        agent_id: String,
        /// Required allowlist scope (`live_doc.<section>`).
        scope: String,
        /// Path checked.
        allowlist_path: PathBuf,
    },
    /// Optimistic revision mismatch: caller read a stale revision.
    #[error(
        "stale revision for section '{section}': expected rev {expected}, current rev is {current}"
    )]
    StaleRevision {
        /// Section name.
        section: String,
        /// Revision supplied by the caller.
        expected: u64,
        /// Current authoritative revision in the store.
        current: u64,
    },
    /// Agent write omitted mandatory provenance citations.
    #[error("agent writes require at least one citation (e.g. transcript_final:line-12)")]
    MissingCitation,
    /// Referenced agenda/question/decision item ID does not exist.
    #[error("item '{item_id}' not found in section '{section}'")]
    ItemNotFound {
        /// Section name.
        section: String,
        /// Missing item ID.
        item_id: String,
    },
    /// Invalid caller input.
    #[error("{0}")]
    InvalidInput(String),
    /// Filesystem I/O failure.
    #[error("meeting doc I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization/deserialization failure.
    #[error("meeting doc JSON error: {0}")]
    Serde(#[from] serde_json::Error),
}

/// Request from an agent to write `outline`, `advice`, `questions`, or `decisions`.
#[derive(Debug, Clone)]
pub struct AgentSectionWrite {
    /// Expected capture session ID (optional; verified when present).
    pub session_id: Option<String>,
    /// Target section (`outline`, `advice`, `questions`, or `decisions`).
    pub section: SectionKind,
    /// Optimistic section revision the agent read before writing.
    pub expected_rev: u64,
    /// Stable agent identifier from `~/.minutes/agents.allow`.
    pub agent_id: String,
    /// Content body (replaces `outline`, appends card to `advice`, or proposes item in `questions`/`decisions`).
    pub content: String,
    /// Mandatory provenance citations.
    pub citations: Vec<Citation>,
    /// Optional TTL in seconds for `advice` cards.
    pub ttl_secs: Option<u64>,
}

/// Request from an agent to update an agenda item's coverage status.
#[derive(Debug, Clone)]
pub struct AgentAgendaUpdate {
    /// Expected capture session ID (optional; verified when present).
    pub session_id: Option<String>,
    /// Agenda item ID (`a1`, `a2`, ...).
    pub item_id: String,
    /// New status (`open`, `covered`, or `skipped`).
    pub status: AgendaStatus,
    /// Optimistic `agenda` section revision.
    pub expected_rev: u64,
    /// Stable agent identifier from `~/.minutes/agents.allow`.
    pub agent_id: String,
    /// Mandatory provenance citations.
    pub citations: Vec<Citation>,
}

/// Outcome returned after a store mutation, including tamper detection notice.
#[derive(Debug, Clone)]
pub struct WriteOutcome {
    /// Updated authoritative meeting doc.
    pub doc: MeetingDoc,
    /// True if a direct out-of-band edit to `meeting-doc.md` was detected and
    /// overwritten from the authoritative store.
    pub projection_tamper_detected: bool,
}

/// Filesystem-backed store for the active live meeting doc.
#[derive(Debug, Clone)]
pub struct MeetingDocStore {
    root: PathBuf,
    allowlist_path: PathBuf,
    notes_mirror_path: Option<PathBuf>,
}

impl MeetingDocStore {
    /// Default store rooted at `~/.minutes/live-doc`, checking
    /// `~/.minutes/agents.allow` and mirroring user notes to
    /// `~/.minutes/current-notes.md`.
    pub fn default_store() -> Self {
        Self {
            root: Config::minutes_dir().join("live-doc"),
            allowlist_path: events::agents_allowlist_path(),
            notes_mirror_path: Some(notes::notes_path()),
        }
    }

    /// Isolated store rooted at a custom directory (used in tests).
    pub fn in_dir(
        root: impl Into<PathBuf>,
        allowlist_path: impl Into<PathBuf>,
        notes_mirror_path: Option<PathBuf>,
    ) -> Self {
        Self {
            root: root.into(),
            allowlist_path: allowlist_path.into(),
            notes_mirror_path,
        }
    }

    /// Path to the authoritative JSON record.
    pub fn store_path(&self) -> PathBuf {
        self.root.join(STORE_FILENAME)
    }

    /// Path to the read-only markdown projection.
    pub fn projection_path(&self) -> PathBuf {
        self.root.join(PROJECTION_FILENAME)
    }

    /// Initialize a new meeting doc bound to `session_id` with optional seeded
    /// agenda items, writing both the canonical store and the initial projection.
    pub fn init(
        &self,
        session_id: impl Into<String>,
        title: Option<String>,
        agenda_items: &[String],
    ) -> Result<MeetingDoc, MeetingDocError> {
        let mut doc = MeetingDoc::new(session_id, title)?;
        for item in agenda_items {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                let id = format!("a{}", doc.agenda.items.len() + 1);
                doc.agenda.items.push(AgendaItem {
                    id,
                    text: trimmed.to_string(),
                    status: AgendaStatus::Open,
                    updated_by: None,
                    citations: Vec::new(),
                });
            }
        }
        if !doc.agenda.items.is_empty() {
            doc.agenda.rev = 1;
        }
        let outcome = self.save_and_project(doc, true)?;
        Ok(outcome.doc)
    }

    /// Load the current meeting doc, optionally asserting it matches `session_id`.
    pub fn load(&self, session_id: Option<&str>) -> Result<MeetingDoc, MeetingDocError> {
        let path = self.store_path();
        if !path.exists() {
            return Err(MeetingDocError::NotFound);
        }
        let raw = fs::read(&path)?;
        if raw.len() > MAX_DOC_BYTES {
            return Err(MeetingDocError::InvalidInput(
                "meeting doc store exceeds 512 KiB budget".into(),
            ));
        }
        let doc: MeetingDoc = serde_json::from_slice(&raw)?;
        verify_session(&doc, session_id)?;
        Ok(doc)
    }

    /// Append a user-authored note to the `notes` section and mirror `notes`
    /// into `current-notes.md`. Allowed even after the doc is frozen.
    pub fn append_user_note(
        &self,
        session_id: Option<&str>,
        text: &str,
        elapsed: Option<String>,
    ) -> Result<WriteOutcome, MeetingDocError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(MeetingDocError::InvalidInput(
                "note text cannot be empty".into(),
            ));
        }
        let mut doc = self.load(session_id)?;
        let id = format!("n{}", doc.notes.entries.len() + 1);
        let now = Utc::now();
        doc.notes.entries.push(NoteEntry {
            id,
            created_at: now,
            elapsed,
            text: trimmed.to_string(),
        });
        doc.notes.rev += 1;
        doc.revision += 1;
        doc.updated_at = now;
        self.save_and_project(doc, true)
    }

    /// Add a user-owned agenda item. Allowed even after the doc is frozen.
    pub fn add_agenda_item(
        &self,
        session_id: Option<&str>,
        text: &str,
    ) -> Result<WriteOutcome, MeetingDocError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(MeetingDocError::InvalidInput(
                "agenda item text cannot be empty".into(),
            ));
        }
        let mut doc = self.load(session_id)?;
        let id = format!("a{}", doc.agenda.items.len() + 1);
        doc.agenda.items.push(AgendaItem {
            id,
            text: trimmed.to_string(),
            status: AgendaStatus::Open,
            updated_by: None,
            citations: Vec::new(),
        });
        doc.agenda.rev += 1;
        doc.revision += 1;
        doc.updated_at = Utc::now();
        self.save_and_project(doc, false)
    }

    /// Apply an allowlisted, revision-checked, citation-verified agent write to
    /// `outline`, `advice`, `questions`, or `decisions`.
    pub fn apply_agent_write(
        &self,
        req: AgentSectionWrite,
    ) -> Result<WriteOutcome, MeetingDocError> {
        validate_agent_id(&req.agent_id)?;
        if req.section == SectionKind::Notes {
            return Err(MeetingDocError::UserOwnedSection {
                section: SectionKind::Notes.as_str().into(),
            });
        }
        if req.section == SectionKind::Agenda {
            return Err(MeetingDocError::InvalidInput(
                "use agenda status update for the 'agenda' section; agents cannot rewrite agenda wording".into(),
            ));
        }
        self.check_allowlist(&req.agent_id, req.section)?;
        validate_citations(&req.citations)?;
        let content = req.content.trim();
        if content.is_empty() {
            return Err(MeetingDocError::InvalidInput(
                "content cannot be empty".into(),
            ));
        }

        let mut doc = self.load(req.session_id.as_deref())?;
        if doc.frozen {
            return Err(MeetingDocError::Frozen {
                section: req.section.as_str().into(),
            });
        }
        let current_rev = doc.section_rev(req.section);
        if req.expected_rev != current_rev {
            return Err(MeetingDocError::StaleRevision {
                section: req.section.as_str().into(),
                expected: req.expected_rev,
                current: current_rev,
            });
        }

        let now = Utc::now();
        match req.section {
            SectionKind::Outline => {
                doc.outline.body = content.to_string();
                doc.outline.updated_by = Some(req.agent_id);
                doc.outline.updated_at = Some(now);
                doc.outline.citations = req.citations;
                doc.outline.rev += 1;
            }
            SectionKind::Advice => {
                let id = format!("c{}", doc.advice.cards.len() + 1);
                let expires_at = req
                    .ttl_secs
                    .map(|secs| now + Duration::seconds(i64::try_from(secs).unwrap_or(i64::MAX)));
                doc.advice.cards.push(AdviceCard {
                    id,
                    text: content.to_string(),
                    author_agent: req.agent_id,
                    created_at: now,
                    expires_at,
                    citations: req.citations,
                });
                if doc.advice.cards.len() > MAX_ADVICE_CARDS {
                    let drop_count = doc.advice.cards.len() - MAX_ADVICE_CARDS;
                    doc.advice.cards.drain(0..drop_count);
                }
                doc.advice.rev += 1;
            }
            SectionKind::Questions => {
                let id = format!("q{}", doc.questions.items.len() + 1);
                doc.questions.items.push(ProposedItem {
                    id,
                    text: content.to_string(),
                    status: ProposalStatus::Proposed,
                    proposed_by: req.agent_id,
                    proposed_at: now,
                    decided_at: None,
                    citations: req.citations,
                });
                doc.questions.rev += 1;
            }
            SectionKind::Decisions => {
                let id = format!("d{}", doc.decisions.items.len() + 1);
                doc.decisions.items.push(ProposedItem {
                    id,
                    text: content.to_string(),
                    status: ProposalStatus::Proposed,
                    proposed_by: req.agent_id,
                    proposed_at: now,
                    decided_at: None,
                    citations: req.citations,
                });
                doc.decisions.rev += 1;
            }
            SectionKind::Notes | SectionKind::Agenda => unreachable!(),
        }

        doc.revision += 1;
        doc.updated_at = now;
        self.save_and_project(doc, false)
    }

    /// Apply an allowlisted agent status update to an existing agenda item.
    /// Agents can never add, remove, or reword agenda items.
    pub fn apply_agent_agenda_status(
        &self,
        req: AgentAgendaUpdate,
    ) -> Result<WriteOutcome, MeetingDocError> {
        validate_agent_id(&req.agent_id)?;
        self.check_allowlist(&req.agent_id, SectionKind::Agenda)?;
        validate_citations(&req.citations)?;

        let mut doc = self.load(req.session_id.as_deref())?;
        if doc.frozen {
            return Err(MeetingDocError::Frozen {
                section: SectionKind::Agenda.as_str().into(),
            });
        }
        if req.expected_rev != doc.agenda.rev {
            return Err(MeetingDocError::StaleRevision {
                section: SectionKind::Agenda.as_str().into(),
                expected: req.expected_rev,
                current: doc.agenda.rev,
            });
        }

        let item = doc
            .agenda
            .items
            .iter_mut()
            .find(|i| i.id == req.item_id)
            .ok_or_else(|| MeetingDocError::ItemNotFound {
                section: SectionKind::Agenda.as_str().into(),
                item_id: req.item_id.clone(),
            })?;
        item.status = req.status;
        item.updated_by = Some(req.agent_id);
        item.citations = req.citations;

        doc.agenda.rev += 1;
        doc.revision += 1;
        doc.updated_at = Utc::now();
        self.save_and_project(doc, false)
    }

    /// User accepts or dismisses a proposed item in `questions` or `decisions`.
    /// Allowed even after the meeting doc is frozen.
    pub fn decide_proposal(
        &self,
        session_id: Option<&str>,
        section: SectionKind,
        item_id: &str,
        action: UserDecisionAction,
    ) -> Result<WriteOutcome, MeetingDocError> {
        let mut doc = self.load(session_id)?;
        let proposal_section = match section {
            SectionKind::Questions => &mut doc.questions,
            SectionKind::Decisions => &mut doc.decisions,
            other => {
                return Err(MeetingDocError::InvalidInput(format!(
                    "section '{}' does not hold proposals (expected questions or decisions)",
                    other.as_str()
                )));
            }
        };

        let item = proposal_section
            .items
            .iter_mut()
            .find(|i| i.id == item_id)
            .ok_or_else(|| MeetingDocError::ItemNotFound {
                section: section.as_str().into(),
                item_id: item_id.to_string(),
            })?;
        let now = Utc::now();
        item.status = match action {
            UserDecisionAction::Accept => ProposalStatus::Accepted,
            UserDecisionAction::Dismiss => ProposalStatus::Dismissed,
        };
        item.decided_at = Some(now);
        proposal_section.rev += 1;
        doc.revision += 1;
        doc.updated_at = now;
        self.save_and_project(doc, false)
    }

    /// Freeze agent sections when capture stops. The user can still edit
    /// `notes` and accept or dismiss proposed questions and decisions.
    pub fn freeze(&self, session_id: Option<&str>) -> Result<WriteOutcome, MeetingDocError> {
        let mut doc = self.load(session_id)?;
        if !doc.frozen {
            doc.frozen = true;
            doc.revision += 1;
            doc.updated_at = Utc::now();
        }
        self.save_and_project(doc, false)
    }

    fn check_allowlist(&self, agent_id: &str, section: SectionKind) -> Result<(), MeetingDocError> {
        let Some(scope) = section.allowlist_scope() else {
            return Err(MeetingDocError::UserOwnedSection {
                section: section.as_str().into(),
            });
        };
        let allowed =
            events::is_agent_scope_explicitly_allowlisted(agent_id, scope, &self.allowlist_path)?;
        if !allowed {
            return Err(MeetingDocError::NotAllowlisted {
                agent_id: agent_id.to_string(),
                scope: scope.to_string(),
                allowlist_path: self.allowlist_path.clone(),
            });
        }
        Ok(())
    }

    fn save_and_project(
        &self,
        mut doc: MeetingDoc,
        mirror_notes: bool,
    ) -> Result<WriteOutcome, MeetingDocError> {
        fs::create_dir_all(&self.root)?;
        set_dir_permissions_0700(&self.root);

        let projection_path = self.projection_path();
        let mut tamper_detected = false;
        if let Some(expected_hash) = doc.last_projection_sha256.as_deref() {
            if projection_path.exists() {
                if let Ok(existing_bytes) = fs::read(&projection_path) {
                    let actual_hash = sha256_hex(&existing_bytes);
                    if actual_hash != expected_hash {
                        tamper_detected = true;
                        tracing::warn!(
                            path = %projection_path.display(),
                            "direct edit to meeting-doc.md projection detected; overwriting from authoritative store"
                        );
                    }
                }
            }
        }

        let markdown = doc.render_markdown();
        let new_hash = sha256_hex(markdown.as_bytes());
        doc.last_projection_sha256 = Some(new_hash);

        let json_bytes = serde_json::to_vec_pretty(&doc)?;
        if json_bytes.len() > MAX_DOC_BYTES {
            return Err(MeetingDocError::InvalidInput(
                "meeting doc exceeds 512 KiB storage budget".into(),
            ));
        }

        write_atomic_0600(&self.store_path(), &json_bytes)?;
        write_atomic_0600(&projection_path, markdown.as_bytes())?;

        if mirror_notes {
            if let Some(notes_path) = &self.notes_mirror_path {
                if let Some(parent) = notes_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let rendered_notes = doc.render_current_notes();
                write_atomic_0600(notes_path, rendered_notes.as_bytes())?;
            }
        }

        Ok(WriteOutcome {
            doc,
            projection_tamper_detected: tamper_detected,
        })
    }
}

fn verify_session(doc: &MeetingDoc, requested: Option<&str>) -> Result<(), MeetingDocError> {
    if let Some(got) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if doc.session_id != got {
            return Err(MeetingDocError::SessionMismatch {
                expected: doc.session_id.clone(),
                got: got.to_string(),
            });
        }
    }
    Ok(())
}

fn validate_agent_id(agent_id: &str) -> Result<(), MeetingDocError> {
    let trimmed = agent_id.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c == ':' || c == ',' || c.is_control())
    {
        return Err(MeetingDocError::InvalidInput(
            "agent_id must be non-empty and must not contain ':', ',', or control characters"
                .into(),
        ));
    }
    Ok(())
}

fn validate_citations(citations: &[Citation]) -> Result<(), MeetingDocError> {
    if citations.is_empty() {
        return Err(MeetingDocError::MissingCitation);
    }
    for cite in citations {
        cite.validate()?;
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn write_atomic_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp_path = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    let mut file = fs::File::create(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    set_file_permissions_0600(&tmp_path);
    fs::rename(&tmp_path, path)?;
    set_file_permissions_0600(path);
    Ok(())
}

#[cfg(unix)]
fn set_dir_permissions_0700(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_dir_permissions_0700(_path: &Path) {}

#[cfg(unix)]
fn set_file_permissions_0600(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_file_permissions_0600(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store(allowlist_contents: Option<&str>) -> (tempfile::TempDir, MeetingDocStore) {
        let dir = tempfile::tempdir().unwrap();
        let allowlist = dir.path().join("agents.allow");
        if let Some(text) = allowlist_contents {
            fs::write(&allowlist, text).unwrap();
        }
        let notes_mirror = dir.path().join("current-notes.md");
        let store =
            MeetingDocStore::in_dir(dir.path().join("live-doc"), allowlist, Some(notes_mirror));
        (dir, store)
    }

    fn cite(id: &str) -> Vec<Citation> {
        vec![Citation {
            event_id: id.into(),
            source_kind: CitationSourceKind::TranscriptFinal,
        }]
    }

    #[test]
    fn allowlist_is_default_deny_and_bare_agent_does_not_grant_live_doc() {
        let (_dir, store) = test_store(Some("claude\n"));
        store.init("sess-1", Some("Weekly".into()), &[]).unwrap();

        let err = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-1".into()),
                section: SectionKind::Outline,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "- Key topic".into(),
                citations: cite("line-1"),
                ttl_secs: None,
            })
            .unwrap_err();
        assert!(matches!(err, MeetingDocError::NotAllowlisted { .. }));
    }

    #[test]
    fn agent_cannot_write_user_notes_even_if_in_allowlist() {
        let (_dir, store) = test_store(Some("claude: live_doc.notes, live_doc.outline\n"));
        store.init("sess-1", None, &[]).unwrap();

        let err = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-1".into()),
                section: SectionKind::Notes,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "Hijacked note".into(),
                citations: cite("line-1"),
                ttl_secs: None,
            })
            .unwrap_err();
        assert!(matches!(err, MeetingDocError::UserOwnedSection { .. }));
    }

    #[test]
    fn optimistic_revision_and_citations_and_session_binding_are_enforced() {
        let (_dir, store) = test_store(Some("claude: live_doc.outline\n"));
        store
            .init("sess-1", Some("Design Review".into()), &[])
            .unwrap();

        // Missing citation rejected.
        let err = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-1".into()),
                section: SectionKind::Outline,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "- Uncited claim".into(),
                citations: vec![],
                ttl_secs: None,
            })
            .unwrap_err();
        assert!(matches!(err, MeetingDocError::MissingCitation));

        // Wrong session rejected.
        let err = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("other-session".into()),
                section: SectionKind::Outline,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "- Wrong session".into(),
                citations: cite("line-2"),
                ttl_secs: None,
            })
            .unwrap_err();
        assert!(matches!(err, MeetingDocError::SessionMismatch { .. }));

        // Valid write succeeds and advances section rev 0 -> 1.
        let out = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-1".into()),
                section: SectionKind::Outline,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "- Agreed to ship Phase 2".into(),
                citations: cite("line-3"),
                ttl_secs: None,
            })
            .unwrap();
        assert_eq!(out.doc.outline.rev, 1);

        // Stale revision rejected with current rev = 1.
        let err = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-1".into()),
                section: SectionKind::Outline,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "- Overwrite".into(),
                citations: cite("line-4"),
                ttl_secs: None,
            })
            .unwrap_err();
        assert!(matches!(
            err,
            MeetingDocError::StaleRevision {
                expected: 0,
                current: 1,
                ..
            }
        ));
    }

    #[test]
    fn agenda_status_updates_preserve_user_wording_and_require_allowlist() {
        let (_dir, store) = test_store(Some("claude: live_doc.agenda\n"));
        let doc = store
            .init(
                "sess-1",
                None,
                &["Review Q4 budget".into(), "Confirm launch date".into()],
            )
            .unwrap();
        assert_eq!(doc.agenda.rev, 1);

        let updated = store
            .apply_agent_agenda_status(AgentAgendaUpdate {
                session_id: Some("sess-1".into()),
                item_id: "a1".into(),
                status: AgendaStatus::Covered,
                expected_rev: 1,
                agent_id: "claude".into(),
                citations: cite("line-9"),
            })
            .unwrap();
        assert_eq!(updated.doc.agenda.items[0].text, "Review Q4 budget");
        assert_eq!(updated.doc.agenda.items[0].status, AgendaStatus::Covered);
        assert_eq!(updated.doc.agenda.rev, 2);
    }

    #[test]
    fn freeze_blocks_agent_writes_but_allows_user_notes_and_decision_acceptance() {
        let (dir, store) = test_store(Some("claude: live_doc.decisions, live_doc.outline\n"));
        store.init("sess-1", Some("Sync".into()), &[]).unwrap();

        let proposed = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-1".into()),
                section: SectionKind::Decisions,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "Keep Decision Board separate from meeting doc".into(),
                citations: cite("line-7"),
                ttl_secs: None,
            })
            .unwrap();
        assert!(proposed.doc.accepted_decisions().is_empty());

        store.freeze(Some("sess-1")).unwrap();

        // Agent write now rejected.
        let err = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-1".into()),
                section: SectionKind::Outline,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "- Late edit".into(),
                citations: cite("line-8"),
                ttl_secs: None,
            })
            .unwrap_err();
        assert!(matches!(err, MeetingDocError::Frozen { .. }));

        // User can still add notes (mirrored to current-notes.md) and accept decisions.
        store
            .append_user_note(
                Some("sess-1"),
                "Follow up with Dana",
                Some("[12:04]".into()),
            )
            .unwrap();
        let mirrored = fs::read_to_string(dir.path().join("current-notes.md")).unwrap();
        assert!(mirrored.contains("- [12:04] Follow up with Dana"));

        let accepted = store
            .decide_proposal(
                Some("sess-1"),
                SectionKind::Decisions,
                "d1",
                UserDecisionAction::Accept,
            )
            .unwrap();
        assert_eq!(accepted.doc.accepted_decisions().len(), 1);
        assert_eq!(
            accepted.doc.accepted_decisions()[0].text,
            "Keep Decision Board separate from meeting doc"
        );
    }

    #[test]
    fn direct_projection_tamper_is_detected_and_overwritten_on_next_write() {
        let (_dir, store) = test_store(Some("claude: live_doc.outline\n"));
        store
            .init("sess-1", Some("Tamper Test".into()), &[])
            .unwrap();

        // Simulate an agent editing meeting-doc.md directly.
        fs::write(store.projection_path(), "# Tampered directly\n").unwrap();

        let outcome = store
            .append_user_note(Some("sess-1"), "Authoritative user note", None)
            .unwrap();
        assert!(outcome.projection_tamper_detected);

        let projected = fs::read_to_string(store.projection_path()).unwrap();
        assert!(!projected.contains("Tampered directly"));
        assert!(projected.contains("Authoritative user note"));
    }

    #[test]
    fn citation_parse_spec_validates_format() {
        let c = Citation::parse_spec("transcript_final:line-42").unwrap();
        assert_eq!(c.source_kind, CitationSourceKind::TranscriptFinal);
        assert_eq!(c.event_id, "line-42");
        assert!(Citation::parse_spec("missing_colon").is_err());
        assert!(Citation::parse_spec("bogus:line-1").is_err());
        assert!(Citation::parse_spec("transcript_final:").is_err());
    }
}
