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
use crate::markdown::{Frontmatter, Sensitivity};
use crate::notes;
use chrono::{DateTime, Duration, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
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
    /// Live-transcript file generation this doc is bound to once live synthesis
    /// runs against it. Prevents a later meeting's transcript from feeding this doc.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_transcript_generation: Option<u64>,
    /// Optional stale transcript generation observed on disk when this doc was
    /// initialized while no live session was active (prevents leftover lines
    /// from an earlier finished meeting from bleeding into a brand-new doc).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_transcript_generation: Option<u64>,
    /// Verified active live-transcript writer session ID this doc is bound to
    /// (prevents a later meeting's live transcript from binding an earlier doc
    /// that was initialized before line 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_live_session_id: Option<String>,
}

/// Initial live-transcript binding/exclusion policy stamped atomically when a
/// [`MeetingDoc`] is created.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscriptInitPolicy {
    pub bound_transcript_generation: Option<u64>,
    pub excluded_transcript_generation: Option<u64>,
    pub bound_live_session_id: Option<String>,
}

impl MeetingDoc {
    /// Create a new empty meeting doc bound to `session_id`.
    pub fn new(
        session_id: impl Into<String>,
        title: Option<String>,
    ) -> Result<Self, MeetingDocError> {
        Self::new_at(session_id, title, Utc::now())
    }

    fn new_at(
        session_id: impl Into<String>,
        title: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<Self, MeetingDocError> {
        let session_id = session_id.into().trim().to_string();
        if session_id.is_empty() || session_id.chars().any(|c| c.is_control()) {
            return Err(MeetingDocError::InvalidInput(
                "session_id must be non-empty without control characters".into(),
            ));
        }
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
            bound_transcript_generation: None,
            excluded_transcript_generation: None,
            bound_live_session_id: None,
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

    /// Return only the user-accepted open questions eligible for promotion
    /// into canonical meeting notes.
    pub fn accepted_questions(&self) -> Vec<&ProposedItem> {
        self.questions
            .items
            .iter()
            .filter(|item| item.status == ProposalStatus::Accepted)
            .collect()
    }

    /// Render a human-approved summary block suitable for idempotent promotion
    /// into a saved meeting markdown file.
    ///
    /// Includes ONLY user-authored `notes`, user-owned `agenda` items, and
    /// explicitly accepted `decisions` and `questions` with their citations.
    /// Unaccepted (`Proposed`) and `Dismissed` proposals, agent `outline`, and
    /// ephemeral `advice` cards are never promoted.
    pub fn render_approved_record_markdown(&self) -> Option<String> {
        let decisions = self.accepted_decisions();
        let questions = self.accepted_questions();
        if self.notes.entries.is_empty()
            && self.agenda.items.is_empty()
            && decisions.is_empty()
            && questions.is_empty()
        {
            return None;
        }

        let safe_session: String = self
            .session_id
            .chars()
            .filter(|c| !c.is_control() && *c != '"' && *c != '-')
            .collect();
        let mut out = String::new();
        out.push_str(&format!(
            "<!-- minutes:approved-doc:start session=\"{safe_session}\" -->\n"
        ));
        out.push_str("## Live Meeting Doc (Human-Approved)\n\n");

        if !self.notes.entries.is_empty() {
            out.push_str("### Notes\n\n");
            for entry in &self.notes.entries {
                if let Some(elapsed) = &entry.elapsed {
                    out.push_str(&format!("- {elapsed} {}\n", entry.text));
                } else {
                    out.push_str(&format!("- {}\n", entry.text));
                }
            }
            out.push('\n');
        }

        if !self.agenda.items.is_empty() {
            out.push_str("### Agenda\n\n");
            for item in &self.agenda.items {
                let mark = match item.status {
                    AgendaStatus::Open => " ",
                    AgendaStatus::Covered => "x",
                    AgendaStatus::Skipped => "-",
                };
                let cite_suffix = format_citations_suffix(&item.citations);
                out.push_str(&format!(
                    "- [{mark}] {} ({}){cite_suffix}\n",
                    item.text,
                    item.status.as_str()
                ));
            }
            out.push('\n');
        }

        if !decisions.is_empty() {
            out.push_str("### Approved Decisions\n\n");
            for item in decisions {
                let cite_suffix = format_citations_suffix(&item.citations);
                out.push_str(&format!("- {}{cite_suffix}\n", item.text));
            }
            out.push('\n');
        }

        if !questions.is_empty() {
            out.push_str("### Approved Questions\n\n");
            for item in questions {
                let cite_suffix = format_citations_suffix(&item.citations);
                out.push_str(&format!("- {}{cite_suffix}\n", item.text));
            }
            out.push('\n');
        }

        out.push_str("<!-- minutes:approved-doc:end -->");
        Some(out)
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
    /// Another Autopilot process already holds the live-doc writer lease.
    #[error("Autopilot is already running ({owner}, PID {pid}) — stop that instance before starting another")]
    AutopilotAlreadyRunning {
        /// Owner surface (`cli` or `desktop`).
        owner: String,
        /// Owner process ID (0 if unavailable).
        pid: u32,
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

/// Result of promoting human-approved Meeting Doc sections into a saved meeting.
#[derive(Debug, Clone)]
pub struct PromoteOutcome {
    pub promoted_notes: usize,
    pub promoted_agenda: usize,
    pub promoted_decisions: usize,
    pub promoted_questions: usize,
    pub wrote: bool,
    pub rendered: Option<String>,
    /// Previously merged approved block in the target meeting file (if any),
    /// allowing an immediate Undo Promote to restore the exact prior state.
    pub previous_approved_block: Option<String>,
}

/// Metadata recorded while a process holds the live-doc Autopilot lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutopilotLeaseInfo {
    /// Process ID holding the exclusive OS lock.
    pub pid: u32,
    /// Origin surface (`cli` or `desktop`).
    pub source: String,
    /// Optional meeting doc session ID targeted by the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// UTC timestamp when the lease was acquired.
    pub started_at: DateTime<Utc>,
}

/// OS-enforced exclusive lease preventing concurrent CLI + Desktop Autopilot writers.
///
/// Dropping this handle removes `autopilot-owner.json` while the OS lock is still
/// held and then releases `.autopilot.lock`. If the owner process crashes, the OS
/// releases `.autopilot.lock` automatically so callers never see stale-PID false
/// positives.
#[derive(Debug)]
pub struct AutopilotLease {
    info: AutopilotLeaseInfo,
    owner_path: PathBuf,
    _lock_file: fs::File,
}

impl AutopilotLease {
    /// Metadata describing this active lease.
    pub fn info(&self) -> &AutopilotLeaseInfo {
        &self.info
    }
}

impl Drop for AutopilotLease {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.owner_path);
    }
}

/// One policy-authorized local memory item prepared for a live meeting doc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryPrepCard {
    /// Human-readable prep line (for example an open commitment or contradiction).
    pub text: String,
    /// Mandatory provenance citations pointing to policy-authorized meeting artifacts.
    pub citations: Vec<Citation>,
    /// When true, also propose this item in `questions` so the user can accept
    /// or dismiss it during the call.
    pub propose_question: bool,
}

/// Result of seeding a live meeting doc with policy-authorized local memory.
#[derive(Debug, Clone)]
pub struct MemoryPrepOutcome {
    pub outcome: WriteOutcome,
    pub advice_added: usize,
    pub questions_proposed: usize,
    pub skipped_duplicates: usize,
}

/// Minutes-owned Live Autopilot Strategist agent identifier (RFC 0008 Phase 4).
pub const STRATEGIST_AGENT_ID: &str = "minutes-strategist";

/// Verified outline replacement from a live strategist synthesis pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrategistOutlinePatch {
    pub body: String,
    pub citations: Vec<Citation>,
}

/// Verified agenda status update from a live strategist synthesis pass.
/// Only transitions existing `Open` items to `Covered` or `Skipped`; never
/// adds, deletes, or rewords agenda items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrategistAgendaPatch {
    pub item_id: String,
    pub status: AgendaStatus,
    pub citations: Vec<Citation>,
}

/// Verified proposal (open question or draft decision) from a live strategist pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrategistProposalPatch {
    pub text: String,
    pub citations: Vec<Citation>,
}

/// Verified advice card from a live strategist pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrategistAdvicePatch {
    pub text: String,
    pub citations: Vec<Citation>,
    pub ttl_secs: Option<u64>,
    pub author_agent: Option<String>,
}

/// Bundled, citation-verified output of one Live Autopilot Strategist pass.
#[derive(Debug, Clone, Default)]
pub struct StrategistPassInput {
    pub outline: Option<StrategistOutlinePatch>,
    pub agenda_updates: Vec<StrategistAgendaPatch>,
    pub decisions: Vec<StrategistProposalPatch>,
    pub questions: Vec<StrategistProposalPatch>,
    pub advice: Vec<StrategistAdvicePatch>,
}

/// Summary of what a Live Autopilot Strategist pass actually applied.
#[derive(Debug, Clone)]
pub struct StrategistApplyOutcome {
    pub outcome: WriteOutcome,
    pub outline_updated: bool,
    pub agenda_updated: usize,
    pub decisions_proposed: usize,
    pub questions_proposed: usize,
    pub advice_added: usize,
    pub skipped_duplicates: usize,
}

const APPROVED_DOC_START_PREFIX: &str = "<!-- minutes:approved-doc:start";
const APPROVED_DOC_END_MARKER: &str = "<!-- minutes:approved-doc:end -->";
const MEMORY_PREP_AGENT_ID: &str = "minutes-memory";

fn normalize_dedup_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(|tok| tok.to_ascii_lowercase())
        .filter(|tok| tok.len() >= 2)
        .collect()
}

/// Returns true if `candidate` is an exact normalized match or high-overlap
/// paraphrase (Jaccard >= 0.72 over >= 3 alphanumeric tokens) of `existing`.
pub(crate) fn is_near_duplicate_text(existing: &str, candidate: &str) -> bool {
    let a = existing.trim().to_ascii_lowercase();
    let b = candidate.trim().to_ascii_lowercase();
    if a == b {
        return true;
    }
    let a_tokens: std::collections::HashSet<String> =
        normalize_dedup_tokens(&a).into_iter().collect();
    let b_tokens: std::collections::HashSet<String> =
        normalize_dedup_tokens(&b).into_iter().collect();
    if a_tokens.len() < 3 || b_tokens.len() < 3 {
        return false;
    }
    let intersection = a_tokens.intersection(&b_tokens).count();
    let union = a_tokens.union(&b_tokens).count();
    union > 0 && (intersection as f32 / union as f32) >= 0.72
}

/// Extract an existing managed approved meeting doc block from a markdown file,
/// including its start and end HTML comment markers.
pub fn extract_approved_doc_from_markdown(existing: &str) -> Option<String> {
    let start_idx = existing.find(APPROVED_DOC_START_PREFIX)?;
    let end_rel = existing[start_idx..].find(APPROVED_DOC_END_MARKER)?;
    let end_idx = start_idx + end_rel + APPROVED_DOC_END_MARKER.len();
    Some(existing[start_idx..end_idx].to_string())
}

/// Remove any managed approved meeting doc block from a markdown file while
/// preserving surrounding content and clean trailing newlines.
pub fn remove_approved_doc_from_markdown(existing: &str) -> String {
    let Some(start_idx) = existing.find(APPROVED_DOC_START_PREFIX) else {
        return existing.to_string();
    };
    let Some(end_rel) = existing[start_idx..].find(APPROVED_DOC_END_MARKER) else {
        return existing.to_string();
    };
    let end_idx = start_idx + end_rel + APPROVED_DOC_END_MARKER.len();
    let before = existing[..start_idx].trim_end_matches('\n');
    let after = existing[end_idx..].trim_start_matches('\n');
    match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("{before}\n"),
        (true, false) => {
            if after.ends_with('\n') {
                after.to_string()
            } else {
                format!("{after}\n")
            }
        }
        (false, false) => {
            let mut out = format!("{before}\n\n{after}");
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out
        }
    }
}

/// Idempotently merge a rendered human-approved meeting doc block into an
/// existing meeting markdown file without altering frontmatter, summary, or
/// transcript bytes outside the managed marker range.
pub fn merge_approved_doc_into_markdown(existing: &str, approved_block: &str) -> String {
    if let Some(start_idx) = existing.find(APPROVED_DOC_START_PREFIX) {
        if let Some(end_rel) = existing[start_idx..].find(APPROVED_DOC_END_MARKER) {
            let end_idx = start_idx + end_rel + APPROVED_DOC_END_MARKER.len();
            let mut merged = String::with_capacity(existing.len() + approved_block.len());
            merged.push_str(&existing[..start_idx]);
            merged.push_str(approved_block);
            merged.push_str(&existing[end_idx..]);
            if !merged.ends_with('\n') {
                merged.push('\n');
            }
            return merged;
        }
    }

    let trimmed = existing.trim_end_matches('\n');
    if trimmed.is_empty() {
        format!("{approved_block}\n")
    } else {
        format!("{trimmed}\n\n{approved_block}\n")
    }
}

fn normalize_person_token(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .replace('_', "-")
}

fn candidate_matches_person(candidate: &str, person_lower: &str, person_slug: &str) -> bool {
    let cand_lower = candidate.trim().to_ascii_lowercase();
    if cand_lower.is_empty() {
        return false;
    }
    cand_lower == person_lower || normalize_person_token(&cand_lower) == person_slug
}

/// True iff the saved meeting at `path` is non-restricted and explicitly
/// involves `person` (attendee, person slug, speaker map, action assignee, or
/// intent owner). Returns `false` on restricted or unparseable frontmatter.
fn meeting_involves_person(path: &Path, person: &str) -> bool {
    let person_lower = person.trim().to_ascii_lowercase();
    let person_slug = normalize_person_token(person);
    if person_lower.is_empty() {
        return false;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    let (frontmatter_str, _) = crate::markdown::split_frontmatter(&content);
    if frontmatter_str.is_empty() {
        return false;
    }
    let Ok(fm) = serde_yaml::from_str::<Frontmatter>(frontmatter_str) else {
        return false;
    };
    if matches!(fm.sensitivity, Some(Sensitivity::Restricted)) {
        return false;
    }
    fm.attendees
        .iter()
        .any(|a| candidate_matches_person(a, &person_lower, &person_slug))
        || fm
            .people
            .iter()
            .any(|p| candidate_matches_person(p, &person_lower, &person_slug))
        || fm
            .speaker_map
            .iter()
            .any(|s| candidate_matches_person(&s.name, &person_lower, &person_slug))
        || fm
            .action_items
            .iter()
            .any(|a| candidate_matches_person(&a.assignee, &person_lower, &person_slug))
        || fm.intents.iter().any(|i| {
            i.who
                .as_deref()
                .is_some_and(|w| candidate_matches_person(w, &person_lower, &person_slug))
        })
}

fn artifact_citation(path: &Path) -> Citation {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("meeting");
    Citation {
        source_kind: CitationSourceKind::MeetingArtifact,
        event_id: stem.to_string(),
    }
}

/// Build cited prior-meeting context cards using full-text topic search,
/// optionally scoped to `person`.
///
/// Never reads `sensitivity: restricted` meetings: delegates exclusively to
/// [`crate::search::search`] with default non-restricted filters.
pub fn build_topic_search_prep_cards(
    config: &Config,
    topic: &str,
    person: Option<&str>,
    limit: usize,
) -> Result<Vec<MemoryPrepCard>, crate::error::SearchError> {
    let cap = limit.clamp(1, 20);
    let query = topic.trim();
    if query.is_empty() || !config.output_dir.exists() {
        return Ok(Vec::new());
    }
    let person_clean = person.map(str::trim).filter(|s| !s.is_empty());
    let filters = crate::search::SearchFilters {
        attendee: person_clean.map(str::to_string),
        ..Default::default()
    };
    let mut cards: Vec<MemoryPrepCard> = Vec::new();
    let mut seen_cites: std::collections::HashSet<String> = std::collections::HashSet::new();
    for hit in crate::search::search(query, config, &filters)? {
        if cards.len() >= cap {
            break;
        }
        let cite = artifact_citation(&hit.path);
        if !seen_cites.insert(cite.event_id.clone()) {
            continue;
        }
        let snippet = hit.snippet.split_whitespace().collect::<Vec<_>>().join(" ");
        let clipped: String = snippet.chars().take(120).collect();
        cards.push(MemoryPrepCard {
            text: format!("Prior meeting ({} · {}): {}", hit.date, hit.title, clipped),
            citations: vec![cite],
            propose_question: false,
        });
    }
    Ok(cards)
}

/// Build cited pre-call memory cards from policy-authorized meetings in
/// `config.output_dir`.
///
/// Never reads `sensitivity: restricted` meetings: delegates exclusively to
/// [`crate::search::consistency_report`], [`crate::search::find_open_actions`]
/// with `include_restricted = false`, and [`crate::search::search`].
pub fn build_memory_prep_cards(
    config: &Config,
    topic: Option<&str>,
    person: Option<&str>,
    limit: usize,
) -> Result<Vec<MemoryPrepCard>, crate::error::SearchError> {
    let cap = limit.clamp(1, 20);
    let topic_clean = topic.map(str::trim).filter(|s| !s.is_empty());
    let topic_lower = topic_clean.map(|s| s.to_ascii_lowercase());
    let person_clean = person.map(str::trim).filter(|s| !s.is_empty());
    let mut cards: Vec<MemoryPrepCard> = Vec::new();

    if !config.output_dir.exists() {
        return Ok(cards);
    }

    let mut person_match_cache: std::collections::HashMap<PathBuf, bool> =
        std::collections::HashMap::new();
    let mut involves_person_cached = |path: &Path, person: &str| -> bool {
        if let Some(&cached) = person_match_cache.get(path) {
            return cached;
        }
        let matched = meeting_involves_person(path, person);
        person_match_cache.insert(path.to_path_buf(), matched);
        matched
    };

    // 1. Unresolved decision contradictions -> advice card + proposed question.
    if let Ok(report) = crate::search::consistency_report(config, person_clean, 14) {
        for conflict in report.decision_conflicts {
            if cards.len() >= cap {
                break;
            }
            if conflict.resolution.is_some() {
                continue;
            }
            let matching_previous: Vec<_> = if let Some(person) = person_clean {
                if !involves_person_cached(&conflict.latest.path, person) {
                    continue;
                }
                let prevs: Vec<_> = conflict
                    .previous
                    .iter()
                    .filter(|p| {
                        p.path != conflict.latest.path
                            && p.date != conflict.latest.date
                            && involves_person_cached(&p.path, person)
                            && !crate::search::decisions_effectively_same(
                                &conflict.latest.what,
                                &p.what,
                            )
                    })
                    .collect();
                if prevs.is_empty() {
                    continue;
                }
                prevs
            } else {
                let prevs: Vec<_> = conflict
                    .previous
                    .iter()
                    .filter(|p| {
                        p.path != conflict.latest.path
                            && p.date != conflict.latest.date
                            && !crate::search::decisions_effectively_same(
                                &conflict.latest.what,
                                &p.what,
                            )
                    })
                    .collect();
                if prevs.is_empty() {
                    continue;
                }
                prevs
            };
            if let Some(ref needle) = topic_lower {
                let hay = format!(
                    "{} {} {}",
                    conflict.topic, conflict.latest.what, conflict.latest.title
                )
                .to_ascii_lowercase();
                if !hay.contains(needle) {
                    continue;
                }
            }
            let mut citations = vec![artifact_citation(&conflict.latest.path)];
            if let Some(prev) = matching_previous.first() {
                let prev_cite = artifact_citation(&prev.path);
                if prev_cite != citations[0] {
                    citations.push(prev_cite);
                }
            }
            let prev_note = matching_previous
                .first()
                .map(|p| format!(" vs earlier ({}): {}", p.date, p.what))
                .unwrap_or_default();
            cards.push(MemoryPrepCard {
                text: format!(
                    "Unresolved decision conflict on '{}': latest ({}) {}{}",
                    conflict.topic, conflict.latest.date, conflict.latest.what, prev_note
                ),
                citations,
                propose_question: true,
            });
        }
    }

    // 2. Open commitments (strictly non-restricted: include_restricted = false).
    if cards.len() < cap {
        if let Ok(actions) = crate::search::find_open_actions(config, person_clean, false) {
            for action in actions {
                if cards.len() >= cap {
                    break;
                }
                if let Some(ref needle) = topic_lower {
                    let hay =
                        format!("{} {}", action.task, action.meeting_title).to_ascii_lowercase();
                    if !hay.contains(needle) {
                        continue;
                    }
                }
                let due_suffix = action
                    .due
                    .as_deref()
                    .filter(|d| !d.trim().is_empty())
                    .map(|d| format!(" (due {d})"))
                    .unwrap_or_default();
                cards.push(MemoryPrepCard {
                    text: format!(
                        "Open commitment ({}): {}{due_suffix}",
                        action.assignee, action.task
                    ),
                    citations: vec![artifact_citation(&action.meeting_path)],
                    propose_question: false,
                });
            }
        }
    }

    // 3. Prior meeting context when a topic query was supplied.
    if cards.len() < cap {
        if let Some(query) = topic_clean {
            if let Ok(topic_cards) = build_topic_search_prep_cards(config, query, person_clean, cap)
            {
                for card in topic_cards {
                    if cards.len() >= cap {
                        break;
                    }
                    if card
                        .citations
                        .iter()
                        .any(|cite| cards.iter().any(|c| c.citations.contains(cite)))
                    {
                        continue;
                    }
                    cards.push(card);
                }
            }
        }
    }

    Ok(cards)
}

trait DocClock: Send + Sync + std::fmt::Debug {
    fn now(&self) -> DateTime<Utc>;
}

#[derive(Debug)]
struct SystemDocClock;

impl DocClock for SystemDocClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

trait DocFs: Send + Sync + std::fmt::Debug {
    fn create_dir_all_0700(&self, path: &Path) -> std::io::Result<()>;
    fn exists(&self, path: &Path) -> bool;
    fn read(&self, path: &Path) -> std::io::Result<Vec<u8>>;
    fn write_atomic_0600(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()>;
    fn lock_exclusive(&self, root: &Path) -> Result<Box<dyn Send>, MeetingDocError>;
    fn check_allowlist_scope(
        &self,
        agent_id: &str,
        scope: &str,
        allowlist_path: &Path,
    ) -> std::io::Result<bool>;
}

#[derive(Debug)]
struct RealDocFs;

impl DocFs for RealDocFs {
    fn create_dir_all_0700(&self, path: &Path) -> std::io::Result<()> {
        fs::create_dir_all(path)?;
        set_dir_permissions_0700(path);
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        fs::read(path)
    }

    fn write_atomic_0600(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        write_atomic_0600(path, bytes)
    }

    fn lock_exclusive(&self, root: &Path) -> Result<Box<dyn Send>, MeetingDocError> {
        fs::create_dir_all(root)?;
        set_dir_permissions_0700(root);
        let lock_path = root.join(".meeting-doc.lock");
        let file = open_lock_file_0600(&lock_path)?;
        file.lock_exclusive()?;
        Ok(Box::new(file))
    }

    fn check_allowlist_scope(
        &self,
        agent_id: &str,
        scope: &str,
        allowlist_path: &Path,
    ) -> std::io::Result<bool> {
        events::is_agent_scope_explicitly_allowlisted(agent_id, scope, allowlist_path)
    }
}

/// Filesystem-backed store for the active live meeting doc.
#[derive(Debug, Clone)]
pub struct MeetingDocStore {
    root: PathBuf,
    allowlist_path: PathBuf,
    notes_mirror_path: Option<PathBuf>,
    fs: Arc<dyn DocFs>,
    clock: Arc<dyn DocClock>,
}

fn open_lock_file_0600(lock_path: &Path) -> Result<fs::File, MeetingDocError> {
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    set_file_permissions_0600(lock_path);
    Ok(file)
}

impl MeetingDocStore {
    /// Default store rooted at `~/.minutes/live-doc`, checking
    /// `~/.minutes/agents.allow` and mirroring user notes to
    /// `~/.minutes/current-notes.md`.
    pub fn default_store() -> Self {
        Self::in_dir(
            Config::minutes_dir().join("live-doc"),
            events::agents_allowlist_path(),
            Some(notes::notes_path()),
        )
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
            fs: Arc::new(RealDocFs),
            clock: Arc::new(SystemDocClock),
        }
    }

    #[cfg(test)]
    fn with_capabilities(
        root: impl Into<PathBuf>,
        allowlist_path: impl Into<PathBuf>,
        notes_mirror_path: Option<PathBuf>,
        fs: Arc<dyn DocFs>,
        clock: Arc<dyn DocClock>,
    ) -> Self {
        Self {
            root: root.into(),
            allowlist_path: allowlist_path.into(),
            notes_mirror_path,
            fs,
            clock,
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

    fn lock_exclusive(&self) -> Result<Box<dyn Send>, MeetingDocError> {
        self.fs.lock_exclusive(&self.root)
    }

    fn autopilot_lock_path(&self) -> PathBuf {
        self.root.join(".autopilot.lock")
    }

    fn autopilot_owner_path(&self) -> PathBuf {
        self.root.join("autopilot-owner.json")
    }

    /// Inspect whether an active OS-locked Autopilot lease exists for this store.
    ///
    /// Returns `None` if no process currently holds `.autopilot.lock` (even if a
    /// stale `autopilot-owner.json` was left behind after a crash).
    pub fn inspect_autopilot_lease(&self) -> Option<AutopilotLeaseInfo> {
        let lock_path = self.autopilot_lock_path();
        if !lock_path.exists() {
            return None;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .ok()?;
        if file.try_lock_exclusive().is_ok() {
            // Nobody holds the lock; clean up any stale metadata file.
            let _ = fs::remove_file(self.autopilot_owner_path());
            let _ = file.unlock();
            return None;
        }
        // Active lock held by another open file descriptor (same or different process).
        if let Ok(bytes) = fs::read(self.autopilot_owner_path()) {
            if let Ok(info) = serde_json::from_slice::<AutopilotLeaseInfo>(&bytes) {
                return Some(info);
            }
        }
        Some(AutopilotLeaseInfo {
            pid: 0,
            source: "another process".to_string(),
            session_id: None,
            started_at: Utc::now(),
        })
    }

    /// Acquire the exclusive Autopilot writer lease for this store.
    ///
    /// Fails with [`MeetingDocError::AutopilotAlreadyRunning`] if another CLI or
    /// desktop Autopilot instance already holds the lease.
    pub fn try_acquire_autopilot_lease(
        &self,
        source: &str,
        session_id: Option<&str>,
    ) -> Result<AutopilotLease, MeetingDocError> {
        fs::create_dir_all(&self.root)?;
        set_dir_permissions_0700(&self.root);
        let lock_path = self.autopilot_lock_path();
        let owner_path = self.autopilot_owner_path();
        let file = open_lock_file_0600(&lock_path)?;
        if file.try_lock_exclusive().is_err() {
            let (owner_source, owner_pid) = fs::read(&owner_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<AutopilotLeaseInfo>(&bytes).ok())
                .map(|info| (info.source, info.pid))
                .unwrap_or_else(|| ("another process".to_string(), 0));
            return Err(MeetingDocError::AutopilotAlreadyRunning {
                owner: owner_source,
                pid: owner_pid,
            });
        }
        let info = AutopilotLeaseInfo {
            pid: std::process::id(),
            source: source.trim().to_string(),
            session_id: session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            started_at: Utc::now(),
        };
        let bytes = serde_json::to_vec_pretty(&info)?;
        write_atomic_0600(&owner_path, &bytes)?;
        Ok(AutopilotLease {
            info,
            owner_path,
            _lock_file: file,
        })
    }

    /// Initialize a new meeting doc bound to `session_id` with optional seeded
    /// agenda items, writing both the canonical store and the initial projection.
    pub fn init(
        &self,
        session_id: impl Into<String>,
        title: Option<String>,
        agenda_items: &[String],
    ) -> Result<MeetingDoc, MeetingDocError> {
        self.init_with_transcript_policy(
            session_id,
            title,
            agenda_items,
            TranscriptInitPolicy::default(),
        )
    }

    /// Atomically initialize a new meeting doc together with its live-transcript
    /// binding/exclusion policy inside one exclusive store lock so no reader or
    /// strategist pass can observe an unbound intermediate state.
    pub fn init_with_transcript_policy(
        &self,
        session_id: impl Into<String>,
        title: Option<String>,
        agenda_items: &[String],
        policy: TranscriptInitPolicy,
    ) -> Result<MeetingDoc, MeetingDocError> {
        let _lock = self.lock_exclusive()?;
        let now = self.clock.now();
        let mut doc = MeetingDoc::new_at(session_id, title, now)?;
        doc.bound_transcript_generation = policy.bound_transcript_generation;
        doc.excluded_transcript_generation = policy.excluded_transcript_generation;
        doc.bound_live_session_id = policy
            .bound_live_session_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        for item in agenda_items {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                let id = next_prefixed_id('a', doc.agenda.items.iter().map(|i| i.id.as_str()));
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
        let outcome = self.save_and_project(doc, true, now)?;
        Ok(outcome.doc)
    }

    /// Load the current meeting doc, optionally asserting it matches `session_id`.
    pub fn load(&self, session_id: Option<&str>) -> Result<MeetingDoc, MeetingDocError> {
        let path = self.store_path();
        if !self.fs.exists(&path) {
            return Err(MeetingDocError::NotFound);
        }
        let raw = self.fs.read(&path)?;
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
        let _lock = self.lock_exclusive()?;
        let mut doc = self.load(session_id)?;
        let id = next_prefixed_id('n', doc.notes.entries.iter().map(|e| e.id.as_str()));
        let now = self.clock.now();
        doc.notes.entries.push(NoteEntry {
            id,
            created_at: now,
            elapsed,
            text: trimmed.to_string(),
        });
        doc.notes.rev += 1;
        doc.revision += 1;
        doc.updated_at = now;
        self.save_and_project(doc, true, now)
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
        let _lock = self.lock_exclusive()?;
        let mut doc = self.load(session_id)?;
        let id = next_prefixed_id('a', doc.agenda.items.iter().map(|i| i.id.as_str()));
        let now = self.clock.now();
        doc.agenda.items.push(AgendaItem {
            id,
            text: trimmed.to_string(),
            status: AgendaStatus::Open,
            updated_by: None,
            citations: Vec::new(),
        });
        doc.agenda.rev += 1;
        doc.revision += 1;
        doc.updated_at = now;
        self.save_and_project(doc, false, now)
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

        let _lock = self.lock_exclusive()?;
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

        let now = self.clock.now();
        match req.section {
            SectionKind::Outline => {
                doc.outline.body = content.to_string();
                doc.outline.updated_by = Some(req.agent_id);
                doc.outline.updated_at = Some(now);
                doc.outline.citations = req.citations;
                doc.outline.rev += 1;
            }
            SectionKind::Advice => {
                let id = next_advice_card_id("c", &doc.advice.cards);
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
                let id = next_prefixed_id('q', doc.questions.items.iter().map(|i| i.id.as_str()));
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
                let id = next_prefixed_id('d', doc.decisions.items.iter().map(|i| i.id.as_str()));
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
        self.save_and_project(doc, false, now)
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

        let _lock = self.lock_exclusive()?;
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

        let now = self.clock.now();
        doc.agenda.rev += 1;
        doc.revision += 1;
        doc.updated_at = now;
        self.save_and_project(doc, false, now)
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
        let _lock = self.lock_exclusive()?;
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
        let now = self.clock.now();
        item.status = match action {
            UserDecisionAction::Accept => ProposalStatus::Accepted,
            UserDecisionAction::Dismiss => ProposalStatus::Dismissed,
        };
        item.decided_at = Some(now);
        proposal_section.rev += 1;
        doc.revision += 1;
        doc.updated_at = now;
        self.save_and_project(doc, false, now)
    }

    /// Dismiss (remove) an advice card from the `advice` section.
    /// Allowed even after the meeting doc is frozen.
    pub fn dismiss_advice(
        &self,
        session_id: Option<&str>,
        card_id: &str,
    ) -> Result<WriteOutcome, MeetingDocError> {
        let _lock = self.lock_exclusive()?;
        let mut doc = self.load(session_id)?;
        let idx = doc
            .advice
            .cards
            .iter()
            .position(|c| c.id == card_id)
            .ok_or_else(|| MeetingDocError::ItemNotFound {
                section: SectionKind::Advice.as_str().into(),
                item_id: card_id.to_string(),
            })?;
        doc.advice.cards.remove(idx);
        let now = self.clock.now();
        doc.advice.rev += 1;
        doc.revision += 1;
        doc.updated_at = now;
        self.save_and_project(doc, false, now)
    }

    /// Record a leftover transcript generation to exclude when a new doc is
    /// initialized while an earlier meeting's JSONL is still on disk.
    pub fn set_excluded_transcript_generation(
        &self,
        session_id: Option<&str>,
        generation: u64,
    ) -> Result<MeetingDoc, MeetingDocError> {
        let _lock = self.lock_exclusive()?;
        let mut doc = self.load(session_id)?;
        if doc.bound_transcript_generation == Some(generation)
            || doc.excluded_transcript_generation == Some(generation)
        {
            return Ok(doc);
        }
        doc.excluded_transcript_generation = Some(generation);
        let now = self.clock.now();
        let outcome = self.save_and_project(doc, false, now)?;
        Ok(outcome.doc)
    }

    /// Freeze agent sections when capture stops. The user can still edit
    /// `notes` and accept or dismiss proposed questions and decisions.
    ///
    /// Retrying freeze on an already-frozen doc repairs a missing or stale
    /// markdown projection without incrementing `doc.revision`.
    pub fn freeze(&self, session_id: Option<&str>) -> Result<WriteOutcome, MeetingDocError> {
        let _lock = self.lock_exclusive()?;
        let mut doc = self.load(session_id)?;
        let now = self.clock.now();
        if doc.frozen {
            let projection_path = self.projection_path();
            let needs_repair = match (
                doc.last_projection_sha256.as_deref(),
                self.fs.read(&projection_path).ok(),
            ) {
                (Some(expected), Some(bytes)) => sha256_hex(&bytes) != expected,
                _ => true,
            };
            if !needs_repair {
                return Ok(WriteOutcome {
                    doc,
                    projection_tamper_detected: false,
                });
            }
            return self.save_and_project(doc, false, now);
        }
        doc.frozen = true;
        doc.revision += 1;
        doc.updated_at = now;
        self.save_and_project(doc, false, now)
    }

    fn check_allowlist(&self, agent_id: &str, section: SectionKind) -> Result<(), MeetingDocError> {
        let Some(scope) = section.allowlist_scope() else {
            return Err(MeetingDocError::UserOwnedSection {
                section: section.as_str().into(),
            });
        };
        let allowed = self
            .fs
            .check_allowlist_scope(agent_id, scope, &self.allowlist_path)?;
        if !allowed {
            return Err(MeetingDocError::NotAllowlisted {
                agent_id: agent_id.to_string(),
                scope: scope.to_string(),
                allowlist_path: self.allowlist_path.clone(),
            });
        }
        Ok(())
    }

    /// Seed the live meeting doc with cited local-memory prep cards (explicit
    /// human CLI action: `minutes doc prep`).
    ///
    /// Refuses if the doc is frozen, validates every citation, never writes to
    /// `notes`, and deduplicates against existing `advice` and `questions`.
    pub fn apply_memory_prep(
        &self,
        session_id: Option<&str>,
        cards: &[MemoryPrepCard],
    ) -> Result<MemoryPrepOutcome, MeetingDocError> {
        let _lock = self.lock_exclusive()?;
        let mut doc = self.load(session_id)?;
        if doc.frozen {
            return Err(MeetingDocError::Frozen {
                section: SectionKind::Advice.as_str().into(),
            });
        }
        let now = Utc::now();
        let mut advice_added = 0usize;
        let mut questions_proposed = 0usize;
        let mut skipped_duplicates = 0usize;

        for card in cards {
            let text = card.text.trim();
            if text.is_empty() {
                continue;
            }
            validate_citations(&card.citations)?;
            let exists_advice = doc.advice.cards.iter().any(|c| c.text == text);
            let exists_question = doc.questions.items.iter().any(|q| q.text == text);
            if exists_advice && (!card.propose_question || exists_question) {
                skipped_duplicates += 1;
                continue;
            }
            if !exists_advice {
                let id = next_advice_card_id("adv", &doc.advice.cards);
                doc.advice.cards.push(AdviceCard {
                    id,
                    text: text.to_string(),
                    author_agent: MEMORY_PREP_AGENT_ID.into(),
                    created_at: now,
                    expires_at: None,
                    citations: card.citations.clone(),
                });
                if doc.advice.cards.len() > MAX_ADVICE_CARDS {
                    let excess = doc.advice.cards.len() - MAX_ADVICE_CARDS;
                    doc.advice.cards.drain(0..excess);
                }
                doc.advice.rev += 1;
                advice_added += 1;
            }
            if card.propose_question && !exists_question {
                let id = format!("q{}", doc.questions.items.len() + 1);
                doc.questions.items.push(ProposedItem {
                    id,
                    text: text.to_string(),
                    status: ProposalStatus::Proposed,
                    proposed_by: MEMORY_PREP_AGENT_ID.into(),
                    proposed_at: now,
                    decided_at: None,
                    citations: card.citations.clone(),
                });
                doc.questions.rev += 1;
                questions_proposed += 1;
            }
        }

        let outcome = if advice_added > 0 || questions_proposed > 0 {
            doc.revision += 1;
            doc.updated_at = now;
            self.save_and_project(doc, false, now)?
        } else {
            WriteOutcome {
                doc,
                projection_tamper_detected: false,
            }
        };
        Ok(MemoryPrepOutcome {
            outcome,
            advice_added,
            questions_proposed,
            skipped_duplicates,
        })
    }

    /// Atomically apply one bounded Minutes-owned Live Autopilot Strategist
    /// pass (RFC 0008 Phase 4).
    ///
    /// Enforces all live-doc trust invariants:
    /// - Refuses writes once the doc is frozen.
    /// - Never writes `notes` and never adds, removes, or rewords `agenda` items.
    /// - Only transitions `Open` agenda items to `Covered` or `Skipped`.
    /// - Validates every citation on every section update.
    /// - Never re-proposes items matching any existing `Proposed`, `Accepted`,
    ///   or `Dismissed` decision/question (exact or high-overlap paraphrase).
    pub fn apply_strategist_pass(
        &self,
        session_id: Option<&str>,
        patch: &StrategistPassInput,
    ) -> Result<StrategistApplyOutcome, MeetingDocError> {
        self.apply_strategist_pass_guarded(session_id, None, false, None, None, patch, || Ok(()))
    }

    /// Atomically apply one strategist pass while executing `pre_commit_guard`
    /// and holding its returned commit permit across load, validation, and the
    /// canonical store write inside the exclusive store lock.
    ///
    /// When `bind_transcript_generation` is true (verified live transcript
    /// source), `transcript_generation`, `live_source_session_id`, and
    /// `live_source_active` are enforced against and bound to the document's
    /// live transcript identity. When false (one-shot `--transcript-file`
    /// import), the document's live binding is left untouched.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_strategist_pass_guarded<F, G>(
        &self,
        session_id: Option<&str>,
        transcript_generation: Option<u64>,
        bind_transcript_generation: bool,
        live_source_session_id: Option<&str>,
        live_source_active: Option<bool>,
        patch: &StrategistPassInput,
        pre_commit_guard: F,
    ) -> Result<StrategistApplyOutcome, MeetingDocError>
    where
        F: FnOnce() -> Result<G, MeetingDocError>,
    {
        let _lock = self.lock_exclusive()?;
        let _commit_permit = pre_commit_guard()?;
        let mut doc = self.load(session_id)?;
        if doc.frozen {
            return Err(MeetingDocError::Frozen {
                section: SectionKind::Outline.as_str().into(),
            });
        }
        let mut binding_updated = false;
        if bind_transcript_generation {
            let clean_live_sid = live_source_session_id
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(bound_sid) = doc.bound_live_session_id.as_deref() {
                if let Some(got_sid) = clean_live_sid {
                    if got_sid != bound_sid {
                        return Err(MeetingDocError::SessionMismatch {
                            expected: bound_sid.to_string(),
                            got: got_sid.to_string(),
                        });
                    }
                }
            }
            if let Some(gen) = transcript_generation {
                if doc.excluded_transcript_generation == Some(gen) {
                    return Err(MeetingDocError::SessionMismatch {
                        expected: format!("new-transcript-not-{gen}"),
                        got: gen.to_string(),
                    });
                }
                if let Some(bound) = doc.bound_transcript_generation {
                    if bound != gen {
                        return Err(MeetingDocError::SessionMismatch {
                            expected: bound.to_string(),
                            got: gen.to_string(),
                        });
                    }
                } else {
                    // Never bind a brand-new live transcript generation from an
                    // idle leftover file, or from a different live session than
                    // the one this doc was created for.
                    if live_source_active == Some(false) {
                        return Err(MeetingDocError::SessionMismatch {
                            expected: "active-live-transcript".into(),
                            got: format!("idle-generation-{gen}"),
                        });
                    }
                    if let Some(bound_sid) = doc.bound_live_session_id.as_deref() {
                        if clean_live_sid != Some(bound_sid) {
                            return Err(MeetingDocError::SessionMismatch {
                                expected: bound_sid.to_string(),
                                got: clean_live_sid.unwrap_or("none").to_string(),
                            });
                        }
                    } else if let Some(got_sid) = clean_live_sid {
                        doc.bound_live_session_id = Some(got_sid.to_string());
                    }
                    doc.bound_transcript_generation = Some(gen);
                    binding_updated = true;
                }
            }
        }
        let now = Utc::now();
        let mut outline_updated = false;
        let mut agenda_updated = 0usize;
        let mut decisions_proposed = 0usize;
        let mut questions_proposed = 0usize;
        let mut advice_added = 0usize;
        let mut skipped_duplicates = 0usize;

        if let Some(ref outline) = patch.outline {
            let body = outline.body.trim();
            if !body.is_empty() {
                validate_citations(&outline.citations)?;
                if doc.outline.body.trim() != body {
                    doc.outline.body = body.to_string();
                    doc.outline.updated_by = Some(STRATEGIST_AGENT_ID.to_string());
                    doc.outline.updated_at = Some(now);
                    doc.outline.citations = outline.citations.clone();
                    doc.outline.rev += 1;
                    outline_updated = true;
                }
            }
        }

        for update in &patch.agenda_updates {
            if !matches!(update.status, AgendaStatus::Covered | AgendaStatus::Skipped) {
                continue;
            }
            validate_citations(&update.citations)?;
            let Some(item) = doc.agenda.items.iter_mut().find(|i| i.id == update.item_id) else {
                continue;
            };
            if item.status != AgendaStatus::Open {
                continue;
            }
            item.status = update.status;
            item.updated_by = Some(STRATEGIST_AGENT_ID.to_string());
            item.citations = update.citations.clone();
            doc.agenda.rev += 1;
            agenda_updated += 1;
        }

        for proposal in &patch.decisions {
            let text = proposal.text.trim();
            if text.is_empty() {
                continue;
            }
            validate_citations(&proposal.citations)?;
            if doc
                .decisions
                .items
                .iter()
                .any(|existing| is_near_duplicate_text(&existing.text, text))
            {
                skipped_duplicates += 1;
                continue;
            }
            let id = format!("d{}", doc.decisions.items.len() + 1);
            doc.decisions.items.push(ProposedItem {
                id,
                text: text.to_string(),
                status: ProposalStatus::Proposed,
                proposed_by: STRATEGIST_AGENT_ID.to_string(),
                proposed_at: now,
                decided_at: None,
                citations: proposal.citations.clone(),
            });
            doc.decisions.rev += 1;
            decisions_proposed += 1;
        }

        for proposal in &patch.questions {
            let text = proposal.text.trim();
            if text.is_empty() {
                continue;
            }
            validate_citations(&proposal.citations)?;
            if doc
                .questions
                .items
                .iter()
                .any(|existing| is_near_duplicate_text(&existing.text, text))
            {
                skipped_duplicates += 1;
                continue;
            }
            let id = format!("q{}", doc.questions.items.len() + 1);
            doc.questions.items.push(ProposedItem {
                id,
                text: text.to_string(),
                status: ProposalStatus::Proposed,
                proposed_by: STRATEGIST_AGENT_ID.to_string(),
                proposed_at: now,
                decided_at: None,
                citations: proposal.citations.clone(),
            });
            doc.questions.rev += 1;
            questions_proposed += 1;
        }

        for card in &patch.advice {
            let text = card.text.trim();
            if text.is_empty() {
                continue;
            }
            validate_citations(&card.citations)?;
            let exists_active = doc.advice.cards.iter().any(|existing| {
                existing.expires_at.is_none_or(|exp| exp > now)
                    && is_near_duplicate_text(&existing.text, text)
            });
            if exists_active {
                skipped_duplicates += 1;
                continue;
            }
            let id = next_advice_card_id("adv", &doc.advice.cards);
            let expires_at = card
                .ttl_secs
                .map(|secs| now + Duration::seconds(i64::try_from(secs).unwrap_or(i64::MAX)));
            doc.advice.cards.push(AdviceCard {
                id,
                text: text.to_string(),
                author_agent: card
                    .author_agent
                    .clone()
                    .unwrap_or_else(|| STRATEGIST_AGENT_ID.to_string()),
                created_at: now,
                expires_at,
                citations: card.citations.clone(),
            });
            if doc.advice.cards.len() > MAX_ADVICE_CARDS {
                let excess = doc.advice.cards.len() - MAX_ADVICE_CARDS;
                doc.advice.cards.drain(0..excess);
            }
            doc.advice.rev += 1;
            advice_added += 1;
        }

        let changed = outline_updated
            || agenda_updated > 0
            || decisions_proposed > 0
            || questions_proposed > 0
            || advice_added > 0;
        let outcome = if changed || binding_updated {
            if changed {
                doc.revision += 1;
                doc.updated_at = now;
            }
            self.save_and_project(doc, false, now)?
        } else {
            WriteOutcome {
                doc,
                projection_tamper_detected: false,
            }
        };
        Ok(StrategistApplyOutcome {
            outcome,
            outline_updated,
            agenda_updated,
            decisions_proposed,
            questions_proposed,
            advice_added,
            skipped_duplicates,
        })
    }

    /// Promote ONLY human-authored `notes`, `agenda`, and explicitly accepted
    /// `decisions` and `questions` into a saved meeting markdown file.
    ///
    /// Acquires the store's exclusive lock across doc snapshot, target read,
    /// merge, and atomic replacement so concurrent promotions never clobber a
    /// newer approved record.
    pub fn promote_into_meeting_file(
        &self,
        session_id: Option<&str>,
        meeting_path: &Path,
        dry_run: bool,
    ) -> Result<PromoteOutcome, MeetingDocError> {
        let _lock = if dry_run {
            None
        } else {
            Some(self.lock_exclusive()?)
        };
        let doc = self.load(session_id)?;
        let promoted_notes = doc.notes.entries.len();
        let promoted_agenda = doc.agenda.items.len();
        let promoted_decisions = doc.accepted_decisions().len();
        let promoted_questions = doc.accepted_questions().len();
        let rendered = doc.render_approved_record_markdown();
        let Some(ref block) = rendered else {
            return Ok(PromoteOutcome {
                promoted_notes: 0,
                promoted_agenda: 0,
                promoted_decisions: 0,
                promoted_questions: 0,
                wrote: false,
                rendered: None,
                previous_approved_block: None,
            });
        };

        if dry_run {
            return Ok(PromoteOutcome {
                promoted_notes,
                promoted_agenda,
                promoted_decisions,
                promoted_questions,
                wrote: false,
                rendered,
                previous_approved_block: None,
            });
        }

        let target_lock = lock_meeting_target(meeting_path)?;
        let existing = fs::read_to_string(meeting_path)?;
        let previous_approved_block = extract_approved_doc_from_markdown(&existing);
        let merged = merge_approved_doc_into_markdown(&existing, block);
        write_atomic_preserve_mode(meeting_path, merged.as_bytes())?;
        drop(target_lock);

        Ok(PromoteOutcome {
            promoted_notes,
            promoted_agenda,
            promoted_decisions,
            promoted_questions,
            wrote: true,
            rendered,
            previous_approved_block,
        })
    }

    /// Undo a previous `promote_into_meeting_file` by restoring `previous_approved_block`
    /// (if the file already had an earlier approved block) or removing the managed
    /// approved block cleanly when none existed before.
    pub fn undo_promote_in_meeting_file(
        meeting_path: &Path,
        previous_approved_block: Option<&str>,
    ) -> Result<bool, MeetingDocError> {
        let target_lock = lock_meeting_target(meeting_path)?;
        let existing = fs::read_to_string(meeting_path)?;
        if extract_approved_doc_from_markdown(&existing).is_none()
            && previous_approved_block.is_none()
        {
            drop(target_lock);
            return Ok(false);
        }
        let restored = match previous_approved_block {
            Some(prev) => merge_approved_doc_into_markdown(&existing, prev),
            None => remove_approved_doc_from_markdown(&existing),
        };
        write_atomic_preserve_mode(meeting_path, restored.as_bytes())?;
        drop(target_lock);
        Ok(true)
    }

    fn save_and_project(
        &self,
        mut doc: MeetingDoc,
        mirror_notes: bool,
        now: DateTime<Utc>,
    ) -> Result<WriteOutcome, MeetingDocError> {
        self.fs.create_dir_all_0700(&self.root)?;

        let projection_path = self.projection_path();
        let mut tamper_detected = false;
        if let Some(expected_hash) = doc.last_projection_sha256.as_deref() {
            if self.fs.exists(&projection_path) {
                if let Ok(existing_bytes) = self.fs.read(&projection_path) {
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

        let markdown = doc.render_markdown_at(now);
        let new_hash = sha256_hex(markdown.as_bytes());
        doc.last_projection_sha256 = Some(new_hash);

        let json_bytes = serde_json::to_vec_pretty(&doc)?;
        if json_bytes.len() > MAX_DOC_BYTES {
            return Err(MeetingDocError::InvalidInput(
                "meeting doc exceeds 512 KiB storage budget".into(),
            ));
        }

        self.fs.write_atomic_0600(&self.store_path(), &json_bytes)?;
        self.fs
            .write_atomic_0600(&projection_path, markdown.as_bytes())?;

        if mirror_notes {
            if let Some(notes_path) = &self.notes_mirror_path {
                if let Some(parent) = notes_path.parent() {
                    self.fs.create_dir_all_0700(parent)?;
                }
                let rendered_notes = doc.render_current_notes();
                self.fs
                    .write_atomic_0600(notes_path, rendered_notes.as_bytes())?;
            }
        }

        Ok(WriteOutcome {
            doc,
            projection_tamper_detected: tamper_detected,
        })
    }
}

fn next_advice_card_id(prefix: &str, cards: &[AdviceCard]) -> String {
    let max_num = cards
        .iter()
        .filter_map(|c| c.id.strip_prefix(prefix)?.parse::<usize>().ok())
        .max()
        .unwrap_or(0);
    let mut n = max_num.max(cards.len()) + 1;
    loop {
        let candidate = format!("{prefix}{n}");
        if !cards.iter().any(|c| c.id == candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn next_prefixed_id<'a>(prefix: char, existing: impl Iterator<Item = &'a str>) -> String {
    let max_num = existing
        .filter_map(|id| id.strip_prefix(prefix)?.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    format!("{prefix}{}", max_num.saturating_add(1))
}

fn lock_meeting_target(meeting_path: &Path) -> Result<fs::File, MeetingDocError> {
    let meta = fs::symlink_metadata(meeting_path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(MeetingDocError::InvalidInput(format!(
            "refusing to modify non-regular or symlink path: {}",
            meeting_path.display()
        )));
    }
    // Serialize against any cooperating promoter targeting the same meeting
    // file (even from distinct store roots) via a persistent, never-unlinked
    // per-target lock inside Minutes's controlled lock directory so the lock
    // file inode stays stable across queued waiters. Hash the canonicalized
    // parent + literal file name (never following a symlink on the target
    // itself), re-validate `symlink_metadata` under the lock, and write to
    // `meeting_path` directly.
    let lock_key = match (meeting_path.parent(), meeting_path.file_name()) {
        (Some(parent), Some(file_name)) => {
            let canon_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            canon_parent.join(file_name)
        }
        _ => meeting_path.to_path_buf(),
    };
    let target_hash = sha256_hex(lock_key.to_string_lossy().as_bytes());
    let locks_dir = crate::config::Config::minutes_dir().join("locks");
    fs::create_dir_all(&locks_dir)?;
    set_dir_permissions_0700(&locks_dir);
    let target_lock_path = locks_dir.join(format!("promote-{target_hash}.lock"));
    let target_lock = open_lock_file_0600(&target_lock_path)?;
    target_lock.lock_exclusive()?;
    let locked_meta = fs::symlink_metadata(meeting_path)?;
    if locked_meta.file_type().is_symlink() || !locked_meta.file_type().is_file() {
        return Err(MeetingDocError::InvalidInput(format!(
            "refusing to modify non-regular or symlink path: {}",
            meeting_path.display()
        )));
    }
    Ok(target_lock)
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

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_tmp_path(path: &Path) -> PathBuf {
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()))
}

fn write_atomic_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp_path = unique_tmp_path(path);
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        set_file_permissions_0600(&tmp_path);
        fs::rename(&tmp_path, path)?;
        set_file_permissions_0600(path);
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

fn write_atomic_preserve_mode(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());
    let tmp_path = unique_tmp_path(path);
    let mut file = fs::File::create(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&tmp_path, perms);
    }
    fs::rename(&tmp_path, path)?;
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

    #[test]
    fn promote_includes_only_user_notes_agenda_and_accepted_proposals_idempotently() {
        let (dir, store) = test_store(Some(
            "claude: live_doc.outline, live_doc.advice, live_doc.questions, live_doc.decisions\n",
        ));
        store
            .init(
                "sess-42",
                Some("Pricing".into()),
                &["Enterprise tier".into()],
            )
            .unwrap();
        store
            .append_user_note(Some("sess-42"), "Customer wants annual billing", None)
            .unwrap();
        store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-42".into()),
                section: SectionKind::Outline,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "UNAPPROVED OUTLINE BODY".into(),
                citations: cite("line-1"),
                ttl_secs: None,
            })
            .unwrap();
        store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-42".into()),
                section: SectionKind::Advice,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "EPHEMERAL ADVICE CARD".into(),
                citations: cite("line-2"),
                ttl_secs: None,
            })
            .unwrap();
        store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-42".into()),
                section: SectionKind::Decisions,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "Keep enterprise at $49/seat".into(),
                citations: cite("line-3"),
                ttl_secs: None,
            })
            .unwrap();
        store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-42".into()),
                section: SectionKind::Decisions,
                expected_rev: 1,
                agent_id: "claude".into(),
                content: "UNACCEPTED DRAFT DECISION".into(),
                citations: cite("line-4"),
                ttl_secs: None,
            })
            .unwrap();
        store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-42".into()),
                section: SectionKind::Questions,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "Confirm SOC2 renewal date".into(),
                citations: cite("line-5"),
                ttl_secs: None,
            })
            .unwrap();
        store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-42".into()),
                section: SectionKind::Questions,
                expected_rev: 1,
                agent_id: "claude".into(),
                content: "DISMISSED QUESTION".into(),
                citations: cite("line-6"),
                ttl_secs: None,
            })
            .unwrap();

        store
            .decide_proposal(
                Some("sess-42"),
                SectionKind::Decisions,
                "d1",
                UserDecisionAction::Accept,
            )
            .unwrap();
        store
            .decide_proposal(
                Some("sess-42"),
                SectionKind::Questions,
                "q1",
                UserDecisionAction::Accept,
            )
            .unwrap();
        store
            .decide_proposal(
                Some("sess-42"),
                SectionKind::Questions,
                "q2",
                UserDecisionAction::Dismiss,
            )
            .unwrap();

        let meeting_path = dir.path().join("2026-12-05-pricing.md");
        let original = "---\ntitle: Pricing\n---\n\n## Transcript\n\n[00:01] Hello.\n";
        fs::write(&meeting_path, original).unwrap();

        let first = store
            .promote_into_meeting_file(Some("sess-42"), &meeting_path, false)
            .unwrap();
        assert!(first.wrote);
        assert_eq!(first.promoted_notes, 1);
        assert_eq!(first.promoted_agenda, 1);
        assert_eq!(first.promoted_decisions, 1);
        assert_eq!(first.promoted_questions, 1);

        let after_first = fs::read_to_string(&meeting_path).unwrap();
        assert!(after_first.starts_with(original.trim_end()));
        assert!(after_first.contains("Customer wants annual billing"));
        assert!(after_first.contains("Keep enterprise at $49/seat"));
        assert!(after_first.contains("Confirm SOC2 renewal date"));
        assert!(!after_first.contains("UNAPPROVED OUTLINE BODY"));
        assert!(!after_first.contains("EPHEMERAL ADVICE CARD"));
        assert!(!after_first.contains("UNACCEPTED DRAFT DECISION"));
        assert!(!after_first.contains("DISMISSED QUESTION"));

        store
            .append_user_note(Some("sess-42"), "Second note after freeze", None)
            .unwrap();
        store
            .promote_into_meeting_file(Some("sess-42"), &meeting_path, false)
            .unwrap();
        let after_second = fs::read_to_string(&meeting_path).unwrap();
        assert_eq!(after_second.matches(APPROVED_DOC_START_PREFIX).count(), 1);
        assert_eq!(after_second.matches(APPROVED_DOC_END_MARKER).count(), 1);
        assert!(after_second.contains("Second note after freeze"));
        assert!(after_second.contains("[00:01] Hello."));
    }

    #[test]
    fn memory_prep_excludes_restricted_meetings_and_deduplicates() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        fs::create_dir_all(&meetings_dir).unwrap();

        fs::write(
            meetings_dir.join("2026-11-24-pricing-public.md"),
            "---\ntitle: Public Pricing Sync\ntype: meeting\ndate: 2026-11-24T10:00:00\naction_items:\n  - assignee: Sarah\n    task: Send updated pricing sheet\n    status: open\n---\n\nWe agreed enterprise stays at $49/seat.\n",
        )
        .unwrap();
        fs::write(
            meetings_dir.join("2026-11-25-pricing-secret.md"),
            "---\ntitle: Secret M&A Pricing\ntype: meeting\ndate: 2026-11-25T10:00:00\nsensitivity: restricted\naction_items:\n  - assignee: Sarah\n    task: TOP_SECRET_RESTRICTED_COMMITMENT\n    status: open\n---\n\nTOP_SECRET_RESTRICTED_BODY.\n",
        )
        .unwrap();

        let config = Config {
            output_dir: meetings_dir,
            ..Config::default()
        };
        let cards = build_memory_prep_cards(&config, Some("pricing"), Some("Sarah"), 5).unwrap();
        assert!(!cards.is_empty());
        assert!(cards
            .iter()
            .any(|c| c.text.contains("Send updated pricing sheet")));
        assert!(!cards
            .iter()
            .any(|c| c.text.contains("TOP_SECRET_RESTRICTED")));
        assert!(cards.iter().all(|c| !c.citations.is_empty()
            && c.citations[0].source_kind == CitationSourceKind::MeetingArtifact));

        let (_store_dir, store) = test_store(None);
        store
            .init("sess-prep", Some("Pricing".into()), &[])
            .unwrap();
        let first = store.apply_memory_prep(Some("sess-prep"), &cards).unwrap();
        assert!(first.advice_added >= 1);
        assert_eq!(first.skipped_duplicates, 0);

        let second = store.apply_memory_prep(Some("sess-prep"), &cards).unwrap();
        assert_eq!(second.advice_added, 0);
        assert_eq!(second.skipped_duplicates, cards.len());
    }

    #[test]
    fn build_memory_prep_cards_excludes_unrelated_decision_conflicts_for_person() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        fs::create_dir_all(&meetings_dir).unwrap();

        // Two unrelated meetings with Bob & Carol that produce a decision conflict.
        fs::write(
            meetings_dir.join("2026-12-01-infra-a.md"),
            "---\ntitle: Infra A\ntype: meeting\ndate: 2026-12-01T10:00:00Z\nattendees:\n  - Bob\n  - Carol\ndecisions:\n  - text: Use Postgres for billing\n    topic: billing-db\n---\n\nBob and Carol discussed billing.\n",
        )
        .unwrap();
        fs::write(
            meetings_dir.join("2026-12-02-infra-b.md"),
            "---\ntitle: Infra B\ntype: meeting\ndate: 2026-12-02T10:00:00Z\nattendees:\n  - Bob\n  - Carol\ndecisions:\n  - text: Switch billing to SQLite\n    topic: billing-db\n---\n\nBob and Carol switched.\n",
        )
        .unwrap();

        // Separate meeting where Alice actually has an open commitment.
        fs::write(
            meetings_dir.join("2026-12-03-alice.md"),
            "---\ntitle: Alice Sync\ntype: meeting\ndate: 2026-12-03T10:00:00Z\nattendees:\n  - Alice\naction_items:\n  - assignee: Alice\n    task: Finalize onboarding checklist\n    status: open\n---\n\nAlice action item.\n",
        )
        .unwrap();

        let config = Config {
            output_dir: meetings_dir,
            ..Config::default()
        };

        // Person-scoped lookup for Alice must NOT attribute Bob & Carol's conflict to Alice.
        let alice_cards = build_memory_prep_cards(&config, None, Some("Alice"), 5).unwrap();
        assert!(
            alice_cards
                .iter()
                .all(|c| !c.text.contains("billing-db") && !c.text.contains("SQLite")),
            "unrelated decision conflict leaked into Alice's person cards: {alice_cards:?}"
        );
        assert!(alice_cards
            .iter()
            .any(|c| c.text.contains("Finalize onboarding checklist")));

        // Person-scoped lookup for Bob DOES include the conflict because Bob attended.
        let bob_cards = build_memory_prep_cards(&config, None, Some("Bob"), 5).unwrap();
        assert!(bob_cards.iter().any(|c| c.text.contains("billing-db")));
    }

    #[test]
    fn concurrent_notes_and_empty_strategist_patches_never_clobber_store() {
        let (_dir, store) = test_store(None);
        store
            .init("sess-lock", Some("Lock Test".into()), &[])
            .unwrap();

        // Empty strategist patch must not bump revision or rewrite store.
        let before_rev = store.load(Some("sess-lock")).unwrap().revision;
        let empty_out = store
            .apply_strategist_pass(Some("sess-lock"), &StrategistPassInput::default())
            .unwrap();
        assert_eq!(empty_out.outcome.doc.revision, before_rev);

        // Concurrent writers (human notes + strategist updates) must serialize cleanly
        // with zero lost updates and zero temp-file collisions.
        std::thread::scope(|scope| {
            let store_a = store.clone();
            let store_b = store.clone();
            let t1 = scope.spawn(move || {
                for i in 0..8 {
                    store_a
                        .append_user_note(Some("sess-lock"), &format!("Human note {i}"), None)
                        .unwrap();
                }
            });
            let t2 = scope.spawn(move || {
                for i in 0..8 {
                    let patch = StrategistPassInput {
                        outline: Some(StrategistOutlinePatch {
                            body: format!("- Outline pass {i}"),
                            citations: vec![Citation {
                                source_kind: CitationSourceKind::TranscriptFinal,
                                event_id: format!("line-{}", i + 1),
                            }],
                        }),
                        ..Default::default()
                    };
                    store_b
                        .apply_strategist_pass(Some("sess-lock"), &patch)
                        .unwrap();
                }
            });
            t1.join().unwrap();
            t2.join().unwrap();
        });

        let final_doc = store.load(Some("sess-lock")).unwrap();
        assert_eq!(
            final_doc.notes.entries.len(),
            8,
            "all 8 concurrent human notes must survive"
        );
        assert!(final_doc.outline.body.contains("Outline pass"));
    }

    #[test]
    fn dismiss_advice_removes_card_and_next_id_does_not_collide() {
        let (_dir, store) = test_store(Some("claude: live_doc.advice\n"));
        store
            .init("sess-adv", Some("Advice Test".into()), &[])
            .unwrap();
        let cite = vec![Citation {
            source_kind: CitationSourceKind::TranscriptFinal,
            event_id: "line-1".into(),
        }];
        let out1 = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-adv".into()),
                section: SectionKind::Advice,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "First advice card".into(),
                citations: cite.clone(),
                ttl_secs: None,
            })
            .unwrap();
        let out2 = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-adv".into()),
                section: SectionKind::Advice,
                expected_rev: out1.doc.advice.rev,
                agent_id: "claude".into(),
                content: "Second advice card".into(),
                citations: cite.clone(),
                ttl_secs: None,
            })
            .unwrap();
        assert_eq!(out2.doc.advice.cards.len(), 2);
        let first_id = out2.doc.advice.cards[0].id.clone();

        // Dismiss works even when frozen.
        store.freeze(Some("sess-adv")).unwrap();
        let after = store.dismiss_advice(Some("sess-adv"), &first_id).unwrap();
        assert_eq!(after.doc.advice.cards.len(), 1);
        assert_eq!(after.doc.advice.cards[0].text, "Second advice card");

        // Missing ID returns ItemNotFound.
        let err = store
            .dismiss_advice(Some("sess-adv"), "nonexistent")
            .unwrap_err();
        assert!(matches!(err, MeetingDocError::ItemNotFound { .. }));
    }

    #[test]
    fn promote_and_undo_promote_restore_original_and_prior_blocks() {
        let (dir, store) = test_store(None);
        store
            .init("sess-undo", Some("Undo Test".into()), &[])
            .unwrap();
        store
            .append_user_note(Some("sess-undo"), "Important note to promote", None)
            .unwrap();

        let meeting_file = dir.path().join("2026-12-10-saved.md");
        let original = "---\ntitle: Saved Call\n---\n\n## Summary\n\nOriginal summary.\n";
        fs::write(&meeting_file, original).unwrap();

        // First promote writes block and records previous_approved_block == None.
        let outcome1 = store
            .promote_into_meeting_file(Some("sess-undo"), &meeting_file, false)
            .unwrap();
        assert!(outcome1.wrote);
        assert!(outcome1.previous_approved_block.is_none());
        let promoted_content = fs::read_to_string(&meeting_file).unwrap();
        assert!(promoted_content.contains("Important note to promote"));

        // Undo restores exact original file without the approved block.
        let undone1 = MeetingDocStore::undo_promote_in_meeting_file(&meeting_file, None).unwrap();
        assert!(undone1);
        assert_eq!(fs::read_to_string(&meeting_file).unwrap(), original);

        // Second promote -> third promote -> undo restores second promote's block.
        let outcome2 = store
            .promote_into_meeting_file(Some("sess-undo"), &meeting_file, false)
            .unwrap();
        assert!(outcome2.wrote);
        store
            .append_user_note(Some("sess-undo"), "Second note", None)
            .unwrap();
        let outcome3 = store
            .promote_into_meeting_file(Some("sess-undo"), &meeting_file, false)
            .unwrap();
        assert!(outcome3.previous_approved_block.is_some());
        assert!(fs::read_to_string(&meeting_file)
            .unwrap()
            .contains("Second note"));

        let undone2 = MeetingDocStore::undo_promote_in_meeting_file(
            &meeting_file,
            outcome3.previous_approved_block.as_deref(),
        )
        .unwrap();
        assert!(undone2);
        let restored = fs::read_to_string(&meeting_file).unwrap();
        assert!(restored.contains("Important note to promote"));
        assert!(!restored.contains("Second note"));
    }

    #[test]
    fn autopilot_lease_prevents_concurrent_writers_and_clears_on_drop() {
        let (_dir, store) = test_store(None);
        assert!(store.inspect_autopilot_lease().is_none());

        let lease = store
            .try_acquire_autopilot_lease("cli", Some("sess-ap"))
            .unwrap();
        assert_eq!(lease.info().source, "cli");
        assert_eq!(lease.info().pid, std::process::id());

        // Inspecting while held reports the active owner.
        let active = store
            .inspect_autopilot_lease()
            .expect("lease should be visible while held");
        assert_eq!(active.source, "cli");
        assert_eq!(active.pid, std::process::id());

        // A second acquire attempt fails with AutopilotAlreadyRunning.
        let err = store
            .try_acquire_autopilot_lease("desktop", Some("sess-ap"))
            .unwrap_err();
        assert!(matches!(
            err,
            MeetingDocError::AutopilotAlreadyRunning { ref owner, pid }
                if owner == "cli" && pid == std::process::id()
        ));

        // Dropping releases the lock and removes the owner file.
        drop(lease);
        assert!(store.inspect_autopilot_lease().is_none());

        // Re-acquiring succeeds immediately.
        let lease2 = store
            .try_acquire_autopilot_lease("desktop", Some("sess-ap"))
            .unwrap();
        assert_eq!(lease2.info().source, "desktop");
    }

    #[test]
    fn build_topic_search_prep_cards_scopes_to_person_and_excludes_restricted() {
        let dir = tempfile::tempdir().unwrap();
        let meetings = dir.path().join("meetings");
        fs::create_dir_all(&meetings).unwrap();

        fs::write(
            meetings.join("2026-04-01-origin-public.md"),
            "---\ntitle: Origin Ventures Intro\ntype: meeting\ndate: 2026-04-01T10:00:00Z\nduration: 30m\nattendees:\n  - Brent Hill\n---\n\nDiscussed Origin Ventures seed thesis and X1 demo.\n",
        )
        .unwrap();
        fs::write(
            meetings.join("2026-04-02-origin-restricted.md"),
            "---\ntitle: Origin Ventures Private Terms\ntype: meeting\ndate: 2026-04-02T10:00:00Z\nduration: 15m\nsensitivity: restricted\nattendees:\n  - Brent Hill\n---\n\nConfidential Origin Ventures term sheet details.\n",
        )
        .unwrap();

        let config = Config {
            output_dir: meetings,
            ..Default::default()
        };

        let cards =
            build_topic_search_prep_cards(&config, "Origin Ventures", Some("Brent Hill"), 5)
                .unwrap();
        assert_eq!(cards.len(), 1);
        assert!(cards[0].text.contains("Origin Ventures Intro"));
        assert!(!cards[0].text.contains("Private Terms"));
        assert_eq!(cards[0].citations[0].event_id, "2026-04-01-origin-public");

        let unrelated =
            build_topic_search_prep_cards(&config, "Origin Ventures", Some("Nobody Else"), 5)
                .unwrap();
        assert!(unrelated.is_empty());
    }

    // ── Blood-inspired deterministic simulation (SimFs + FixedClock) ─────

    use crate::verify::{explore_bfs, ExploreConfig, InvariantFailure, Model};
    use chrono::TimeZone;
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::ErrorKind;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct FixedClock {
        now: Mutex<DateTime<Utc>>,
    }

    impl FixedClock {
        fn new(initial: DateTime<Utc>) -> Self {
            Self {
                now: Mutex::new(initial),
            }
        }

        fn advance(&self, delta: Duration) {
            let mut guard = self.now.lock().unwrap();
            *guard += delta;
        }
    }

    impl DocClock for FixedClock {
        fn now(&self) -> DateTime<Utc> {
            *self.now.lock().unwrap()
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct WriteFault {
        /// 1-indexed atomic write call on which to inject an error.
        on_write_nth: usize,
        kind: ErrorKind,
    }

    #[derive(Debug, Default)]
    struct SimFsState {
        files: BTreeMap<PathBuf, Vec<u8>>,
        temp_files: BTreeSet<PathBuf>,
        allowlist: BTreeSet<(String, String)>,
        write_calls: usize,
        fault: Option<WriteFault>,
    }

    #[derive(Debug)]
    struct SimDocFs {
        state: Mutex<SimFsState>,
    }

    impl SimDocFs {
        fn new(grants: &[(&str, &str)]) -> Self {
            let mut allowlist = BTreeSet::new();
            for (agent, scope) in grants {
                allowlist.insert(((*agent).to_string(), (*scope).to_string()));
            }
            Self {
                state: Mutex::new(SimFsState {
                    allowlist,
                    ..SimFsState::default()
                }),
            }
        }

        fn inject_fault(&self, on_write_nth: usize, kind: ErrorKind) {
            let mut st = self.state.lock().unwrap();
            st.write_calls = 0;
            st.fault = Some(WriteFault { on_write_nth, kind });
        }

        fn clear_fault(&self) {
            self.state.lock().unwrap().fault = None;
        }

        fn overwrite_raw(&self, path: &Path, bytes: &[u8]) {
            self.state
                .lock()
                .unwrap()
                .files
                .insert(path.to_path_buf(), bytes.to_vec());
        }

        fn read_text(&self, path: &Path) -> Option<String> {
            self.state
                .lock()
                .unwrap()
                .files
                .get(path)
                .map(|b| String::from_utf8_lossy(b).into_owned())
        }

        fn temp_files(&self) -> Vec<PathBuf> {
            self.state
                .lock()
                .unwrap()
                .temp_files
                .iter()
                .cloned()
                .collect()
        }
    }

    impl DocFs for SimDocFs {
        fn create_dir_all_0700(&self, _path: &Path) -> std::io::Result<()> {
            Ok(())
        }

        fn exists(&self, path: &Path) -> bool {
            self.state.lock().unwrap().files.contains_key(path)
        }

        fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
            self.state
                .lock()
                .unwrap()
                .files
                .get(path)
                .cloned()
                .ok_or_else(|| std::io::Error::new(ErrorKind::NotFound, "simulated ENOENT"))
        }

        fn write_atomic_0600(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
            let mut st = self.state.lock().unwrap();
            st.write_calls += 1;
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
            let tmp_path = path.with_file_name(format!(".{file_name}.sim.tmp"));
            st.temp_files.insert(tmp_path.clone());

            if let Some(fault) = st.fault {
                if st.write_calls == fault.on_write_nth {
                    // Simulate errdefer cleanup on failed atomic write/sync/rename.
                    st.temp_files.remove(&tmp_path);
                    return Err(std::io::Error::new(
                        fault.kind,
                        format!("simulated disk fault on write #{}", st.write_calls),
                    ));
                }
            }

            st.files.insert(path.to_path_buf(), bytes.to_vec());
            st.temp_files.remove(&tmp_path);
            Ok(())
        }

        fn check_allowlist_scope(
            &self,
            agent_id: &str,
            scope: &str,
            _allowlist_path: &Path,
        ) -> std::io::Result<bool> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .allowlist
                .contains(&(agent_id.to_string(), scope.to_string())))
        }

        fn lock_exclusive(&self, _root: &Path) -> Result<Box<dyn Send>, MeetingDocError> {
            Ok(Box::new(()))
        }
    }

    fn sim_store(grants: &[(&str, &str)]) -> (Arc<SimDocFs>, Arc<FixedClock>, MeetingDocStore) {
        let sim_fs = Arc::new(SimDocFs::new(grants));
        let clock = Arc::new(FixedClock::new(
            Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap(),
        ));
        let store = MeetingDocStore::with_capabilities(
            PathBuf::from("/sim/live-doc"),
            PathBuf::from("/sim/agents.allow"),
            Some(PathBuf::from("/sim/current-notes.md")),
            sim_fs.clone(),
            clock.clone(),
        );
        (sim_fs, clock, store)
    }

    #[test]
    fn advice_cap_eviction_keeps_card_ids_strictly_unique() {
        let (_fs, _clock, store) = sim_store(&[("strategist", "live_doc.advice")]);
        store.init("sess-cap", None, &[]).unwrap();

        let mut rev = 0;
        for i in 1..=(MAX_ADVICE_CARDS + 5) {
            let out = store
                .apply_agent_write(AgentSectionWrite {
                    session_id: Some("sess-cap".into()),
                    section: SectionKind::Advice,
                    expected_rev: rev,
                    agent_id: "strategist".into(),
                    content: format!("Tip {i}"),
                    citations: cite(&format!("line-{i}")),
                    ttl_secs: None,
                })
                .unwrap();
            rev = out.doc.advice.rev;
        }

        let doc = store.load(Some("sess-cap")).unwrap();
        assert_eq!(doc.advice.cards.len(), MAX_ADVICE_CARDS);
        let unique_ids: BTreeSet<&str> = doc.advice.cards.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            unique_ids.len(),
            doc.advice.cards.len(),
            "advice card IDs must stay strictly unique after cap eviction"
        );
        assert_eq!(doc.advice.cards.first().unwrap().id, "c6");
        assert_eq!(
            doc.advice.cards.last().unwrap().id,
            format!("c{}", MAX_ADVICE_CARDS + 5)
        );
    }

    #[test]
    fn sim_fs_fault_on_store_write_preserves_prior_doc_and_leaves_no_temp_files() {
        let (sim_fs, _clock, store) = sim_store(&[("strategist", "live_doc.outline")]);
        store
            .init("sess-fault", Some("Fault Proof".into()), &[])
            .unwrap();
        store
            .append_user_note(Some("sess-fault"), "First committed note", None)
            .unwrap();

        // Inject ENOSPC on the 1st write of the next mutation (meeting-doc.json).
        sim_fs.inject_fault(1, ErrorKind::StorageFull);
        let err = store
            .append_user_note(Some("sess-fault"), "Should fail atomically", None)
            .unwrap_err();
        assert!(matches!(err, MeetingDocError::Io(_)));
        assert!(
            sim_fs.temp_files().is_empty(),
            "failed atomic write must not leave orphan temp files"
        );

        // Prior committed state must remain intact and readable.
        let loaded = store.load(Some("sess-fault")).unwrap();
        assert_eq!(loaded.notes.entries.len(), 1);
        assert_eq!(loaded.notes.entries[0].text, "First committed note");
        let md = sim_fs.read_text(&store.projection_path()).unwrap();
        assert!(md.contains("First committed note"));
        assert!(!md.contains("Should fail atomically"));
    }

    #[test]
    fn sim_fs_fault_on_projection_write_recovers_cleanly_on_next_write() {
        let (sim_fs, _clock, store) = sim_store(&[("strategist", "live_doc.outline")]);
        store.init("sess-proj", None, &[]).unwrap();

        // 1st write is meeting-doc.json (succeeds), 2nd write is meeting-doc.md (fails EIO).
        sim_fs.inject_fault(2, ErrorKind::Other);
        let err = store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-proj".into()),
                section: SectionKind::Outline,
                expected_rev: 0,
                agent_id: "strategist".into(),
                content: "- Authoritative outline".into(),
                citations: cite("line-1"),
                ttl_secs: None,
            })
            .unwrap_err();
        assert!(matches!(err, MeetingDocError::Io(_)));
        assert!(sim_fs.temp_files().is_empty());

        // Canonical store kept the outline; next write heals the stale projection.
        sim_fs.clear_fault();
        let loaded = store.load(Some("sess-proj")).unwrap();
        assert_eq!(loaded.outline.body, "- Authoritative outline");
        let outcome = store
            .append_user_note(Some("sess-proj"), "Follow up", None)
            .unwrap();
        assert!(outcome.projection_tamper_detected);
        let md = sim_fs.read_text(&store.projection_path()).unwrap();
        assert!(md.contains("- Authoritative outline"));
        assert!(md.contains("Follow up"));
    }

    #[test]
    fn real_write_atomic_cleans_up_temp_file_on_rename_failure() {
        let dir = tempfile::tempdir().unwrap();
        // Put a directory at the target path so fs::rename(file, dir) fails on all platforms.
        let blocking_dir = dir.path().join("meeting-doc.json");
        fs::create_dir(&blocking_dir).unwrap();

        let err = write_atomic_0600(&blocking_dir, b"payload").unwrap_err();
        assert!(err.raw_os_error().is_some() || err.kind() != ErrorKind::NotFound);

        let leftover_temps: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "write_atomic_0600 leaked temp files after failure: {leftover_temps:?}"
        );
    }

    #[test]
    fn fixed_clock_deterministically_expires_advice_cards_in_projection() {
        let (sim_fs, clock, store) = sim_store(&[("strategist", "live_doc.advice")]);
        store.init("sess-ttl", None, &[]).unwrap();

        store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-ttl".into()),
                section: SectionKind::Advice,
                expected_rev: 0,
                agent_id: "strategist".into(),
                content: "Ask about timeline risk".into(),
                citations: cite("line-5"),
                ttl_secs: Some(60),
            })
            .unwrap();

        // At +59s, card is still active in the rendered projection.
        clock.advance(Duration::seconds(59));
        store
            .append_user_note(Some("sess-ttl"), "t+59", None)
            .unwrap();
        let md_59 = sim_fs.read_text(&store.projection_path()).unwrap();
        assert!(md_59.contains("Ask about timeline risk"));

        // At +60s, card expires deterministically with zero wall-clock sleeps.
        clock.advance(Duration::seconds(1));
        store
            .append_user_note(Some("sess-ttl"), "t+60", None)
            .unwrap();
        let md_60 = sim_fs.read_text(&store.projection_path()).unwrap();
        assert!(!md_60.contains("Ask about timeline risk"));
        assert!(md_60.contains("_No active advice._"));
    }

    // ── Blood-inspired exhaustive BFS model check for RFC 0008 MeetingDoc ─

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct DocModelState {
        store_json: String,
        projection_md: String,
        projection_tampered: bool,
        expected_notes: u8,
        expected_agenda: Vec<&'static str>,
        expected_accepted_decisions: Vec<&'static str>,
        frozen: bool,
        prior_rev: u64,
        violation: Option<(&'static str, String)>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DocAction {
        UserAddNote,
        UserAddAgenda,
        AgentUpdateAgendaValid,
        AgentWriteOutlineValid,
        AgentWriteOutlineStale,
        AgentWriteOutlineUncited,
        AgentWriteOutlineUnauthorized,
        AgentWriteUserNotes,
        AgentProposeDecision,
        UserAcceptDecision,
        UserDismissDecision,
        UserFreeze,
        TamperProjection,
    }

    struct MeetingDocModel;

    impl MeetingDocModel {
        const GRANTS: &'static [(&'static str, &'static str)] = &[
            ("strategist", "live_doc.agenda"),
            ("strategist", "live_doc.outline"),
            ("strategist", "live_doc.advice"),
            ("strategist", "live_doc.questions"),
            ("strategist", "live_doc.decisions"),
        ];

        fn hydrate(state: &DocModelState) -> (Arc<SimDocFs>, MeetingDocStore) {
            let (sim_fs, _clock, store) = sim_store(Self::GRANTS);
            sim_fs.overwrite_raw(&store.store_path(), state.store_json.as_bytes());
            sim_fs.overwrite_raw(&store.projection_path(), state.projection_md.as_bytes());
            (sim_fs, store)
        }

        fn fail_state(
            state: &DocModelState,
            invariant: &'static str,
            detail: impl Into<String>,
        ) -> DocModelState {
            let mut next = state.clone();
            next.violation = Some((invariant, detail.into()));
            next
        }
    }

    impl Model for MeetingDocModel {
        type State = DocModelState;
        type Action = DocAction;

        fn init(&self) -> Vec<Self::State> {
            let (sim_fs, _clock, store) = sim_store(Self::GRANTS);
            let doc = store.init("sess-model", Some("Model".into()), &[]).unwrap();
            let store_json = sim_fs.read_text(&store.store_path()).unwrap();
            let projection_md = sim_fs.read_text(&store.projection_path()).unwrap();
            vec![DocModelState {
                store_json,
                projection_md,
                projection_tampered: false,
                expected_notes: 0,
                expected_agenda: Vec::new(),
                expected_accepted_decisions: Vec::new(),
                frozen: doc.frozen,
                prior_rev: doc.revision,
                violation: None,
            }]
        }

        fn actions(&self, state: &Self::State, out: &mut Vec<Self::Action>) {
            if state.violation.is_some() {
                return;
            }
            let doc: MeetingDoc = serde_json::from_str(&state.store_json).unwrap();
            if state.expected_notes < 1 {
                out.push(DocAction::UserAddNote);
            }
            if state.expected_agenda.is_empty() {
                out.push(DocAction::UserAddAgenda);
            }
            if doc
                .agenda
                .items
                .first()
                .is_some_and(|i| i.status == AgendaStatus::Open)
            {
                out.push(DocAction::AgentUpdateAgendaValid);
            }
            if doc.outline.rev < 1 {
                out.push(DocAction::AgentWriteOutlineValid);
            }
            // Adversarial agent actions tested in EVERY reachable state (live + frozen).
            out.push(DocAction::AgentWriteOutlineStale);
            out.push(DocAction::AgentWriteOutlineUncited);
            out.push(DocAction::AgentWriteOutlineUnauthorized);
            out.push(DocAction::AgentWriteUserNotes);
            if doc.decisions.items.is_empty() {
                out.push(DocAction::AgentProposeDecision);
            }
            if doc
                .decisions
                .items
                .first()
                .is_some_and(|d| d.status == ProposalStatus::Proposed)
            {
                out.push(DocAction::UserAcceptDecision);
                out.push(DocAction::UserDismissDecision);
            }
            if !state.frozen {
                out.push(DocAction::UserFreeze);
            }
            if !state.projection_tampered {
                out.push(DocAction::TamperProjection);
            }
        }

        fn step(&self, state: &Self::State, action: &Self::Action) -> Option<Self::State> {
            let (sim_fs, store) = Self::hydrate(state);
            let before_doc = store.load(Some("sess-model")).unwrap();

            let mut expected_notes = state.expected_notes;
            let mut expected_agenda = state.expected_agenda.clone();
            let mut expected_accepted = state.expected_accepted_decisions.clone();

            match action {
                DocAction::TamperProjection => {
                    sim_fs.overwrite_raw(&store.projection_path(), b"# AGENT TAMPERED\n");
                    let mut next = state.clone();
                    next.projection_md = sim_fs.read_text(&store.projection_path()).unwrap();
                    next.projection_tampered = true;
                    Some(next)
                }
                DocAction::AgentWriteOutlineStale => {
                    let stale_rev = before_doc.outline.rev + 1;
                    let res = store.apply_agent_write(AgentSectionWrite {
                        session_id: Some("sess-model".into()),
                        section: SectionKind::Outline,
                        expected_rev: stale_rev,
                        agent_id: "strategist".into(),
                        content: "- Stale".into(),
                        citations: cite("line-stale"),
                        ttl_secs: None,
                    });
                    if res.is_ok() {
                        return Some(Self::fail_state(
                            state,
                            "stale_revision_rejected",
                            "stale outline write unexpectedly succeeded",
                        ));
                    }
                    let after_json = sim_fs.read_text(&store.store_path()).unwrap();
                    if after_json != state.store_json {
                        return Some(Self::fail_state(
                            state,
                            "failed_write_is_atomic",
                            "rejected stale write mutated store bytes",
                        ));
                    }
                    Some(state.clone())
                }
                DocAction::AgentWriteOutlineUncited => {
                    let res = store.apply_agent_write(AgentSectionWrite {
                        session_id: Some("sess-model".into()),
                        section: SectionKind::Outline,
                        expected_rev: before_doc.outline.rev,
                        agent_id: "strategist".into(),
                        content: "- Uncited".into(),
                        citations: vec![],
                        ttl_secs: None,
                    });
                    if !matches!(res, Err(MeetingDocError::MissingCitation)) {
                        return Some(Self::fail_state(
                            state,
                            "citations_mandatory",
                            format!("uncited write returned {res:?}"),
                        ));
                    }
                    Some(state.clone())
                }
                DocAction::AgentWriteOutlineUnauthorized => {
                    let res = store.apply_agent_write(AgentSectionWrite {
                        session_id: Some("sess-model".into()),
                        section: SectionKind::Outline,
                        expected_rev: before_doc.outline.rev,
                        agent_id: "rogue".into(),
                        content: "- Rogue".into(),
                        citations: cite("line-rogue"),
                        ttl_secs: None,
                    });
                    if !matches!(res, Err(MeetingDocError::NotAllowlisted { .. })) {
                        return Some(Self::fail_state(
                            state,
                            "allowlist_enforced",
                            format!("unauthorized agent write returned {res:?}"),
                        ));
                    }
                    Some(state.clone())
                }
                DocAction::AgentWriteUserNotes => {
                    let res = store.apply_agent_write(AgentSectionWrite {
                        session_id: Some("sess-model".into()),
                        section: SectionKind::Notes,
                        expected_rev: before_doc.notes.rev,
                        agent_id: "strategist".into(),
                        content: "Hijacked".into(),
                        citations: cite("line-hijack"),
                        ttl_secs: None,
                    });
                    if !matches!(res, Err(MeetingDocError::UserOwnedSection { .. })) {
                        return Some(Self::fail_state(
                            state,
                            "notes_immutable_to_agents",
                            format!("agent write to notes returned {res:?}"),
                        ));
                    }
                    Some(state.clone())
                }
                DocAction::UserAddNote => {
                    let outcome = store
                        .append_user_note(Some("sess-model"), "User note", None)
                        .ok()?;
                    expected_notes += 1;
                    Some(finish_model_step(
                        state,
                        &sim_fs,
                        &store,
                        outcome,
                        expected_notes,
                        expected_agenda,
                        expected_accepted,
                    ))
                }
                DocAction::UserAddAgenda => {
                    let outcome = store
                        .add_agenda_item(Some("sess-model"), "Confirm launch date")
                        .ok()?;
                    expected_agenda.push("Confirm launch date");
                    Some(finish_model_step(
                        state,
                        &sim_fs,
                        &store,
                        outcome,
                        expected_notes,
                        expected_agenda,
                        expected_accepted,
                    ))
                }
                DocAction::AgentUpdateAgendaValid => {
                    let res = store.apply_agent_agenda_status(AgentAgendaUpdate {
                        session_id: Some("sess-model".into()),
                        item_id: "a1".into(),
                        status: AgendaStatus::Covered,
                        expected_rev: before_doc.agenda.rev,
                        agent_id: "strategist".into(),
                        citations: cite("line-agenda"),
                    });
                    if state.frozen {
                        if !matches!(res, Err(MeetingDocError::Frozen { .. })) {
                            return Some(Self::fail_state(
                                state,
                                "frozen_blocks_agent_writes",
                                format!("frozen agenda update returned {res:?}"),
                            ));
                        }
                        return Some(state.clone());
                    }
                    let outcome = res.ok()?;
                    Some(finish_model_step(
                        state,
                        &sim_fs,
                        &store,
                        outcome,
                        expected_notes,
                        expected_agenda,
                        expected_accepted,
                    ))
                }
                DocAction::AgentWriteOutlineValid => {
                    let res = store.apply_agent_write(AgentSectionWrite {
                        session_id: Some("sess-model".into()),
                        section: SectionKind::Outline,
                        expected_rev: before_doc.outline.rev,
                        agent_id: "strategist".into(),
                        content: "- Draft outline".into(),
                        citations: cite("line-outline"),
                        ttl_secs: None,
                    });
                    if state.frozen {
                        if !matches!(res, Err(MeetingDocError::Frozen { .. })) {
                            return Some(Self::fail_state(
                                state,
                                "frozen_blocks_agent_writes",
                                format!("frozen outline write returned {res:?}"),
                            ));
                        }
                        return Some(state.clone());
                    }
                    let outcome = res.ok()?;
                    Some(finish_model_step(
                        state,
                        &sim_fs,
                        &store,
                        outcome,
                        expected_notes,
                        expected_agenda,
                        expected_accepted,
                    ))
                }
                DocAction::AgentProposeDecision => {
                    let res = store.apply_agent_write(AgentSectionWrite {
                        session_id: Some("sess-model".into()),
                        section: SectionKind::Decisions,
                        expected_rev: before_doc.decisions.rev,
                        agent_id: "strategist".into(),
                        content: "Ship v1 Friday".into(),
                        citations: cite("line-dec"),
                        ttl_secs: None,
                    });
                    if state.frozen {
                        if !matches!(res, Err(MeetingDocError::Frozen { .. })) {
                            return Some(Self::fail_state(
                                state,
                                "frozen_blocks_agent_writes",
                                format!("frozen decision proposal returned {res:?}"),
                            ));
                        }
                        return Some(state.clone());
                    }
                    let outcome = res.ok()?;
                    Some(finish_model_step(
                        state,
                        &sim_fs,
                        &store,
                        outcome,
                        expected_notes,
                        expected_agenda,
                        expected_accepted,
                    ))
                }
                DocAction::UserAcceptDecision => {
                    let outcome = store
                        .decide_proposal(
                            Some("sess-model"),
                            SectionKind::Decisions,
                            "d1",
                            UserDecisionAction::Accept,
                        )
                        .ok()?;
                    expected_accepted.push("Ship v1 Friday");
                    Some(finish_model_step(
                        state,
                        &sim_fs,
                        &store,
                        outcome,
                        expected_notes,
                        expected_agenda,
                        expected_accepted,
                    ))
                }
                DocAction::UserDismissDecision => {
                    let outcome = store
                        .decide_proposal(
                            Some("sess-model"),
                            SectionKind::Decisions,
                            "d1",
                            UserDecisionAction::Dismiss,
                        )
                        .ok()?;
                    Some(finish_model_step(
                        state,
                        &sim_fs,
                        &store,
                        outcome,
                        expected_notes,
                        expected_agenda,
                        expected_accepted,
                    ))
                }
                DocAction::UserFreeze => {
                    let outcome = store.freeze(Some("sess-model")).ok()?;
                    Some(finish_model_step(
                        state,
                        &sim_fs,
                        &store,
                        outcome,
                        expected_notes,
                        expected_agenda,
                        expected_accepted,
                    ))
                }
            }
        }

        fn check(&self, state: &Self::State, broken: &mut Vec<InvariantFailure>) {
            if let Some((inv, detail)) = &state.violation {
                broken.push(InvariantFailure::new(inv, detail.clone()));
                return;
            }
            let doc: MeetingDoc = serde_json::from_str(&state.store_json).unwrap();
            if doc.notes.entries.len() != state.expected_notes as usize {
                broken.push(InvariantFailure::new(
                    "notes_immutable_to_agents",
                    format!(
                        "expected {} notes, found {}",
                        state.expected_notes,
                        doc.notes.entries.len()
                    ),
                ));
            }
            let actual_agenda: Vec<&str> =
                doc.agenda.items.iter().map(|i| i.text.as_str()).collect();
            if actual_agenda != state.expected_agenda {
                broken.push(InvariantFailure::new(
                    "agenda_wording_immutable",
                    format!(
                        "agenda wording drifted: expected {:?}, got {:?}",
                        state.expected_agenda, actual_agenda
                    ),
                ));
            }
            let actual_accepted: Vec<&str> = doc
                .accepted_decisions()
                .into_iter()
                .map(|d| d.text.as_str())
                .collect();
            if actual_accepted != state.expected_accepted_decisions {
                broken.push(InvariantFailure::new(
                    "accepted_decisions_user_only",
                    format!(
                        "accepted decisions mismatch: expected {:?}, got {:?}",
                        state.expected_accepted_decisions, actual_accepted
                    ),
                ));
            }
            if doc.revision < state.prior_rev {
                broken.push(InvariantFailure::new(
                    "revisions_monotonic",
                    format!("revision regressed {} -> {}", state.prior_rev, doc.revision),
                ));
            }
            if state.frozen && !doc.frozen {
                broken.push(InvariantFailure::new(
                    "freeze_is_irreversible",
                    "frozen doc transitioned back to live",
                ));
            }
        }
    }

    fn finish_model_step(
        prev: &DocModelState,
        sim_fs: &SimDocFs,
        store: &MeetingDocStore,
        outcome: WriteOutcome,
        expected_notes: u8,
        expected_agenda: Vec<&'static str>,
        expected_accepted_decisions: Vec<&'static str>,
    ) -> DocModelState {
        if !sim_fs.temp_files().is_empty() {
            return MeetingDocModel::fail_state(
                prev,
                "no_temp_files_leaked",
                "temp files remained after write",
            );
        }
        let projection_md = sim_fs.read_text(&store.projection_path()).unwrap();
        if prev.projection_tampered && !outcome.projection_tamper_detected {
            return MeetingDocModel::fail_state(
                prev,
                "tamper_always_detected",
                "tampered projection was not reported on subsequent write",
            );
        }
        if projection_md.contains("# AGENT TAMPERED") {
            return MeetingDocModel::fail_state(
                prev,
                "tamper_always_healed",
                "tampered projection content survived overwrite",
            );
        }
        DocModelState {
            store_json: sim_fs.read_text(&store.store_path()).unwrap(),
            projection_md,
            projection_tampered: false,
            expected_notes,
            expected_agenda,
            expected_accepted_decisions,
            frozen: outcome.doc.frozen,
            prior_rev: outcome.doc.revision,
            violation: None,
        }
    }

    #[test]
    fn meeting_doc_state_machine_is_exhaustively_proved_by_model_checker() {
        let verdict = explore_bfs(
            &MeetingDocModel,
            ExploreConfig {
                max_states: 10_000,
                max_depth: 20,
            },
        );
        verdict.assert_proved("meeting_doc_rfc_0008");
    }
}
