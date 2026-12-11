//! `minutes doc review`: Plannotator-style visual Living War Room review UI.
//!
//! Starts an ephemeral loopback-only HTTP server (`127.0.0.1:0`) guarded by a
//! per-session CSRF token, opens it in `terminal-browser` (or a `Rex` split
//! when inside Rex, or the system browser), lets the user review prep cards,
//! Accept/Dismiss cited agent proposals, add notes/agenda items, preview and
//! promote approved items into a saved meeting, and click **Send to Agent & Close Review**
//! to close the temporary review server and print a structured review summary to stdout.

use anyhow::{bail, Context, Result};
use minutes_core::meeting_doc::{
    build_memory_prep_cards, MeetingDoc, MeetingDocError, MeetingDocStore, SectionKind,
    UserDecisionAction,
};
use minutes_core::Config;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_HTTP_BODY_BYTES: usize = 256 * 1024;
const MACOS_REX_BIN: &str =
    "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex";

#[derive(Debug, Clone)]
pub struct ReviewOptions {
    pub session: Option<String>,
    pub browser: String,
    pub split: String,
    pub json: bool,
    pub no_open: bool,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub kind: &'static str,
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct LaunchEnv {
    pub minutes_browser: Option<String>,
    pub rex_block: Option<String>,
    pub rex_bin: Option<String>,
    pub terminal_browser_bin: Option<String>,
    pub os: &'static str,
}

impl LaunchEnv {
    pub fn detect() -> Self {
        let minutes_browser = std::env::var("MINUTES_BROWSER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let rex_block = std::env::var("REX_BLOCK")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let rex_bin = find_executable("rex").or_else(|| {
            if cfg!(target_os = "macos") && Path::new(MACOS_REX_BIN).is_file() {
                Some(MACOS_REX_BIN.to_string())
            } else {
                None
            }
        });
        let terminal_browser_bin = find_executable("terminal-browser");
        Self {
            minutes_browser,
            rex_block,
            rex_bin,
            terminal_browser_bin,
            os: std::env::consts::OS,
        }
    }
}

fn find_executable(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path_var).collect();
    if cfg!(unix) {
        for extra in ["/opt/homebrew/bin", "/usr/local/bin"] {
            let p = PathBuf::from(extra);
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
        if let Some(home) = dirs::home_dir() {
            let local_bin = home.join(".local").join("bin");
            if !dirs.contains(&local_bin) {
                dirs.push(local_bin);
            }
        }
    }
    let candidates: Vec<String> = if cfg!(windows) {
        vec![
            format!("{name}.exe"),
            format!("{name}.cmd"),
            name.to_string(),
        ]
    } else {
        vec![name.to_string()]
    };
    for dir in dirs {
        for cand in &candidates {
            let full = dir.join(cand);
            if full.is_file() {
                return Some(full.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Resolve how to open the review URL without touching the filesystem or network.
pub fn resolve_launch_plan(
    mode: &str,
    split: &str,
    url: &str,
    env: &LaunchEnv,
) -> Option<LaunchPlan> {
    let split_dir = match split {
        "right" | "down" | "left" | "up" => split,
        _ => "right",
    };

    if mode == "none" {
        return None;
    }

    if mode == "auto" {
        if let Some(custom) = env.minutes_browser.as_deref() {
            return Some(LaunchPlan {
                kind: "custom",
                program: custom.to_string(),
                args: vec![url.to_string()],
            });
        }
        if let (Some(block), Some(rex), Some(tb)) = (
            env.rex_block.as_deref(),
            env.rex_bin.as_deref(),
            env.terminal_browser_bin.as_deref(),
        ) {
            return Some(LaunchPlan {
                kind: "rex+terminal-browser",
                program: rex.to_string(),
                args: vec![
                    "split".into(),
                    "-b".into(),
                    block.to_string(),
                    format!("--split={split_dir}"),
                    "--focus=false".into(),
                    "--shell=none".into(),
                    "--".into(),
                    tb.to_string(),
                    "open".into(),
                    url.to_string(),
                ],
            });
        }
        if let Some(tb) = env.terminal_browser_bin.as_deref() {
            return Some(LaunchPlan {
                kind: "terminal-browser",
                program: tb.to_string(),
                args: vec![
                    "open".into(),
                    url.to_string(),
                    "--split".into(),
                    split_dir.to_string(),
                ],
            });
        }
        if let (Some(_block), Some(rex)) = (env.rex_block.as_deref(), env.rex_bin.as_deref()) {
            return Some(LaunchPlan {
                kind: "rex",
                program: rex.to_string(),
                args: vec!["open".into(), url.to_string()],
            });
        }
    }

    if mode == "terminal" {
        let tb = env.terminal_browser_bin.as_deref()?;
        return Some(LaunchPlan {
            kind: "terminal-browser",
            program: tb.to_string(),
            args: vec![
                "open".into(),
                url.to_string(),
                "--split".into(),
                split_dir.to_string(),
            ],
        });
    }

    if mode == "rex" {
        let rex = env.rex_bin.as_deref()?;
        if let (Some(block), Some(tb)) = (
            env.rex_block.as_deref(),
            env.terminal_browser_bin.as_deref(),
        ) {
            return Some(LaunchPlan {
                kind: "rex+terminal-browser",
                program: rex.to_string(),
                args: vec![
                    "split".into(),
                    "-b".into(),
                    block.to_string(),
                    format!("--split={split_dir}"),
                    "--focus=false".into(),
                    "--shell=none".into(),
                    "--".into(),
                    tb.to_string(),
                    "open".into(),
                    url.to_string(),
                ],
            });
        }
        return Some(LaunchPlan {
            kind: "rex",
            program: rex.to_string(),
            args: vec!["open".into(), url.to_string()],
        });
    }

    // System browser fallback ("auto" fallback or explicit "system")
    match env.os {
        "macos" => Some(LaunchPlan {
            kind: "system",
            program: "/usr/bin/open".into(),
            args: vec![url.to_string()],
        }),
        "windows" => Some(LaunchPlan {
            kind: "system",
            program: "cmd".into(),
            args: vec!["/C".into(), "start".into(), "".into(), url.to_string()],
        }),
        _ => Some(LaunchPlan {
            kind: "system",
            program: "xdg-open".into(),
            args: vec![url.to_string()],
        }),
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewFeedback {
    pub accepted: Vec<String>,
    pub dismissed: Vec<String>,
    pub notes_added: Vec<String>,
    pub agenda_added: Vec<String>,
    pub prep_cards_added: usize,
    pub promoted_path: Option<String>,
    pub feedback_note: Option<String>,
    pub completed: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct MeetingOption {
    path: String,
    name: String,
}

fn generate_session_token() -> String {
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let mut hex = String::with_capacity(32);
    for i in 0..2u64 {
        let state = RandomState::new();
        let mut hasher = state.build_hasher();
        hasher.write_u128(now_nanos);
        hasher.write_u32(pid);
        hasher.write_u64(i);
        hex.push_str(&format!("{:016x}", hasher.finish()));
    }
    hex
}

fn list_meeting_options(meetings_dir: &Path) -> Vec<MeetingOption> {
    let Ok(entries) = std::fs::read_dir(meetings_dir) else {
        return Vec::new();
    };
    let mut files: Vec<(SystemTime, MeetingOption)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let is_md = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"));
        if !is_md {
            continue;
        }
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("meeting.md")
            .to_string();
        files.push((
            modified,
            MeetingOption {
                path: path.to_string_lossy().into_owned(),
                name,
            },
        ));
    }
    files.sort_by_key(|b| std::cmp::Reverse(b.0));
    files.into_iter().take(25).map(|(_, opt)| opt).collect()
}

fn validate_meeting_target_in_dir(raw_path: &str, meetings_dir: &Path) -> Result<PathBuf, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("Select a saved meeting file first.".into());
    }
    let candidate = PathBuf::from(trimmed);
    let meta = std::fs::symlink_metadata(&candidate)
        .map_err(|e| format!("Could not inspect target meeting file: {e}"))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err("Promotion target must be a regular saved meeting Markdown file.".into());
    }
    let canonical_root = std::fs::canonicalize(meetings_dir)
        .map_err(|e| format!("Meetings directory is unavailable: {e}"))?;
    let canonical_target = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("Could not resolve target meeting path: {e}"))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err("Promotion target must live inside your Minutes meetings folder.".into());
    }
    let is_md = canonical_target
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
    if !is_md {
        return Err("Promotion target must be a .md meeting file.".into());
    }
    Ok(canonical_target)
}

fn load_doc_optional(
    store: &MeetingDocStore,
    session: Option<&str>,
) -> Result<Option<MeetingDoc>, String> {
    match store.load(session) {
        Ok(doc) => Ok(Some(doc)),
        Err(MeetingDocError::NotFound) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

struct ReviewServerState<'a> {
    store: &'a MeetingDocStore,
    config: &'a Config,
    session: Option<String>,
    token: String,
    feedback: ReviewFeedback,
    done: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrepReq {
    topic: Option<String>,
    person: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DecideReq {
    section: String,
    item_id: String,
    action: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextReq {
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromoteReq {
    path: String,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DoneReq {
    feedback_note: Option<String>,
}

struct HttpRequest {
    method: String,
    path: String,
    token_header: Option<String>,
    body: String,
}

fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(None);
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target.split('?').next().unwrap_or("/").to_string();

    let mut content_length: usize = 0;
    let mut token_header: Option<String> = None;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0);
            } else if key == "x-minutes-token" {
                token_header = Some(val.to_string());
            }
        }
    }

    if content_length > MAX_HTTP_BODY_BYTES {
        bail!("request body exceeds {} bytes", MAX_HTTP_BODY_BYTES);
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_bytes)?;
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();

    Ok(Some(HttpRequest {
        method,
        path,
        token_header,
        body,
    }))
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) -> Result<()> {
    let bytes = body.as_bytes();
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'\r\n\
         Connection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(bytes)?;
    stream.flush()?;
    Ok(())
}

fn json_ok(stream: &mut TcpStream, payload: serde_json::Value) -> Result<()> {
    write_http_response(
        stream,
        "200 OK",
        "application/json; charset=utf-8",
        &payload.to_string(),
    )
}

fn json_err(stream: &mut TcpStream, status: &str, msg: &str) -> Result<()> {
    write_http_response(
        stream,
        status,
        "application/json; charset=utf-8",
        &serde_json::json!({ "error": msg }).to_string(),
    )
}

fn handle_request(
    req: &HttpRequest,
    state: &mut ReviewServerState<'_>,
    stream: &mut TcpStream,
) -> Result<()> {
    if req.method == "GET" && req.path == "/" {
        let html = REVIEW_HTML.replace("__MINUTES_TOKEN__", &state.token);
        return write_http_response(stream, "200 OK", "text/html; charset=utf-8", &html);
    }

    if req.method == "GET" && req.path == "/api/state" {
        return match load_doc_optional(state.store, state.session.as_deref()) {
            Ok(doc) => json_ok(
                stream,
                serde_json::json!({
                    "doc": doc,
                    "meetings": list_meeting_options(&state.config.output_dir),
                    "feedback": state.feedback,
                }),
            ),
            Err(e) => json_err(stream, "400 Bad Request", &e),
        };
    }

    // All mutating endpoints require the per-session CSRF token.
    if req.method == "POST" && req.token_header.as_deref() != Some(state.token.as_str()) {
        return json_err(stream, "403 Forbidden", "missing or invalid session token");
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/prep") => {
            let body: PrepReq = match serde_json::from_str(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    return json_err(stream, "400 Bad Request", &format!("invalid JSON: {e}"))
                }
            };
            let topic = body
                .topic
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let person = body
                .person
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = body.limit.unwrap_or(6).clamp(1, 20);

            if matches!(
                state.store.load(state.session.as_deref()),
                Err(MeetingDocError::NotFound)
            ) {
                let sid = state.session.clone().unwrap_or_else(|| {
                    format!("review-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"))
                });
                let title = topic
                    .map(ToString::to_string)
                    .or_else(|| person.map(|p| format!("Meeting with {p}")))
                    .or_else(|| Some("Live Meeting Doc".into()));
                if let Err(e) = state.store.init(sid, title, &[]) {
                    return json_err(stream, "400 Bad Request", &e.to_string());
                }
            }

            let cards = match build_memory_prep_cards(state.config, topic, person, limit) {
                Ok(c) => c,
                Err(e) => return json_err(stream, "400 Bad Request", &e.to_string()),
            };
            match state
                .store
                .apply_memory_prep(state.session.as_deref(), &cards)
            {
                Ok(prep) => {
                    let added = prep.advice_added + prep.questions_proposed;
                    state.feedback.prep_cards_added += added;
                    json_ok(
                        stream,
                        serde_json::json!({
                            "doc": prep.outcome.doc,
                            "adviceAdded": prep.advice_added,
                            "questionsProposed": prep.questions_proposed,
                            "skippedDuplicates": prep.skipped_duplicates,
                        }),
                    )
                }
                Err(e) => json_err(stream, "400 Bad Request", &e.to_string()),
            }
        }
        ("POST", "/api/decide") => {
            let body: DecideReq = match serde_json::from_str(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    return json_err(stream, "400 Bad Request", &format!("invalid JSON: {e}"))
                }
            };
            let section_raw = body.section.trim().to_ascii_lowercase();
            let action = match body.action.trim().to_ascii_lowercase().as_str() {
                "accept" => UserDecisionAction::Accept,
                "dismiss" => UserDecisionAction::Dismiss,
                other => {
                    return json_err(
                        stream,
                        "400 Bad Request",
                        &format!("unsupported action '{other}'"),
                    )
                }
            };
            if section_raw == "advice" {
                if action != UserDecisionAction::Dismiss {
                    return json_err(
                        stream,
                        "400 Bad Request",
                        "advice cards only support dismiss",
                    );
                }
                return match state
                    .store
                    .dismiss_advice(state.session.as_deref(), body.item_id.trim())
                {
                    Ok(outcome) => {
                        state
                            .feedback
                            .dismissed
                            .push(format!("advice:{}", body.item_id.trim()));
                        json_ok(stream, serde_json::json!({ "doc": outcome.doc }))
                    }
                    Err(e) => json_err(stream, "400 Bad Request", &e.to_string()),
                };
            }
            let section = match section_raw.as_str() {
                "decisions" => SectionKind::Decisions,
                "questions" => SectionKind::Questions,
                other => {
                    return json_err(
                        stream,
                        "400 Bad Request",
                        &format!("unsupported section '{other}'"),
                    )
                }
            };
            match state.store.decide_proposal(
                state.session.as_deref(),
                section,
                body.item_id.trim(),
                action,
            ) {
                Ok(outcome) => {
                    let tag = format!("{}:{}", section.as_str(), body.item_id.trim());
                    match action {
                        UserDecisionAction::Accept => state.feedback.accepted.push(tag),
                        UserDecisionAction::Dismiss => state.feedback.dismissed.push(tag),
                    }
                    json_ok(stream, serde_json::json!({ "doc": outcome.doc }))
                }
                Err(e) => json_err(stream, "400 Bad Request", &e.to_string()),
            }
        }
        ("POST", "/api/note") => {
            let body: TextReq = match serde_json::from_str(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    return json_err(stream, "400 Bad Request", &format!("invalid JSON: {e}"))
                }
            };
            let text = body.text.trim();
            if text.is_empty() {
                return json_err(stream, "400 Bad Request", "note text cannot be empty");
            }
            match state
                .store
                .append_user_note(state.session.as_deref(), text, None)
            {
                Ok(outcome) => {
                    state.feedback.notes_added.push(text.to_string());
                    json_ok(stream, serde_json::json!({ "doc": outcome.doc }))
                }
                Err(e) => json_err(stream, "400 Bad Request", &e.to_string()),
            }
        }
        ("POST", "/api/agenda") => {
            let body: TextReq = match serde_json::from_str(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    return json_err(stream, "400 Bad Request", &format!("invalid JSON: {e}"))
                }
            };
            let text = body.text.trim();
            if text.is_empty() {
                return json_err(stream, "400 Bad Request", "agenda text cannot be empty");
            }
            match state.store.add_agenda_item(state.session.as_deref(), text) {
                Ok(outcome) => {
                    state.feedback.agenda_added.push(text.to_string());
                    json_ok(stream, serde_json::json!({ "doc": outcome.doc }))
                }
                Err(e) => json_err(stream, "400 Bad Request", &e.to_string()),
            }
        }
        ("POST", "/api/promote") => {
            let body: PromoteReq = match serde_json::from_str(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    return json_err(stream, "400 Bad Request", &format!("invalid JSON: {e}"))
                }
            };
            let target = match validate_meeting_target_in_dir(&body.path, &state.config.output_dir)
            {
                Ok(t) => t,
                Err(e) => return json_err(stream, "400 Bad Request", &e),
            };
            match state.store.promote_into_meeting_file(
                state.session.as_deref(),
                &target,
                body.dry_run,
            ) {
                Ok(promoted) => {
                    if !body.dry_run && promoted.wrote {
                        state.feedback.promoted_path = Some(target.to_string_lossy().into_owned());
                    }
                    let doc = load_doc_optional(state.store, state.session.as_deref())
                        .ok()
                        .flatten();
                    json_ok(
                        stream,
                        serde_json::json!({
                            "doc": doc,
                            "path": target.to_string_lossy(),
                            "dryRun": body.dry_run,
                            "wrote": promoted.wrote,
                            "renderedMarkdown": promoted.rendered.unwrap_or_default(),
                            "notesCount": promoted.promoted_notes,
                            "agendaCount": promoted.promoted_agenda,
                            "acceptedDecisions": promoted.promoted_decisions,
                            "acceptedQuestions": promoted.promoted_questions,
                        }),
                    )
                }
                Err(e) => json_err(stream, "400 Bad Request", &e.to_string()),
            }
        }
        ("POST", "/api/done") => {
            let body: DoneReq = serde_json::from_str(&req.body).unwrap_or(DoneReq {
                feedback_note: None,
            });
            state.feedback.feedback_note = body
                .feedback_note
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            state.feedback.completed = true;
            state.done = true;
            json_ok(
                stream,
                serde_json::json!({ "ok": true, "feedback": state.feedback }),
            )
        }
        _ => json_err(stream, "404 Not Found", "not found"),
    }
}

/// Bind an ephemeral loopback listener and serve until Done, Ctrl-C, or timeout.
pub fn serve_review_on_listener(
    listener: TcpListener,
    store: &MeetingDocStore,
    config: &Config,
    session: Option<String>,
    token: String,
    timeout: Duration,
    stop_flag: Arc<AtomicBool>,
) -> Result<ReviewFeedback> {
    listener
        .set_nonblocking(true)
        .context("setting nonblocking review socket")?;

    let mut state = ReviewServerState {
        store,
        config,
        session,
        token,
        feedback: ReviewFeedback::default(),
        done: false,
    };

    let deadline = Instant::now() + timeout;

    while !state.done && !stop_flag.load(Ordering::Relaxed) && Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _addr)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                match read_http_request(&mut stream) {
                    Ok(Some(req)) => {
                        let _ = handle_request(&req, &mut state, &mut stream);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let _ = json_err(&mut stream, "400 Bad Request", &err.to_string());
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => return Err(err.into()),
        }
    }

    Ok(state.feedback)
}

fn spawn_browser(plan: &LaunchPlan) -> Result<()> {
    Command::new(&plan.program)
        .args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("launching {} ({})", plan.kind, plan.program))?;
    Ok(())
}

pub fn format_feedback_markdown(feedback: &ReviewFeedback, doc: Option<&MeetingDoc>) -> String {
    let mut lines = Vec::new();
    let title = doc
        .and_then(|d| d.title.as_deref())
        .unwrap_or("Live Meeting Doc");
    lines.push(format!("## Live Doc Review Complete — {title}"));
    if !feedback.accepted.is_empty() {
        lines.push(format!("- Accepted: {}", feedback.accepted.join(", ")));
    }
    if !feedback.dismissed.is_empty() {
        lines.push(format!("- Dismissed: {}", feedback.dismissed.join(", ")));
    }
    if feedback.prep_cards_added > 0 {
        lines.push(format!(
            "- Local-memory prep cards seeded: {}",
            feedback.prep_cards_added
        ));
    }
    if !feedback.notes_added.is_empty() {
        lines.push(format!(
            "- Notes added: {}",
            feedback.notes_added.join(" | ")
        ));
    }
    if !feedback.agenda_added.is_empty() {
        lines.push(format!(
            "- Agenda added: {}",
            feedback.agenda_added.join(" | ")
        ));
    }
    if let Some(ref path) = feedback.promoted_path {
        lines.push(format!("- Promoted approved record into: {path}"));
    }
    if let Some(ref note) = feedback.feedback_note {
        lines.push(format!("- Reviewer note: {note}"));
    }
    if lines.len() == 1 {
        lines.push("- No changes recorded during review.".into());
    }
    lines.join("\n")
}

/// Entry point for `minutes doc review`.
pub fn cmd_doc_review(
    opts: ReviewOptions,
    store: &MeetingDocStore,
    config: &Config,
    out: &mut impl Write,
) -> Result<()> {
    // Ensure a live doc exists so `minutes doc review` works even on a fresh session.
    if matches!(
        store.load(opts.session.as_deref()),
        Err(MeetingDocError::NotFound)
    ) {
        let sid = opts
            .session
            .clone()
            .unwrap_or_else(|| format!("review-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S")));
        store.init(sid, Some("Live Meeting Doc".into()), &[])?;
    }

    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .context("binding loopback review server")?;
    let addr = listener.local_addr()?;
    let url = format!("http://127.0.0.1:{}/", addr.port());
    let token = generate_session_token();

    if !opts.no_open {
        let env = LaunchEnv::detect();
        if let Some(plan) = resolve_launch_plan(&opts.browser, &opts.split, &url, &env) {
            if let Err(err) = spawn_browser(&plan) {
                eprintln!(
                    "[minutes] Could not launch {} ({err}); open manually: {url}",
                    plan.kind
                );
            } else {
                eprintln!("[minutes] Opened Live Doc review in {} ({url})", plan.kind);
            }
        } else {
            eprintln!("[minutes] Live Doc review ready: {url}");
        }
    } else {
        eprintln!("[minutes] Live Doc review ready: {url}");
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_flag);
    let _ = ctrlc::set_handler(move || {
        stop_clone.store(true, Ordering::Relaxed);
    });

    let feedback = serve_review_on_listener(
        listener,
        store,
        config,
        opts.session.clone(),
        token,
        Duration::from_secs(opts.timeout_secs.clamp(5, 86_400)),
        stop_flag,
    )?;

    let doc = load_doc_optional(store, opts.session.as_deref())
        .ok()
        .flatten();
    if opts.json {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "url": url,
                "feedback": feedback,
                "doc": doc,
            }))?
        )?;
    } else {
        writeln!(out, "{}", format_feedback_markdown(&feedback, doc.as_ref()))?;
    }
    Ok(())
}

const REVIEW_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>Minutes · Live Meeting Doc Review</title>
<style>
  :root {
    --bg: #f5f2eb;
    --bg-elevated: #fbf9f5;
    --bg-card: #ffffff;
    --border: #e4ded2;
    --border-mid: #cfc6b5;
    --text: #1c1917;
    --text-secondary: #57534e;
    --text-tertiary: #78716c;
    --accent: #b4532a;
    --accent-hover: #9a4420;
    --radius: 10px;
    --font-sans: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    --font-mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --bg: #161513;
      --bg-elevated: #1e1c19;
      --bg-card: #25221e;
      --border: #34302a;
      --border-mid: #4a443b;
      --text: #f5f2eb;
      --text-secondary: #c4bdb2;
      --text-tertiary: #8f887d;
      --accent: #d97548;
      --accent-hover: #e5875b;
    }
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    background: var(--bg);
    color: var(--text);
    font-family: var(--font-sans);
    font-size: 14px;
    line-height: 1.5;
  }
  .shell {
    max-width: 820px;
    margin: 0 auto;
    padding: 20px 18px 36px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  header {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 12px;
    padding-bottom: 12px;
    border-bottom: 1px solid var(--border);
  }
  h1 {
    margin: 0;
    font-size: 19px;
    font-weight: 650;
    letter-spacing: -0.01em;
  }
  .sub {
    margin-top: 3px;
    font-size: 12px;
    color: var(--text-secondary);
  }
  .section {
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 13px 14px;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .section-title {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.08em;
    color: var(--text-tertiary);
  }
  .row {
    display: flex;
    gap: 8px;
    align-items: center;
    flex-wrap: wrap;
  }
  .grid-two {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(260px, 1fr));
    gap: 12px;
  }
  input, select, textarea {
    flex: 1;
    min-width: 140px;
    padding: 7px 10px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--bg-card);
    color: var(--text);
    font: inherit;
    font-size: 13px;
  }
  .btn {
    border-radius: 8px;
    padding: 7px 12px;
    font: inherit;
    font-size: 12.5px;
    font-weight: 550;
    cursor: pointer;
    border: 1px solid var(--border);
    background: var(--bg-card);
    color: var(--text);
  }
  .btn:hover { border-color: var(--border-mid); }
  .btn-primary {
    background: var(--accent);
    border-color: var(--accent);
    color: #fff;
  }
  .btn-primary:hover {
    background: var(--accent-hover);
    border-color: var(--accent-hover);
  }
  .btn:disabled { opacity: 0.5; cursor: default; }
  .card {
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 10px 12px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .card-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .pill {
    display: inline-flex;
    align-items: center;
    padding: 2px 8px;
    border-radius: 999px;
    border: 1px solid var(--border);
    font-size: 11px;
    font-weight: 600;
    color: var(--text-secondary);
  }
  .pill[data-kind="accepted"] {
    border-color: var(--accent);
    color: var(--accent);
  }
  .meta {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-tertiary);
  }
  .status {
    padding: 8px 11px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--bg-card);
    font-size: 12.5px;
    color: var(--text-secondary);
  }
  .status[data-error="true"] {
    border-color: var(--accent);
    color: var(--accent);
  }
  .preview {
    margin: 0;
    padding: 10px 12px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--bg);
    font-family: var(--font-mono);
    font-size: 12px;
    white-space: pre-wrap;
    max-height: 220px;
    overflow-y: auto;
  }
  .empty {
    font-size: 12.5px;
    color: var(--text-tertiary);
  }
  .bullet {
    font-size: 13.5px;
    padding: 2px 0;
  }
</style>
</head>
<body>
<div class="shell">
  <header>
    <div>
      <h1 id="doc-title">Live Meeting Doc Review</h1>
      <div class="sub" id="doc-sub">Loading live meeting doc…</div>
    </div>
    <div class="row">
      <button class="btn" id="btn-refresh" type="button">Refresh</button>
      <button class="btn btn-primary" id="btn-done" type="button" title="Returns your review summary to the calling agent and closes this temporary review server">Send to Agent &amp; Close Review</button>
    </div>
  </header>

  <div class="status" id="status" role="status" hidden></div>

  <section class="section">
    <div class="section-title">Local Memory Prep &amp; Advice</div>
    <div class="row">
      <input id="prep-topic" type="text" placeholder="Filter topic (optional)…" />
      <input id="prep-person" type="text" placeholder="Filter person (optional)…" />
      <button class="btn" id="btn-prep" type="button">Prep from Memory</button>
    </div>
    <div id="advice-list"></div>
  </section>

  <section class="section">
    <div class="section-title">Agent Proposals · Decisions &amp; Open Questions</div>
    <div id="proposals-list"></div>
  </section>

  <div class="grid-two">
    <section class="section">
      <div class="section-title">Your Notes</div>
      <div class="row">
        <input id="note-input" type="text" placeholder="Add a note…" />
        <button class="btn" id="btn-note" type="button">Add</button>
      </div>
      <div id="notes-list"></div>
    </section>

    <section class="section">
      <div class="section-title">Agenda</div>
      <div class="row">
        <input id="agenda-input" type="text" placeholder="Add agenda item…" />
        <button class="btn" id="btn-agenda" type="button">Add</button>
      </div>
      <div id="agenda-list"></div>
    </section>
  </div>

  <section class="section">
    <div class="section-title">Promote Approved Record into Saved Meeting</div>
    <div class="row">
      <select id="promote-target"></select>
      <button class="btn" id="btn-preview" type="button">Preview</button>
      <button class="btn btn-primary" id="btn-promote" type="button">Promote</button>
    </div>
    <pre class="preview" id="promote-preview" hidden></pre>
  </section>

  <section class="section">
    <div class="section-title">Optional Note for Agent on Finish</div>
    <div class="row">
      <input id="feedback-note" type="text" placeholder="Optional instruction returned to your agent when clicking Done…" />
    </div>
  </section>
</div>
<script>
(() => {
  'use strict';
  const TOKEN = "__MINUTES_TOKEN__";
  const $ = (id) => document.getElementById(id);
  let state = { doc: null, meetings: [], feedback: null };

  function setStatus(msg, isError = false) {
    const el = $('status');
    if (!msg) { el.hidden = true; el.textContent = ''; return; }
    el.hidden = false;
    el.textContent = msg;
    el.dataset.error = String(Boolean(isError));
  }

  function clear(node) { while (node && node.firstChild) node.removeChild(node.firstChild); }

  function formatCites(cites) {
    if (!Array.isArray(cites) || cites.length === 0) return '';
    return cites.map((c) => `${c.source_kind || 'ref'}:${c.event_id || ''}`).join(' · ');
  }

  async function api(path, body) {
    const res = await fetch(path, {
      method: body === undefined ? 'GET' : 'POST',
      headers: body === undefined ? {} : {
        'Content-Type': 'application/json',
        'X-Minutes-Token': TOKEN,
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const data = await res.json();
    if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
    return data;
  }

  function render() {
    const doc = state.doc;
    $('doc-title').textContent = doc?.title || 'Live Meeting Doc Review';
    $('doc-sub').textContent = doc
      ? `Session ${doc.session_id} · rev ${doc.revision ?? 0} · Restricted meetings stay excluded from memory prep.`
      : 'No active live doc.';

    const adviceEl = $('advice-list');
    clear(adviceEl);
    const cards = doc?.advice?.cards || [];
    if (cards.length === 0) {
      const p = document.createElement('div');
      p.className = 'empty';
      p.textContent = 'No prep or advice cards yet. Click Prep from Memory to seed cited context.';
      adviceEl.appendChild(p);
    } else {
      for (const c of cards) {
        const card = document.createElement('div');
        card.className = 'card';
        const head = document.createElement('div');
        head.className = 'card-head';
        const txt = document.createElement('div');
        txt.textContent = c.text || '';
        head.appendChild(txt);
        const dis = document.createElement('button');
        dis.type = 'button';
        dis.className = 'btn';
        dis.textContent = 'Dismiss';
        dis.addEventListener('click', () => decide('advice', c.id, 'dismiss'));
        head.appendChild(dis);
        card.appendChild(head);
        const meta = document.createElement('div');
        meta.className = 'meta';
        const cites = formatCites(c.citations);
        meta.textContent = cites ? `${c.author_agent || 'memory'} · ${cites}` : (c.author_agent || 'memory');
        card.appendChild(meta);
        adviceEl.appendChild(card);
      }
    }

    const propEl = $('proposals-list');
    clear(propEl);
    const rows = [];
    for (const item of doc?.decisions?.items || []) rows.push({ section: 'decisions', label: 'Decision', item });
    for (const item of doc?.questions?.items || []) rows.push({ section: 'questions', label: 'Question', item });
    const visible = rows.filter((r) => r.item.status !== 'dismissed');
    visible.sort((a, b) => (a.item.status === 'proposed' ? 0 : 1) - (b.item.status === 'proposed' ? 0 : 1));
    if (visible.length === 0) {
      const p = document.createElement('div');
      p.className = 'empty';
      p.textContent = 'No pending or accepted proposals yet.';
      propEl.appendChild(p);
    } else {
      for (const { section, label, item } of visible) {
        const card = document.createElement('div');
        card.className = 'card';
        const head = document.createElement('div');
        head.className = 'card-head';
        const pill = document.createElement('span');
        pill.className = 'pill';
        pill.dataset.kind = item.status === 'accepted' ? 'accepted' : 'proposed';
        pill.textContent = item.status === 'accepted' ? `${label} · Accepted` : `${label} · Pending`;
        head.appendChild(pill);
        if (item.status === 'proposed') {
          const actions = document.createElement('div');
          actions.className = 'row';
          const acc = document.createElement('button');
          acc.type = 'button';
          acc.className = 'btn btn-primary';
          acc.textContent = 'Accept';
          acc.addEventListener('click', () => decide(section, item.id, 'accept'));
          const dis = document.createElement('button');
          dis.type = 'button';
          dis.className = 'btn';
          dis.textContent = 'Dismiss';
          dis.addEventListener('click', () => decide(section, item.id, 'dismiss'));
          actions.appendChild(acc);
          actions.appendChild(dis);
          head.appendChild(actions);
        }
        card.appendChild(head);
        const body = document.createElement('div');
        body.textContent = item.text || '';
        card.appendChild(body);
        const meta = document.createElement('div');
        meta.className = 'meta';
        const cites = formatCites(item.citations);
        meta.textContent = cites ? `${item.proposed_by || 'agent'} · ${cites}` : (item.proposed_by || 'agent');
        card.appendChild(meta);
        propEl.appendChild(card);
      }
    }

    const notesEl = $('notes-list');
    clear(notesEl);
    const notes = doc?.notes?.entries || [];
    if (notes.length === 0) {
      const p = document.createElement('div'); p.className = 'empty'; p.textContent = 'No notes yet.'; notesEl.appendChild(p);
    } else {
      for (const n of notes) {
        const d = document.createElement('div');
        d.className = 'bullet';
        d.textContent = n.elapsed ? `[${n.elapsed}] ${n.text}` : (n.text || '');
        notesEl.appendChild(d);
      }
    }

    const agendaEl = $('agenda-list');
    clear(agendaEl);
    const agenda = doc?.agenda?.items || [];
    if (agenda.length === 0) {
      const p = document.createElement('div'); p.className = 'empty'; p.textContent = 'No agenda items yet.'; agendaEl.appendChild(p);
    } else {
      for (const a of agenda) {
        const d = document.createElement('div');
        d.className = 'bullet';
        const m = a.status === 'covered' ? '✓' : a.status === 'skipped' ? '–' : '○';
        d.textContent = `${m} ${a.text || ''}`;
        agendaEl.appendChild(d);
      }
    }

    const sel = $('promote-target');
    const prev = sel.value;
    clear(sel);
    const list = state.meetings || [];
    const placeholder = document.createElement('option');
    placeholder.value = '';
    placeholder.textContent = list.length === 0 ? 'No saved meetings found' : 'Choose a saved meeting…';
    sel.appendChild(placeholder);
    for (const m of list) {
      const opt = document.createElement('option'); opt.value = m.path; opt.textContent = m.name; sel.appendChild(opt);
    }
    if (prev && Array.from(sel.options).some((o) => o.value === prev)) sel.value = prev;
    const hasTarget = Boolean(sel.value);
    $('btn-preview').disabled = !hasTarget;
    $('btn-promote').disabled = !hasTarget;
  }

  async function refresh() {
    try {
      state = await api('/api/state');
      render();
    } catch (e) { setStatus(e.message, true); }
  }

  async function decide(section, itemId, action) {
    try {
      const res = await api('/api/decide', { section, itemId, action });
      state.doc = res.doc;
      render();
      setStatus(`${action === 'accept' ? 'Accepted' : 'Dismissed'} ${itemId}.`);
    } catch (e) { setStatus(e.message, true); }
  }

  async function prep() {
    try {
      const res = await api('/api/prep', {
        topic: $('prep-topic').value.trim() || null,
        person: $('prep-person').value.trim() || null,
        limit: 6,
      });
      state.doc = res.doc;
      render();
      const added = (res.adviceAdded || 0) + (res.questionsProposed || 0);
      const personVal = $('prep-person').value.trim();
      if (added === 0 && personVal) {
        setStatus(`No prior history found for ${personVal}; nothing seeded.`);
      } else {
        setStatus(`Seeded ${added} cited local-memory card(s) (restricted meetings excluded).`);
      }
    } catch (e) { setStatus(e.message, true); }
  }

  async function addNote() {
    const text = $('note-input').value.trim();
    if (!text) return;
    try {
      const res = await api('/api/note', { text });
      $('note-input').value = '';
      state.doc = res.doc;
      render();
      setStatus('Added user note.');
    } catch (e) { setStatus(e.message, true); }
  }

  async function addAgenda() {
    const text = $('agenda-input').value.trim();
    if (!text) return;
    try {
      const res = await api('/api/agenda', { text });
      $('agenda-input').value = '';
      state.doc = res.doc;
      render();
      setStatus('Added agenda item.');
    } catch (e) { setStatus(e.message, true); }
  }

  async function promote(dryRun) {
    const sel = $('promote-target');
    const path = sel.value;
    if (!path) { setStatus('Select a saved meeting file first.', true); return; }
    if (!dryRun) {
      const targetName = sel.options[sel.selectedIndex]?.textContent || path;
      const docDate = (state.doc?.created_at || '').slice(0, 10);
      const targetDate = targetName.slice(0, 10);
      const dateMismatch = docDate && /^\d{4}-\d{2}-\d{2}$/.test(targetDate) && targetDate !== docDate;
      const warn = dateMismatch
        ? `This saved meeting (${targetName}) is from ${targetDate}, not this doc's date (${docDate}). Promote approved notes & decisions into ${targetName}?`
        : `Promote approved notes, agenda, and accepted decisions/questions into ${targetName}?`;
      if (!window.confirm(warn)) return;
    }
    try {
      const res = await api('/api/promote', { path, dryRun });
      if (res.doc) state.doc = res.doc;
      const pre = $('promote-preview');
      pre.textContent = res.renderedMarkdown || '';
      pre.hidden = !res.renderedMarkdown;
      render();
      setStatus(dryRun ? 'Preview ready (no files modified).' : (res.wrote ? 'Promoted approved record.' : 'Nothing approved to promote yet.'));
    } catch (e) { setStatus(e.message, true); }
  }

  async function finish() {
    try {
      const feedbackNote = $('feedback-note').value.trim() || null;
      await api('/api/done', { feedbackNote });
      setStatus('Review sent back to your agent. You can close this split.');
      $('btn-done').disabled = true;
      setTimeout(() => { try { window.close(); } catch (_) {} }, 150);
    } catch (e) { setStatus(e.message, true); }
  }

  $('promote-target').addEventListener('change', () => {
    const hasTarget = Boolean($('promote-target').value);
    $('btn-preview').disabled = !hasTarget;
    $('btn-promote').disabled = !hasTarget;
  });
  $('btn-refresh').addEventListener('click', refresh);
  $('btn-prep').addEventListener('click', prep);
  $('btn-note').addEventListener('click', addNote);
  $('btn-agenda').addEventListener('click', addAgenda);
  $('btn-preview').addEventListener('click', () => promote(true));
  $('btn-promote').addEventListener('click', () => promote(false));
  $('btn-done').addEventListener('click', finish);

  // Publish WebMCP tools when supported (e.g., terminal-browser action -- webmcp list/invoke).
  if (navigator.modelContext && typeof navigator.modelContext.registerTool === 'function') {
    try {
      navigator.modelContext.registerTool({
        name: 'minutes_review_get_state',
        description: 'Read the active Minutes Live Doc review state and pending proposals.',
        inputSchema: { type: 'object', properties: {}, additionalProperties: false },
        annotations: { readOnlyHint: true },
        execute: async () => api('/api/state'),
      });
      navigator.modelContext.registerTool({
        name: 'minutes_review_prep_memory',
        description: 'Seed policy-authorized local-memory prep cards into the open review UI.',
        inputSchema: {
          type: 'object',
          properties: {
            topic: { type: 'string' },
            person: { type: 'string' },
          },
          additionalProperties: false,
        },
        annotations: { readOnlyHint: false },
        execute: async (params = {}) => {
          const res = await api('/api/prep', { topic: params.topic || null, person: params.person || null, limit: 6 });
          state.doc = res.doc;
          render();
          return res;
        },
      });
    } catch (_) {}
  }

  refresh();
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use minutes_core::meeting_doc::{AgentSectionWrite, Citation, CitationSourceKind};

    #[test]
    fn launcher_resolution_prefers_custom_then_rex_tb_then_tb_then_rex_then_system() {
        let url = "http://127.0.0.1:4321/";

        // 1. Custom MINUTES_BROWSER wins in auto mode
        let custom = resolve_launch_plan(
            "auto",
            "right",
            url,
            &LaunchEnv {
                minutes_browser: Some("/usr/local/bin/my-browser".into()),
                rex_block: Some("blk-1".into()),
                rex_bin: Some("/opt/homebrew/bin/rex".into()),
                terminal_browser_bin: Some("/opt/homebrew/bin/terminal-browser".into()),
                os: "macos",
            },
        )
        .unwrap();
        assert_eq!(custom.kind, "custom");
        assert_eq!(custom.program, "/usr/local/bin/my-browser");

        // 2. Inside Rex with terminal-browser -> rex split right running terminal-browser
        let rex_tb = resolve_launch_plan(
            "auto",
            "down",
            url,
            &LaunchEnv {
                minutes_browser: None,
                rex_block: Some("blk-9".into()),
                rex_bin: Some("/opt/homebrew/bin/rex".into()),
                terminal_browser_bin: Some("/opt/homebrew/bin/terminal-browser".into()),
                os: "macos",
            },
        )
        .unwrap();
        assert_eq!(rex_tb.kind, "rex+terminal-browser");
        assert!(rex_tb.args.contains(&"--split=down".to_string()));
        assert!(rex_tb.args.contains(&"blk-9".to_string()));

        // 3. Standalone terminal-browser -> terminal-browser open <url> --split right
        let tb_only = resolve_launch_plan(
            "auto",
            "right",
            url,
            &LaunchEnv {
                terminal_browser_bin: Some("/opt/homebrew/bin/terminal-browser".into()),
                os: "macos",
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(tb_only.kind, "terminal-browser");
        assert_eq!(tb_only.args, vec!["open", url, "--split", "right"]);

        // 4. Inside Rex without terminal-browser (remote VM) -> rex open <url>
        let rex_only = resolve_launch_plan(
            "auto",
            "right",
            url,
            &LaunchEnv {
                rex_block: Some("blk-remote".into()),
                rex_bin: Some("/usr/local/bin/rex".into()),
                os: "linux",
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rex_only.kind, "rex");
        assert_eq!(rex_only.args, vec!["open", url]);

        // 5. Fallback to system browser
        let sys = resolve_launch_plan(
            "auto",
            "right",
            url,
            &LaunchEnv {
                os: "macos",
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(sys.kind, "system");
        assert_eq!(sys.program, "/usr/bin/open");

        // 6. Explicit none
        assert!(resolve_launch_plan(
            "none",
            "right",
            url,
            &LaunchEnv {
                os: "macos",
                ..Default::default()
            }
        )
        .is_none());
    }

    fn http_call(
        addr: SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).unwrap();
        let body_str = body.unwrap_or("");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n",
            body_str.len()
        );
        if let Some(t) = token {
            req.push_str(&format!("X-Minutes-Token: {t}\r\n"));
        }
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
        }
        req.push_str("Connection: close\r\n\r\n");
        req.push_str(body_str);
        stream.write_all(req.as_bytes()).unwrap();

        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        let (head, payload) = resp.split_once("\r\n\r\n").unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, payload.to_string())
    }

    #[test]
    fn review_server_enforces_csrf_bounds_and_returns_structured_feedback() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        std::fs::create_dir_all(&meetings_dir).unwrap();
        let target_meeting = meetings_dir.join("2026-05-01-sync.md");
        std::fs::write(
            &target_meeting,
            "---\ntitle: Q3 Sync\ntype: meeting\ndate: 2026-05-01T10:00:00Z\nduration: 20m\n---\n\n## Transcript\n\n[Mat 0:00] Looks good.\n",
        )
        .unwrap();
        let outside = dir.path().join("outside.md");
        std::fs::write(&outside, "# Outside\n").unwrap();

        let allow = dir.path().join("agents.allow");
        std::fs::write(
            &allow,
            "claude: live_doc.outline, live_doc.advice, live_doc.questions, live_doc.decisions\n",
        )
        .unwrap();
        let store = MeetingDocStore::in_dir(dir.path().join("live-doc"), allow, None);
        store.init("sess-rev", Some("Q3 Sync".into()), &[]).unwrap();
        store
            .apply_agent_write(AgentSectionWrite {
                session_id: Some("sess-rev".into()),
                section: SectionKind::Decisions,
                expected_rev: 0,
                agent_id: "claude".into(),
                content: "Hold Pro at $29/mo".into(),
                citations: vec![Citation {
                    event_id: "line-1".into(),
                    source_kind: CitationSourceKind::TranscriptFinal,
                }],
                ttl_secs: None,
            })
            .unwrap();

        let config = Config {
            output_dir: meetings_dir.clone(),
            ..Default::default()
        };
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "test-csrf-token-123".to_string();
        let stop = Arc::new(AtomicBool::new(false));

        let store_bg = store.clone();
        let config_bg = config.clone();
        let token_bg = token.clone();
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            serve_review_on_listener(
                listener,
                &store_bg,
                &config_bg,
                Some("sess-rev".into()),
                token_bg,
                Duration::from_secs(10),
                stop_bg,
            )
            .unwrap()
        });

        // 1. GET / returns HTML containing the token and WebMCP hooks
        let (st, html) = http_call(addr, "GET", "/", None, None);
        assert_eq!(st, 200);
        assert!(html.contains("test-csrf-token-123"));
        assert!(html.contains("minutes_review_get_state"));

        // 2. POST without CSRF token is rejected with 403
        let (st, _) = http_call(
            addr,
            "POST",
            "/api/decide",
            None,
            Some(r#"{"section":"decisions","itemId":"d1","action":"accept"}"#),
        );
        assert_eq!(st, 403);

        // 3. POST with CSRF token accepts d1
        let (st, _) = http_call(
            addr,
            "POST",
            "/api/decide",
            Some(&token),
            Some(r#"{"section":"decisions","itemId":"d1","action":"accept"}"#),
        );
        assert_eq!(st, 200);

        // 4. Add a user note
        let (st, _) = http_call(
            addr,
            "POST",
            "/api/note",
            Some(&token),
            Some(r#"{"text":"Confirm enterprise cap"}"#),
        );
        assert_eq!(st, 200);

        // 5. Promote rejects files outside meetings_dir
        let outside_body =
            serde_json::json!({ "path": outside.to_string_lossy(), "dryRun": false }).to_string();
        let (st, err_body) = http_call(
            addr,
            "POST",
            "/api/promote",
            Some(&token),
            Some(&outside_body),
        );
        assert_eq!(st, 400);
        assert!(err_body.contains("meetings folder"));

        // 6. Promote succeeds inside meetings_dir
        let target_body =
            serde_json::json!({ "path": target_meeting.to_string_lossy(), "dryRun": false })
                .to_string();
        let (st, _) = http_call(
            addr,
            "POST",
            "/api/promote",
            Some(&token),
            Some(&target_body),
        );
        assert_eq!(st, 200);

        // 7. Done closes server and returns structured feedback
        let (st, _) = http_call(
            addr,
            "POST",
            "/api/done",
            Some(&token),
            Some(r#"{"feedbackNote":"Draft follow-up email with Pro pricing"}"#),
        );
        assert_eq!(st, 200);

        let feedback = handle.join().unwrap();
        assert!(feedback.completed);
        assert_eq!(feedback.accepted, vec!["decisions:d1"]);
        assert_eq!(feedback.notes_added, vec!["Confirm enterprise cap"]);
        assert_eq!(
            feedback.feedback_note.as_deref(),
            Some("Draft follow-up email with Pro pricing")
        );
        assert!(feedback.promoted_path.is_some());
        let merged = std::fs::read_to_string(&target_meeting).unwrap();
        assert!(merged.contains("Hold Pro at $29/mo"));
        assert!(merged.contains("Confirm enterprise cap"));
    }
}
