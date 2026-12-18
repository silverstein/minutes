use minutes_core::config::Config;
use serde::Serialize;
use std::sync::Mutex;
#[cfg(feature = "voice-live")]
use tauri::Emitter;
use tauri::Manager;

pub(crate) const LABEL: &str = "voice-hud";
pub(crate) const SIZE: (f64, f64) = (320.0, 52.0);
const PREVIEW_HEIGHT: f64 = 94.0;
const REVIEW_HEIGHT: f64 = 152.0;
const EXPANDED_HEIGHT: f64 = 244.0;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingReview {
    id: u64,
    title: String,
    summary: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    revision: u64,
    state: &'static str,
    capture_style: &'static str,
    user: String,
    reply: String,
    detail: String,
    tool_started_ms: Option<i64>,
    output_device: Option<String>,
    virtual_output: bool,
    pending_review: Option<PendingReview>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            revision: 0,
            state: "closed",
            capture_style: "open_mic",
            user: String::new(),
            reply: String::new(),
            detail: String::new(),
            tool_started_ms: None,
            output_device: None,
            virtual_output: false,
            pending_review: None,
        }
    }
}

#[derive(Default)]
struct Session {
    #[cfg(feature = "voice-live")]
    generation: u64,
    snapshot: Snapshot,
    #[cfg(feature = "voice-live")]
    user_partial: bool,
    #[cfg(feature = "voice-live")]
    reply_partial: bool,
}

#[derive(Default)]
pub(crate) struct VoiceHud(Mutex<Session>);

fn position(window: &tauri::WebviewWindow, height: f64) -> Result<(), String> {
    let monitor = window
        .current_monitor()
        .map_err(|e| e.to_string())?
        .or_else(|| window.primary_monitor().ok().flatten());
    if let Some(monitor) = monitor {
        let scale = monitor.scale_factor();
        let area = monitor.work_area();
        let anchor = Config::load().ui.voice_hud_anchor;
        let (x, y) = crate::commands::dictation_hud_anchor_position(
            &anchor,
            area.position.x as f64 / scale,
            area.position.y as f64 / scale,
            area.size.width as f64 / scale,
            area.size.height as f64 / scale,
            SIZE.0,
            height,
        );
        window
            .set_position(tauri::LogicalPosition::new(x, y))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(feature = "voice-live")]
pub(crate) fn open(app: &tauri::AppHandle) -> Result<u64, String> {
    if let Some(window) = app.get_webview_window(LABEL) {
        window.destroy().map_err(|e| e.to_string())?;
    }
    let hud = app.state::<VoiceHud>();
    let generation = {
        let mut session = hud.0.lock().unwrap_or_else(|e| e.into_inner());
        session.generation += 1;
        session.snapshot = Snapshot {
            state: "connecting",
            revision: session.snapshot.revision + 1,
            ..Snapshot::default()
        };
        session.user_partial = false;
        session.reply_partial = false;
        session.generation
    };
    let window = tauri::WebviewWindowBuilder::new(
        app,
        LABEL,
        tauri::WebviewUrl::App("voice-hud.html".into()),
    )
    .title("Voice")
    .inner_size(SIZE.0, SIZE.1)
    .visible(false)
    .resizable(false)
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .always_on_top(true)
    .content_protected(true)
    .focused(false)
    .skip_taskbar(true)
    .build()
    .map_err(|e| e.to_string())?;
    position(&window, SIZE.1)?;
    window.show().map_err(|e| e.to_string())?;
    Ok(generation)
}

#[cfg(feature = "voice-live")]
pub(crate) fn event(
    app: &tauri::AppHandle,
    generation: u64,
    event: &minutes_core::voice_live::VoiceLiveEvent,
) -> bool {
    use minutes_core::voice_live::{VoiceLiveEvent as Event, VoiceLiveState as State};

    let hud = app.state::<VoiceHud>();
    let mut session = hud.0.lock().unwrap_or_else(|e| e.into_inner());
    if session.generation != generation {
        return false;
    }
    if matches!(session.snapshot.state, "closed" | "error") {
        return true;
    }
    match event {
        Event::Level { rms } | Event::PlaybackLevel { rms } => {
            let displaying_stream = matches!(
                (event, session.snapshot.state),
                (Event::Level { .. }, "ready" | "listening")
                    | (Event::PlaybackLevel { .. }, "speaking")
            );
            if displaying_stream {
                if let Some(window) = app.get_webview_window(LABEL) {
                    let _ = window.emit("voice:hud-level", rms.clamp(0.0, 1.0));
                }
            }
            return true;
        }
        Event::State {
            state: State::Closed,
        }
        | Event::Closed { .. } => {
            if let Event::Closed { reason } = event {
                if is_error_close_reason(session.snapshot.state, reason) {
                    let detail = if reason.trim().is_empty() {
                        "Voice connection closed before becoming ready.".to_string()
                    } else {
                        reason.chars().take(240).collect()
                    };
                    session.snapshot = Snapshot {
                        state: "error",
                        detail,
                        revision: session.snapshot.revision,
                        ..Snapshot::default()
                    };
                    publish(app, &mut session.snapshot);
                    return true;
                }
            }
            let detail = match event {
                Event::Closed { reason } => reason.chars().take(160).collect(),
                _ => "Voice ended".into(),
            };
            finish(app, &mut session, detail);
            return true;
        }
        Event::OutputDevice { name } => {
            session.snapshot.virtual_output = is_virtual_output(name);
            session.snapshot.output_device = Some(name.clone());
        }
        Event::State { state } => {
            if *state == State::Listening && session.snapshot.state == "ready" {
                session.snapshot.user.clear();
                session.snapshot.reply.clear();
            }
            session.snapshot.state = match state {
                State::Connecting => "connecting",
                State::Ready => "ready",
                State::Listening => "listening",
                State::Thinking => "thinking",
                State::Speaking => "speaking",
                State::Closed => unreachable!("handled above"),
            };
        }
        Event::UserTranscript { text, partial } => {
            let was_partial = session.user_partial;
            if !was_partial {
                session.snapshot.reply.clear();
            }
            transcript(&mut session.snapshot.user, text, *partial, was_partial);
            session.user_partial = *partial;
        }
        Event::AssistantTranscript { text, partial } => {
            let was_partial = session.reply_partial;
            transcript(&mut session.snapshot.reply, text, *partial, was_partial);
            session.reply_partial = *partial;
        }
        Event::ToolCall { name, .. } => {
            session.snapshot.detail = match name.as_str() {
                "upcoming_meetings" => "Checking calendar",
                "search_meetings" | "get_meeting" | "list_meetings" => "Looking up meetings",
                "search_brain" | "read_brain" => "Looking up your notes",
                "read_meeting_doc"
                | "add_meeting_doc_note"
                | "add_meeting_doc_agenda"
                | "decide_meeting_doc_item" => "Updating meeting doc",
                "look_at_screen" => "Looking at screen",
                "ask_agent" => "Preparing agent review",
                _ => "Looking up an answer",
            }
            .into();
            session.snapshot.tool_started_ms = Some(chrono::Utc::now().timestamp_millis());
        }
        Event::ToolResult { .. } => {
            session.snapshot.detail.clear();
            session.snapshot.tool_started_ms = None;
        }
        Event::Review { proposal } => {
            session.snapshot.detail.clear();
            session.snapshot.tool_started_ms = None;
            session.snapshot.pending_review = Some(format_pending_review(proposal));
        }
        _ => return true,
    }
    publish(app, &mut session.snapshot);
    true
}

#[cfg(feature = "voice-live")]
fn is_error_close_reason(current_state: &str, reason: &str) -> bool {
    let trimmed = reason.trim();
    let is_clean_close = trimmed.eq_ignore_ascii_case("closed by client")
        || trimmed.eq_ignore_ascii_case("voice ended")
        || trimmed == "1000"
        || trimmed.starts_with("1000 ");
    if is_clean_close {
        return false;
    }
    if current_state == "connecting" {
        return true;
    }
    !trimmed.is_empty()
}

#[cfg(feature = "voice-live")]
fn is_virtual_output(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "jump desktop audio",
        "blackhole",
        "soundflower",
        "loopback",
        "vb-audio",
        "virtual",
    ]
    .iter()
    .any(|label| name.contains(label))
}

#[cfg(feature = "voice-live")]
fn transcript(target: &mut String, text: &str, partial: bool, was_partial: bool) {
    if !partial || !was_partial {
        target.clear();
    }
    target.push_str(text);
    if target.chars().count() > 1200 {
        if let Some((start, _)) = target.char_indices().rev().nth(1199) {
            target.drain(..start);
        }
    }
}

#[cfg(feature = "voice-live")]
fn publish(app: &tauri::AppHandle, snapshot: &mut Snapshot) {
    snapshot.revision += 1;
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.emit("voice:hud", &*snapshot);
    }
}

#[cfg(feature = "voice-live")]
fn finish(app: &tauri::AppHandle, session: &mut Session, detail: String) {
    session.snapshot = Snapshot {
        detail,
        revision: session.snapshot.revision,
        ..Snapshot::default()
    };
    publish(app, &mut session.snapshot);

    let generation = session.generation;
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(650));
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let hud = handle.state::<VoiceHud>();
            let session = hud.0.lock().unwrap_or_else(|e| e.into_inner());
            if session.generation == generation && session.snapshot.state == "closed" {
                if let Some(window) = handle.get_webview_window(LABEL) {
                    let _ = window.destroy();
                }
            }
        });
    });
}

#[cfg(feature = "voice-live")]
pub(crate) fn close(app: &tauri::AppHandle, detail: &str) {
    let hud = app.state::<VoiceHud>();
    let mut session = hud.0.lock().unwrap_or_else(|e| e.into_inner());
    if session.snapshot.state == "error" {
        session.snapshot = Snapshot {
            detail: detail.into(),
            revision: session.snapshot.revision,
            ..Snapshot::default()
        };
        publish(app, &mut session.snapshot);
        if let Some(window) = app.get_webview_window(LABEL) {
            let _ = window.destroy();
        }
    } else if session.snapshot.state != "closed" {
        finish(app, &mut session, detail.into());
    }
}

#[cfg(feature = "voice-live")]
pub(crate) fn is_active_generation(app: &tauri::AppHandle, generation: u64) -> bool {
    let hud = app.state::<VoiceHud>();
    let session = hud.0.lock().unwrap_or_else(|e| e.into_inner());
    session.generation == generation && !matches!(session.snapshot.state, "closed" | "error")
}

/// Show a start error in the HUD and keep it visible until the user dismisses
/// it or starts another Voice session. Unlike `finish`, this never auto-closes
/// after 650ms so the user has time to read why Voice could not connect.
#[cfg(feature = "voice-live")]
pub(crate) fn fail_if_generation(app: &tauri::AppHandle, generation: u64, detail: &str) -> bool {
    let hud = app.state::<VoiceHud>();
    let mut session = hud.0.lock().unwrap_or_else(|e| e.into_inner());
    if session.generation != generation {
        return false;
    }
    if !matches!(session.snapshot.state, "closed" | "error") {
        session.snapshot = Snapshot {
            state: "error",
            detail: detail.chars().take(240).collect(),
            revision: session.snapshot.revision,
            ..Snapshot::default()
        };
        publish(app, &mut session.snapshot);
    }
    true
}

#[tauri::command]
pub(crate) fn cmd_voice_hud_ready(hud: tauri::State<VoiceHud>) -> Snapshot {
    hud.0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot
        .clone()
}

#[cfg(feature = "voice-live")]
fn format_pending_review(
    proposal: &minutes_core::interaction::authority::Proposal,
) -> PendingReview {
    let op = proposal.action.operation.as_str();
    let title = match op {
        "add_meeting_doc_note" => "Add note to meeting doc?",
        "add_meeting_doc_agenda" => "Add agenda item?",
        "decide_meeting_doc_item" => "Update meeting doc decision?",
        "add_note" => "Save meeting note?",
        "ask_agent" => "Ask coding agent?",
        _ => "Approve Voice action?",
    }
    .to_string();
    let extracted = serde_json::from_str::<serde_json::Value>(&proposal.action.payload)
        .ok()
        .and_then(|v| {
            v.get("text")
                .or_else(|| v.get("question"))
                .or_else(|| v.get("approved_question"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    let action = v.get("action").and_then(serde_json::Value::as_str)?;
                    let item_id = v.get("item_id").and_then(serde_json::Value::as_str)?;
                    let section = v
                        .get("section")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("decisions");
                    Some(format!("{action} {item_id} in {section}"))
                })
        })
        .unwrap_or_else(|| proposal.action.payload.clone());
    let summary: String = extracted
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect();
    PendingReview {
        id: proposal.id,
        title,
        summary,
    }
}

#[tauri::command]
pub(crate) fn cmd_resolve_voice_review(
    app: tauri::AppHandle,
    state: tauri::State<crate::commands::AppState>,
    proposal_id: u64,
    approve: bool,
) -> Result<(), String> {
    #[cfg(feature = "voice-live")]
    {
        let cmd = if approve {
            format!("/approve {proposal_id}")
        } else {
            "/reject".to_string()
        };
        let slot = state
            .voice_session
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(session) = slot.as_ref() {
            session.send_text(&cmd);
        } else {
            return Err("No active Voice session.".into());
        }
        drop(slot);
        let hud = app.state::<VoiceHud>();
        let mut session = hud.0.lock().unwrap_or_else(|e| e.into_inner());
        if session
            .snapshot
            .pending_review
            .as_ref()
            .is_some_and(|r| r.id == proposal_id)
        {
            session.snapshot.pending_review = None;
            publish(&app, &mut session.snapshot);
        }
        Ok(())
    }
    #[cfg(not(feature = "voice-live"))]
    {
        let _ = (app, state, proposal_id, approve);
        Err("Desktop Voice is unavailable in this build.".into())
    }
}

#[tauri::command]
pub(crate) fn cmd_voice_hud_resize(app: tauri::AppHandle, layout: &str) -> Result<(), String> {
    let window = app.get_webview_window(LABEL).ok_or("Voice HUD is closed")?;
    let height = match layout {
        "compact" => SIZE.1,
        "preview" => PREVIEW_HEIGHT,
        "review" => REVIEW_HEIGHT,
        "expanded" => EXPANDED_HEIGHT,
        _ => return Err("Unknown Voice HUD layout".into()),
    };
    window
        .set_size(tauri::LogicalSize::new(SIZE.0, height))
        .map_err(|e| e.to_string())?;
    position(&window, height)
}

#[tauri::command]
pub(crate) fn cmd_remember_voice_hud_position(app: tauri::AppHandle) -> Result<(), String> {
    let window = app.get_webview_window(LABEL).ok_or("Voice HUD is closed")?;
    let anchor = crate::commands::current_hud_anchor(&window)?;
    let mut config = Config::load();
    if config.ui.voice_hud_anchor != anchor {
        config.ui.voice_hud_anchor = anchor.into();
        config.save().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(all(test, feature = "voice-live"))]
mod tests {
    use super::*;

    #[test]
    fn recognizes_known_virtual_output_names() {
        assert!(is_virtual_output("Jump Desktop Audio"));
        assert!(is_virtual_output("BlackHole 2ch"));
        assert!(!is_virtual_output("MacBook Pro Speakers"));
        assert!(!is_virtual_output("AirPods Pro"));
    }

    #[test]
    fn provider_or_connecting_closes_persist_as_hud_errors() {
        assert!(is_error_close_reason(
            "connecting",
            "1011 Your prepayment credits are depleted. Please go to AI Studio"
        ));
        assert!(is_error_close_reason("connecting", ""));
        assert!(is_error_close_reason("ready", "1008 Policy violation"));
        assert!(is_error_close_reason("ready", "microphone stream ended"));
        assert!(!is_error_close_reason("ready", "closed by client"));
        assert!(!is_error_close_reason("connecting", "closed by client"));
        assert!(!is_error_close_reason("ready", "1000 Normal closure"));
        assert!(!is_error_close_reason("ready", "Voice ended"));
        assert!(!is_error_close_reason("ready", ""));
    }

    #[test]
    fn transcript_chunks_reconcile_with_final_and_roll_over() {
        let mut text = String::new();
        transcript(&mut text, "Good ", true, false);
        transcript(&mut text, "morning", true, true);
        assert_eq!(text, "Good morning");
        transcript(&mut text, "Good morning.", false, true);
        assert_eq!(text, "Good morning.");
        transcript(&mut text, &"字".repeat(1201), true, false);
        assert_eq!(text.chars().count(), 1200);
    }

    #[test]
    fn format_pending_review_extracts_title_and_summary() {
        use minutes_core::interaction::authority::{Action, Proposal};

        let make = |id: u64, op: &str, payload: &str| Proposal {
            id,
            action: Action {
                operation: op.into(),
                account: "local".into(),
                recipient_or_target: "meeting-doc".into(),
                payload: payload.into(),
            },
            expires_at_ms: 120_000,
            policy_generation: 1,
        };

        let note = format_pending_review(&make(
            7,
            "add_meeting_doc_note",
            r#"{"text":"Ship   v0.36\nnext week"}"#,
        ));
        assert_eq!(note.id, 7);
        assert_eq!(note.title, "Add note to meeting doc?");
        assert_eq!(note.summary, "Ship v0.36 next week");

        let decision = format_pending_review(&make(
            8,
            "decide_meeting_doc_item",
            r#"{"action":"accept","item_id":"d2","section":"decisions"}"#,
        ));
        assert_eq!(decision.title, "Update meeting doc decision?");
        assert_eq!(decision.summary, "accept d2 in decisions");

        let agent = format_pending_review(&make(
            9,
            "ask_agent",
            r#"{"question":"Check why CI failed"}"#,
        ));
        assert_eq!(agent.title, "Ask coding agent?");
        assert_eq!(agent.summary, "Check why CI failed");
    }
}
