//! Deterministic provenance linter for user-owned Markdown wikis ("LLM Wiki" /
//! Open Knowledge Format, Bet 4 / `minutes-78wc.5`).
//!
//! Positions `~/meetings/` as immutable, schema-versioned raw sources compiled
//! by external frontier harnesses (Claude Code, Codex, OpenCode, Pi) into a
//! user-owned Markdown knowledge base. Minutes does **not** own or mutate the
//! wiki; it provides deterministic, read-only provenance verification:
//!
//! 1. **Missing or retracted source (`MissingSource`)**: cited meeting slug does
//!    not exist in the authorized non-restricted meeting corpus (restricted /
//!    no-capture / malformed meetings fail closed with zero existence oracle).
//! 2. **Ambiguous bare slug (`AmbiguousSource`)**: bare filename matches
//!    multiple subdirectories under `meetings_dir`.
//! 3. **Revision drift (`RevisionDrifted`)**: citation pins `rev:<hex>` or
//!    `sha256:<hex>` (matching [`crate::evidence::evidence_hash`]) that no longer
//!    matches the current meeting Markdown digest.
//! 4. **Timestamp invalid / out of range (`TimestampOutOfRange`)**: cited
//!    `@MM:SS` / `@H:MM:SS` is malformed (e.g. `@99:99`) or exceeds the
//!    meeting's actual duration / transcript timeline.
//! 5. **Speaker attribution mismatch (`SpeakerMismatch`)**: explicitly annotated
//!    speaker (`minutes://slug@14:20#Sarah`, `speaker: Sarah`) disagrees with
//!    high-confidence named speakers in the `±15 s` transcript window.
//! 6. **Quote not found (`QuoteNotFound`)**: verbatim quoted claim (`"..."`) on
//!    a single-citation line does not appear in the transcript window.
//! 7. **Superseded / conflicting decision (`DecisionSuperseded`)**: cited
//!    meeting appears as an earlier decision in [`crate::search::ConsistencyReport`]
//!    on a topic overlapping the citing line.
//! 8. **Stale cited commitment (`StaleCitedCommitment`)**: cited line references
//!    a stale/overdue commitment flagged by `ConsistencyReport`.

use crate::config::Config;
use crate::diarize::Confidence;
use crate::evidence::evidence_hash;
use crate::markdown::{
    first_section_text, is_inactive_corpus_dir_name, split_frontmatter, CapturePolicy, Frontmatter,
    Sensitivity,
};
use crate::policy_fs::{canonical_path_wire, read_bound_utf8_file};
use crate::search::{ConsistencyReport, DecisionConflict, StaleCommitment};
use regex::Regex;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use walkdir::WalkDir;

/// Maximum directory depth scanned under a wiki root.
const MAX_WIKI_SCAN_DEPTH: usize = 6;
/// Maximum Markdown files scanned under a wiki root.
const MAX_WIKI_SCAN_FILES: usize = 2_000;
/// Aggregate byte budget across all wiki Markdown files read in one lint pass.
const MAX_WIKI_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum single wiki Markdown file size (2 MiB).
const MAX_WIKI_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum citations extracted from any single wiki file (prevents pathological
/// single-line amplification).
const MAX_CITATIONS_PER_FILE: usize = 1_000;
/// Maximum directory depth scanned under the meetings corpus root.
const MAX_MEETINGS_SCAN_DEPTH: usize = 4;
/// Maximum authorized meetings indexed from the meetings corpus root, newest
/// first.
const MAX_MEETINGS_INDEXED: usize = 4_000;
/// Grace window beyond meeting duration before flagging `TimestampOutOfRange`.
const TIMESTAMP_TOLERANCE_SECS: f64 = 10.0;
/// Half-window around a cited timestamp for speaker attribution matching.
const SPEAKER_WINDOW_SECS: f64 = 15.0;
/// Half-window around a cited timestamp for verbatim quote verification.
const QUOTE_WINDOW_SECS: f64 = 30.0;
/// Minimum character length for a double-quoted claim to be checked verbatim.
const MIN_QUOTE_CHARS: usize = 20;
/// Minimum alphanumeric word count for a double-quoted claim to be checked.
const MIN_QUOTE_WORDS: usize = 4;

/// Errors returned when [`lint_wiki`] cannot safely access the wiki or meetings corpus.
#[derive(Debug, thiserror::Error)]
pub enum WikiLintError {
    #[error("wiki directory not found: {0}")]
    WikiDirNotFound(PathBuf),
    #[error("meetings directory not found: {0}")]
    MeetingsDirNotFound(PathBuf),
    #[error("path is not a directory: {0}")]
    NotADirectory(PathBuf),
    #[error(
        "wiki directory ({wiki}) cannot be the same as or nested inside the meetings directory ({meetings})"
    )]
    OverlappingRoots { wiki: PathBuf, meetings: PathBuf },
    #[error("wiki directory ({wiki}) cannot be inside the restricted directory ({restricted})")]
    RestrictedWikiRoot { wiki: PathBuf, restricted: PathBuf },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Severity level for a provenance lint finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WikiLintSeverity {
    Error,
    Warning,
    Info,
}

/// Category of deterministic provenance finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WikiLintKind {
    MissingSource,
    AmbiguousSource,
    RevisionDrifted,
    TimestampOutOfRange,
    SpeakerMismatch,
    QuoteNotFound,
    DecisionSuperseded,
    StaleCitedCommitment,
}

/// Pointer to a newer meeting that supersedes or conflicts with a cited decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SupersedingDecision {
    pub topic: String,
    pub latest_title: String,
    pub latest_date: String,
    pub latest_what: String,
    pub latest_path: PathBuf,
    /// When `Some`, the newer decision explicitly superseded the earlier one
    /// with this rationale. When `None`, the two meetings hold an unresolved
    /// contradiction on the same topic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
}

/// Single deterministic provenance issue found in a wiki Markdown file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WikiLintFinding {
    pub severity: WikiLintSeverity,
    pub kind: WikiLintKind,
    pub wiki_file: PathBuf,
    pub line: usize,
    pub target_slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_seconds: Option<f64>,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<SupersedingDecision>,
}

/// Summary report emitted by [`lint_wiki`].
#[derive(Debug, Clone, Serialize)]
pub struct WikiLintReport {
    pub wiki_root: PathBuf,
    pub meetings_dir: PathBuf,
    pub files_scanned: usize,
    pub files_skipped: usize,
    pub meetings_indexed: usize,
    pub scan_truncated: bool,
    pub citations_found: usize,
    pub citations_verified: usize,
    pub errors: usize,
    pub warnings: usize,
    pub infos: usize,
    pub findings: Vec<WikiLintFinding>,
}

impl WikiLintReport {
    pub fn has_errors(&self) -> bool {
        self.errors > 0
    }
}

#[derive(Debug, Clone)]
struct TranscriptLine {
    timestamp_secs: Option<f64>,
    raw_speaker: Option<String>,
    resolved_speaker: Option<String>,
    /// True when either `speaker_map` resolved this speaker at `Confidence::High`
    /// or the raw label itself is a human name (not `SPEAKER_0` / `UNKNOWN`).
    has_confident_identity: bool,
    normalized_text: String,
}

#[derive(Debug, Clone)]
struct IndexedMeeting {
    slug: String,
    canonical_wire_path: String,
    title: String,
    sha256: String,
    effective_duration_secs: Option<f64>,
    lines: Vec<TranscriptLine>,
    normalized_transcript: String,
}

#[derive(Debug, Default)]
struct MeetingCorpusIndex {
    meetings: Vec<IndexedMeeting>,
    by_rel_key: HashMap<String, usize>,
    /// Maps lowercase filename stem -> `Some(idx)` when unique, `None` when
    /// multiple subdirectories contain the same filename stem.
    by_stem: HashMap<String, Option<usize>>,
    truncated: bool,
}

impl MeetingCorpusIndex {
    fn contains_target(&self, raw: &str) -> bool {
        let Some(parsed) = normalize_meeting_target(raw) else {
            return false;
        };
        if parsed.is_qualified {
            self.by_rel_key.contains_key(&parsed.key)
        } else {
            self.by_rel_key.contains_key(&parsed.key) || self.by_stem.contains_key(&parsed.key)
        }
    }

    fn resolve(&self, raw: &str) -> LookupResult<'_> {
        let Some(parsed) = normalize_meeting_target(raw) else {
            return LookupResult::Missing;
        };
        if let Some(&idx) = self.by_rel_key.get(&parsed.key) {
            return LookupResult::Found(&self.meetings[idx]);
        }
        // Qualified paths (e.g. `private/sync`) must match their exact relative
        // path; never silently fall back to an unrelated subdir with the same stem.
        if parsed.is_qualified {
            return LookupResult::Missing;
        }
        if let Some(slot) = self.by_stem.get(&parsed.key) {
            return match slot {
                Some(idx) => LookupResult::Found(&self.meetings[*idx]),
                None => LookupResult::Ambiguous,
            };
        }
        LookupResult::Missing
    }
}

enum LookupResult<'a> {
    Found(&'a IndexedMeeting),
    Ambiguous,
    Missing,
}

#[derive(Debug)]
struct NormalizedTarget {
    key: String,
    is_qualified: bool,
}

#[derive(Debug, Clone)]
struct ExtractedCitation<'a> {
    line: usize,
    target: String,
    timestamp_seconds: Option<f64>,
    malformed_timestamp: Option<String>,
    speaker: Option<String>,
    revision_prefix: Option<String>,
    quotes: &'a [String],
    /// Every citation on the line, this one included.
    same_line: &'a [OwnedCitation],
    /// Prose portion of the line with citation syntax stripped (borrowed or
    /// lazily referenced via the line's single stripped text).
    line_prose: &'a str,
}

#[derive(Debug, Clone)]
struct IndexedConflict {
    decision: SupersedingDecision,
    previous_what: String,
}

type ConflictIndex = HashMap<String, Vec<IndexedConflict>>;
type StaleIndex<'a> = HashMap<String, Vec<&'a StaleCommitment>>;

/// Lint a user-owned Markdown wiki directory against Minutes' authorized
/// non-restricted meeting corpus, optionally cross-referencing decisions and
/// stale commitments from [`ConsistencyReport`].
pub fn lint_wiki(
    wiki_dir: &Path,
    config: &Config,
    consistency: Option<&ConsistencyReport>,
) -> Result<WikiLintReport, WikiLintError> {
    lint_wiki_in(
        wiki_dir,
        config,
        consistency,
        &Config::minutes_dir().join("restricted"),
    )
}

/// [`lint_wiki`] with an explicit restricted directory (for unit tests).
pub fn lint_wiki_in(
    wiki_dir: &Path,
    config: &Config,
    consistency: Option<&ConsistencyReport>,
    restricted_dir: &Path,
) -> Result<WikiLintReport, WikiLintError> {
    if !wiki_dir.exists() {
        return Err(WikiLintError::WikiDirNotFound(wiki_dir.to_path_buf()));
    }
    if !wiki_dir.is_dir() {
        return Err(WikiLintError::NotADirectory(wiki_dir.to_path_buf()));
    }
    let meetings_dir = &config.output_dir;
    if !meetings_dir.exists() {
        return Err(WikiLintError::MeetingsDirNotFound(
            meetings_dir.to_path_buf(),
        ));
    }
    if !meetings_dir.is_dir() {
        return Err(WikiLintError::NotADirectory(meetings_dir.to_path_buf()));
    }

    let canonical_wiki = wiki_dir.canonicalize()?;
    let canonical_meetings = meetings_dir.canonicalize()?;
    if canonical_wiki == canonical_meetings || canonical_wiki.starts_with(&canonical_meetings) {
        return Err(WikiLintError::OverlappingRoots {
            wiki: canonical_wiki,
            meetings: canonical_meetings,
        });
    }
    let canonical_restricted = restricted_dir.canonicalize().ok();
    if let Some(ref restricted) = canonical_restricted {
        if canonical_wiki == *restricted || canonical_wiki.starts_with(restricted) {
            return Err(WikiLintError::RestrictedWikiRoot {
                wiki: canonical_wiki,
                restricted: restricted.clone(),
            });
        }
    }

    let index = build_meeting_index(&canonical_meetings, MAX_MEETINGS_INDEXED);
    let superseded_by_path = index_superseded_decisions(consistency);
    let stale_by_path = index_stale_commitments(consistency);

    let mut files_scanned = 0usize;
    let mut files_skipped = 0usize;
    let mut bytes_read = 0u64;
    let mut scan_truncated = index.truncated;
    let mut citations_found = 0usize;
    let mut citations_verified = 0usize;
    let mut findings = Vec::new();

    for entry in WalkDir::new(&canonical_wiki)
        .follow_links(false)
        .max_depth(MAX_WIKI_SCAN_DEPTH)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            !should_skip_wiki_entry(e, &canonical_meetings, canonical_restricted.as_deref())
        })
    {
        let Ok(entry) = entry else {
            files_skipped += 1;
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        if !path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            continue;
        }
        if files_scanned >= MAX_WIKI_SCAN_FILES || bytes_read >= MAX_WIKI_TOTAL_BYTES {
            files_skipped += 1;
            scan_truncated = true;
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if meta.len() > MAX_WIKI_FILE_BYTES
                || bytes_read.saturating_add(meta.len()) > MAX_WIKI_TOTAL_BYTES
            {
                files_skipped += 1;
                scan_truncated = true;
                continue;
            }
        }
        let Ok(snapshot) = read_bound_utf8_file(&canonical_wiki, path) else {
            files_skipped += 1;
            continue;
        };
        bytes_read = bytes_read.saturating_add(snapshot.content.len() as u64);
        files_scanned += 1;

        let rel_wiki = path
            .strip_prefix(&canonical_wiki)
            .unwrap_or(path)
            .to_path_buf();

        let (line_proses, citations, file_truncated) =
            extract_citations_from_file(&snapshot.content, &index);
        if file_truncated {
            scan_truncated = true;
        }
        let by_line = citations.chunk_by(|a, b| a.line == b.line);
        for (citation, same_line) in by_line.flat_map(|line| line.iter().map(move |c| (c, line))) {
            citations_found += 1;
            let prose = line_proses
                .get(citation.line.saturating_sub(1))
                .map(String::as_str)
                .unwrap_or("");
            let cited = ExtractedCitation {
                line: citation.line,
                target: citation.target.clone(),
                timestamp_seconds: citation.timestamp_seconds,
                malformed_timestamp: citation.malformed_timestamp.clone(),
                speaker: citation.speaker.clone(),
                revision_prefix: citation.revision_prefix.clone(),
                quotes: &citation.quotes,
                same_line,
                line_prose: prose,
            };
            let before = findings.len();
            verify_citation(
                &cited,
                &rel_wiki,
                &index,
                &superseded_by_path,
                &stale_by_path,
                &mut findings,
            );
            let had_error_or_warn = findings[before..].iter().any(|f| {
                matches!(
                    f.severity,
                    WikiLintSeverity::Error | WikiLintSeverity::Warning
                )
            });
            if !had_error_or_warn {
                citations_verified += 1;
            }
        }
    }

    findings.sort_by(|a, b| {
        a.wiki_file
            .cmp(&b.wiki_file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.target_slug.cmp(&b.target_slug))
    });

    let errors = findings
        .iter()
        .filter(|f| f.severity == WikiLintSeverity::Error)
        .count();
    let warnings = findings
        .iter()
        .filter(|f| f.severity == WikiLintSeverity::Warning)
        .count();
    let infos = findings
        .iter()
        .filter(|f| f.severity == WikiLintSeverity::Info)
        .count();

    Ok(WikiLintReport {
        wiki_root: PathBuf::from(canonical_path_wire(&canonical_wiki)),
        meetings_dir: PathBuf::from(canonical_path_wire(&canonical_meetings)),
        files_scanned,
        files_skipped,
        meetings_indexed: index.meetings.len(),
        scan_truncated,
        citations_found,
        citations_verified,
        errors,
        warnings,
        infos,
        findings,
    })
}

fn should_skip_wiki_entry(
    entry: &walkdir::DirEntry,
    canonical_meetings: &Path,
    canonical_restricted: Option<&Path>,
) -> bool {
    if entry.depth() == 0 {
        return false;
    }
    if entry.file_type().is_symlink() {
        return true;
    }
    // Never lint raw meeting transcripts as wiki pages when meetings_dir is
    // nested inside wiki_dir (e.g. an Obsidian vault holding both).
    if entry.path() == canonical_meetings {
        return true;
    }
    // Never descend into Minutes' restricted data directory.
    if canonical_restricted.is_some_and(|restricted| entry.path() == restricted) {
        return true;
    }
    let name = entry.file_name();
    if name.to_str().is_some_and(|s| s.starts_with('.')) {
        return true;
    }
    if entry.file_type().is_dir() {
        if is_inactive_corpus_dir_name(name) {
            return true;
        }
        if name
            .to_str()
            .is_some_and(|s| matches!(s, "node_modules" | "target"))
        {
            return true;
        }
    }
    false
}

/// The day a meeting file is from: the date its name starts with, as Minutes
/// names them, or else the day it was last changed.
fn meeting_file_day(entry: &walkdir::DirEntry) -> Option<chrono::NaiveDate> {
    let from_name = entry
        .file_name()
        .to_str()
        .and_then(|name| name.get(..10))
        .and_then(|day| chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok());
    from_name.or_else(|| {
        let modified = entry.metadata().ok()?.modified().ok()?;
        Some(chrono::DateTime::<chrono::Local>::from(modified).date_naive())
    })
}

fn build_meeting_index(canonical_meetings: &Path, max_meetings: usize) -> MeetingCorpusIndex {
    let mut index = MeetingCorpusIndex::default();

    let mut files: Vec<_> = WalkDir::new(canonical_meetings)
        .follow_links(false)
        .max_depth(MAX_MEETINGS_SCAN_DEPTH)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_symlink() {
                return false;
            }
            let name = e.file_name();
            if name.to_str().is_some_and(|s| s.starts_with('.')) {
                return false;
            }
            if e.file_type().is_dir() && is_inactive_corpus_dir_name(name) {
                return false;
            }
            true
        })
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_file()
                && entry
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        })
        .collect();
    // Past the limit, the oldest meetings are the ones to leave out.
    files.sort_by_cached_key(|entry| std::cmp::Reverse(meeting_file_day(entry)));

    for entry in files {
        let path = entry.path();
        let Ok(snapshot) = read_bound_utf8_file(canonical_meetings, path) else {
            continue;
        };
        let (frontmatter_str, body) = split_frontmatter(&snapshot.content);
        if frontmatter_str.is_empty() {
            continue;
        }
        // Fail closed on malformed frontmatter, restricted sensitivity, or no-capture artifacts.
        let Ok(frontmatter) = serde_yaml::from_str::<Frontmatter>(frontmatter_str) else {
            continue;
        };
        if matches!(frontmatter.sensitivity, Some(Sensitivity::Restricted))
            || matches!(frontmatter.capture, Some(CapturePolicy::None))
        {
            continue;
        }

        // Only count authorized meetings toward the index ceiling so excluded
        // restricted files cannot create an aggregate scan-limit side channel.
        if index.meetings.len() >= max_meetings {
            index.truncated = true;
            break;
        }

        let mut high_conf_speakers = BTreeMap::new();
        for attr in &frontmatter.speaker_map {
            if attr.confidence == Confidence::High && !attr.name.trim().is_empty() {
                high_conf_speakers.insert(
                    attr.speaker_label.trim().to_ascii_lowercase(),
                    attr.name.trim().to_string(),
                );
            }
        }

        // Restrict transcript parsing & quote matching to the `## Transcript`
        // section when present so summary/notes prose cannot mask quote drift.
        let transcript_body =
            first_section_text(body, "Transcript").unwrap_or_else(|| body.to_string());
        let lines = parse_transcript_lines(&transcript_body, &high_conf_speakers);
        let parsed_duration = parse_duration_secs(&frontmatter.duration);
        let max_ts = lines
            .iter()
            .filter_map(|l| l.timestamp_secs)
            .fold(None::<f64>, |acc, ts| {
                Some(acc.map_or(ts, |prev| prev.max(ts)))
            });
        let effective_duration_secs = match (parsed_duration, max_ts) {
            (Some(d), Some(m)) => Some(d.max(m)),
            (Some(d), None) => Some(d),
            (None, Some(m)) => Some(m),
            (None, None) => None,
        };

        let rel_path = path.strip_prefix(canonical_meetings).unwrap_or(path);
        let rel_key = normalize_rel_path_key(rel_path);
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let slug = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();

        let idx = index.meetings.len();
        index.meetings.push(IndexedMeeting {
            slug,
            canonical_wire_path: canonical_path_wire(&snapshot.canonical_path),
            title: frontmatter.title,
            sha256: evidence_hash(&snapshot.content),
            effective_duration_secs,
            lines,
            normalized_transcript: normalize_prose(&transcript_body),
        });
        if !rel_key.is_empty() {
            index.by_rel_key.insert(rel_key, idx);
        }
        if !stem.is_empty() {
            index
                .by_stem
                .entry(stem)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(idx));
        }
    }

    index
}

fn index_superseded_decisions(consistency: Option<&ConsistencyReport>) -> ConflictIndex {
    let mut by_path: ConflictIndex = HashMap::new();
    let Some(report) = consistency else {
        return by_path;
    };
    for conflict in &report.decision_conflicts {
        index_one_conflict(conflict, &mut by_path);
    }
    by_path
}

fn index_one_conflict(conflict: &DecisionConflict, by_path: &mut ConflictIndex) {
    let decision = SupersedingDecision {
        topic: conflict.topic.clone(),
        latest_title: conflict.latest.title.clone(),
        latest_date: conflict.latest.date.clone(),
        latest_what: conflict.latest.what.clone(),
        latest_path: conflict.latest.path.clone(),
        resolution: conflict.resolution.clone(),
    };
    for prev in &conflict.previous {
        let canonical = prev
            .path
            .canonicalize()
            .unwrap_or_else(|_| prev.path.clone());
        let wire = canonical_path_wire(&canonical);
        by_path.entry(wire).or_default().push(IndexedConflict {
            decision: decision.clone(),
            previous_what: prev.what.clone(),
        });
    }
}

fn index_stale_commitments<'a>(consistency: Option<&'a ConsistencyReport>) -> StaleIndex<'a> {
    let mut by_path: StaleIndex<'a> = HashMap::new();
    let Some(report) = consistency else {
        return by_path;
    };
    for stale in &report.stale_commitments {
        let canonical = stale
            .entry
            .path
            .canonicalize()
            .unwrap_or_else(|_| stale.entry.path.clone());
        let wire = canonical_path_wire(&canonical);
        by_path.entry(wire).or_default().push(stale);
    }
    by_path
}

fn verify_citation(
    citation: &ExtractedCitation<'_>,
    rel_wiki: &Path,
    index: &MeetingCorpusIndex,
    superseded_by_path: &ConflictIndex,
    stale_by_path: &StaleIndex<'_>,
    findings: &mut Vec<WikiLintFinding>,
) {
    let meeting = match index.resolve(&citation.target) {
        LookupResult::Found(m) => m,
        LookupResult::Ambiguous => {
            findings.push(WikiLintFinding {
                severity: WikiLintSeverity::Warning,
                kind: WikiLintKind::AmbiguousSource,
                wiki_file: rel_wiki.to_path_buf(),
                line: citation.line,
                target_slug: citation.target.clone(),
                timestamp_seconds: citation.timestamp_seconds,
                detail: format!(
                    "multiple meetings match '{}'; cite a relative path under meetings_dir to disambiguate",
                    citation.target
                ),
                remediation: None,
                superseded_by: None,
            });
            return;
        }
        LookupResult::Missing if index.truncated => {
            // It may be one of the older meetings that were left out.
            findings.push(WikiLintFinding {
                severity: WikiLintSeverity::Warning,
                kind: WikiLintKind::MissingSource,
                wiki_file: rel_wiki.to_path_buf(),
                line: citation.line,
                target_slug: citation.target.clone(),
                timestamp_seconds: citation.timestamp_seconds,
                detail: format!(
                    "cited meeting '{}' is not among the {} newest meetings, which is as many as one check reads; it was not verified",
                    citation.target,
                    index.meetings.len()
                ),
                remediation: Some(format!("Verify `{}` with `minutes list`", citation.target)),
                superseded_by: None,
            });
            return;
        }
        LookupResult::Missing => {
            findings.push(WikiLintFinding {
                severity: WikiLintSeverity::Error,
                kind: WikiLintKind::MissingSource,
                wiki_file: rel_wiki.to_path_buf(),
                line: citation.line,
                target_slug: citation.target.clone(),
                timestamp_seconds: citation.timestamp_seconds,
                detail: format!(
                    "cited meeting '{}' was not found in the authorized meeting corpus (deleted, renamed, or restricted)",
                    citation.target
                ),
                remediation: Some(format!("Verify `{}` with `minutes list`", citation.target)),
                superseded_by: None,
            });
            return;
        }
    };

    // 1. Optional source_revision / sha256 prefix pin check.
    if let Some(pin) = citation.revision_prefix.as_deref() {
        let lower = pin.to_ascii_lowercase();
        if !meeting.sha256.starts_with(&lower) {
            let current_short = &meeting.sha256[..meeting.sha256.len().min(12)];
            findings.push(WikiLintFinding {
                severity: WikiLintSeverity::Warning,
                kind: WikiLintKind::RevisionDrifted,
                wiki_file: rel_wiki.to_path_buf(),
                line: citation.line,
                target_slug: meeting.slug.clone(),
                timestamp_seconds: citation.timestamp_seconds,
                detail: format!(
                    "pinned revision '{}' no longer matches '{}' (current sha256 prefix: {})",
                    pin, meeting.title, current_short
                ),
                remediation: Some(format!(
                    "Re-verify the claim against `{}` and update rev:{current_short}",
                    meeting.slug
                )),
                superseded_by: None,
            });
        }
    }

    // 2. Timestamp syntax & range check.
    let mut timestamp_valid = true;
    if let Some(bad_ts) = citation.malformed_timestamp.as_deref() {
        timestamp_valid = false;
        findings.push(WikiLintFinding {
            severity: WikiLintSeverity::Error,
            kind: WikiLintKind::TimestampOutOfRange,
            wiki_file: rel_wiki.to_path_buf(),
            line: citation.line,
            target_slug: meeting.slug.clone(),
            timestamp_seconds: None,
            detail: format!(
                "cited timestamp '{}' in '{}' is not a valid MM:SS or H:MM:SS timestamp",
                bad_ts, meeting.title
            ),
            remediation: Some(format!(
                "Fix the timestamp format citing `{}`",
                meeting.slug
            )),
            superseded_by: None,
        });
    } else if let Some(ts) = citation.timestamp_seconds {
        if let Some(dur) = meeting.effective_duration_secs {
            if timestamp_out_of_range(meeting, ts) {
                timestamp_valid = false;
                findings.push(WikiLintFinding {
                    severity: WikiLintSeverity::Error,
                    kind: WikiLintKind::TimestampOutOfRange,
                    wiki_file: rel_wiki.to_path_buf(),
                    line: citation.line,
                    target_slug: meeting.slug.clone(),
                    timestamp_seconds: Some(ts),
                    detail: format!(
                        "cited timestamp {} exceeds '{}' duration ({})",
                        format_timestamp(ts),
                        meeting.title,
                        format_timestamp(dur)
                    ),
                    remediation: Some(format!(
                        "Check valid timestamps in `{}` or run `minutes search`",
                        meeting.slug
                    )),
                    superseded_by: None,
                });
            }
        }
    }

    // 3. Explicit speaker claim check (only when speaker is explicitly annotated
    //    AND the cited window has high-confidence / named speaker identity).
    if timestamp_valid {
        if let Some(claimed_speaker) = citation.speaker.as_deref() {
            let (confident_speakers, _) =
                speakers_near_timestamp(meeting, citation.timestamp_seconds, SPEAKER_WINDOW_SECS);
            if !confident_speakers.is_empty()
                && !speaker_matches_any(claimed_speaker, &confident_speakers)
            {
                let observed = confident_speakers
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(", ");
                let clip_cmd = citation.timestamp_seconds.map(|ts| {
                    format!(
                        "Verify raw audio with `minutes clip {} {}`",
                        meeting.slug,
                        format_clip_window(ts)
                    )
                });
                findings.push(WikiLintFinding {
                    severity: WikiLintSeverity::Warning,
                    kind: WikiLintKind::SpeakerMismatch,
                    wiki_file: rel_wiki.to_path_buf(),
                    line: citation.line,
                    target_slug: meeting.slug.clone(),
                    timestamp_seconds: citation.timestamp_seconds,
                    detail: format!(
                        "citation attributes speaker '{}' near {}, but transcript attributes [{}]",
                        claimed_speaker,
                        citation
                            .timestamp_seconds
                            .map(format_timestamp)
                            .unwrap_or_else(|| "meeting".to_string()),
                        observed
                    ),
                    remediation: clip_cmd,
                    superseded_by: None,
                });
            }
        }
    }

    // 4. Verbatim quote check. When a line cites several meetings it is not
    //    certain which one a quote is from, so any of them can hold it.
    if timestamp_valid {
        for quote in citation.quotes {
            let norm_quote = normalize_prose(quote);
            if !norm_quote.is_empty() && quote_is_missing(citation.same_line, index, &norm_quote) {
                let clip_cmd = citation.timestamp_seconds.map(|ts| {
                    format!(
                        "Verify exact wording with `minutes clip {} {}`",
                        meeting.slug,
                        format_clip_window(ts)
                    )
                });
                findings.push(WikiLintFinding {
                    severity: WikiLintSeverity::Warning,
                    kind: WikiLintKind::QuoteNotFound,
                    wiki_file: rel_wiki.to_path_buf(),
                    line: citation.line,
                    target_slug: meeting.slug.clone(),
                    timestamp_seconds: citation.timestamp_seconds,
                    detail: format!(
                        "quoted text \"{}\" was not found in '{}'{}{}",
                        truncate_preview(quote, 72),
                        meeting.title,
                        if citation.same_line.len() > 1 {
                            " or the other meetings cited on this line"
                        } else {
                            ""
                        },
                        citation
                            .timestamp_seconds
                            .map(|ts| format!(" near {}", format_timestamp(ts)))
                            .unwrap_or_default()
                    ),
                    remediation: clip_cmd,
                    superseded_by: None,
                });
            }
        }
    }

    // 5. Superseded / conflicting decision check from `ConsistencyReport`
    //    (matched strictly by canonical wire path + prose topic/decision overlap).
    let line_tokens = meaningful_tokens(citation.line_prose);
    if let Some(conflicts) = superseded_by_path.get(&meeting.canonical_wire_path) {
        for conflict in conflicts {
            let topic_tokens = meaningful_tokens(&conflict.decision.topic);
            let prev_tokens = meaningful_tokens(&conflict.previous_what);
            let latest_tokens = meaningful_tokens(&conflict.decision.latest_what);
            let relevant = tokens_overlap(&line_tokens, &topic_tokens, 1)
                || tokens_overlap(&line_tokens, &prev_tokens, 2)
                || tokens_overlap(&line_tokens, &latest_tokens, 2);
            if relevant {
                let status_phrase = match conflict.decision.resolution.as_deref() {
                    Some(reason) if !reason.trim().is_empty() => format!(
                        "has a decision on '{}' superseded by '{}' ({}): {} (resolution: {})",
                        conflict.decision.topic,
                        conflict.decision.latest_title,
                        conflict.decision.latest_date,
                        conflict.decision.latest_what,
                        reason.trim()
                    ),
                    _ => format!(
                        "has a decision on '{}' conflicting with newer meeting '{}' ({}): {}",
                        conflict.decision.topic,
                        conflict.decision.latest_title,
                        conflict.decision.latest_date,
                        conflict.decision.latest_what
                    ),
                };
                findings.push(WikiLintFinding {
                    severity: WikiLintSeverity::Warning,
                    kind: WikiLintKind::DecisionSuperseded,
                    wiki_file: rel_wiki.to_path_buf(),
                    line: citation.line,
                    target_slug: meeting.slug.clone(),
                    timestamp_seconds: citation.timestamp_seconds,
                    detail: format!("cited meeting '{}' {}", meeting.title, status_phrase),
                    remediation: Some(format!(
                        "Review newer decision in `{}` and update this wiki claim if superseded",
                        conflict
                            .decision
                            .latest_path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("newer meeting")
                    )),
                    superseded_by: Some(conflict.decision.clone()),
                });
            }
        }
    }

    // 6. Stale cited commitment check from `ConsistencyReport` (strictly by
    //    canonical wire path + prose token overlap, excluding citation syntax).
    if let Some(commitments) = stale_by_path.get(&meeting.canonical_wire_path) {
        for stale in commitments {
            let mut target_tokens = meaningful_tokens(&stale.entry.what);
            if let Some(who) = stale.entry.who.as_deref() {
                target_tokens.extend(meaningful_tokens(who));
            }
            if tokens_overlap(&line_tokens, &target_tokens, 2) {
                findings.push(WikiLintFinding {
                    severity: WikiLintSeverity::Info,
                    kind: WikiLintKind::StaleCitedCommitment,
                    wiki_file: rel_wiki.to_path_buf(),
                    line: citation.line,
                    target_slug: meeting.slug.clone(),
                    timestamp_seconds: citation.timestamp_seconds,
                    detail: format!(
                        "cited commitment '{}' ({} days old, {} meetings since) is flagged stale: {}",
                        stale.entry.what,
                        stale.age_days,
                        stale.meetings_since,
                        stale.reasons.join(", ")
                    ),
                    remediation: Some(
                        "Run `minutes consistency` to inspect open follow-ups before treating as current"
                            .to_string(),
                    ),
                    superseded_by: None,
                });
            }
        }
    }
}

#[derive(Debug, Clone)]
struct OwnedCitation {
    line: usize,
    start: usize,
    end: usize,
    target: String,
    timestamp_seconds: Option<f64>,
    malformed_timestamp: Option<String>,
    speaker: Option<String>,
    revision_prefix: Option<String>,
    /// Quotes on the line that are closest to this citation.
    quotes: Vec<String>,
}

/// Extract deterministic Minutes meeting citations from a Markdown wiki file,
/// skipping fenced code blocks, scoping inline annotations per citation, and
/// returning per-line citation-stripped prose alongside the citations.
fn extract_citations_from_file(
    content: &str,
    index: &MeetingCorpusIndex,
) -> (Vec<String>, Vec<OwnedCitation>, bool) {
    static WIKILINK_RE: OnceLock<Regex> = OnceLock::new();
    static MDLINK_RE: OnceLock<Regex> = OnceLock::new();
    static ADJACENT_TS_RE: OnceLock<Regex> = OnceLock::new();
    static REV_PIN_RE: OnceLock<Regex> = OnceLock::new();
    static SPEAKER_TAG_RE: OnceLock<Regex> = OnceLock::new();
    static QUOTE_RE: OnceLock<Regex> = OnceLock::new();

    let wikilink_re = WIKILINK_RE.get_or_init(|| {
        Regex::new(r"\[\[([^\]|#]+?)(?:#([^\]|]+?))?(?:\|[^\]]+)?\]\]")
            .expect("static wikilink regex")
    });
    let mdlink_re = MDLINK_RE.get_or_init(|| {
        Regex::new(r"(!?)\[[^\]]*\]\(([^)\s]+)\)").expect("static markdown link regex")
    });
    let adjacent_ts_re = ADJACENT_TS_RE.get_or_init(|| {
        Regex::new(r"^\s*[,;:]?\s*(?:@\s*|at\s+)([0-9]{1,2}:[0-9]{2}(?::[0-9]{2})?)")
            .expect("static adjacent timestamp regex")
    });
    let rev_pin_re = REV_PIN_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:rev|sha256):([0-9a-f]{8,64})\b").expect("static revision pin regex")
    });
    let speaker_tag_re = SPEAKER_TAG_RE.get_or_init(|| {
        // Quoted `speaker:"Sarah Chen"` accepts arbitrary names; unquoted
        // `speaker:Sarah` or `speaker:Sarah Chen` stops before lowercase
        // prose words like `and` / `in` on multi-citation lines.
        Regex::new(
            r#"(?i:\bspeaker)\s*[:=]\s*(?:"([^"]+)"|([A-Za-z][A-Za-z0-9._-]{0,40}(?:\s+[A-Z][A-Za-z0-9._-]{0,40})?))"#,
        )
        .expect("static speaker tag regex")
    });
    let quote_re = QUOTE_RE.get_or_init(|| {
        // Straight or curly. A curly single quote is also an apostrophe, so it
        // only closes a quote when no letter or digit follows.
        Regex::new(
            r#""([^"\r\n]{20,300})"|“([^“”\r\n]{20,300})”|‘([^‘\r\n]{20,300}?)’(?:[^\p{L}\p{N}]|$)"#,
        )
        .expect("static quote regex")
    });

    let mut line_proses = Vec::new();
    let mut citations = Vec::new();
    let mut truncated = false;
    let mut fence_char: Option<char> = None;
    let mut fence_len = 0usize;

    for (line_idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim_start();
        if let Some(fc) = fence_char {
            let run = trimmed.chars().take_while(|&c| c == fc).count();
            if run >= fence_len && trimmed[run..].trim().is_empty() {
                fence_char = None;
                fence_len = 0;
            }
            line_proses.push(String::new());
            continue;
        } else if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fc = trimmed.chars().next().unwrap();
            let run = trimmed.chars().take_while(|&c| c == fc).count();
            if run >= 3 {
                fence_char = Some(fc);
                fence_len = run;
                line_proses.push(String::new());
                continue;
            }
        }

        let line_no = line_idx + 1;
        let mut line_citations: Vec<OwnedCitation> = Vec::new();
        let mut citation_spans: Vec<(usize, usize)> = Vec::new();

        // 1. Canonical `minutes://<target>[@MM:SS][#<speaker>]` URIs.
        for uri in scan_minutes_uris(raw_line) {
            citation_spans.push((uri.start, uri.end));
            line_citations.push(OwnedCitation {
                line: line_no,
                start: uri.start,
                end: uri.end,
                target: uri.target,
                timestamp_seconds: uri.timestamp_seconds,
                malformed_timestamp: uri.malformed_timestamp,
                speaker: uri.speaker,
                revision_prefix: None,
                quotes: Vec::new(),
            });
        }

        // 2. Obsidian / Wiki links `[[2026-12-19-sync#14:20]]`.
        for cap in wikilink_re.captures_iter(raw_line) {
            let full = cap.get(0).unwrap();
            let raw_target = decode_percent_utf8(cap[1].trim());
            if !is_meeting_target_candidate(&raw_target, false, index) {
                continue;
            }
            let (frag_ts, frag_bad_ts, frag_spk) = cap
                .get(2)
                .map(|m| parse_fragment(m.as_str()))
                .unwrap_or((None, None, None));
            let after = &raw_line[full.end()..];
            let (adj_ts, adj_bad_ts) = if frag_ts.is_none() && frag_bad_ts.is_none() {
                parse_adjacent_timestamp(after, adjacent_ts_re)
            } else {
                (None, None)
            };
            let target = strip_md_suffix(&raw_target).to_string();
            citation_spans.push((full.start(), full.end()));
            line_citations.push(OwnedCitation {
                line: line_no,
                start: full.start(),
                end: full.end(),
                target,
                timestamp_seconds: frag_ts.or(adj_ts),
                malformed_timestamp: frag_bad_ts.or(adj_bad_ts),
                speaker: frag_spk,
                revision_prefix: None,
                quotes: Vec::new(),
            });
        }

        // 3. Standard Markdown links `[Sync](meetings/2026-12-19-sync.md#t=14:20)`.
        for cap in mdlink_re.captures_iter(raw_line) {
            if !cap[1].is_empty() {
                continue;
            }
            let full = cap.get(0).unwrap();
            let href = cap[2].trim();
            if href.starts_with("http://")
                || href.starts_with("https://")
                || href.starts_with("mailto:")
                || href.starts_with("minutes://")
                || href.starts_with('#')
            {
                continue;
            }
            let (path_part, frag_part) = match href.split_once('#') {
                Some((p, f)) => (p, Some(f)),
                None => (href, None),
            };
            let decoded_path = decode_percent_utf8(path_part);
            if !decoded_path.to_ascii_lowercase().ends_with(".md") {
                continue;
            }
            let lower_path = decoded_path.to_ascii_lowercase();
            let in_meetings_dir =
                lower_path.starts_with("meetings/") || lower_path.contains("/meetings/");
            let clean_target = strip_md_suffix(&decoded_path).to_string();
            if !is_meeting_target_candidate(&clean_target, in_meetings_dir, index) {
                continue;
            }
            let (frag_ts, frag_bad_ts, frag_spk) =
                frag_part.map(parse_fragment).unwrap_or((None, None, None));
            let after = &raw_line[full.end()..];
            let (adj_ts, adj_bad_ts) = if frag_ts.is_none() && frag_bad_ts.is_none() {
                parse_adjacent_timestamp(after, adjacent_ts_re)
            } else {
                (None, None)
            };
            citation_spans.push((full.start(), full.end()));
            line_citations.push(OwnedCitation {
                line: line_no,
                start: full.start(),
                end: full.end(),
                target: clean_target,
                timestamp_seconds: frag_ts.or(adj_ts),
                malformed_timestamp: frag_bad_ts.or(adj_bad_ts),
                speaker: frag_spk,
                revision_prefix: None,
                quotes: Vec::new(),
            });
        }

        // Order left-to-right and scope inline `rev:` / `speaker:` annotations
        // strictly to the trailing slice before the next citation on the line.
        line_citations.sort_by_key(|c| c.start);
        for i in 0..line_citations.len() {
            let slice_start = line_citations[i].end;
            let slice_end = line_citations
                .get(i + 1)
                .map(|next| next.start)
                .unwrap_or(raw_line.len());
            if slice_start < slice_end {
                let tail = &raw_line[slice_start..slice_end];
                if line_citations[i].revision_prefix.is_none() {
                    line_citations[i].revision_prefix = rev_pin_re
                        .captures(tail)
                        .and_then(|c| c.get(1))
                        .map(|m| m.as_str().to_string());
                }
                if line_citations[i].speaker.is_none() {
                    line_citations[i].speaker = speaker_tag_re
                        .captures(tail)
                        .and_then(|c| c.get(1).or_else(|| c.get(2)))
                        .map(|m| {
                            m.as_str()
                                .trim()
                                .trim_end_matches([',', ';', '.', ')', ']', '!'])
                                .to_string()
                        })
                        .filter(|s| !s.is_empty());
                }
            }
        }

        // Each quote goes with the citation after it, or the last one before it.
        // This only decides where a finding is reported.
        for cap in quote_re.captures_iter(raw_line) {
            let Some(quote) = cap.iter().skip(1).flatten().next() else {
                continue;
            };
            let next = line_citations.iter().position(|c| c.start >= quote.end());
            let nearest = next.unwrap_or(line_citations.len().saturating_sub(1));
            let q = quote.as_str().trim();
            let word_count = q
                .split_whitespace()
                .filter(|w| w.chars().any(|c| c.is_alphanumeric()))
                .count();
            if q.chars().count() >= MIN_QUOTE_CHARS && word_count >= MIN_QUOTE_WORDS {
                if let Some(citation) = line_citations.get_mut(nearest) {
                    citation.quotes.push(q.to_string());
                }
            }
        }

        // Strip citation spans & inline metadata from line prose before
        // cross-referencing consistency decisions/commitments.
        let stripped_prose =
            strip_spans_and_annotations(raw_line, &citation_spans, rev_pin_re, speaker_tag_re);
        line_proses.push(stripped_prose);

        for c in line_citations {
            if citations.len() >= MAX_CITATIONS_PER_FILE {
                truncated = true;
                break;
            }
            citations.push(c);
        }
    }

    (line_proses, citations, truncated)
}

#[derive(Debug)]
struct ScannedMinutesUri {
    start: usize,
    end: usize,
    target: String,
    timestamp_seconds: Option<f64>,
    malformed_timestamp: Option<String>,
    speaker: Option<String>,
}

/// Token-based parser for `minutes://<target>[@<timestamp>][#<speaker>]` URIs.
/// Handles dots inside targets (`sync.md@44:00`, `team.v2@14:20`), percent-
/// encoded spaces (`Team%20Sync@14:20#Sarah%20Chen`), trailing punctuation
/// (`minutes://sync@14:20!`), and explicit malformed timestamps (`@99:99`).
fn scan_minutes_uris(line: &str) -> Vec<ScannedMinutesUri> {
    const SCHEME: &str = "minutes://";
    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = line[cursor..].find(SCHEME) {
        let start = cursor + rel;
        let body_start = start + SCHEME.len();
        let rest = &line[body_start..];

        // Scan until whitespace or a closing markdown/quote delimiter.
        let mut raw_len = 0usize;
        for (idx, ch) in rest.char_indices() {
            if ch.is_whitespace() || matches!(ch, ')' | ']' | '>' | '"' | '\'' | '`') {
                break;
            }
            raw_len = idx + ch.len_utf8();
        }
        let mut token = &rest[..raw_len];
        // Trim trailing sentence punctuation (`minutes://sync@14:20!`, `...,`, `....`).
        token = token.trim_end_matches(['.', ',', ';', '!', '?']);
        let end = body_start + token.len();
        cursor = body_start + raw_len;

        if token.is_empty() {
            continue;
        }

        // Split optional `#speaker` first.
        let (before_hash, raw_speaker) = match token.split_once('#') {
            Some((left, right)) => (left, Some(decode_percent_utf8(right.trim()))),
            None => (token, None),
        };
        let speaker = raw_speaker.filter(|s| !s.is_empty());

        // Split optional `@timestamp` from the right (in case a path contains `@`).
        let (raw_target, ts, bad_ts) = match before_hash.rsplit_once('@') {
            Some((left, right)) if !left.is_empty() && !right.is_empty() => {
                match parse_timestamp_secs(right) {
                    Some(secs) => (left, Some(secs), None),
                    None => (left, None, Some(right.to_string())),
                }
            }
            _ => (before_hash, None, None),
        };

        let decoded_target = decode_percent_utf8(raw_target);
        let target = strip_md_suffix(&decoded_target).to_string();
        if target.is_empty() {
            continue;
        }

        out.push(ScannedMinutesUri {
            start,
            end,
            target,
            timestamp_seconds: ts,
            malformed_timestamp: bad_ts,
            speaker,
        });
    }

    out
}

fn parse_adjacent_timestamp(after: &str, re: &Regex) -> (Option<f64>, Option<String>) {
    let Some(cap) = re.captures(after) else {
        return (None, None);
    };
    let raw = &cap[1];
    match parse_timestamp_secs(raw) {
        Some(secs) => (Some(secs), None),
        None => (None, Some(raw.to_string())),
    }
}

fn strip_spans_and_annotations(
    line: &str,
    spans: &[(usize, usize)],
    rev_pin_re: &Regex,
    speaker_tag_re: &Regex,
) -> String {
    let mut sorted = spans.to_vec();
    sorted.sort_by_key(|&(s, _)| s);
    let mut without_links = String::with_capacity(line.len());
    let mut pos = 0usize;
    for (s, e) in sorted {
        if s > pos && s <= line.len() {
            without_links.push_str(&line[pos..s]);
        }
        if e > pos {
            without_links.push(' ');
            pos = e.min(line.len());
        }
    }
    if pos < line.len() {
        without_links.push_str(&line[pos..]);
    }
    let without_rev = rev_pin_re.replace_all(&without_links, " ");
    speaker_tag_re.replace_all(&without_rev, " ").into_owned()
}

fn decode_percent_utf8(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn strip_md_suffix(s: &str) -> &str {
    s.strip_suffix(".md")
        .or_else(|| s.strip_suffix(".MD"))
        .unwrap_or(s)
}

fn is_meeting_target_candidate(
    raw_target: &str,
    in_meetings_dir: bool,
    index: &MeetingCorpusIndex,
) -> bool {
    if in_meetings_dir || index.contains_target(raw_target) {
        return true;
    }
    let stem = strip_md_suffix(raw_target)
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw_target);
    looks_like_meeting_slug(stem)
}

/// True when `stem` starts with Minutes' dated meeting slug prefix `YYYY-MM-DD-`.
fn looks_like_meeting_slug(stem: &str) -> bool {
    let bytes = stem.as_bytes();
    bytes.len() > 11
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && bytes[10] == b'-'
}

fn normalize_rel_path_key(rel_path: &Path) -> String {
    let joined = rel_path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    strip_md_suffix(&joined).to_ascii_lowercase()
}

/// Normalize a citation target while strictly rejecting path traversal (`..`).
/// Leading `./` and a single leading `meetings/` prefix are accepted; any
/// remaining `/` marks the target as a qualified relative path that must match
/// `by_rel_key` exactly rather than falling back to bare filename stems.
fn normalize_meeting_target(raw: &str) -> Option<NormalizedTarget> {
    let replaced = raw.trim().replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    // Strip a leading `meetings/` prefix (common in relative vault links like
    // `meetings/2026-12-10-sync.md`), but NEVER strip `../` traversal segments!
    if let Some(rest) = s.strip_prefix("meetings/") {
        s = rest;
    }
    let trimmed = strip_md_suffix(s.trim_matches('/'));
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        parts.push(seg.to_ascii_lowercase());
    }
    if parts.is_empty() {
        return None;
    }
    let is_qualified = parts.len() > 1;
    Some(NormalizedTarget {
        key: parts.join("/"),
        is_qualified,
    })
}

/// Parse URL/wikilink fragments like `14:20`, `t=14:20`, `14:20@Sarah`, `t=860`.
/// Returns `(valid_secs, malformed_timestamp, explicit_speaker)`.
fn parse_fragment(fragment: &str) -> (Option<f64>, Option<String>, Option<String>) {
    let trimmed = decode_percent_utf8(fragment.trim());
    if trimmed.is_empty() {
        return (None, None, None);
    }
    let (time_part, spk_part) = match trimmed.split_once('@') {
        Some((t, s)) => (
            t.trim(),
            Some(s.trim().to_string()).filter(|v| !v.is_empty()),
        ),
        None => (trimmed.as_str(), None),
    };
    let has_t_prefix = time_part.starts_with("t=") || time_part.starts_with("T=");
    let stripped = time_part
        .strip_prefix("t=")
        .or_else(|| time_part.strip_prefix("T="))
        .unwrap_or(time_part);
    if let Some(ts) = parse_timestamp_secs(stripped) {
        return (Some(ts), None, spk_part);
    }
    if has_t_prefix {
        if let Ok(secs) = stripped.trim_end_matches('s').parse::<f64>() {
            if secs.is_finite() && secs >= 0.0 {
                return (Some(secs), None, spk_part);
            }
        }
        return (None, Some(stripped.to_string()), spk_part);
    }
    // Look for an explicit numeric `NN:NN` pattern that failed range validation
    // (e.g. `#99:99`), while leaving ordinary heading anchors (`#Decisions`) untouched.
    if looks_like_malformed_timestamp(stripped) {
        return (None, Some(stripped.to_string()), spk_part);
    }
    (None, None, spk_part)
}

fn looks_like_malformed_timestamp(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    (parts.len() == 2 || parts.len() == 3)
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
}

/// Parse `MM:SS` or `H:MM:SS` (with optional fractional seconds) into seconds.
fn parse_timestamp_secs(raw: &str) -> Option<f64> {
    let parts: Vec<&str> = raw.trim().split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    let mut total = 0.0f64;
    for (idx, part) in parts.iter().enumerate() {
        let value: f64 = part.parse().ok()?;
        if !value.is_finite() || value < 0.0 || (idx > 0 && value >= 60.0) {
            return None;
        }
        total = total * 60.0 + value;
    }
    Some(total)
}

/// Parse Minutes frontmatter duration strings (`"42m 15s"`, `"1h 05m"`, `"90s"`,
/// `"14:20"`) into seconds.
fn parse_duration_secs(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(ts) = parse_timestamp_secs(trimmed) {
        return Some(ts);
    }
    static UNIT_RE: OnceLock<Regex> = OnceLock::new();
    let unit_re = UNIT_RE.get_or_init(|| {
        Regex::new(r"(?i)([0-9]+(?:\.[0-9]+)?)\s*(h|hr|hrs|hour|hours|m|min|mins|minute|minutes|s|sec|secs|second|seconds)\b")
            .expect("static duration unit regex")
    });
    let mut total = 0.0f64;
    let mut matched = false;
    for cap in unit_re.captures_iter(trimmed) {
        let val: f64 = cap[1].parse().ok()?;
        let mult = match cap[2].to_ascii_lowercase().as_str() {
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            _ => 1.0,
        };
        total += val * mult;
        matched = true;
    }
    matched.then_some(total)
}

fn is_placeholder_speaker(label: &str) -> bool {
    let lower = label.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower == "unknown"
        || lower == "speaker"
        || lower.starts_with("speaker_")
        || lower.starts_with("speaker ")
}

fn parse_transcript_lines(
    body: &str,
    high_conf_speakers: &BTreeMap<String, String>,
) -> Vec<TranscriptLine> {
    static LINE_RE: OnceLock<Regex> = OnceLock::new();
    let line_re = LINE_RE.get_or_init(|| {
        Regex::new(
            r"^\s*(?:[-*]\s*)?\[(?:([^\]\r\n]+?)\s+)?([0-9]+(?::[0-9]{2}){1,2}(?:\.[0-9]+)?)\]\s*(.*)$",
        )
        .expect("static transcript line regex")
    });

    let mut out = Vec::new();
    for line in body.lines() {
        if let Some(cap) = line_re.captures(line) {
            let raw_speaker = cap
                .get(1)
                .map(|m| m.as_str().trim().to_string())
                .filter(|s| !s.is_empty());
            let ts = cap.get(2).and_then(|m| parse_timestamp_secs(m.as_str()));
            let text = cap.get(3).map(|m| m.as_str()).unwrap_or_default();
            let (resolved, has_confident_identity) = match raw_speaker.as_ref() {
                Some(label) => {
                    if let Some(mapped) = high_conf_speakers.get(&label.to_ascii_lowercase()) {
                        (Some(mapped.clone()), true)
                    } else if !is_placeholder_speaker(label) {
                        (Some(label.clone()), true)
                    } else {
                        (Some(label.clone()), false)
                    }
                }
                None => (None, false),
            };
            out.push(TranscriptLine {
                timestamp_secs: ts,
                raw_speaker,
                resolved_speaker: resolved,
                has_confident_identity,
                normalized_text: normalize_prose(text),
            });
        }
    }
    out
}

/// Returns `(confident_named_speakers, all_raw_labels)` within the window.
fn speakers_near_timestamp(
    meeting: &IndexedMeeting,
    timestamp_secs: Option<f64>,
    half_window_secs: f64,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut confident = BTreeSet::new();
    let mut all_labels = BTreeSet::new();
    for line in &meeting.lines {
        let in_window = match (timestamp_secs, line.timestamp_secs) {
            (Some(target), Some(line_ts)) => (line_ts - target).abs() <= half_window_secs,
            (None, _) => true,
            (Some(_), None) => false,
        };
        if !in_window {
            continue;
        }
        if let Some(raw) = &line.raw_speaker {
            if !raw.eq_ignore_ascii_case("unknown") {
                all_labels.insert(raw.clone());
            }
        }
        if line.has_confident_identity {
            if let Some(resolved) = &line.resolved_speaker {
                confident.insert(resolved.clone());
            }
            if let Some(raw) = &line.raw_speaker {
                if !is_placeholder_speaker(raw) {
                    confident.insert(raw.clone());
                }
            }
        }
    }
    (confident, all_labels)
}

fn speaker_matches_any(claimed: &str, observed: &BTreeSet<String>) -> bool {
    let needle = normalize_prose(claimed);
    if needle.is_empty() {
        return true;
    }
    observed.iter().any(|cand| {
        let cand_norm = normalize_prose(cand);
        cand_norm == needle
            || cand_norm.split_whitespace().any(|tok| tok == needle)
            || needle.split_whitespace().any(|tok| tok == cand_norm)
    })
}

fn timestamp_out_of_range(meeting: &IndexedMeeting, ts: f64) -> bool {
    meeting
        .effective_duration_secs
        .is_some_and(|dur| dur > 0.0 && ts > dur + TIMESTAMP_TOLERANCE_SECS)
}

/// Whether none of `citations` has the quote. `false` when one of them cannot be
/// checked, which is reported on its own.
fn quote_is_missing(
    citations: &[OwnedCitation],
    index: &MeetingCorpusIndex,
    norm_quote: &str,
) -> bool {
    citations.iter().all(|c| {
        let LookupResult::Found(meeting) = index.resolve(&c.target) else {
            return false;
        };
        c.malformed_timestamp.is_none()
            && !c
                .timestamp_seconds
                .is_some_and(|ts| timestamp_out_of_range(meeting, ts))
            && !quote_exists_in_meeting(meeting, norm_quote, c.timestamp_seconds)
    })
}

fn quote_exists_in_meeting(
    meeting: &IndexedMeeting,
    norm_quote: &str,
    timestamp_secs: Option<f64>,
) -> bool {
    if let Some(ts) = timestamp_secs {
        // Only search the cited timestamp window when the transcript is timed.
        // Never silently fall back to matching a quote 20 minutes away!
        let has_timed_lines = meeting.lines.iter().any(|l| l.timestamp_secs.is_some());
        if has_timed_lines {
            let mut window_text = String::new();
            for line in &meeting.lines {
                if let Some(line_ts) = line.timestamp_secs {
                    if (line_ts - ts).abs() <= QUOTE_WINDOW_SECS {
                        if !window_text.is_empty() {
                            window_text.push(' ');
                        }
                        window_text.push_str(&line.normalized_text);
                    }
                }
            }
            return window_text.contains(norm_quote);
        }
    }
    meeting.normalized_transcript.contains(norm_quote)
}

fn normalize_prose(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim_end().to_string()
}

fn meaningful_tokens(text: &str) -> BTreeSet<String> {
    const STOP: &[&str] = &[
        "about", "after", "again", "before", "being", "between", "could", "every", "first", "from",
        "have", "into", "just", "meeting", "more", "next", "only", "other", "over", "should",
        "since", "some", "still", "than", "that", "their", "them", "then", "there", "these",
        "they", "this", "through", "under", "until", "very", "week", "were", "what", "when",
        "where", "which", "while", "will", "with", "would", "your",
    ];
    normalize_prose(text)
        .split_whitespace()
        .filter(|tok| tok.len() >= 4 && !STOP.contains(tok))
        .map(str::to_string)
        .collect()
}

fn tokens_overlap(a: &BTreeSet<String>, b: &BTreeSet<String>, min_shared: usize) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a.intersection(b).count() >= min_shared
}

fn format_timestamp(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn format_clip_window(center_secs: f64) -> String {
    let start = (center_secs - 3.0).max(0.0);
    let end = center_secs + 5.0;
    format!("{}-{}", format_timestamp(start), format_timestamp(end))
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let prefix: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::IntentKind;
    use crate::search::{DecisionConflict, ReportEntry, StaleCommitment};

    fn write_sample_meeting(dir: &Path, filename: &str, sensitivity: Option<&str>) -> PathBuf {
        let path = dir.join(filename);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let sens_line = sensitivity
            .map(|s| format!("sensitivity: {s}\n"))
            .unwrap_or_default();
        let content = format!(
            "---\n\
title: Product Pricing Sync\n\
type: meeting\n\
date: 2026-12-10T10:00:00-08:00\n\
duration: 20m 00s\n\
{sens_line}\
speaker_map:\n  \
  - speaker_label: SPEAKER_0\n    \
    name: Sarah Chen\n    \
    confidence: high\n    \
    source: voice\n  \
  - speaker_label: SPEAKER_1\n    \
    name: Mat Silverstein\n    \
    confidence: high\n    \
    source: voice\n\
---\n\
\n\
## Summary\n\
\n\
Decided on pricing and compliance schedule.\n\
\n\
## Transcript\n\
\n\
[SPEAKER_0 0:15] Let us keep the enterprise tier at ninety nine dollars per seat.\n\
[SPEAKER_1 14:20] We will ship the SOC 2 compliance pack before Friday.\n\
[SPEAKER_0 18:45] Sounds good, I will send the updated pricing sheet tomorrow.\n"
        );
        std::fs::write(&path, content).unwrap();
        path
    }

    fn quote_findings(wiki_line: &str) -> Vec<String> {
        let meetings = tempfile::tempdir().unwrap();
        let wiki = tempfile::tempdir().unwrap();
        write_sample_meeting(meetings.path(), "2026-12-10-pricing.md", None);
        let other = write_sample_meeting(meetings.path(), "2026-12-11-launch.md", None);
        let text = std::fs::read_to_string(&other).unwrap().replace(
            "We will ship the SOC 2 compliance pack before Friday.",
            "The launch isn't moving, whatever the customers' lawyers say.",
        );
        std::fs::write(&other, text).unwrap();
        std::fs::write(wiki.path().join("page.md"), wiki_line).unwrap();
        let config = Config {
            output_dir: meetings.path().to_path_buf(),
            ..Config::default()
        };
        let report = lint_wiki_in(
            wiki.path(),
            &config,
            None,
            &meetings.path().join("no-restricted"),
        )
        .unwrap();
        report
            .findings
            .into_iter()
            .map(|f| {
                assert_eq!(f.kind, WikiLintKind::QuoteNotFound, "{}", f.detail);
                format!("{}: {}", f.target_slug, f.detail)
            })
            .collect()
    }

    #[test]
    fn curly_quotes_are_verified_like_straight_ones() {
        for (open, close) in [("\"", "\""), ("“", "”"), ("‘", "’")] {
            let line = |quote: &str| {
                quote_findings(&format!(
                    "- {open}{quote}{close} ([[2026-12-10-pricing]])\n"
                ))
            };
            assert!(line("ship the SOC 2 compliance pack before Friday").is_empty());
            let wrong = line("ship the SOC 2 compliance pack before Monday");
            assert_eq!(wrong.len(), 1, "{open}{close}");
        }
        // An apostrophe does not end the quote.
        let line = |last: &str| {
            quote_findings(&format!(
                "- ‘The launch isn’t moving, whatever the customers’ {last}’ [[2026-12-11-launch]]\n"
            ))
        };
        assert!(line("lawyers say").is_empty());
        assert!(quote_findings(
            "- ‘The launch isn’t moving until all of the lawyers agree’ [[2026-12-11-launch]]\n"
        )
        .len()
            == 1);
    }

    #[test]
    fn quotes_are_checked_on_lines_with_several_citations() {
        let pack = "We will ship the SOC 2 compliance pack";
        let launch = "The launch isn't moving, whatever the customers' lawyers say";
        let both = |a: &str, b: &str| {
            quote_findings(&format!(
                "- \"{a}\" ([[2026-12-10-pricing]]) and \"{b}\" ([[2026-12-11-launch]])\n"
            ))
        };
        assert!(both(pack, launch).is_empty());
        // Which citation a quote belongs to is a guess, so no false alarm here.
        assert!(both(launch, pack).is_empty());
        let wrong = both(pack, "The launch moved to the end of March");
        assert_eq!(wrong.len(), 1, "{wrong:?}");
        assert!(wrong[0].starts_with("2026-12-11-launch: "), "{wrong:?}");
        assert!(wrong[0].contains("or the other meetings"), "{wrong:?}");
        // Every quote on a line counts, not just the first.
        let second = quote_findings(&format!(
            "- \"{pack}\", then \"nobody ever said these words out loud\" [[2026-12-10-pricing]]\n"
        ));
        assert_eq!(second.len(), 1, "{second:?}");
    }

    #[test]
    fn past_the_limit_the_oldest_meetings_are_left_out() {
        let meetings = tempfile::tempdir().unwrap();
        for name in [
            "2024-01-05-old.md",
            "2026-12-10-newest.md",
            "memos/2026-12-09-memo.md",
            "2025-06-01-middle.md",
        ] {
            write_sample_meeting(meetings.path(), name, None);
        }
        let root = meetings.path().canonicalize().unwrap();
        let slugs = |limit| {
            let index = build_meeting_index(&root, limit);
            let slugs: Vec<_> = index.meetings.iter().map(|m| m.slug.clone()).collect();
            (slugs, index.truncated)
        };
        let (kept, truncated) = slugs(2);
        assert_eq!(kept, ["2026-12-10-newest", "2026-12-09-memo"]);
        assert!(truncated);
        let (all, truncated) = slugs(4);
        assert_eq!(all.len(), 4);
        assert!(!truncated);

        // A meeting that was left out is unverified, not proven missing.
        let index = build_meeting_index(&root, 2);
        let mut findings = Vec::new();
        let (_, citations, _) = extract_citations_from_file("[[2024-01-05-old]]\n", &index);
        let c = &citations[0];
        verify_citation(
            &ExtractedCitation {
                line: c.line,
                target: c.target.clone(),
                timestamp_seconds: None,
                malformed_timestamp: None,
                speaker: None,
                revision_prefix: None,
                quotes: &[],
                same_line: &citations,
                line_prose: "",
            },
            Path::new("page.md"),
            &index,
            &Default::default(),
            &Default::default(),
            &mut findings,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, WikiLintSeverity::Warning);
    }

    #[test]
    fn lint_wiki_verifies_valid_citations_and_ignores_normal_wiki_links() {
        let meetings_dir = tempfile::tempdir().unwrap();
        let wiki_dir = tempfile::tempdir().unwrap();
        let meeting_path = write_sample_meeting(
            meetings_dir.path(),
            "2026-12-10-product-pricing-sync.md",
            None,
        );
        let content = std::fs::read_to_string(&meeting_path).unwrap();
        let rev_prefix = &evidence_hash(&content)[..10];

        std::fs::write(
            wiki_dir.path().join("pricing.md"),
            format!(
                "# Pricing\n\
See [[Architecture]] and [Roadmap](./roadmap.md) for context.\n\
- Enterprise tier stays at $99/seat ([[2026-12-10-product-pricing-sync]] @ 0:15 rev:{rev_prefix} speaker:Sarah)\n\
- \"We will ship the SOC 2 compliance pack before Friday\" (minutes://2026-12-10-product-pricing-sync@14:20#Mat%20Silverstein!)\n\
```markdown\n\
[[2026-01-01-fake-example-in-code-block#99:99]]\n\
```\n"
            ),
        )
        .unwrap();

        let config = Config {
            output_dir: meetings_dir.path().to_path_buf(),
            ..Default::default()
        };

        let report = lint_wiki(wiki_dir.path(), &config, None).unwrap();
        assert_eq!(report.files_scanned, 1);
        assert_eq!(report.meetings_indexed, 1);
        assert_eq!(report.citations_found, 2);
        assert_eq!(report.citations_verified, 2);
        assert_eq!(report.errors, 0);
        assert_eq!(report.warnings, 0);
        assert!(report.findings.is_empty(), "{:?}", report.findings);
    }

    #[test]
    fn lint_wiki_flags_missing_out_of_range_speaker_quote_and_revision_drift() {
        let meetings_dir = tempfile::tempdir().unwrap();
        let wiki_dir = tempfile::tempdir().unwrap();
        write_sample_meeting(
            meetings_dir.path(),
            "2026-12-10-product-pricing-sync.md",
            None,
        );
        // Restricted meeting must fail closed (indistinguishable from missing).
        write_sample_meeting(
            meetings_dir.path(),
            "2026-12-11-private-legal-review.md",
            Some("restricted"),
        );

        std::fs::write(
            wiki_dir.path().join("claims.md"),
            "\
- Missing meeting [[2026-12-01-deleted-call]]\n\
- Restricted meeting [[2026-12-11-private-legal-review#1:00]]\n\
- Bad timestamp (minutes://2026-12-10-product-pricing-sync.md@45:00)\n\
- Malformed timestamp (minutes://2026-12-10-product-pricing-sync@99:99)\n\
- Wrong speaker (minutes://2026-12-10-product-pricing-sync@14:20#Sarah)\n\
- Drifted digest ([[2026-12-10-product-pricing-sync#0:15]] rev:deadbeef00)\n\
- Fabricated quote \"We promised a fifty percent discount forever\" [sync](meetings/2026-12-10-product-pricing-sync.md#t=0:15)\n",
        )
        .unwrap();

        let config = Config {
            output_dir: meetings_dir.path().to_path_buf(),
            ..Default::default()
        };

        let report = lint_wiki(wiki_dir.path(), &config, None).unwrap();
        let kinds: Vec<WikiLintKind> = report.findings.iter().map(|f| f.kind).collect();
        assert!(kinds.contains(&WikiLintKind::MissingSource), "{kinds:?}");
        assert!(
            kinds.contains(&WikiLintKind::TimestampOutOfRange),
            "{kinds:?}"
        );
        assert!(kinds.contains(&WikiLintKind::SpeakerMismatch), "{kinds:?}");
        assert!(kinds.contains(&WikiLintKind::RevisionDrifted), "{kinds:?}");
        assert!(kinds.contains(&WikiLintKind::QuoteNotFound), "{kinds:?}");
        assert_eq!(
            kinds
                .iter()
                .filter(|&&k| k == WikiLintKind::MissingSource)
                .count(),
            2
        );
        assert_eq!(
            kinds
                .iter()
                .filter(|&&k| k == WikiLintKind::TimestampOutOfRange)
                .count(),
            2
        );
        assert_eq!(report.errors, 4);
        assert_eq!(report.warnings, 3);
    }

    #[test]
    fn lint_wiki_rejects_overlapping_roots_and_qualified_path_mismatch() {
        let meetings_dir = tempfile::tempdir().unwrap();
        write_sample_meeting(meetings_dir.path(), "public/2026-12-10-sync.md", None);
        write_sample_meeting(meetings_dir.path(), "team.v2.md", None);
        write_sample_meeting(meetings_dir.path(), "Team Sync.md", None);
        let nested_wiki = meetings_dir.path().join("wiki");
        std::fs::create_dir_all(&nested_wiki).unwrap();

        let config = Config {
            output_dir: meetings_dir.path().to_path_buf(),
            ..Default::default()
        };

        // Same root or wiki nested inside meetings_dir must fail closed.
        assert!(matches!(
            lint_wiki(meetings_dir.path(), &config, None),
            Err(WikiLintError::OverlappingRoots { .. })
        ));
        assert!(matches!(
            lint_wiki(&nested_wiki, &config, None),
            Err(WikiLintError::OverlappingRoots { .. })
        ));

        let wiki_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            wiki_dir.path().join("edge.md"),
            "\
- Wrong subdir must NOT match public/sync: minutes://private/2026-12-10-sync@0:15\n\
- Traversal must NOT resolve: minutes://../public/2026-12-10-sync@0:15\n\
- Dotted slug with timestamp: minutes://team.v2@14:20\n\
- Percent-encoded spaces: minutes://Team%20Sync@14:20\n",
        )
        .unwrap();

        let report = lint_wiki(wiki_dir.path(), &config, None).unwrap();
        assert_eq!(report.citations_found, 4);
        assert_eq!(report.citations_verified, 2);
        assert_eq!(report.errors, 2);
        assert!(report
            .findings
            .iter()
            .all(|f| f.kind == WikiLintKind::MissingSource));
    }

    #[test]
    fn lint_wiki_scopes_multi_citation_annotations_and_respects_unresolved_speakers() {
        let meetings_dir = tempfile::tempdir().unwrap();
        let wiki_dir = tempfile::tempdir().unwrap();
        let m1 = write_sample_meeting(meetings_dir.path(), "2026-12-10-alpha.md", None);
        // Meeting with unresolved SPEAKER_0 (no speaker_map).
        std::fs::write(
            meetings_dir.path().join("2026-12-11-beta.md"),
            "---\n\
title: Beta Sync\n\
type: meeting\n\
date: 2026-12-11T10:00:00-08:00\n\
duration: 10m 00s\n\
---\n\
\n\
## Transcript\n\
\n\
[SPEAKER_0 1:00] Beta launch looks ready.\n",
        )
        .unwrap();
        let rev1 = &evidence_hash(&std::fs::read_to_string(&m1).unwrap())[..10];

        std::fs::write(
            wiki_dir.path().join("multi.md"),
            format!(
                "- Confirmed in minutes://2026-12-10-alpha@0:15 rev:{rev1} speaker:Sarah and minutes://2026-12-11-beta@1:00#Jordan\n"
            ),
        )
        .unwrap();

        let config = Config {
            output_dir: meetings_dir.path().to_path_buf(),
            ..Default::default()
        };
        let report = lint_wiki(wiki_dir.path(), &config, None).unwrap();
        assert_eq!(report.citations_found, 2);
        assert_eq!(report.citations_verified, 2);
        assert!(report.findings.is_empty(), "{:?}", report.findings);
    }

    #[test]
    fn lint_wiki_cross_references_superseded_decisions_and_stale_commitments() {
        let meetings_dir = tempfile::tempdir().unwrap();
        let wiki_dir = tempfile::tempdir().unwrap();
        let old_path = write_sample_meeting(
            meetings_dir.path(),
            "2026-12-10-product-pricing-sync.md",
            None,
        );

        std::fs::write(
            wiki_dir.path().join("decisions.md"),
            "\
- Enterprise pricing stays at $99 [[2026-12-10-product-pricing-sync#0:15]]\n\
- Unrelated office lunch note [[2026-12-10-product-pricing-sync#18:45]]\n\
- Mat to ship the SOC 2 compliance pack [[2026-12-10-product-pricing-sync#14:20]]\n",
        )
        .unwrap();

        let consistency = ConsistencyReport {
            decision_conflicts: vec![DecisionConflict {
                topic: "enterprise pricing".into(),
                latest: ReportEntry {
                    title: "Q1 Pricing Update".into(),
                    date: "2026-12-18".into(),
                    path: meetings_dir.path().join("2026-12-18-q1-pricing-update.md"),
                    what: "Raised enterprise tier to $129/seat".into(),
                    who: Some("Sarah Chen".into()),
                    who_original: None,
                    who_provenance: None,
                    by_date: None,
                    authority: None,
                },
                previous: vec![ReportEntry {
                    title: "Product Pricing Sync".into(),
                    date: "2026-12-10".into(),
                    path: old_path.clone(),
                    what: "Keep enterprise tier at $99/seat".into(),
                    who: Some("Sarah Chen".into()),
                    who_original: None,
                    who_provenance: None,
                    by_date: None,
                    authority: None,
                }],
                resolution: Some("Updated after Q1 board review".into()),
            }],
            stale_commitments: vec![StaleCommitment {
                kind: IntentKind::ActionItem,
                entry: ReportEntry {
                    title: "Product Pricing Sync".into(),
                    date: "2026-12-10".into(),
                    path: old_path,
                    what: "Ship the SOC 2 compliance pack".into(),
                    who: Some("Mat Silverstein".into()),
                    who_original: None,
                    who_provenance: None,
                    by_date: Some("2026-12-12".into()),
                    authority: None,
                },
                age_days: 10,
                meetings_since: 4,
                latest_follow_up: None,
                reasons: vec!["overdue past 2026-12-12".into()],
            }],
        };

        let config = Config {
            output_dir: meetings_dir.path().to_path_buf(),
            ..Default::default()
        };

        let report = lint_wiki(wiki_dir.path(), &config, Some(&consistency)).unwrap();
        let superseded: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.kind == WikiLintKind::DecisionSuperseded)
            .collect();
        // Only the pricing line (line 1) is flagged — NOT the unrelated lunch line (line 2)!
        assert_eq!(superseded.len(), 1);
        assert_eq!(superseded[0].line, 1);
        assert_eq!(
            superseded[0]
                .superseded_by
                .as_ref()
                .and_then(|s| s.resolution.as_deref()),
            Some("Updated after Q1 board review")
        );
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == WikiLintKind::StaleCitedCommitment && f.line == 3));
    }

    #[test]
    fn rejects_wiki_root_inside_restricted_directory_and_skips_nested_restricted_dir() {
        let meetings_dir = tempfile::tempdir().unwrap();
        let restricted_root = tempfile::tempdir().unwrap();
        let nested_wiki = restricted_root.path().join("notes");
        std::fs::create_dir_all(&nested_wiki).unwrap();
        std::fs::write(
            nested_wiki.join("secret.md"),
            "See [minutes://2026-12-10-pricing-sync](minutes://2026-12-10-pricing-sync).\n",
        )
        .unwrap();

        let config = Config {
            output_dir: meetings_dir.path().to_path_buf(),
            ..Default::default()
        };

        assert!(matches!(
            lint_wiki_in(
                restricted_root.path(),
                &config,
                None,
                restricted_root.path()
            ),
            Err(WikiLintError::RestrictedWikiRoot { .. })
        ));
        assert!(matches!(
            lint_wiki_in(&nested_wiki, &config, None, restricted_root.path()),
            Err(WikiLintError::RestrictedWikiRoot { .. })
        ));

        // If a parent directory contains the restricted directory, the walk skips it.
        let parent_dir = tempfile::tempdir().unwrap();
        let child_restricted = parent_dir.path().join("restricted-vault");
        std::fs::create_dir_all(&child_restricted).unwrap();
        std::fs::write(
            child_restricted.join("private.md"),
            "See [minutes://missing](minutes://missing).\n",
        )
        .unwrap();
        std::fs::write(parent_dir.path().join("public.md"), "# Clean page\n").unwrap();

        let report = lint_wiki_in(parent_dir.path(), &config, None, &child_restricted).unwrap();
        assert_eq!(report.files_scanned, 1);
        assert!(report.findings.is_empty());
    }
}
