//! Desktop Tauri commands for the Live Meeting Doc ("Living War Room").
//!
//! All storage, allowlist enforcement, policy-safe local-memory prep, and
//! idempotent human-approved promotion live in `minutes_core::meeting_doc`.
//! This module only binds the desktop UI to those invariants and constrains
//! promotion targets to the configured meetings directory.

use chrono::Utc;
use minutes_core::meeting_doc::{
    build_memory_prep_cards, MeetingDoc, MeetingDocError, MeetingDocStore, MemoryPrepCard,
    SectionKind, UserDecisionAction,
};
use minutes_core::Config;
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingDocPrepResponse {
    pub doc: MeetingDoc,
    pub advice_added: usize,
    pub questions_proposed: usize,
    pub skipped_duplicates: usize,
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
}

fn active_live_session_id() -> Option<String> {
    minutes_core::live_transcript::session_status()
        .session_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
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
    let resolved_session = session_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(active_live_session_id)
        .unwrap_or_else(|| format!("desktop-{}", Utc::now().format("%Y%m%d-%H%M%S")));
    let clean_title = title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    store
        .init(resolved_session, clean_title, &[])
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
    let mut clean_people: Vec<String> = Vec::new();
    let mut seen_people: HashSet<String> = HashSet::new();
    if let Some(p) = person
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        if seen_people.insert(p.to_ascii_lowercase()) {
            clean_people.push(p);
        }
    }
    let from_people_list = people
        .as_ref()
        .is_some_and(|list| list.iter().any(|s| !s.trim().is_empty()));
    if let Some(list) = people {
        for raw in list {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen_people.insert(trimmed.to_ascii_lowercase()) {
                clean_people.push(trimmed.to_string());
                if clean_people.len() >= 6 {
                    break;
                }
            }
        }
    }
    let bounded_limit = limit.unwrap_or(6).clamp(1, 20);

    // Ensure a live doc exists before seeding memory cards so Prep works in one click.
    if matches!(store.load(None), Err(MeetingDocError::NotFound)) {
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
        let batch = build_memory_prep_cards(config, clean_topic.as_deref(), None, bounded_limit)
            .map_err(|e| e.to_string())?;
        push_unique_cards(&mut cards, &mut seen_cards, batch, bounded_limit);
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
        // Multi-attendee / calendar prep: pull topic-scoped context first, then
        // per-attendee open commitments & conflicts across past meetings.
        if let Some(topic_str) = clean_topic.as_deref() {
            let topic_batch = build_memory_prep_cards(config, Some(topic_str), None, bounded_limit)
                .map_err(|e| e.to_string())?;
            push_unique_cards(&mut cards, &mut seen_cards, topic_batch, bounded_limit);
        }
        for attendee in &clean_people {
            if cards.len() >= bounded_limit {
                break;
            }
            let batch =
                build_memory_prep_cards(config, None, Some(attendee.as_str()), bounded_limit)
                    .map_err(|e| e.to_string())?;
            push_unique_cards(&mut cards, &mut seen_cards, batch, bounded_limit);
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
    })
}

fn decide_in_store(
    store: &MeetingDocStore,
    section: &str,
    item_id: &str,
    action: &str,
) -> Result<MeetingDoc, String> {
    let section_kind = match section.trim().to_ascii_lowercase().as_str() {
        "decisions" => SectionKind::Decisions,
        "questions" => SectionKind::Questions,
        other => {
            return Err(format!(
                "unsupported proposal section '{other}' (expected decisions or questions)"
            ))
        }
    };
    let decision_action = match action.trim().to_ascii_lowercase().as_str() {
        "accept" => UserDecisionAction::Accept,
        "dismiss" => UserDecisionAction::Dismiss,
        other => {
            return Err(format!(
                "unsupported proposal action '{other}' (expected accept or dismiss)"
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
    })
}

#[tauri::command]
pub fn cmd_meeting_doc_get() -> Result<Option<MeetingDoc>, String> {
    load_optional(&MeetingDocStore::default_store())
}

#[tauri::command]
pub fn cmd_meeting_doc_init(
    title: Option<String>,
    session_id: Option<String>,
) -> Result<MeetingDoc, String> {
    init_in_store(&MeetingDocStore::default_store(), title, session_id)
}

#[tauri::command]
pub fn cmd_meeting_doc_prep(
    title: Option<String>,
    topic: Option<String>,
    person: Option<String>,
    people: Option<Vec<String>>,
    limit: Option<usize>,
) -> Result<MeetingDocPrepResponse, String> {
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

#[tauri::command]
pub fn cmd_meeting_doc_promote(
    path: String,
    dry_run: bool,
) -> Result<MeetingDocPromoteResponse, String> {
    let config = Config::load();
    promote_in_store(&MeetingDocStore::default_store(), &config, &path, dry_run)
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
}
