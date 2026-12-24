//! Desktop Tauri commands for the Live Meeting Doc ("Living War Room").
//!
//! All storage, allowlist enforcement, policy-safe local-memory prep, and
//! idempotent human-approved promotion live in `minutes_core::meeting_doc`.
//! This module only binds the desktop UI to those invariants and constrains
//! promotion targets to the configured meetings directory.

use chrono::Utc;
use minutes_core::config::IdentityConfig;
use minutes_core::events;
use minutes_core::live_strategist::{
    current_live_transcript_init_policy, is_live_transcript_allowed_for_doc, live_transcript_owner,
    probe_strategist_backend, read_transcript_lines_from_path, resolve_strategist_backend,
    run_strategist_pass_with_commit_guard, transcript_file_generation, IncrementalTranscriptCache,
    LiveSpeakerSummary, LiveTranscriptOwner, LiveTranscriptSnapshot, StrategistBackendInfo,
    StrategistError, StrategistRunOptions, StrategistRunReport,
};
use minutes_core::meeting_doc::{
    build_memory_prep_cards, build_topic_search_prep_cards, AutopilotLease, MeetingDoc,
    MeetingDocError, MeetingDocStore, MemoryPrepCard, SectionKind, TranscriptInitPolicy,
    UserDecisionAction,
};
use minutes_core::ollama::CancelToken;
use minutes_core::pid;
use minutes_core::Config;
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const LIVE_DOC_GRANT_SCOPES: [&str; 4] = [
    "live_doc.outline",
    "live_doc.advice",
    "live_doc.questions",
    "live_doc.decisions",
];

const CURATED_LIVE_DOC_AGENTS: [(&str, &str); 6] = [
    ("claude", "Claude"),
    ("codex", "Codex"),
    ("antigravity", "Antigravity"),
    ("gemini", "Gemini"),
    ("opencode", "OpenCode"),
    ("eve", "Eve"),
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGrantStatus {
    pub id: String,
    pub label: String,
    pub allowed: bool,
    pub custom: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGrantsResponse {
    pub allowlist_path: String,
    pub agents: Vec<AgentGrantStatus>,
    #[serde(default)]
    pub warnings: Vec<events::AllowlistScopeWarning>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingDocPrepResponse {
    pub doc: MeetingDoc,
    pub advice_added: usize,
    pub questions_proposed: usize,
    pub skipped_duplicates: usize,
    #[serde(default)]
    pub prep_people: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingDocPromoteResponse {
    pub doc: MeetingDoc,
    pub path: String,
    pub dry_run: bool,
    pub wrote: bool,
    pub rendered_markdown: String,
    pub accepted_decisions: usize,
    pub accepted_questions: usize,
    pub notes_count: usize,
    pub agenda_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_approved_block: Option<String>,
}

fn active_live_session_id() -> Option<String> {
    live_transcript_owner().session_id
}

fn validate_meeting_target_in_dir(raw_path: &str, meetings_dir: &Path) -> Result<PathBuf, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("Select a saved meeting file first.".to_string());
    }
    let candidate = PathBuf::from(trimmed);
    let meta = std::fs::symlink_metadata(&candidate)
        .map_err(|e| format!("Could not inspect target meeting file: {e}"))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err("Promotion target must be a regular saved meeting Markdown file.".to_string());
    }
    let canonical_root = std::fs::canonicalize(meetings_dir)
        .map_err(|e| format!("Meetings directory is unavailable: {e}"))?;
    let canonical_target = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("Could not resolve target meeting path: {e}"))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err("Promotion target must live inside your Minutes meetings folder.".to_string());
    }
    let is_md = canonical_target
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
    if !is_md {
        return Err("Promotion target must be a .md meeting file.".to_string());
    }
    Ok(canonical_target)
}

fn load_optional(store: &MeetingDocStore) -> Result<Option<MeetingDoc>, String> {
    match store.load(None) {
        Ok(doc) => Ok(Some(doc)),
        Err(MeetingDocError::NotFound) => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

fn init_in_store(
    store: &MeetingDocStore,
    title: Option<String>,
    session_id: Option<String>,
) -> Result<MeetingDoc, String> {
    let is_default_store = store.store_path() == MeetingDocStore::default_store().store_path();
    let policy = if is_default_store {
        current_live_transcript_init_policy()
    } else {
        TranscriptInitPolicy::default()
    };
    let resolved_session = session_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| policy.bound_live_session_id.clone())
        .or_else(|| is_default_store.then(active_live_session_id).flatten())
        .unwrap_or_else(|| format!("desktop-{}", Utc::now().format("%Y%m%d-%H%M%S")));
    let clean_title = title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    store
        .init_with_transcript_policy(resolved_session, clean_title, &[], policy)
        .map_err(|e| e.to_string())
}

fn push_unique_cards(
    cards: &mut Vec<MemoryPrepCard>,
    seen: &mut HashSet<(bool, String)>,
    batch: Vec<MemoryPrepCard>,
    cap: usize,
) {
    for card in batch {
        if cards.len() >= cap {
            break;
        }
        let key = (card.propose_question, card.text.trim().to_ascii_lowercase());
        if seen.insert(key) {
            cards.push(card);
        }
    }
}

fn normalize_identity_slug(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .replace('_', "-")
}

/// True iff `candidate` (e.g. a calendar attendee name or `Name <email>`)
/// unambiguously refers to the local user configured in `[identity]`.
fn is_self_attendee(candidate: &str, identity: &IdentityConfig) -> bool {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return false;
    }

    let mut self_exact: HashSet<String> = HashSet::new();
    let mut self_slugs: HashSet<String> = HashSet::new();
    let mut add_self = |raw: &str| {
        let t = raw.trim();
        if !t.is_empty() {
            self_exact.insert(t.to_ascii_lowercase());
            self_slugs.insert(normalize_identity_slug(t));
        }
    };
    if let Some(name) = identity.name.as_deref() {
        add_self(name);
    }
    for alias in identity.all_user_aliases() {
        add_self(&alias);
    }
    if self_exact.is_empty() {
        return false;
    }

    // Parse optional "Display Name <email@domain>" shape.
    let (display_part, email_part) = if let Some((before, rest)) = trimmed.split_once('<') {
        let email = rest
            .split_once('>')
            .map(|(addr, _)| addr.trim())
            .filter(|s| !s.is_empty());
        (before.trim().trim_matches('"'), email)
    } else {
        (trimmed, None)
    };

    let matches_token = |tok: &str| -> bool {
        let lower = tok.trim().to_ascii_lowercase();
        !lower.is_empty()
            && (self_exact.contains(&lower)
                || self_slugs.contains(&normalize_identity_slug(&lower)))
    };

    if matches_token(trimmed)
        || matches_token(display_part)
        || email_part.is_some_and(matches_token)
    {
        return true;
    }

    // Match "<alias-first> <identity-last>" (e.g. name="Mat Silverstein",
    // aliases=["Mathieu"] -> calendar attendee "Mathieu Silverstein") without
    // collapsing unrelated people who share only a first or last name.
    if let Some(id_name) = identity.name.as_deref() {
        let id_parts: Vec<&str> = id_name.split_whitespace().collect();
        let cand_parts: Vec<&str> = display_part.split_whitespace().collect();
        if id_parts.len() >= 2 && cand_parts.len() >= 2 {
            let id_last = id_parts[id_parts.len() - 1].to_ascii_lowercase();
            let cand_last = cand_parts[cand_parts.len() - 1].to_ascii_lowercase();
            if id_last == cand_last {
                let cand_first = cand_parts[0].to_ascii_lowercase();
                let id_first = id_parts[0].to_ascii_lowercase();
                if cand_first == id_first {
                    return true;
                }
                if identity.aliases.iter().any(|alias| {
                    let parts: Vec<&str> = alias.split_whitespace().collect();
                    parts.len() == 1 && parts[0].eq_ignore_ascii_case(&cand_first)
                }) {
                    return true;
                }
            }
        }
    }

    false
}

fn prep_in_store(
    store: &MeetingDocStore,
    config: &Config,
    title: Option<String>,
    topic: Option<String>,
    person: Option<String>,
    people: Option<Vec<String>>,
    limit: Option<usize>,
) -> Result<MeetingDocPrepResponse, String> {
    let clean_title = title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let clean_topic = topic
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let from_people_list = people
        .as_ref()
        .is_some_and(|list| list.iter().any(|s| !s.trim().is_empty()));
    let mut clean_people: Vec<String> = Vec::new();
    let mut seen_people: HashSet<String> = HashSet::new();
    if let Some(p) = person
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        if (!from_people_list || !is_self_attendee(&p, &config.identity))
            && seen_people.insert(p.to_ascii_lowercase())
        {
            clean_people.push(p);
        }
    }
    if let Some(list) = people {
        for raw in list {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && !is_self_attendee(trimmed, &config.identity)
                && seen_people.insert(trimmed.to_ascii_lowercase())
            {
                clean_people.push(trimmed.to_string());
                if clean_people.len() >= 6 {
                    break;
                }
            }
        }
    }
    let bounded_limit = limit.unwrap_or(6).clamp(1, 20);

    // Ensure an active unfrozen live doc exists before seeding memory cards so
    // Prep works in one click even after a prior finished call froze the old doc.
    let needs_fresh_doc = match store.load(None) {
        Err(MeetingDocError::NotFound) => true,
        Ok(existing) => existing.frozen,
        Err(err) => return Err(err.to_string()),
    };
    if needs_fresh_doc {
        let auto_title = clean_title.or_else(|| match (&clean_topic, clean_people.first()) {
            (Some(t), Some(p)) => Some(format!("{t} · {p}")),
            (Some(t), None) => Some(t.clone()),
            (None, Some(p)) => Some(format!("Meeting with {p}")),
            (None, None) => Some("Live Meeting Doc".to_string()),
        });
        init_in_store(store, auto_title, None)?;
    }

    let mut cards: Vec<MemoryPrepCard> = Vec::new();
    let mut seen_cards: HashSet<(bool, String)> = HashSet::new();

    if clean_people.is_empty() {
        if from_people_list {
            // Calendar attendees only contained the local user; search by topic
            // alone (if supplied) without dumping global unrelated conflicts.
            if let Some(topic_str) = clean_topic.as_deref() {
                let batch = build_topic_search_prep_cards(config, topic_str, None, bounded_limit)
                    .map_err(|e| e.to_string())?;
                push_unique_cards(&mut cards, &mut seen_cards, batch, bounded_limit);
            }
        } else {
            let batch =
                build_memory_prep_cards(config, clean_topic.as_deref(), None, bounded_limit)
                    .map_err(|e| e.to_string())?;
            push_unique_cards(&mut cards, &mut seen_cards, batch, bounded_limit);
        }
    } else if clean_people.len() == 1 && !from_people_list {
        let batch = build_memory_prep_cards(
            config,
            clean_topic.as_deref(),
            Some(clean_people[0].as_str()),
            bounded_limit,
        )
        .map_err(|e| e.to_string())?;
        push_unique_cards(&mut cards, &mut seen_cards, batch, bounded_limit);
    } else {
        // Multi-attendee / calendar prep: scope every lookup to the named
        // non-self attendees so a call with someone who has no prior history
        // never pulls in unrelated global decision conflicts.
        for attendee in &clean_people {
            if cards.len() >= bounded_limit {
                break;
            }
            let batch =
                build_memory_prep_cards(config, None, Some(attendee.as_str()), bounded_limit)
                    .map_err(|e| e.to_string())?;
            push_unique_cards(&mut cards, &mut seen_cards, batch, bounded_limit);
        }
        // Pass 2 runs topic-only search (never re-scanning conflicts/actions).
        if let Some(topic_str) = clean_topic.as_deref() {
            for attendee in &clean_people {
                let remaining = bounded_limit.saturating_sub(cards.len());
                if remaining == 0 {
                    break;
                }
                let batch = build_topic_search_prep_cards(
                    config,
                    topic_str,
                    Some(attendee.as_str()),
                    remaining,
                )
                .map_err(|e| e.to_string())?;
                push_unique_cards(&mut cards, &mut seen_cards, batch, bounded_limit);
            }
        }
    }

    let prep = store
        .apply_memory_prep(None, &cards)
        .map_err(|e| e.to_string())?;
    Ok(MeetingDocPrepResponse {
        doc: prep.outcome.doc,
        advice_added: prep.advice_added,
        questions_proposed: prep.questions_proposed,
        skipped_duplicates: prep.skipped_duplicates,
        prep_people: clean_people,
    })
}

fn decide_in_store(
    store: &MeetingDocStore,
    section: &str,
    item_id: &str,
    action: &str,
) -> Result<MeetingDoc, String> {
    let section_raw = section.trim().to_ascii_lowercase();
    let decision_action = match action.trim().to_ascii_lowercase().as_str() {
        "accept" => UserDecisionAction::Accept,
        "dismiss" => UserDecisionAction::Dismiss,
        other => {
            return Err(format!(
                "unsupported proposal action '{other}' (expected accept or dismiss)"
            ))
        }
    };
    if section_raw == "advice" {
        if decision_action != UserDecisionAction::Dismiss {
            return Err("advice cards only support dismiss".to_string());
        }
        let outcome = store
            .dismiss_advice(None, item_id.trim())
            .map_err(|e| e.to_string())?;
        return Ok(outcome.doc);
    }
    let section_kind = match section_raw.as_str() {
        "decisions" => SectionKind::Decisions,
        "questions" => SectionKind::Questions,
        other => {
            return Err(format!(
                "unsupported proposal section '{other}' (expected decisions, questions, or advice)"
            ))
        }
    };
    let outcome = store
        .decide_proposal(None, section_kind, item_id.trim(), decision_action)
        .map_err(|e| e.to_string())?;
    Ok(outcome.doc)
}

fn promote_in_store(
    store: &MeetingDocStore,
    config: &Config,
    raw_path: &str,
    dry_run: bool,
) -> Result<MeetingDocPromoteResponse, String> {
    let target = validate_meeting_target_in_dir(raw_path, &config.output_dir)?;
    let promoted = store
        .promote_into_meeting_file(None, &target, dry_run)
        .map_err(|e| e.to_string())?;
    let doc = store.load(None).map_err(|e| e.to_string())?;
    Ok(MeetingDocPromoteResponse {
        doc,
        path: target.to_string_lossy().into_owned(),
        dry_run,
        wrote: promoted.wrote,
        rendered_markdown: promoted.rendered.unwrap_or_default(),
        accepted_decisions: promoted.promoted_decisions,
        accepted_questions: promoted.promoted_questions,
        notes_count: promoted.promoted_notes,
        agenda_count: promoted.promoted_agenda,
        previous_approved_block: promoted.previous_approved_block,
    })
}

fn undo_promote_in_store(
    config: &Config,
    raw_path: &str,
    previous_approved_block: Option<&str>,
) -> Result<bool, String> {
    let target = validate_meeting_target_in_dir(raw_path, &config.output_dir)?;
    MeetingDocStore::undo_promote_in_meeting_file(&target, previous_approved_block)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cmd_meeting_doc_get() -> Result<Option<MeetingDoc>, String> {
    tauri::async_runtime::spawn_blocking(move || load_optional(&MeetingDocStore::default_store()))
        .await
        .map_err(|e| format!("background task failed: {e}"))?
}

#[tauri::command]
pub async fn cmd_meeting_doc_init(
    title: Option<String>,
    session_id: Option<String>,
) -> Result<MeetingDoc, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let store = MeetingDocStore::default_store();
        init_in_store(&store, title, session_id)
    })
    .await
    .map_err(|e| format!("background task failed: {e}"))?
}

#[tauri::command]
pub async fn cmd_meeting_doc_prep(
    title: Option<String>,
    topic: Option<String>,
    person: Option<String>,
    people: Option<Vec<String>>,
    limit: Option<usize>,
) -> Result<MeetingDocPrepResponse, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let config = Config::load();
        prep_in_store(
            &MeetingDocStore::default_store(),
            &config,
            title,
            topic,
            person,
            people,
            limit,
        )
    })
    .await
    .map_err(|e| format!("background task failed: {e}"))?
}

#[tauri::command]
pub fn cmd_meeting_doc_add_note(text: String) -> Result<MeetingDoc, String> {
    let store = MeetingDocStore::default_store();
    let outcome = store
        .append_user_note(None, &text, None)
        .map_err(|e| e.to_string())?;
    Ok(outcome.doc)
}

#[tauri::command]
pub fn cmd_meeting_doc_add_agenda(text: String) -> Result<MeetingDoc, String> {
    let store = MeetingDocStore::default_store();
    let outcome = store
        .add_agenda_item(None, &text)
        .map_err(|e| e.to_string())?;
    Ok(outcome.doc)
}

#[tauri::command]
pub fn cmd_meeting_doc_decide_proposal(
    section: String,
    item_id: String,
    action: String,
) -> Result<MeetingDoc, String> {
    decide_in_store(
        &MeetingDocStore::default_store(),
        &section,
        &item_id,
        &action,
    )
}

fn validate_agent_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 48 {
        return Err("Agent ID must be between 1 and 48 characters.".to_string());
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return Err("Agent ID cannot be empty.".to_string());
    };
    if !first.is_ascii_alphanumeric() {
        return Err("Agent ID must start with a letter or digit.".to_string());
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err(
            "Agent ID may only contain ASCII letters, digits, '.', '_', or '-'.".to_string(),
        );
    }
    Ok(trimmed.to_string())
}

fn agent_has_live_doc_grants(agent_id: &str, allowlist_path: &Path) -> Result<bool, String> {
    for scope in LIVE_DOC_GRANT_SCOPES {
        let ok = events::is_agent_scope_explicitly_allowlisted(agent_id, scope, allowlist_path)
            .map_err(|e| format!("Could not read allowlist: {e}"))?;
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

fn read_agent_grants(allowlist_path: &Path) -> Result<AgentGrantsResponse, String> {
    let mut agents: Vec<AgentGrantStatus> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (id, label) in CURATED_LIVE_DOC_AGENTS {
        seen.insert(id.to_string());
        let allowed = agent_has_live_doc_grants(id, allowlist_path)?;
        agents.push(AgentGrantStatus {
            id: id.to_string(),
            label: label.to_string(),
            allowed,
            custom: false,
        });
    }

    // Surface any additional custom agents that already carry live_doc.* grants.
    if allowlist_path.exists() {
        let raw = std::fs::read_to_string(allowlist_path)
            .map_err(|e| format!("Could not read allowlist: {e}"))?;
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((candidate, scopes_raw)) = trimmed.split_once(':') else {
                continue;
            };
            let id = candidate.trim();
            if id.is_empty() || seen.contains(id) {
                continue;
            }
            let has_any_live_doc = scopes_raw
                .split(',')
                .map(str::trim)
                .any(|s| s.starts_with("live_doc."));
            if has_any_live_doc {
                seen.insert(id.to_string());
                let allowed = agent_has_live_doc_grants(id, allowlist_path)?;
                agents.push(AgentGrantStatus {
                    id: id.to_string(),
                    label: id.to_string(),
                    allowed,
                    custom: true,
                });
            }
        }
    }

    let warnings = events::validate_agents_allowlist(allowlist_path).unwrap_or_default();

    Ok(AgentGrantsResponse {
        allowlist_path: allowlist_path.to_string_lossy().into_owned(),
        agents,
        warnings,
    })
}

fn write_allowlist_atomic(allowlist_path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = allowlist_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create allowlist directory: {e}"))?;
    }
    let tmp_path = allowlist_path.with_extension(format!("allow.tmp.{}", std::process::id()));
    std::fs::write(&tmp_path, contents)
        .map_err(|e| format!("Could not write temporary allowlist: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp_path, allowlist_path)
        .map_err(|e| format!("Could not replace allowlist atomically: {e}"))?;
    Ok(())
}

fn set_agent_grant(
    allowlist_path: &Path,
    raw_agent_id: &str,
    enabled: bool,
) -> Result<AgentGrantsResponse, String> {
    let agent_id = validate_agent_id(raw_agent_id)?;
    let existing = if allowlist_path.exists() {
        std::fs::read_to_string(allowlist_path)
            .map_err(|e| format!("Could not read allowlist: {e}"))?
    } else {
        String::new()
    };

    let mut out_lines: Vec<String> = Vec::new();
    let mut updated_scoped_line = false;

    for raw_line in existing.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out_lines.push(raw_line.to_string());
            continue;
        }
        let Some((candidate, scopes_raw)) = trimmed.split_once(':') else {
            // Preserve bare agent lines (wildcard event permissions) verbatim.
            out_lines.push(raw_line.to_string());
            continue;
        };
        if candidate.trim() != agent_id {
            out_lines.push(raw_line.to_string());
            continue;
        }

        let mut scopes: Vec<String> = scopes_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();

        if enabled {
            if !updated_scoped_line {
                for req in LIVE_DOC_GRANT_SCOPES {
                    if !scopes.iter().any(|s| s == req) {
                        scopes.push(req.to_string());
                    }
                }
                updated_scoped_line = true;
            }
            out_lines.push(format!("{agent_id}: {}", scopes.join(", ")));
        } else {
            scopes.retain(|s| !LIVE_DOC_GRANT_SCOPES.contains(&s.as_str()));
            if !scopes.is_empty() {
                out_lines.push(format!("{agent_id}: {}", scopes.join(", ")));
            }
        }
    }

    if enabled && !updated_scoped_line {
        out_lines.push(format!("{agent_id}: {}", LIVE_DOC_GRANT_SCOPES.join(", ")));
    }

    let rendered = if out_lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", out_lines.join("\n"))
    };
    write_allowlist_atomic(allowlist_path, &rendered)?;
    read_agent_grants(allowlist_path)
}

#[tauri::command]
pub async fn cmd_meeting_doc_promote(
    path: String,
    dry_run: bool,
) -> Result<MeetingDocPromoteResponse, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let config = Config::load();
        promote_in_store(&MeetingDocStore::default_store(), &config, &path, dry_run)
    })
    .await
    .map_err(|e| format!("background task failed: {e}"))?
}

#[tauri::command]
pub async fn cmd_meeting_doc_undo_promote(
    path: String,
    previous_approved_block: Option<String>,
) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let config = Config::load();
        undo_promote_in_store(&config, &path, previous_approved_block.as_deref())
    })
    .await
    .map_err(|e| format!("background task failed: {e}"))?
}

#[tauri::command]
pub fn cmd_meeting_doc_get_agent_grants() -> Result<AgentGrantsResponse, String> {
    read_agent_grants(&events::agents_allowlist_path())
}

#[tauri::command]
pub fn cmd_meeting_doc_set_agent_grant(
    agent: String,
    enabled: bool,
) -> Result<AgentGrantsResponse, String> {
    set_agent_grant(&events::agents_allowlist_path(), &agent, enabled)
}

const AUTOPILOT_MIN_NEW_LINES: usize = 4;
const AUTOPILOT_POLL_SECS: u64 = 5;
const AUTOPILOT_MAX_QUIET_WAIT_SECS: u64 = 45;
const AUTOPILOT_PROBE_CACHE_SECS: u64 = 15;

fn live_transcript_cache() -> &'static Mutex<IncrementalTranscriptCache> {
    static CACHE: OnceLock<Mutex<IncrementalTranscriptCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(IncrementalTranscriptCache::new(24)))
}

fn read_live_transcript_snapshot(limit: usize) -> LiveTranscriptSnapshot {
    let path = pid::live_transcript_jsonl_path();
    let mut cache = live_transcript_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache.refresh(&path, limit)
}

fn empty_live_snapshot(generation: Option<u64>) -> LiveTranscriptSnapshot {
    LiveTranscriptSnapshot {
        generation,
        total_lines: 0,
        max_line: 0,
        active_speakers: Vec::new(),
        tail_lines: Vec::new(),
    }
}

fn scope_snapshot_to_doc(
    snap: LiveTranscriptSnapshot,
    doc: Option<&MeetingDoc>,
    owner: &LiveTranscriptOwner,
) -> LiveTranscriptSnapshot {
    let allowed = match (doc, snap.generation) {
        (Some(doc), Some(gen)) => is_live_transcript_allowed_for_doc(doc, gen, owner),
        (Some(_), None) => false,
        (None, Some(_)) => owner.active,
        (None, None) => false,
    };
    if allowed {
        snap
    } else {
        empty_live_snapshot(snap.generation)
    }
}

fn read_scoped_live_transcript_snapshot(
    store: &MeetingDocStore,
    limit: usize,
) -> (Option<String>, LiveTranscriptSnapshot) {
    let snap = read_live_transcript_snapshot(limit);
    let doc = match store.load(None) {
        Ok(doc) => Some(doc),
        Err(MeetingDocError::NotFound) => None,
        // Fail closed on corrupt or unreadable meeting docs instead of
        // treating them as absent and exposing the raw live transcript.
        Err(_) => return (None, empty_live_snapshot(snap.generation)),
    };
    let doc_session_id = doc.as_ref().map(|d| d.session_id.clone());
    let owner = live_transcript_owner();
    (
        doc_session_id,
        scope_snapshot_to_doc(snap, doc.as_ref(), &owner),
    )
}

#[derive(Debug, Default)]
struct AutopilotInner {
    running: bool,
    worker_alive: bool,
    pass_generation: u64,
    active_pass_gen: Option<u64>,
    transcript_generation: Option<u64>,
    doc_session_id: Option<String>,
    last_processed_line: usize,
    total_runs: u64,
    last_run_at: Option<chrono::DateTime<Utc>>,
    last_run_instant: Option<Instant>,
    last_summary: Option<String>,
    last_error: Option<String>,
    cached_probe: Option<(Instant, StrategistBackendInfo)>,
    active_cancel: Option<CancelToken>,
    lease: Option<AutopilotLease>,
}

impl AutopilotInner {
    /// Reset the line cursor & quiet timer when the live transcript or meeting
    /// doc rolls over to a new meeting, preventing a long previous meeting from
    /// silencing Autopilot on the next shorter meeting.
    fn sync_rollover(
        &mut self,
        doc_session_id: Option<&str>,
        transcript_generation: Option<u64>,
        max_line: usize,
    ) {
        let session_changed =
            doc_session_id.is_some() && self.doc_session_id.as_deref() != doc_session_id;
        let generation_changed =
            transcript_generation.is_some() && self.transcript_generation != transcript_generation;
        let line_rewound = max_line < self.last_processed_line;

        if session_changed || generation_changed || line_rewound {
            self.last_processed_line = 0;
            self.last_run_instant = None;
            if session_changed || generation_changed {
                self.last_run_at = None;
                self.last_summary = None;
                self.last_error = None;
            }
            if let Some(sid) = doc_session_id {
                self.doc_session_id = Some(sid.to_string());
            }
            if transcript_generation.is_some() {
                self.transcript_generation = transcript_generation;
            }
        } else {
            if self.doc_session_id.is_none() {
                if let Some(sid) = doc_session_id {
                    self.doc_session_id = Some(sid.to_string());
                }
            }
            if self.transcript_generation.is_none() && transcript_generation.is_some() {
                self.transcript_generation = transcript_generation;
            }
        }
    }

    fn begin_pass(&mut self, cancel: CancelToken) -> u64 {
        if let Some(prev) = self.active_cancel.replace(cancel) {
            prev.cancel();
        }
        self.pass_generation = self.pass_generation.wrapping_add(1).max(1);
        let my_gen = self.pass_generation;
        self.active_pass_gen = Some(my_gen);
        self.running = true;
        self.last_error = None;
        my_gen
    }

    fn is_current_pass(&self, pass_gen: u64) -> bool {
        self.active_pass_gen == Some(pass_gen)
    }

    fn finish_pass_if_current(&mut self, pass_gen: u64) -> bool {
        if !self.is_current_pass(pass_gen) {
            return false;
        }
        self.running = false;
        self.active_cancel = None;
        self.active_pass_gen = None;
        true
    }
}

/// Failure-isolated desktop state for the Live Autopilot Strategist (RFC 0008 Phase 4).
#[derive(Clone, Default)]
pub struct LiveAutopilotState {
    enabled: Arc<AtomicBool>,
    inner: Arc<Mutex<AutopilotInner>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutopilotStatusResponse {
    pub enabled: bool,
    pub running: bool,
    pub backend_provider: String,
    pub backend_model: String,
    pub backend_available: bool,
    pub backend_detail: String,
    pub last_processed_line: usize,
    pub transcript_lines_available: usize,
    pub total_runs: u64,
    pub last_run_at: Option<String>,
    pub last_summary: Option<String>,
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutopilotSynthesizeResponse {
    pub doc: MeetingDoc,
    pub report: StrategistRunReport,
    pub status: AutopilotStatusResponse,
}

impl LiveAutopilotState {
    fn probe_cached(&self, force: bool) -> StrategistBackendInfo {
        if !force {
            if let Ok(guard) = self.inner.lock() {
                if let Some((checked_at, ref info)) = guard.cached_probe {
                    if checked_at.elapsed() < Duration::from_secs(AUTOPILOT_PROBE_CACHE_SECS) {
                        return info.clone();
                    }
                }
            }
        }
        let info = probe_strategist_backend(&Config::load());
        if let Ok(mut guard) = self.inner.lock() {
            guard.cached_probe = Some((Instant::now(), info.clone()));
        }
        info
    }

    fn cancel_in_flight(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(token) = guard.active_cancel.take() {
                token.cancel();
            }
            guard.active_pass_gen = None;
            guard.running = false;
        }
    }

    fn snapshot(&self, force_probe: bool) -> AutopilotStatusResponse {
        let info = self.probe_cached(force_probe);
        let store = MeetingDocStore::default_store();
        let (doc_session, transcript) = read_scoped_live_transcript_snapshot(&store, 1);
        let enabled_local = self.enabled.load(Ordering::Acquire);
        let external_lease = if enabled_local {
            None
        } else {
            store
                .inspect_autopilot_lease()
                .filter(|lease| lease.pid != std::process::id())
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.sync_rollover(
            doc_session.as_deref(),
            transcript.generation,
            transcript.max_line,
        );
        AutopilotStatusResponse {
            enabled: enabled_local,
            running: guard.running,
            backend_provider: info.provider,
            backend_model: info.model,
            backend_available: info.available,
            backend_detail: info.detail,
            last_processed_line: guard.last_processed_line,
            transcript_lines_available: transcript.total_lines,
            total_runs: guard.total_runs,
            last_run_at: guard.last_run_at.map(|t| t.to_rfc3339()),
            last_summary: guard.last_summary.clone(),
            last_error: guard.last_error.clone(),
            external_owner: external_lease.as_ref().map(|l| l.source.clone()),
            external_pid: external_lease.as_ref().map(|l| l.pid),
        }
    }

    fn execute_pass(&self, require_enabled: bool) -> Result<StrategistRunReport, String> {
        let cancel = CancelToken::new();
        let my_gen = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if require_enabled && !self.enabled.load(Ordering::Acquire) {
                return Err("Live Autopilot paused.".to_string());
            }
            guard.begin_pass(cancel.clone())
        };

        let config = Config::load();
        let store = MeetingDocStore::default_store();
        let transcript_path = pid::live_transcript_jsonl_path();
        let mut pinned_session_id: Option<String> = None;
        let mut pinned_transcript_gen: Option<u64> = None;

        let outcome = (|| -> Result<StrategistRunReport, StrategistError> {
            let backend = resolve_strategist_backend(&config)?;
            let doc = store.load(None)?;
            let session_id = doc.session_id.clone();
            pinned_session_id = Some(session_id.clone());
            let owner = live_transcript_owner();
            let gen_before = transcript_file_generation(&transcript_path)
                .ok_or(StrategistError::NoTranscriptLines)?;
            if !is_live_transcript_allowed_for_doc(&doc, gen_before, &owner) {
                return Err(StrategistError::NoTranscriptLines);
            }
            pinned_transcript_gen = Some(gen_before);
            let lines = read_transcript_lines_from_path(&transcript_path, 0).map_err(|e| {
                StrategistError::BackendFailed(format!("could not read live transcript: {e}"))
            })?;
            let options = StrategistRunOptions {
                session_id: Some(session_id),
                expected_transcript_generation: Some((transcript_path.clone(), gen_before)),
                bind_transcript_generation: true,
                live_source_session_id: owner.session_id.clone(),
                live_source_active: Some(owner.active),
                ..Default::default()
            };
            let inner_ref = &self.inner;
            run_strategist_pass_with_commit_guard(
                &store,
                &config,
                backend.as_ref(),
                &lines,
                &options,
                &cancel,
                move || {
                    let guard = inner_ref.lock().ok()?;
                    guard.is_current_pass(my_gen).then_some(guard)
                },
            )
        })();

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let is_owner = guard.finish_pass_if_current(my_gen);
        match outcome {
            Ok(report) => {
                if is_owner {
                    guard.sync_rollover(
                        pinned_session_id.as_deref(),
                        pinned_transcript_gen,
                        report.max_line_seen,
                    );
                    guard.last_processed_line = report.max_line_seen;
                    guard.total_runs += 1;
                    guard.last_run_at = Some(Utc::now());
                    guard.last_run_instant = Some(Instant::now());
                    guard.last_summary = Some(report.concise_summary());
                    guard.last_error = None;
                    guard.cached_probe = Some((
                        Instant::now(),
                        StrategistBackendInfo {
                            provider: report.backend_provider.clone(),
                            model: report.backend_model.clone(),
                            available: true,
                            detail: format!(
                                "Local {} ({})",
                                report.backend_provider, report.backend_model
                            ),
                        },
                    ));
                }
                Ok(report)
            }
            Err(StrategistError::Cancelled) => Err("Live Autopilot pass cancelled.".to_string()),
            Err(StrategistError::TranscriptRolledOver) => {
                Err("Live transcript moved to a new meeting.".to_string())
            }
            Err(err) => {
                let msg = err.to_string();
                if is_owner {
                    guard.last_error = Some(msg.clone());
                }
                Err(msg)
            }
        }
    }

    fn set_enabled(&self, enabled: bool) -> AutopilotStatusResponse {
        if !enabled {
            self.enabled.store(false, Ordering::Release);
            self.cancel_in_flight();
            if let Ok(mut guard) = self.inner.lock() {
                guard.lease = None;
            }
            return self.snapshot(false);
        }

        let store = MeetingDocStore::default_store();
        let doc_session = store.load(None).ok().map(|d| d.session_id);
        let needs_lease = self.inner.lock().map(|g| g.lease.is_none()).unwrap_or(true);
        if needs_lease {
            match store.try_acquire_autopilot_lease("desktop", doc_session.as_deref()) {
                Ok(lease) => {
                    if let Ok(mut guard) = self.inner.lock() {
                        guard.lease = Some(lease);
                        guard.last_error = None;
                    }
                }
                Err(err) => {
                    self.enabled.store(false, Ordering::Release);
                    if let Ok(mut guard) = self.inner.lock() {
                        guard.last_error = Some(err.to_string());
                    }
                    return self.snapshot(false);
                }
            }
        }

        self.enabled.store(true, Ordering::Release);
        let should_spawn = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.worker_alive {
                false
            } else {
                guard.worker_alive = true;
                guard.last_error = None;
                true
            }
        };

        if should_spawn {
            let worker_state = self.clone();
            let _ = std::thread::Builder::new()
                .name("minutes-live-autopilot".to_string())
                .spawn(move || worker_state.run_background_loop());
        }

        self.snapshot(true)
    }

    fn run_background_loop(self) {
        let store = MeetingDocStore::default_store();
        while self.enabled.load(Ordering::Acquire) {
            let should_trigger = match store.load(None) {
                Ok(doc) if doc.frozen => {
                    self.enabled.store(false, Ordering::Release);
                    if let Ok(mut guard) = self.inner.lock() {
                        guard.last_summary = Some("Meeting doc frozen · Autopilot paused".into());
                    }
                    break;
                }
                Ok(doc) => {
                    let (_, transcript) = read_scoped_live_transcript_snapshot(&store, 1);
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.sync_rollover(
                        Some(doc.session_id.as_str()),
                        transcript.generation,
                        transcript.max_line,
                    );
                    if guard.running {
                        false
                    } else {
                        let new_lines = transcript
                            .max_line
                            .saturating_sub(guard.last_processed_line);
                        let quiet_elapsed = guard
                            .last_run_instant
                            .map(|t| {
                                t.elapsed() >= Duration::from_secs(AUTOPILOT_MAX_QUIET_WAIT_SECS)
                            })
                            .unwrap_or(true);
                        new_lines >= AUTOPILOT_MIN_NEW_LINES || (new_lines > 0 && quiet_elapsed)
                    }
                }
                Err(_) => false,
            };

            if should_trigger && self.enabled.load(Ordering::Acquire) {
                let _ = self.execute_pass(true);
            }

            let mut remaining = Duration::from_secs(AUTOPILOT_POLL_SECS);
            let slice = Duration::from_millis(200);
            while !remaining.is_zero() && self.enabled.load(Ordering::Acquire) {
                let nap = remaining.min(slice);
                std::thread::sleep(nap);
                remaining = remaining.saturating_sub(nap);
            }
        }

        if let Ok(mut guard) = self.inner.lock() {
            guard.worker_alive = false;
            if !self.enabled.load(Ordering::Acquire) {
                guard.lease = None;
            }
        }
    }
}

#[tauri::command]
pub async fn cmd_meeting_doc_autopilot_status(
    state: tauri::State<'_, LiveAutopilotState>,
    force_probe: Option<bool>,
) -> Result<AutopilotStatusResponse, String> {
    let state = state.inner().clone();
    let force = force_probe.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || state.snapshot(force))
        .await
        .map_err(|e| format!("Autopilot status task failed: {e}"))
}

#[tauri::command]
pub async fn cmd_meeting_doc_autopilot_set(
    state: tauri::State<'_, LiveAutopilotState>,
    enabled: bool,
) -> Result<AutopilotStatusResponse, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || state.set_enabled(enabled))
        .await
        .map_err(|e| format!("Autopilot toggle failed: {e}"))
}

#[tauri::command]
pub async fn cmd_meeting_doc_synthesize_now(
    state: tauri::State<'_, LiveAutopilotState>,
) -> Result<AutopilotSynthesizeResponse, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let report = state.execute_pass(false)?;
        let doc = report.doc.clone();
        let status = state.snapshot(false);
        Ok(AutopilotSynthesizeResponse {
            doc,
            report,
            status,
        })
    })
    .await
    .map_err(|e| format!("Synthesize task failed: {e}"))?
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveFeedLine {
    pub line: usize,
    pub offset_ms: u64,
    pub speaker: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveFeedResponse {
    pub doc_session_id: Option<String>,
    pub lines: Vec<LiveFeedLine>,
    pub total_lines: usize,
    pub enrolled_voice_count: usize,
    pub active_speakers: Vec<LiveSpeakerSummary>,
}

#[cfg(test)]
fn build_live_feed_response(
    all: Vec<minutes_core::live_strategist::StrategistUtterance>,
    cap: usize,
    enrolled_voice_count: usize,
) -> LiveFeedResponse {
    let total_lines = all.len();
    let active_speakers = minutes_core::live_strategist::summarize_named_speakers(&all);
    let start = total_lines.saturating_sub(cap);
    let lines = all
        .into_iter()
        .skip(start)
        .map(|u| LiveFeedLine {
            line: u.line,
            offset_ms: u.offset_ms,
            speaker: u.speaker,
            text: u.text,
        })
        .collect();
    LiveFeedResponse {
        doc_session_id: None,
        lines,
        total_lines,
        enrolled_voice_count,
        active_speakers,
    }
}

#[tauri::command]
pub async fn cmd_meeting_doc_live_feed(limit: Option<usize>) -> Result<LiveFeedResponse, String> {
    let cap = limit.unwrap_or(8).clamp(1, 24);
    tauri::async_runtime::spawn_blocking(move || {
        let config = Config::load();
        let enrolled_voice_count = minutes_core::voice::count_active_profiles_for_config(&config);
        let store = MeetingDocStore::default_store();
        let (doc_session_id, snap) = read_scoped_live_transcript_snapshot(&store, cap);
        let lines = snap
            .tail_lines
            .into_iter()
            .map(|u| LiveFeedLine {
                line: u.line,
                offset_ms: u.offset_ms,
                speaker: u.speaker,
                text: u.text,
            })
            .collect();
        Ok(LiveFeedResponse {
            doc_session_id,
            lines,
            total_lines: snap.total_lines,
            enrolled_voice_count,
            active_speakers: snap.active_speakers,
        })
    })
    .await
    .map_err(|e| format!("Live feed task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use minutes_core::meeting_doc::{AgentSectionWrite, Citation, CitationSourceKind};

    fn test_store(dir: &Path) -> MeetingDocStore {
        let allow = dir.join("agents.allow");
        std::fs::write(
            &allow,
            "claude: live_doc.outline, live_doc.advice, live_doc.questions, live_doc.decisions\n",
        )
        .unwrap();
        MeetingDocStore::in_dir(dir.join("live-doc"), allow, None)
    }

    #[test]
    fn desktop_meeting_doc_lifecycle_enforces_privacy_and_directory_bounds() {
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
            "---\ntitle: Secret Comp\ntype: meeting\ndate: 2026-04-03T10:00:00Z\nduration: 20m\nsensitivity: restricted\naction_items:\n  - assignee: Sarah\n    task: SECRET_RESTRICTED_TASK\n    status: open\n---\n\nSECRET_RESTRICTED_BODY about pricing.\n",
        )
        .unwrap();

        let target_meeting = meetings_dir.join("2026-04-10-followup.md");
        std::fs::write(
            &target_meeting,
            "---\ntitle: Pricing Followup\ntype: meeting\ndate: 2026-04-10T10:00:00Z\nduration: 15m\n---\n\n## Transcript\n\n[Mat 0:00] Annual billing looks good.\n",
        )
        .unwrap();

        let outside_file = dir.path().join("outside.md");
        std::fs::write(&outside_file, "# Outside\n").unwrap();

        let store = test_store(dir.path());
        let config = Config {
            output_dir: meetings_dir.clone(),
            ..Default::default()
        };

        assert!(load_optional(&store).unwrap().is_none());

        // Prep auto-initializes and excludes restricted meetings.
        let prep = prep_in_store(
            &store,
            &config,
            None,
            Some("pricing".into()),
            Some("Sarah".into()),
            None,
            Some(6),
        )
        .unwrap();
        assert!(prep.advice_added >= 1);
        let advice_text = prep
            .doc
            .advice
            .cards
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(advice_text.contains("Send annual order form"));
        assert!(!advice_text.contains("SECRET_RESTRICTED"));

        // Add user note + agenda + agent proposal, then accept the decision.
        store
            .append_user_note(None, "Offer 15% annual prepay", None)
            .unwrap();
        store
            .add_agenda_item(None, "Confirm SOC2 renewal date")
            .unwrap();
        store
            .apply_agent_write(AgentSectionWrite {
                session_id: None,
                section: SectionKind::Decisions,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "Lock $49/seat annual enterprise pricing".into(),
                citations: vec![Citation {
                    event_id: "line-1".into(),
                    source_kind: CitationSourceKind::TranscriptFinal,
                }],
                ttl_secs: None,
            })
            .unwrap();
        let after_accept = decide_in_store(&store, "decisions", "d1", "accept").unwrap();
        assert_eq!(after_accept.accepted_decisions().len(), 1);

        // Promotion refuses files outside meetings_dir.
        let outside_err =
            promote_in_store(&store, &config, &outside_file.to_string_lossy(), false).unwrap_err();
        assert!(outside_err.contains("meetings folder"));

        // Dry-run previews without modifying target.
        let before = std::fs::read_to_string(&target_meeting).unwrap();
        let preview =
            promote_in_store(&store, &config, &target_meeting.to_string_lossy(), true).unwrap();
        assert!(preview.dry_run);
        assert_eq!(preview.accepted_decisions, 1);
        assert!(preview
            .rendered_markdown
            .contains("Lock $49/seat annual enterprise pricing"));
        assert!(!preview.rendered_markdown.contains("Send annual order form"));
        assert_eq!(std::fs::read_to_string(&target_meeting).unwrap(), before);

        // Real promote merges idempotently and preserves transcript.
        let first =
            promote_in_store(&store, &config, &target_meeting.to_string_lossy(), false).unwrap();
        assert!(first.wrote);
        let second =
            promote_in_store(&store, &config, &target_meeting.to_string_lossy(), false).unwrap();
        assert!(second.wrote);
        let merged = std::fs::read_to_string(&target_meeting).unwrap();
        assert_eq!(merged.matches("<!-- minutes:approved-doc:start").count(), 1);
        assert!(merged.contains("[Mat 0:00] Annual billing looks good."));
        assert!(merged.contains("Offer 15% annual prepay"));
        assert!(merged.contains("Lock $49/seat annual enterprise pricing"));
        assert!(!merged.contains("Send annual order form"));
    }

    #[test]
    fn desktop_meeting_doc_prep_deduplicates_multi_attendee_calendar_cards() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        std::fs::create_dir_all(&meetings_dir).unwrap();

        std::fs::write(
            meetings_dir.join("2026-04-01-alex-sync.md"),
            "---\ntitle: Q3 Kickoff\ntype: meeting\ndate: 2026-04-01T10:00:00Z\nduration: 20m\naction_items:\n  - assignee: Alex\n    task: Share Q3 seat sensitivity sheet\n    status: open\n---\n\nKickoff prep with Alex.\n",
        )
        .unwrap();
        std::fs::write(
            meetings_dir.join("2026-04-02-maya-sync.md"),
            "---\ntitle: Security Review\ntype: meeting\ndate: 2026-04-02T14:00:00Z\nduration: 25m\naction_items:\n  - assignee: Maya\n    task: Confirm EU SOC2 timeline\n    status: open\n---\n\nSecurity review with Maya.\n",
        )
        .unwrap();
        std::fs::write(
            meetings_dir.join("2026-04-03-restricted-maya.md"),
            "---\ntitle: Private HR\ntype: meeting\ndate: 2026-04-03T15:00:00Z\nduration: 10m\nsensitivity: restricted\naction_items:\n  - assignee: Maya\n    task: SECRET_MAYA_ITEM\n    status: open\n---\n\nSECRET_MAYA_BODY\n",
        )
        .unwrap();

        let store = test_store(dir.path());
        let config = Config {
            output_dir: meetings_dir,
            ..Default::default()
        };

        let prep = prep_in_store(
            &store,
            &config,
            Some("Q3 Pricing & Security Sync".into()),
            Some("Q3 Pricing & Security Sync".into()),
            None,
            Some(vec!["Alex".into(), "Maya".into(), "alex".into()]),
            Some(8),
        )
        .unwrap();

        assert_eq!(
            prep.doc.title.as_deref(),
            Some("Q3 Pricing & Security Sync")
        );
        let combined = prep
            .doc
            .advice
            .cards
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(combined.contains("Share Q3 seat sensitivity sheet"));
        assert!(combined.contains("Confirm EU SOC2 timeline"));
        assert!(!combined.contains("SECRET_MAYA"));
    }

    #[test]
    fn desktop_agent_allowlist_toggle_preserves_comments_and_other_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let allow_path = dir.path().join("agents.allow");
        std::fs::write(
            &allow_path,
            "# User comments stay intact\nclaude: transcript_marker\ncustom-bot: live_doc.outline, live_doc.advice, live_doc.questions, live_doc.decisions\n",
        )
        .unwrap();

        let initial = read_agent_grants(&allow_path).unwrap();
        assert_eq!(initial.agents.len(), CURATED_LIVE_DOC_AGENTS.len() + 1);
        for id in [
            "claude",
            "codex",
            "antigravity",
            "gemini",
            "opencode",
            "eve",
        ] {
            assert!(
                initial.agents.iter().any(|a| a.id == id && !a.custom),
                "expected curated agent {id} in grants list"
            );
        }
        assert!(
            !initial
                .agents
                .iter()
                .find(|a| a.id == "claude")
                .unwrap()
                .allowed
        );
        assert!(
            initial
                .agents
                .iter()
                .find(|a| a.id == "custom-bot")
                .unwrap()
                .allowed
        );

        // Reject invalid / injection agent IDs.
        assert!(set_agent_grant(&allow_path, "eve\nmalicious: *", true).is_err());
        assert!(set_agent_grant(&allow_path, "bad:colon", true).is_err());

        // Enable claude and eve -> preserves comment + transcript_marker.
        let after_enable = set_agent_grant(&allow_path, "claude", true).unwrap();
        assert!(
            after_enable
                .agents
                .iter()
                .find(|a| a.id == "claude")
                .unwrap()
                .allowed
        );
        let after_eve = set_agent_grant(&allow_path, "eve", true).unwrap();
        assert!(
            after_eve
                .agents
                .iter()
                .find(|a| a.id == "eve")
                .unwrap()
                .allowed
        );

        let raw = std::fs::read_to_string(&allow_path).unwrap();
        assert!(raw.contains("# User comments stay intact"));
        assert!(raw.contains("transcript_marker"));
        assert!(raw.contains(
            "eve: live_doc.outline, live_doc.advice, live_doc.questions, live_doc.decisions"
        ));

        // Disable claude -> removes only live_doc.* scopes, preserves transcript_marker.
        let after_disable = set_agent_grant(&allow_path, "claude", false).unwrap();
        assert!(
            !after_disable
                .agents
                .iter()
                .find(|a| a.id == "claude")
                .unwrap()
                .allowed
        );
        let raw_after = std::fs::read_to_string(&allow_path).unwrap();
        assert!(raw_after.contains("claude: transcript_marker"));
        assert!(!raw_after.contains("claude: transcript_marker, live_doc."));

        // Disable eve -> removes eve line cleanly since it had no other scopes.
        let after_eve_off = set_agent_grant(&allow_path, "eve", false).unwrap();
        assert!(
            !after_eve_off
                .agents
                .iter()
                .find(|a| a.id == "eve")
                .unwrap()
                .allowed
        );
        let raw_final = std::fs::read_to_string(&allow_path).unwrap();
        assert!(!raw_final.contains("eve:"));
    }

    #[test]
    fn live_feed_response_summarizes_active_speakers_across_full_transcript() {
        use minutes_core::live_strategist::StrategistUtterance;
        let utterances = vec![
            StrategistUtterance {
                line: 1,
                offset_ms: 1_000,
                text: "Kickoff".into(),
                speaker: Some("Mat Silverstein".into()),
            },
            StrategistUtterance {
                line: 2,
                offset_ms: 4_000,
                text: "Generic tag".into(),
                speaker: Some("SPEAKER_0".into()),
            },
            StrategistUtterance {
                line: 3,
                offset_ms: 9_000,
                text: "Timeline update".into(),
                speaker: Some("Alex Rivera".into()),
            },
            StrategistUtterance {
                line: 4,
                offset_ms: 14_000,
                text: "Agreed".into(),
                speaker: Some("Mat Silverstein".into()),
            },
        ];

        // Cap visible lines to 2 while still summarizing speakers across all 4 lines.
        let feed = build_live_feed_response(utterances, 2, 2);
        assert_eq!(feed.total_lines, 4);
        assert_eq!(feed.lines.len(), 2);
        assert_eq!(feed.lines[0].line, 3);
        assert_eq!(feed.active_speakers.len(), 2);
        assert_eq!(feed.active_speakers[0].name, "Mat Silverstein");
        assert_eq!(feed.active_speakers[0].line_count, 2);
        assert_eq!(feed.active_speakers[1].name, "Alex Rivera");
        assert_eq!(feed.active_speakers[1].line_count, 1);
    }

    #[test]
    fn autopilot_cursor_resets_on_transcript_rollover_and_pass_gen_protects_replacement() {
        let mut inner = AutopilotInner::default();
        inner.sync_rollover(Some("meeting-a"), Some(1001), 200);
        inner.last_processed_line = 200;
        inner.last_run_instant = Some(Instant::now());

        // Meeting B starts at line 5 with a new transcript generation -> cursor must reset!
        inner.sync_rollover(Some("meeting-b"), Some(2002), 5);
        assert_eq!(inner.last_processed_line, 0);
        assert!(inner.last_run_instant.is_none());
        assert_eq!(inner.transcript_generation, Some(2002));

        // Pass A starts, then Pass B replaces and cancels Pass A.
        let cancel_a = CancelToken::new();
        let gen_a = inner.begin_pass(cancel_a.clone());
        let cancel_b = CancelToken::new();
        let gen_b = inner.begin_pass(cancel_b.clone());
        assert!(cancel_a.is_cancelled());
        assert!(!cancel_b.is_cancelled());

        // Pass A finishing late must NOT clear Pass B's running flag or cancel token!
        assert!(!inner.finish_pass_if_current(gen_a));
        assert!(inner.running);
        assert!(inner.active_cancel.is_some());

        // Pass B finishing cleanly clears state.
        assert!(inner.finish_pass_if_current(gen_b));
        assert!(!inner.running);
        assert!(inner.active_cancel.is_none());

        // `scope_snapshot_to_doc` must hide excluded or mismatched generations
        // from the live feed so another meeting's transcript never renders.
        let doc = MeetingDoc {
            excluded_transcript_generation: Some(1001),
            ..MeetingDoc::new("meeting-b", Some("Meeting B".into())).unwrap()
        };
        let raw_snap = LiveTranscriptSnapshot {
            generation: Some(1001),
            total_lines: 3,
            max_line: 3,
            active_speakers: vec![LiveSpeakerSummary {
                name: "Alice".into(),
                line_count: 3,
                last_line: 3,
            }],
            tail_lines: vec![minutes_core::live_strategist::StrategistUtterance {
                line: 1,
                offset_ms: 1000,
                text: "Secret from Meeting A".into(),
                speaker: Some("Alice".into()),
            }],
        };
        let owner_idle = LiveTranscriptOwner {
            active: false,
            session_id: None,
        };
        let scoped = scope_snapshot_to_doc(raw_snap.clone(), Some(&doc), &owner_idle);
        assert_eq!(scoped.total_lines, 0);
        assert!(scoped.tail_lines.is_empty());
        assert!(scoped.active_speakers.is_empty());

        let owner_active = LiveTranscriptOwner {
            active: true,
            session_id: Some("meeting-b".into()),
        };
        let mut live_snap = raw_snap;
        live_snap.generation = Some(2002);
        let scoped_live = scope_snapshot_to_doc(live_snap, Some(&doc), &owner_active);
        assert_eq!(scoped_live.total_lines, 3);
        assert_eq!(scoped_live.tail_lines.len(), 1);
    }

    #[test]
    fn prep_with_unknown_person_seeds_nothing_and_advice_dismiss_and_undo_promote_work() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        std::fs::create_dir_all(&meetings_dir).unwrap();

        // Create two meetings involving Bob (NOT Jerry) with a real decision conflict.
        std::fs::write(
            meetings_dir.join("2026-04-01-bob-1.md"),
            "---\ntitle: Pricing Sync\ntype: meeting\ndate: 2026-04-01T10:00:00Z\nduration: 20m\nattendees:\n  - Bob\ndecisions:\n  - text: \"Keep Starter plan free forever\"\n    topic: pricing\n---\n\nPricing discussion with Bob.\n",
        )
        .unwrap();
        std::fs::write(
            meetings_dir.join("2026-04-05-bob-2.md"),
            "---\ntitle: Pricing Sync\ntype: meeting\ndate: 2026-04-05T10:00:00Z\nduration: 20m\nattendees:\n  - Bob\ndecisions:\n  - text: \"Charge $29 monthly for Starter plan\"\n    topic: pricing\n---\n\nPricing change with Bob.\n",
        )
        .unwrap();

        let store = test_store(dir.path());
        let config = Config {
            output_dir: meetings_dir.clone(),
            ..Default::default()
        };

        // Prepping for Jerry (who has zero history) even with a matching topic
        // must NOT leak Bob's unrelated pricing conflict!
        let jerry_prep = prep_in_store(
            &store,
            &config,
            Some("Pricing Sync with Jerry".into()),
            Some("pricing".into()),
            None,
            Some(vec!["Jerry".into()]),
            Some(6),
        )
        .unwrap();
        assert_eq!(jerry_prep.advice_added, 0);
        assert_eq!(jerry_prep.questions_proposed, 0);
        assert!(jerry_prep.doc.advice.cards.is_empty());

        // Prepping for Bob DOES seed the conflict, and dismissing the advice card works.
        let bob_prep = prep_in_store(
            &store,
            &config,
            None,
            None,
            Some("Bob".into()),
            None,
            Some(6),
        )
        .unwrap();
        assert!(bob_prep.advice_added >= 1);
        let card_id = bob_prep.doc.advice.cards[0].id.clone();
        let after_dismiss = decide_in_store(&store, "advice", &card_id, "dismiss").unwrap();
        assert!(after_dismiss.advice.cards.iter().all(|c| c.id != card_id));

        // Promote + Undo Promote round-trip via desktop helpers.
        store.append_user_note(None, "Check renewal", None).unwrap();
        let target = meetings_dir.join("2026-04-05-bob-2.md");
        let original = std::fs::read_to_string(&target).unwrap();
        let promoted = promote_in_store(&store, &config, &target.to_string_lossy(), false).unwrap();
        assert!(promoted.wrote);
        assert!(promoted.previous_approved_block.is_none());
        assert!(std::fs::read_to_string(&target)
            .unwrap()
            .contains("Check renewal"));

        let undone = undo_promote_in_store(
            &config,
            &target.to_string_lossy(),
            promoted.previous_approved_block.as_deref(),
        )
        .unwrap();
        assert!(undone);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), original);

        // Agent allowlist warnings surface typos with nearest-match suggestion.
        let typo_allow = dir.path().join("typo.allow");
        std::fs::write(&typo_allow, "claude: live_doc.decision\n").unwrap();
        let grants = read_agent_grants(&typo_allow).unwrap();
        assert_eq!(grants.warnings.len(), 1);
        assert_eq!(grants.warnings[0].scope, "live_doc.decision");
        assert_eq!(
            grants.warnings[0].suggestion.as_deref(),
            Some("live_doc.decisions")
        );
    }

    #[test]
    fn prep_starts_fresh_doc_when_previous_doc_is_frozen() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        std::fs::create_dir_all(&meetings_dir).unwrap();
        std::fs::write(
            meetings_dir.join("2026-12-01-origin.md"),
            "---\ntitle: Origin Ventures Intro\ntype: meeting\ndate: 2026-12-01T10:00:00Z\nduration: 30m\nattendees:\n  - Brent Hill\n---\n\nDiscussed Origin Ventures seed thesis.\n",
        )
        .unwrap();

        let store = test_store(dir.path());
        init_in_store(
            &store,
            Some("Jerry Fetta: Review".into()),
            Some("old-call".into()),
        )
        .unwrap();
        store.freeze(None).unwrap();
        assert!(store.load(None).unwrap().frozen);

        let config = Config {
            output_dir: meetings_dir,
            ..Default::default()
        };

        let prep = prep_in_store(
            &store,
            &config,
            Some("X1 x Origin Ventures".into()),
            Some("Origin Ventures".into()),
            Some("Brent Hill".into()),
            Some(vec!["Brent Hill".into()]),
            Some(6),
        )
        .expect("prepping over a frozen doc must start a fresh unfrozen doc");

        assert!(!prep.doc.frozen);
        assert_eq!(prep.doc.title.as_deref(), Some("X1 x Origin Ventures"));
        assert_eq!(prep.advice_added, 1);
        assert_eq!(prep.prep_people, vec!["Brent Hill".to_string()]);
    }

    #[test]
    fn prep_filters_self_identity_from_calendar_attendees_and_avoids_self_corpus_scan() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        std::fs::create_dir_all(&meetings_dir).unwrap();

        // Two unrelated meetings involving the user (Mat/Mathieu) with a conflict.
        std::fs::write(
            meetings_dir.join("2026-11-01-mat-1.md"),
            "---\ntitle: Internal Pricing\ntype: meeting\ndate: 2026-11-01T10:00:00Z\nduration: 20m\nattendees:\n  - Mathieu Silverstein\ndecisions:\n  - text: \"Price X1 at $99/month\"\n    topic: pricing\n---\n\nInternal pricing note.\n",
        )
        .unwrap();
        std::fs::write(
            meetings_dir.join("2026-11-10-mat-2.md"),
            "---\ntitle: Internal Pricing 2\ntype: meeting\ndate: 2026-11-10T10:00:00Z\nduration: 20m\nattendees:\n  - Mathieu Silverstein\ndecisions:\n  - text: \"Price X1 at $49/month\"\n    topic: pricing\n---\n\nRevised pricing note.\n",
        )
        .unwrap();
        std::fs::write(
            meetings_dir.join("2026-12-01-origin.md"),
            "---\ntitle: Origin Ventures Follow-up\ntype: meeting\ndate: 2026-12-01T10:00:00Z\nduration: 25m\nattendees:\n  - Mathieu Silverstein\n  - Brent Hill\n---\n\nOrigin Ventures wants a follow-up demo.\n",
        )
        .unwrap();

        let store = test_store(dir.path());
        let mut config = Config {
            output_dir: meetings_dir,
            ..Default::default()
        };
        config.identity = IdentityConfig {
            name: Some("Mat Silverstein".into()),
            email: Some("mat@x1.com".into()),
            emails: vec!["mathieu@x1.com".into()],
            aliases: vec!["Mathieu".into()],
        };

        assert!(is_self_attendee("Mat Silverstein", &config.identity));
        assert!(is_self_attendee("Mathieu Silverstein", &config.identity));
        assert!(is_self_attendee(
            "Mathieu Silverstein <mat@x1.com>",
            &config.identity
        ));
        assert!(!is_self_attendee("Jane Silverstein", &config.identity));
        assert!(!is_self_attendee("Mathieu Dupont", &config.identity));
        assert!(!is_self_attendee("Brent Hill", &config.identity));

        // Calendar event where organizer (self) is first, followed by external attendee.
        let prep = prep_in_store(
            &store,
            &config,
            Some("X1 x Origin Ventures".into()),
            Some("Origin Ventures".into()),
            Some("Mathieu Silverstein".into()),
            Some(vec!["Mathieu Silverstein".into(), "Brent Hill".into()]),
            Some(6),
        )
        .unwrap();
        assert_eq!(prep.prep_people, vec!["Brent Hill".to_string()]);
        assert_eq!(
            prep.questions_proposed, 0,
            "self-only pricing conflict must not bleed into external attendee prep"
        );
        assert_eq!(prep.advice_added, 1);
        assert!(prep.doc.advice.cards[0].text.contains("Origin Ventures"));

        // Calendar event where ONLY self appears in attendees: falls back to topic search only.
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = test_store(dir2.path());
        let self_only = prep_in_store(
            &store2,
            &config,
            Some("X1 x Origin Ventures".into()),
            Some("Origin Ventures".into()),
            Some("Mathieu Silverstein".into()),
            Some(vec!["Mathieu Silverstein".into()]),
            Some(6),
        )
        .unwrap();
        assert!(self_only.prep_people.is_empty());
        assert_eq!(self_only.questions_proposed, 0);
        assert_eq!(self_only.advice_added, 1);
        assert!(self_only.doc.advice.cards[0]
            .text
            .contains("Origin Ventures"));
    }
}
