//! Auto-detect video/voice calls and prompt the user to start recording.
//!
//! Detection strategy: poll for known call-app processes while any audio input
//! is actively capturing. Two signals together (process running + mic active)
//! give high confidence with minimal false positives. When CoreAudio can
//! attribute the capture to a process, the mic signal is narrowed to the
//! process family of the app (native binary or browser) being checked, so a
//! dictation tool holding the mic does not validate an idle call app or a
//! stale meeting tab (#244).
//!
//! Currently macOS-only. The detection functions (`running_process_names`,
//! `is_mic_in_use`) use CoreAudio and `ps`. Windows/Linux would need
//! alternative implementations behind `cfg(target_os)` gates.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use minutes_core::config::{CallDetectionConfig, Config};
use tauri::{Emitter, Manager};

#[path = "call_auto_record.rs"]
mod auto_record;

fn log_call_detect_event(
    level: &str,
    action: &str,
    app_name: Option<&str>,
    process_name: Option<&str>,
    extra: serde_json::Value,
) {
    minutes_core::logging::append_log(&serde_json::json!({
        "ts": chrono::Local::now().to_rfc3339(),
        "level": level,
        "step": "call_detect",
        "file": "",
        "extra": {
            "action": action,
            "app_name": app_name,
            "process_name": process_name,
            "details": extra,
        }
    }))
    .ok();
}

/// State for the call detection background loop.
pub struct CallDetector {
    config: Mutex<CallDetectionConfig>,
    input_cache: Mutex<Option<CachedAudioInput>>,
    /// Last observed active call session. We still re-arm on call end/start,
    /// but we also re-notify the same active app after a short interval so
    /// back-to-back meetings and sticky Zoom states don't go silent forever.
    active_call: Mutex<Option<ActiveCallState>>,
    /// Browser tab probing is slower and lower-confidence than native app
    /// detection, so keep it on its own cadence instead of every call-detect
    /// poll when the mic is hot.
    browser_probe_next_allowed_at: Mutex<Option<Instant>>,
    /// Back off individual browsers after Apple Events / automation failures so
    /// one denied path does not get retried every poll or suppress other browsers.
    browser_probe_backoff_until: Mutex<HashMap<String, Instant>>,
    /// Recent successful browser-based Meet detection. Prevents fast native-app
    /// polling from immediately relabeling the same active session as Slack.
    /// Remembers which browser produced the hit so the window only counts
    /// while that browser holds input (see `browser_hit_has_active_input`).
    recent_google_meet_until: Mutex<Option<BrowserSticky>>,
    /// Recent successful browser-based Teams detection. Same role as the Meet
    /// sticky field but for Microsoft Teams in a browser tab.
    recent_teams_web_until: Mutex<Option<BrowserSticky>>,
    /// Log mic-gate transitions once instead of spamming every poll.
    last_mic_live: Mutex<Option<bool>>,
    /// Set once a poll is skipped because Live or dictation holds the mic
    /// without input attribution, so the skip is logged once per stretch.
    self_audio_skip_logged: AtomicBool,
}

/// Payload emitted to the frontend when a call is detected.
#[derive(Clone, serde::Serialize)]
pub struct CallDetectedPayload {
    pub app_name: String,
    pub process_name: String,
    /// `true` for follow-up reminders about the same ongoing call.
    /// The frontend should NOT steal focus on reminders.
    pub is_reminder: bool,
}

/// Emitted when the call app that triggered the current recording is no
/// longer detected. The frontend shows a countdown banner with Stop now /
/// Keep recording, and the backend arms a cancellable auto-stop timer.
#[derive(Clone, serde::Serialize)]
pub struct CallEndedPayload {
    pub app_name: String,
    pub process_name: String,
    pub countdown_secs: u64,
}

/// Handles shared with the desktop app state so this module can observe and
/// arm the auto-stop countdown without having to reach into `commands::AppState`
/// directly.
#[derive(Clone)]
pub struct CallEndAutoStopHandles {
    pub recording_started_by_call_detect: Arc<AtomicBool>,
    pub countdown_cancel: Arc<AtomicBool>,
    pub countdown_active: Arc<AtomicBool>,
    pub countdown_terminal_state: Arc<AtomicU8>,
    pub stop_flag: Arc<AtomicBool>,
}

#[derive(Clone)]
struct ActiveCallState {
    process_name: String,
    display_name: String,
    last_notified_at: Instant,
    /// Set after `call:ended` has been emitted for the current session.
    /// Keeps repeated "no longer detected" polls from re-arming the
    /// countdown if the user hit "Keep recording".
    call_end_fired: bool,
}

enum DetectionTransition {
    NewSession,
    Reminder,
    Noop,
}

#[derive(Debug, PartialEq, Eq)]
enum DetectActiveCallResult {
    Detected {
        display_name: String,
        process_name: String,
    },
    PermissionWarning {
        browser_app: String,
    },
    None,
}

/// Decision the detector's polling loop makes when `detect_active_call`
/// returns `None`. Extracted as an enum so the invariants can be exercised
/// by a unit test without spinning up the full poll thread.
#[derive(Debug, PartialEq, Eq)]
enum NoCallDecision {
    /// A countdown is already ticking — let its thread own the lifecycle.
    /// Skip all state mutation and logging for this poll.
    DeferToCountdown,
    /// Active call ended and nothing is armed yet — fire the countdown if
    /// an active session exists that hasn't already fired.
    ArmCountdown,
    /// We already emitted `call:ended`, but the active atomic is no longer
    /// set and no explicit cancellation was observed. Re-arm instead of
    /// clearing so an orphaned countdown cannot leave recording running.
    RearmCountdown,
    /// No recording is in scope for auto-stop — safe to clear any stale
    /// `active_call` state and emit the "cleared" log.
    ClearIfStale,
}

/// What one detector poll does while Minutes itself may be holding audio.
#[derive(Debug, PartialEq, Eq)]
enum MinutesAudioPollPolicy {
    /// Run normal detection, clearing and reminders.
    Detect,
    /// A recording owns the session: skip detection for this poll.
    SkipForRecording,
    /// Live transcript or dictation is holding the mic and per-process input
    /// attribution is unavailable, so a hit could be Minutes' own audio. Skip
    /// new detections but keep any call that was already detected: Live and
    /// dictation capture only the microphone, so the user still needs the
    /// call banner to record the other side (#1110).
    SkipKeepingActiveCall,
}

fn decide_minutes_audio_poll_policy(
    is_recording: bool,
    minutes_audio_active: bool,
    started_by_call_detect: bool,
    stop_when_call_ends: bool,
    input_attribution_available: bool,
) -> MinutesAudioPollPolicy {
    if is_recording {
        if started_by_call_detect && stop_when_call_ends {
            return MinutesAudioPollPolicy::Detect;
        }
        return MinutesAudioPollPolicy::SkipForRecording;
    }
    if minutes_audio_active && !input_attribution_available {
        return MinutesAudioPollPolicy::SkipKeepingActiveCall;
    }
    // With per-process attribution, browser and native hits require the call
    // app's own process family to hold input (#244, 1052ed06), so Minutes'
    // own Live or dictation stream cannot fabricate a call.
    MinutesAudioPollPolicy::Detect
}

fn decide_no_call_action(
    is_recording: bool,
    started_by_call_detect: bool,
    stop_when_call_ends: bool,
    countdown_active: bool,
    call_end_fired: bool,
    terminal_state: crate::commands::CallEndCountdownTerminalState,
) -> NoCallDecision {
    if countdown_active {
        return NoCallDecision::DeferToCountdown;
    }
    if is_recording && started_by_call_detect && stop_when_call_ends {
        if call_end_fired {
            if terminal_state != crate::commands::CallEndCountdownTerminalState::None {
                NoCallDecision::ClearIfStale
            } else {
                NoCallDecision::RearmCountdown
            }
        } else {
            NoCallDecision::ArmCountdown
        }
    } else {
        NoCallDecision::ClearIfStale
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MeetingProvider {
    GoogleMeet,
    TeamsWeb,
}

impl MeetingProvider {
    /// Returns (display name, process sentinel) for the provider. The sentinel
    /// is the same opaque string stored in `CallDetectionConfig::apps`.
    fn names(self) -> (&'static str, &'static str) {
        match self {
            MeetingProvider::GoogleMeet => ("Google Meet", "google-meet"),
            MeetingProvider::TeamsWeb => ("Teams", "teams-web"),
        }
    }

    fn sticky_duration(self) -> Duration {
        match self {
            MeetingProvider::GoogleMeet => Duration::from_secs(GOOGLE_MEET_STICKY_SECS),
            MeetingProvider::TeamsWeb => Duration::from_secs(TEAMS_WEB_STICKY_SECS),
        }
    }
}

fn detected_for(provider: MeetingProvider) -> DetectActiveCallResult {
    let (display_name, process_name) = provider.names();
    DetectActiveCallResult::Detected {
        display_name: display_name.into(),
        process_name: process_name.into(),
    }
}

/// A browser-tab meeting hit that is still trusted between two probes.
#[derive(Debug, Clone, Copy)]
struct BrowserSticky {
    until: Instant,
    /// Browser whose tab produced the hit. The window only counts while this
    /// browser, not any process, holds input (`browser_hit_has_active_input`).
    browser: &'static BrowserSpec,
}

fn remember_sticky(
    sticky: &Mutex<Option<BrowserSticky>>,
    ttl: Duration,
    browser: &'static BrowserSpec,
) {
    *sticky.lock().unwrap() = Some(BrowserSticky {
        until: Instant::now() + ttl,
        browser,
    });
}

/// The sticky hit while its window is open; clears the slot once expired.
fn sticky_alive(sticky: &Mutex<Option<BrowserSticky>>) -> Option<BrowserSticky> {
    let mut guard = sticky.lock().unwrap();
    match *guard {
        Some(hit) if Instant::now() < hit.until => Some(hit),
        Some(_) => {
            *guard = None;
            None
        }
        None => None,
    }
}

fn is_low_confidence_native_call_app(app: &str) -> bool {
    matches!(app.to_ascii_lowercase().as_str(), "slack")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunningProcess {
    pid: u32,
    ppid: u32,
    name: String,
}

fn process_name_matches_config_app(config_app: &str, process_name: &str) -> bool {
    // Teams changed its executable name; preserve existing configurations.
    if minutes_core::config::auto_record_app_id(config_app) == Some("MSTeams")
        && minutes_core::config::auto_record_app_id(process_name) == Some("MSTeams")
    {
        return true;
    }
    let config_lower = config_app.to_lowercase();
    let process_lower = process_name.to_lowercase();
    // Exact match (most common) or the config name is a prefix/suffix of
    // the binary name (e.g. "zoom.us" matches "zoom.us"), but NOT a mere
    // substring of a longer daemon name.
    process_lower == config_lower
        || process_lower.starts_with(&format!("{}.", config_lower))
        || process_lower.starts_with(&format!("{} ", config_lower))
}

/// Add every descendant (through ppid, transitively) of the pids already in
/// `family`.
fn expand_process_family(family: &mut HashSet<u32>, processes: &[RunningProcess]) {
    let mut changed = true;
    while changed {
        changed = false;
        for process in processes {
            if family.contains(&process.ppid) && family.insert(process.pid) {
                changed = true;
            }
        }
    }
}

fn native_app_candidate_process_pids(
    config_app: &str,
    processes: &[RunningProcess],
) -> HashSet<u32> {
    let mut candidates: HashSet<u32> = processes
        .iter()
        .filter(|process| process_name_matches_config_app(config_app, &process.name))
        .map(|process| process.pid)
        .collect();
    expand_process_family(&mut candidates, processes);
    candidates
}

fn native_app_has_active_input(
    config_app: &str,
    processes: &[RunningProcess],
    active_input_pids: &HashSet<u32>,
) -> bool {
    let candidate_pids = native_app_candidate_process_pids(config_app, processes);
    candidate_pids
        .iter()
        .any(|pid| active_input_pids.contains(pid))
}

/// PIDs of the browser process family rooted at the processes whose binary
/// name is exactly `root`, expanded through pid/ppid. Exact on purpose: the
/// prefix matcher used for native apps would let "Google Chrome" absorb
/// "Google Chrome Canary" and its whole tree, so Canary holding the mic would
/// validate a stale Chrome sticky.
fn browser_family_pids(root: &str, processes: &[RunningProcess]) -> HashSet<u32> {
    let mut family: HashSet<u32> = processes
        .iter()
        .filter(|process| process.name.eq_ignore_ascii_case(root))
        .map(|process| process.pid)
        .collect();
    expand_process_family(&mut family, processes);
    family
}

/// Whether a browser-tab meeting hit (fresh probe result or open sticky
/// window) is backed by input from the browser that produced it.
///
/// Attribution-gated when the browser has a dogfooded process-family root and
/// per-process input attribution is available: some pid in that family must
/// be capturing. Otherwise any live mic passes, which keeps the pre-#244
/// behavior for Safari and for roots not dogfooded yet.
fn browser_hit_has_active_input(
    browser: &BrowserSpec,
    mic_live: bool,
    processes: Option<&[RunningProcess]>,
    active_input_pids: Option<&HashSet<u32>>,
) -> bool {
    match (browser.attribution, processes, active_input_pids) {
        (BrowserAttribution::ProcessFamily { root }, Some(processes), Some(active_input_pids)) => {
            browser_family_pids(root, processes)
                .iter()
                .any(|pid| active_input_pids.contains(pid))
        }
        _ => mic_live,
    }
}

enum BrowserMeetProbe {
    Detected {
        provider: MeetingProvider,
        /// Browser whose tab matched; the hit is gated on its input.
        browser: &'static BrowserSpec,
    },
    PermissionDenied {
        browser_app: String,
    },
    /// A browser holding input could not be read: its tab query failed, or
    /// an earlier failure put it in backoff. That says nothing about whether
    /// a meeting tab is open, so it must not end a call that is already
    /// being tracked. A Chrome window closing while the AppleScript walks
    /// `windows` was enough to stop a live recording mid-call.
    Inconclusive {
        browser: &'static BrowserSpec,
    },
    NoBrowserProcesses,
    NoMatch,
}

const SAME_APP_REMINDER_SECS: u64 = 20;
const BROWSER_PROBE_INTERVAL_SECS: u64 = 15;
const BROWSER_PROBE_BACKOFF_SECS: u64 = 300;
const GOOGLE_MEET_STICKY_SECS: u64 = 20;
const TEAMS_WEB_STICKY_SECS: u64 = 20;

impl CallDetector {
    pub fn new(config: CallDetectionConfig) -> Self {
        Self {
            config: Mutex::new(config),
            input_cache: Mutex::new(None),
            active_call: Mutex::new(None),
            browser_probe_next_allowed_at: Mutex::new(None),
            browser_probe_backoff_until: Mutex::new(HashMap::new()),
            recent_google_meet_until: Mutex::new(None),
            recent_teams_web_until: Mutex::new(None),
            last_mic_live: Mutex::new(None),
            self_audio_skip_logged: AtomicBool::new(false),
        }
    }

    /// Returns whether this stretch of self-audio skips was already logged.
    fn note_self_audio_skip(&self) -> bool {
        self.self_audio_skip_logged.swap(true, Ordering::Relaxed)
    }

    fn reset_self_audio_skip(&self) {
        self.self_audio_skip_logged.store(false, Ordering::Relaxed);
    }

    fn current_config(&self) -> CallDetectionConfig {
        self.config.lock().unwrap().clone()
    }

    fn reload_config(&self) -> CallDetectionConfig {
        let latest = Config::load().call_detection;
        let mut guard = self.config.lock().unwrap();
        *guard = latest.clone();
        latest
    }

    /// Start the background detection loop. Runs in its own thread.
    pub fn start(
        self: Arc<Self>,
        app: tauri::AppHandle,
        recording: Arc<AtomicBool>,
        dictation_active: Arc<AtomicBool>,
        live_transcript_active: Arc<AtomicBool>,
        _processing: Arc<AtomicBool>,
        auto_stop: CallEndAutoStopHandles,
    ) {
        let startup_config = self.current_config();
        let interval = Duration::from_secs(startup_config.poll_interval_secs.max(1));
        eprintln!(
            "[call-detect] started — polling every {}s for {:?}",
            interval.as_secs(),
            startup_config.apps
        );
        log_call_detect_event(
            "info",
            "started",
            None,
            None,
            serde_json::json!({
                "poll_interval_secs": interval.as_secs(),
                "apps": startup_config.apps,
            }),
        );

        std::thread::spawn(move || {
            let mut input_probe = AudioInputProbe::default();
            // Initial delay to let the app finish launching
            std::thread::sleep(Duration::from_secs(5));

            let mut automatic_starts = auto_record::AutomaticStarts::default();
            loop {
                let config = self.reload_config();
                if !config.enabled {
                    *self.input_cache.lock().unwrap() = None;
                    input_probe.client = None;
                    if let Some(previous) = self.clear_active_call() {
                        log_call_detect_event(
                            "info",
                            "cleared",
                            None,
                            Some(&previous),
                            serde_json::json!({
                                "reason": "call detection disabled"
                            }),
                        );
                    }
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }

                let interval = Duration::from_secs(config.poll_interval_secs.max(1));
                std::thread::sleep(interval);

                let is_recording = recording.load(Ordering::Relaxed);
                let minutes_audio_active = dictation_active.load(Ordering::Relaxed)
                    || live_transcript_active.load(Ordering::Relaxed);
                let started_by_call_detect = auto_stop
                    .recording_started_by_call_detect
                    .load(Ordering::Relaxed);

                // When a recording owns the session (manual `minutes record`,
                // hotkey), skip detection. Only observe calls when the
                // detector's own banner launched this recording AND the user
                // opted into auto-stop.
                //
                // Live transcript and dictation are different: they capture
                // only the microphone. Clearing an already-detected call when
                // they start (as 1a3c3d1e did) hid the only path that records
                // the other side (#1110). Keep detecting when input attribution
                // can rule out Minutes' own audio, and never drop a call that
                // was detected before the session started.
                // With auto-start disabled, skip owned recordings before any
                // CoreAudio work. With auto-start enabled, observe calls so a
                // manual stop cannot immediately re-arm automatic recording.
                if is_recording
                    && !config.auto_record
                    && !(started_by_call_detect && config.stop_when_call_ends)
                {
                    continue;
                }
                let processes = running_processes();
                let input = call_input_snapshot(
                    &config,
                    &processes,
                    &mut self.input_cache.lock().unwrap(),
                    Instant::now(),
                    |attribution| input_probe.sample(attribution),
                );
                let input_attribution_available = input.active_input_pids.is_some();
                match decide_minutes_audio_poll_policy(
                    is_recording,
                    minutes_audio_active,
                    started_by_call_detect,
                    config.stop_when_call_ends,
                    input_attribution_available,
                ) {
                    MinutesAudioPollPolicy::Detect => {}
                    MinutesAudioPollPolicy::SkipForRecording => {
                        // Remember calls already covered by a manual recording.
                        // Stopping that recording must not authorize an auto-start.
                        if config.auto_record {
                            match self.detect_active_call(&config, &processes, &input) {
                                DetectActiveCallResult::Detected { process_name, .. } => {
                                    automatic_starts.observe(&process_name, Instant::now(), true);
                                }
                                DetectActiveCallResult::None => {
                                    automatic_starts.observe_no_call(Instant::now())
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }
                    MinutesAudioPollPolicy::SkipKeepingActiveCall => {
                        if !self.note_self_audio_skip() {
                            log_call_detect_event(
                                "info",
                                "minutes_audio_skip",
                                None,
                                self.active_call_snapshot()
                                    .as_ref()
                                    .map(|(process, _, _)| process.as_str()),
                                serde_json::json!({
                                    "reason": "minutes audio active without input attribution; keeping any detected call",
                                }),
                            );
                        }
                        continue;
                    }
                }
                self.reset_self_audio_skip();

                match self.detect_active_call(&config, &processes, &input) {
                    DetectActiveCallResult::Detected {
                        display_name,
                        process_name,
                    } => {
                        // One attempt per observed call, including failed or blocked
                        // starts. Reminders and manual Stop must never restart it.
                        let should_attempt = automatic_starts.observe(
                            &process_name,
                            Instant::now(),
                            config.auto_record_enabled_for(&process_name),
                        );
                        if should_attempt {
                            let state = app.state::<crate::commands::AppState>();
                            match crate::commands::start_automatic_call_recording(
                                app.clone(),
                                &state,
                                &process_name,
                            ) {
                                Ok(()) => {
                                    log_call_detect_event(
                                        "info",
                                        "auto_record_requested",
                                        Some(&display_name),
                                        Some(&process_name),
                                        serde_json::json!({"source": "native_app_input", "capture": "native_only"}),
                                    );
                                    self.note_active_call(&process_name, &display_name);
                                    continue;
                                }
                                Err(reason) => {
                                    log_call_detect_event(
                                        "warn",
                                        "auto_record_skipped",
                                        Some(&display_name),
                                        Some(&process_name),
                                        serde_json::json!({"source": "native_app_input", "reason": reason}),
                                    );
                                    crate::commands::show_user_notification(
                                        &app,
                                        "Automatic recording did not start",
                                        &reason,
                                    );
                                }
                            }
                        }
                        // Call came back (same app): if the previous call
                        // already fired a countdown that the user dismissed
                        // with "Keep recording", clear the latch so a later
                        // call-end can re-arm the auto-stop prompt. If a
                        // countdown is still ticking from a transient "no
                        // call" poll (e.g. Zoom hiccup, user coming back from
                        // mute), cancel it — the user is back on the call and
                        // doesn't want auto-stop to fire in the middle of it.
                        if is_recording && started_by_call_detect {
                            if auto_stop.countdown_active.load(Ordering::Relaxed) {
                                auto_stop.countdown_cancel.store(true, Ordering::Relaxed);
                                log_call_detect_event(
                                    "info",
                                    "call_end_countdown_cancelled_by_redetect",
                                    Some(&display_name),
                                    Some(&process_name),
                                    serde_json::json!({
                                        "reason": "same call re-detected while countdown was ticking",
                                    }),
                                );
                            }
                            self.reset_call_end_latch();
                        }
                        match self.note_active_call(&process_name, &display_name) {
                            DetectionTransition::Noop => {}
                            transition => {
                                let is_reminder =
                                    matches!(transition, DetectionTransition::Reminder);
                                let action = if is_reminder { "reminder" } else { "detected" };
                                eprintln!(
                                    "[call-detect] {}: {} ({})",
                                    action, display_name, process_name
                                );
                                let recording_active = recording.load(Ordering::Relaxed);
                                log_call_detect_event(
                                    "info",
                                    action,
                                    Some(&display_name),
                                    Some(&process_name),
                                    serde_json::json!({
                                        "recording_active": recording_active,
                                        "reminder_interval_secs": SAME_APP_REMINDER_SECS,
                                    }),
                                );

                                // Repeat the system prompt while recording is still
                                // off. A logged "reminder" that never reaches the
                                // user is worse than a little notification noise.
                                if !is_reminder || !recording_active {
                                    let body = if is_reminder {
                                        "Recording is still off. Open Minutes to start recording."
                                    } else {
                                        "Open Minutes to start recording"
                                    };
                                    crate::commands::show_user_notification(
                                        &app,
                                        &format!("{} call detected", display_name),
                                        body,
                                    );
                                }

                                app.emit(
                                    "call:detected",
                                    CallDetectedPayload {
                                        app_name: display_name,
                                        process_name,
                                        is_reminder,
                                    },
                                )
                                .ok();
                            }
                        }
                    }
                    DetectActiveCallResult::PermissionWarning { browser_app } => {
                        if let Some(previous) = self.clear_active_call() {
                            log_call_detect_event(
                                "info",
                                "cleared",
                                None,
                                Some(&previous),
                                serde_json::json!({
                                    "reason": "browser automation permission required"
                                }),
                            );
                        }
                        crate::commands::show_user_notification(
                            &app,
                            "Browser meeting detection needs access",
                            &format!(
                                "Allow Minutes to control {} in System Settings > Privacy & Security > Automation so Meet and Teams detection can see browser tabs.",
                                browser_app
                            ),
                        );
                    }
                    DetectActiveCallResult::None => {
                        automatic_starts.observe_no_call(Instant::now());
                        // A countdown already in flight owns the lifecycle.
                        // Without this guard any atomics flip mid-countdown
                        // (recording transiently going false, started_by
                        // cleared by a stray cmd_start_recording, etc.)
                        // orphans the countdown: the ClearIfStale arm below
                        // would wipe active_call and a later detector tick
                        // couldn't observe the ended call anymore even
                        // though the user's intent was still to auto-stop.
                        // This is the bug athal7 hit in issue #129.
                        let countdown_active = auto_stop.countdown_active.load(Ordering::Relaxed);
                        let active_snapshot = self.active_call_snapshot();
                        let call_end_fired = active_snapshot
                            .as_ref()
                            .map(|(_, _, already_fired)| *already_fired)
                            .unwrap_or(false);
                        let terminal_state =
                            crate::commands::CallEndCountdownTerminalState::from_u8(
                                auto_stop.countdown_terminal_state.load(Ordering::Relaxed),
                            );
                        match decide_no_call_action(
                            is_recording,
                            started_by_call_detect,
                            config.stop_when_call_ends,
                            countdown_active,
                            call_end_fired,
                            terminal_state,
                        ) {
                            NoCallDecision::DeferToCountdown => {}
                            NoCallDecision::ArmCountdown => {
                                if let Some((process_name, display_name, already_fired)) =
                                    active_snapshot
                                {
                                    if !already_fired {
                                        self.mark_call_end_fired();
                                        self.arm_call_end_countdown(
                                            &app,
                                            &auto_stop,
                                            &recording,
                                            &display_name,
                                            &process_name,
                                            config.call_end_stop_countdown_secs,
                                        );
                                    }
                                }
                            }
                            NoCallDecision::RearmCountdown => {
                                if let Some((process_name, display_name, _)) = active_snapshot {
                                    log_call_detect_event(
                                        "warn",
                                        "call_end_countdown_rearmed",
                                        Some(&display_name),
                                        Some(&process_name),
                                        serde_json::json!({
                                            "reason": "countdown latch was set but countdown_active was false before explicit cancellation or timer firing"
                                        }),
                                    );
                                    self.arm_call_end_countdown(
                                        &app,
                                        &auto_stop,
                                        &recording,
                                        &display_name,
                                        &process_name,
                                        config.call_end_stop_countdown_secs,
                                    );
                                }
                            }
                            NoCallDecision::ClearIfStale => {
                                if let Some(previous) = self.clear_active_call() {
                                    log_call_detect_event(
                                        "info",
                                        "cleared",
                                        None,
                                        Some(&previous),
                                        serde_json::json!({
                                            "reason": "no active call detected on current poll"
                                        }),
                                    );
                                    // The banner is only hidden by user action or
                                    // `call:ended`; without this a call that ended
                                    // outside a recording left it (and Go Live's
                                    // call routing) pointing at a stale call.
                                    app.emit("call:cleared", ()).ok();
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    /// Emit `call:ended` to the frontend and spawn a thread that auto-stops
    /// the recording when the countdown elapses, unless the user cancels.
    /// Returns immediately; the thread owns its own wakeup cadence.
    fn arm_call_end_countdown(
        &self,
        app: &tauri::AppHandle,
        auto_stop: &CallEndAutoStopHandles,
        recording: &Arc<AtomicBool>,
        display_name: &str,
        process_name: &str,
        countdown_secs: u64,
    ) {
        // Bail if another countdown is already in flight. The UI should only
        // ever see one active banner per call-end transition.
        if auto_stop
            .countdown_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        auto_stop.countdown_terminal_state.store(
            crate::commands::CallEndCountdownTerminalState::None as u8,
            Ordering::Relaxed,
        );
        auto_stop.countdown_cancel.store(false, Ordering::Relaxed);

        let secs = countdown_secs.max(1);
        eprintln!(
            "[call-detect] call ended: {} ({}). Auto-stop armed for {}s",
            display_name, process_name, secs
        );
        log_call_detect_event(
            "info",
            "call_ended",
            Some(display_name),
            Some(process_name),
            serde_json::json!({
                "countdown_secs": secs,
                "reason": "call app no longer detected while recording",
            }),
        );

        app.emit(
            "call:ended",
            CallEndedPayload {
                app_name: display_name.to_string(),
                process_name: process_name.to_string(),
                countdown_secs: secs,
            },
        )
        .ok();

        let app_for_thread = app.clone();
        let cancel = auto_stop.countdown_cancel.clone();
        let active = auto_stop.countdown_active.clone();
        let terminal_state = auto_stop.countdown_terminal_state.clone();
        let started_by = auto_stop.recording_started_by_call_detect.clone();
        let stop_flag = auto_stop.stop_flag.clone();
        let recording_flag = recording.clone();
        let display_for_thread = display_name.to_string();
        let process_for_thread = process_name.to_string();

        std::thread::spawn(move || {
            // Poll every 250ms so cancellation and external stops are snappy
            // without busy-spinning.
            let tick = Duration::from_millis(250);
            let total = Duration::from_secs(secs);
            let start = Instant::now();
            loop {
                std::thread::sleep(tick);

                if cancel.load(Ordering::Relaxed) {
                    let reason = crate::commands::CallEndCountdownTerminalState::from_u8(
                        terminal_state.load(Ordering::Relaxed),
                    );
                    eprintln!(
                        "[call-detect] auto-stop cancelled for {} ({:?})",
                        display_for_thread, reason
                    );
                    log_call_detect_event(
                        "info",
                        "call_end_countdown_cancelled",
                        Some(&display_for_thread),
                        Some(&process_for_thread),
                        serde_json::json!({
                            "reason": format!("{reason:?}").to_lowercase(),
                        }),
                    );
                    active.store(false, Ordering::Relaxed);
                    app_for_thread.emit("call:end-countdown:cancelled", ()).ok();
                    return;
                }

                if !recording_flag.load(Ordering::Relaxed) {
                    eprintln!("[call-detect] auto-stop aborted — recording already stopped");
                    terminal_state.store(
                        crate::commands::CallEndCountdownTerminalState::RecordingStopped as u8,
                        Ordering::Relaxed,
                    );
                    cancel.store(true, Ordering::Relaxed);
                    active.store(false, Ordering::Relaxed);
                    app_for_thread.emit("call:end-countdown:cancelled", ()).ok();
                    return;
                }

                if start.elapsed() >= total {
                    // Timer elapsed: fire stop via the same mechanism as the
                    // "Stop" button. `request_stop` would require AppState;
                    // the stop_flag is what the recording loop observes.
                    eprintln!(
                        "[call-detect] auto-stop firing stop for {}",
                        display_for_thread
                    );
                    log_call_detect_event(
                        "info",
                        "call_end_auto_stop_fired",
                        Some(&display_for_thread),
                        None,
                        serde_json::json!({ "countdown_secs": secs }),
                    );
                    stop_flag.store(true, Ordering::Relaxed);
                    started_by.store(false, Ordering::Relaxed);
                    terminal_state.store(
                        crate::commands::CallEndCountdownTerminalState::AutoStopFired as u8,
                        Ordering::Relaxed,
                    );
                    cancel.store(true, Ordering::Relaxed);
                    active.store(false, Ordering::Relaxed);
                    app_for_thread.emit("call:end-countdown:fired", ()).ok();
                    return;
                }
            }
        });
    }

    fn note_mic_state(&self, mic_live: bool) -> bool {
        let mut last = self.last_mic_live.lock().unwrap();
        if last.is_some() && *last == Some(mic_live) {
            return false;
        }
        let just_activated = *last == Some(false) && mic_live;
        *last = Some(mic_live);
        log_call_detect_event(
            "info",
            if mic_live {
                "mic_gate_active"
            } else {
                "mic_gate_inactive"
            },
            None,
            None,
            serde_json::json!({ "mic_live": mic_live }),
        );
        just_activated
    }

    /// Check if any configured call app is active.
    fn detect_active_call(
        &self,
        config: &CallDetectionConfig,
        processes: &[RunningProcess],
        input: &AudioInputSnapshot,
    ) -> DetectActiveCallResult {
        let mic_live = input.mic_live;
        let active_input_pids = input.active_input_pids.as_ref();
        let mic_just_activated = self.note_mic_state(mic_live);

        self.detect_active_call_from_process_snapshot(
            config,
            mic_live,
            processes,
            active_input_pids,
            mic_just_activated,
            |detector, running, has_google_meet, has_teams_web| {
                if has_google_meet || has_teams_web {
                    detector.schedule_next_browser_probe();
                    Some(detector.detect_browser_meeting(
                        running,
                        has_google_meet,
                        has_teams_web,
                        |browser| {
                            browser_hit_has_active_input(
                                browser,
                                mic_live,
                                Some(processes),
                                active_input_pids,
                            )
                        },
                    ))
                } else {
                    None
                }
            },
        )
    }

    #[cfg(test)]
    fn detect_active_call_from_snapshot<F>(
        &self,
        config: &CallDetectionConfig,
        mic_live: bool,
        running: &[String],
        force_browser_probe: bool,
        browser_probe: F,
    ) -> DetectActiveCallResult
    where
        F: FnMut(&Self, &[String], bool, bool) -> Option<BrowserMeetProbe>,
    {
        self.detect_active_call_from_snapshot_with_processes(
            config,
            mic_live,
            running,
            None,
            None,
            force_browser_probe,
            browser_probe,
        )
    }

    fn detect_active_call_from_process_snapshot<F>(
        &self,
        config: &CallDetectionConfig,
        mic_live: bool,
        processes: &[RunningProcess],
        active_input_pids: Option<&HashSet<u32>>,
        force_browser_probe: bool,
        browser_probe: F,
    ) -> DetectActiveCallResult
    where
        F: FnMut(&Self, &[String], bool, bool) -> Option<BrowserMeetProbe>,
    {
        let running = process_names_from_snapshot(processes);
        self.detect_active_call_from_snapshot_with_processes(
            config,
            mic_live,
            &running,
            Some(processes),
            active_input_pids,
            force_browser_probe,
            browser_probe,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn detect_active_call_from_snapshot_with_processes<F>(
        &self,
        config: &CallDetectionConfig,
        mic_live: bool,
        running: &[String],
        processes: Option<&[RunningProcess]>,
        active_input_pids: Option<&HashSet<u32>>,
        force_browser_probe: bool,
        mut browser_probe: F,
    ) -> DetectActiveCallResult
    where
        F: FnMut(&Self, &[String], bool, bool) -> Option<BrowserMeetProbe>,
    {
        let has_google_meet = config.apps.iter().any(|app| app == "google-meet");
        let has_teams_web = config.apps.iter().any(|app| app == "teams-web");
        let native_apps: Vec<&String> = config
            .apps
            .iter()
            .filter(|app| app.as_str() != "google-meet" && app.as_str() != "teams-web")
            .collect();

        // A sticky only bridges probes while the browser that produced it is
        // still the one holding input; a dictation tool grabbing the mic must
        // not re-arm it (#244). A rejected sticky is left to expire on its own.
        let sticky_gate = |sticky: &Mutex<Option<BrowserSticky>>| {
            sticky_alive(sticky).is_some_and(|hit| {
                browser_hit_has_active_input(hit.browser, mic_live, processes, active_input_pids)
            })
        };

        if has_google_meet && sticky_gate(&self.recent_google_meet_until) {
            return detected_for(MeetingProvider::GoogleMeet);
        }

        if has_teams_web && sticky_gate(&self.recent_teams_web_until) {
            return detected_for(MeetingProvider::TeamsWeb);
        }

        if !mic_live {
            return DetectActiveCallResult::None;
        }

        if (has_google_meet || has_teams_web) && (force_browser_probe || self.browser_probe_due()) {
            if let Some(probe) = browser_probe(self, running, has_google_meet, has_teams_web) {
                match probe {
                    BrowserMeetProbe::Detected { provider, browser } => {
                        // The production probe already skips browsers without
                        // attributed input; gating here as well keeps the rule
                        // in one place for fresh hits and stickies, and is
                        // what the snapshot tests exercise.
                        if browser_hit_has_active_input(
                            browser,
                            mic_live,
                            processes,
                            active_input_pids,
                        ) {
                            let sticky = match provider {
                                MeetingProvider::GoogleMeet => &self.recent_google_meet_until,
                                MeetingProvider::TeamsWeb => &self.recent_teams_web_until,
                            };
                            remember_sticky(sticky, provider.sticky_duration(), browser);
                            return detected_for(provider);
                        }
                        // A matching tab in a browser that is not holding the
                        // mic (stale tab plus a dictation tool, or another
                        // browser on the call) is not a call. Fall through to
                        // the native checks.
                    }
                    BrowserMeetProbe::PermissionDenied { browser_app } => {
                        return DetectActiveCallResult::PermissionWarning { browser_app };
                    }
                    BrowserMeetProbe::Inconclusive { browser } => {
                        // An unreadable browser cannot prove a tracked browser
                        // call ended. Keep it while that browser still holds
                        // input; hanging up releases the mic, which ends the
                        // call through the normal path.
                        if let Some(provider) =
                            self.tracked_browser_provider(has_google_meet, has_teams_web)
                        {
                            if browser_hit_has_active_input(
                                browser,
                                mic_live,
                                processes,
                                active_input_pids,
                            ) {
                                log_call_detect_event(
                                    "info",
                                    "browser_probe_inconclusive_kept_call",
                                    Some(provider.names().0),
                                    Some(browser.app_name),
                                    serde_json::json!({}),
                                );
                                return detected_for(provider);
                            }
                        }
                    }
                    BrowserMeetProbe::NoBrowserProcesses | BrowserMeetProbe::NoMatch => {}
                }
            }
        }

        let mut high_confidence_native_apps = Vec::new();
        let mut low_confidence_native_apps = Vec::new();
        for config_app in native_apps {
            if is_low_confidence_native_call_app(config_app) {
                low_confidence_native_apps.push(config_app);
            } else {
                high_confidence_native_apps.push(config_app);
            }
        }

        for config_app in high_confidence_native_apps {
            // Match the actual app binary name, not background daemons.
            // e.g. "FaceTime" should match the "FaceTime" binary, NOT
            // "com.apple.FaceTime.FTConversationService" (a system daemon
            // that runs permanently and caused false positives).
            let native_active = match (processes, active_input_pids) {
                (Some(processes), Some(active_input_pids)) => {
                    native_app_has_active_input(config_app, processes, active_input_pids)
                }
                _ => false,
            };
            if native_active {
                let display = display_name_for(config_app);
                return DetectActiveCallResult::Detected {
                    display_name: display,
                    process_name: config_app.clone(),
                };
            }
        }

        for config_app in low_confidence_native_apps {
            let native_active = match (processes, active_input_pids) {
                (Some(processes), Some(active_input_pids)) => {
                    native_app_has_active_input(config_app, processes, active_input_pids)
                }
                _ => false,
            };
            if native_active {
                let display = display_name_for(config_app);
                return DetectActiveCallResult::Detected {
                    display_name: display,
                    process_name: config_app.clone(),
                };
            }
        }

        DetectActiveCallResult::None
    }

    fn note_active_call(&self, process_name: &str, display_name: &str) -> DetectionTransition {
        let mut active = self.active_call.lock().unwrap();
        let now = Instant::now();
        match active.as_mut() {
            None => {
                *active = Some(ActiveCallState {
                    process_name: process_name.to_string(),
                    display_name: display_name.to_string(),
                    last_notified_at: now,
                    call_end_fired: false,
                });
                DetectionTransition::NewSession
            }
            Some(state) if state.process_name != process_name => {
                *state = ActiveCallState {
                    process_name: process_name.to_string(),
                    display_name: display_name.to_string(),
                    last_notified_at: now,
                    call_end_fired: false,
                };
                DetectionTransition::NewSession
            }
            Some(state) => {
                if now.duration_since(state.last_notified_at)
                    >= Duration::from_secs(SAME_APP_REMINDER_SECS)
                {
                    state.last_notified_at = now;
                    DetectionTransition::Reminder
                } else {
                    DetectionTransition::Noop
                }
            }
        }
    }

    /// Snapshot of the currently-active call session if any. Returns owned
    /// strings so callers don't have to hold the lock.
    fn active_call_snapshot(&self) -> Option<(String, String, bool)> {
        self.active_call.lock().unwrap().as_ref().map(|state| {
            (
                state.process_name.clone(),
                state.display_name.clone(),
                state.call_end_fired,
            )
        })
    }

    /// The browser meeting provider of the call being tracked, if any and if
    /// that provider is still enabled.
    fn tracked_browser_provider(
        &self,
        has_google_meet: bool,
        has_teams_web: bool,
    ) -> Option<MeetingProvider> {
        let active = self.active_call.lock().unwrap();
        match active.as_ref()?.process_name.as_str() {
            "google-meet" if has_google_meet => Some(MeetingProvider::GoogleMeet),
            "teams-web" if has_teams_web => Some(MeetingProvider::TeamsWeb),
            _ => None,
        }
    }

    fn mark_call_end_fired(&self) {
        if let Some(state) = self.active_call.lock().unwrap().as_mut() {
            state.call_end_fired = true;
        }
    }

    /// Drop the "countdown already fired this session" latch. Used when a
    /// new call session becomes active during an ongoing recording so
    /// subsequent call-ends can re-arm the auto-stop prompt.
    fn reset_call_end_latch(&self) {
        if let Some(state) = self.active_call.lock().unwrap().as_mut() {
            state.call_end_fired = false;
        }
    }

    fn clear_active_call(&self) -> Option<String> {
        let mut active = self.active_call.lock().unwrap();
        active.take().map(|state| state.process_name)
    }

    fn browser_probe_due(&self) -> bool {
        let mut next_probe = self.browser_probe_next_allowed_at.lock().unwrap();
        match *next_probe {
            Some(until) if Instant::now() < until => false,
            Some(_) => {
                *next_probe = None;
                true
            }
            None => true,
        }
    }

    fn schedule_next_browser_probe(&self) {
        let mut next_probe = self.browser_probe_next_allowed_at.lock().unwrap();
        *next_probe = Some(Instant::now() + Duration::from_secs(BROWSER_PROBE_INTERVAL_SECS));
    }

    fn browser_probe_allowed_for(&self, browser_app: &str) -> bool {
        let mut backoff = self.browser_probe_backoff_until.lock().unwrap();
        match backoff.get(browser_app).copied() {
            Some(until) if Instant::now() < until => false,
            Some(_) => {
                backoff.remove(browser_app);
                true
            }
            None => true,
        }
    }

    fn defer_browser_probe_for(&self, browser_app: &str, reason: &str) {
        let mut backoff = self.browser_probe_backoff_until.lock().unwrap();
        backoff.insert(
            browser_app.to_string(),
            Instant::now() + Duration::from_secs(BROWSER_PROBE_BACKOFF_SECS),
        );
        log_call_detect_event(
            "warn",
            "browser_probe_backoff",
            None,
            Some(browser_app),
            serde_json::json!({
                "reason": reason,
                "backoff_secs": BROWSER_PROBE_BACKOFF_SECS,
            }),
        );
    }

    /// Probe the running browsers' tabs for a meeting. `browser_has_input`
    /// decides, per browser and before any AppleScript runs, whether that
    /// browser is a plausible mic holder right now. Browsers failing it are
    /// skipped, so a stale Meet tab in an idle browser is never queried and
    /// cannot shadow a live call in the next browser of the table.
    fn detect_browser_meeting(
        &self,
        running: &[String],
        want_meet: bool,
        want_teams: bool,
        browser_has_input: impl Fn(&BrowserSpec) -> bool,
    ) -> BrowserMeetProbe {
        let running_lower: Vec<String> = running.iter().map(|s| s.to_lowercase()).collect();
        let matched = browsers_to_probe(&running_lower);
        let saw_browser = !matched.is_empty();
        let mut unreadable: Option<&'static BrowserSpec> = None;

        for spec in matched {
            let app_name = spec.app_name;
            if !self.browser_probe_allowed_for(app_name) {
                // Backed off after an earlier failure: its tabs are unknown,
                // not empty. Only a browser that still holds input counts.
                if unreadable.is_none() && browser_has_input(spec) {
                    unreadable = Some(spec);
                }
                continue;
            }
            if !browser_has_input(spec) {
                log_call_detect_event(
                    "info",
                    "browser_probe_skipped_no_attributed_input",
                    None,
                    Some(app_name),
                    serde_json::json!({}),
                );
                continue;
            }

            match query_browser_tabs(app_name, spec.kind) {
                AppleScriptProbe::Tabs(tabs) => {
                    for tab in &tabs {
                        if want_meet && looks_like_google_meet_meeting_url(&tab.url) {
                            return BrowserMeetProbe::Detected {
                                provider: MeetingProvider::GoogleMeet,
                                browser: spec,
                            };
                        }
                        if want_teams && looks_like_teams_meeting_tab(&tab.url, &tab.title) {
                            return BrowserMeetProbe::Detected {
                                provider: MeetingProvider::TeamsWeb,
                                browser: spec,
                            };
                        }
                    }
                }
                AppleScriptProbe::PermissionDenied => {
                    self.defer_browser_probe_for(app_name, "apple_events_permission_denied");
                    return BrowserMeetProbe::PermissionDenied {
                        browser_app: app_name.to_string(),
                    };
                }
                AppleScriptProbe::Error { stderr } => {
                    let snippet: String = stderr.chars().take(240).collect();
                    let reason = if snippet.is_empty() {
                        "browser_probe_error".to_string()
                    } else {
                        format!("browser_probe_error: {snippet}")
                    };
                    self.defer_browser_probe_for(app_name, &reason);
                    // Keep probing the other browsers: one unreadable browser
                    // should not hide a meeting in the next one.
                    if unreadable.is_none() {
                        unreadable = Some(spec);
                    }
                }
            }
        }

        if let Some(browser) = unreadable {
            return BrowserMeetProbe::Inconclusive { browser };
        }
        if saw_browser {
            BrowserMeetProbe::NoMatch
        } else {
            BrowserMeetProbe::NoBrowserProcesses
        }
    }
}

/// Friendly display name for a process name or browser sentinel.
fn display_name_for(process: &str) -> String {
    match process {
        "zoom.us" => "Zoom".into(),
        "Microsoft Teams" | "Microsoft Teams (work or school)" => "Teams".into(),
        "FaceTime" => "FaceTime".into(),
        "Webex" => "Webex".into(),
        "Slack" => "Slack".into(),
        "google-meet" => "Google Meet".into(),
        "teams-web" => "Teams".into(),
        other => other.into(),
    }
}

/// How active-input attribution applies to one browser of the probe table.
#[derive(Debug, Clone, Copy)]
enum BrowserAttribution {
    /// Input is attributed to the process family rooted at the processes whose
    /// binary name is exactly `root` (the main browser process), expanded
    /// through pid/ppid. In the Chromium family the capturing pid is the
    /// sandboxed Audio Service utility process, a direct child of the main
    /// process. Only roots dogfooded on a real call are listed this way.
    ProcessFamily { root: &'static str },
    /// The hit is trusted whenever any process holds the mic. Used for Safari,
    /// whose WebContent and GPU processes are reparented to launchd so
    /// pid/ppid cannot attribute them without private SPI, and for Chromium
    /// roots that have not been dogfooded yet.
    GenericGate,
}

/// One row of the browser probe table.
#[derive(Debug)]
struct BrowserSpec {
    /// Lowercased fragment matched against running process names.
    fragment: &'static str,
    /// AppleScript application name, also the key of the probe backoff map.
    app_name: &'static str,
    kind: BrowserKind,
    /// Require a full process-name match instead of a substring hit. The probe
    /// launches the app when it is not already running, so a substring hit on
    /// an unrelated background process would open a browser the user never
    /// started.
    exact: bool,
    attribution: BrowserAttribution,
}

const BROWSERS: &[BrowserSpec] = &[
    BrowserSpec {
        fragment: "google chrome",
        app_name: "Google Chrome",
        kind: BrowserKind::ChromeLike,
        exact: false,
        attribution: BrowserAttribution::ProcessFamily {
            root: "Google Chrome",
        },
    },
    // Canary, Chromium and Arc stay on the generic gate until each root has
    // been dogfooded on a real call (#244). Enabling one is a table edit plus
    // a snapshot test.
    BrowserSpec {
        fragment: "chrome canary",
        app_name: "Google Chrome Canary",
        kind: BrowserKind::ChromeLike,
        exact: false,
        attribution: BrowserAttribution::GenericGate,
    },
    BrowserSpec {
        fragment: "chromium",
        app_name: "Chromium",
        kind: BrowserKind::ChromeLike,
        exact: false,
        attribution: BrowserAttribution::GenericGate,
    },
    // Arc's binary is exactly "Arc"; substring match would catch
    // searchpartyd / searchpartyuseragent / TrialArchivingService.
    BrowserSpec {
        fragment: "arc",
        app_name: "Arc",
        kind: BrowserKind::ChromeLike,
        exact: true,
        attribution: BrowserAttribution::GenericGate,
    },
    // Safari's binary is exactly "Safari"; substring match would catch
    // always-running system agents (SafariBookmarksSyncAgent,
    // SafariLaunchAgent, com.apple.Safari.History, ...), so the probe
    // would launch Safari even when the user never opened it.
    BrowserSpec {
        fragment: "safari",
        app_name: "Safari",
        kind: BrowserKind::Safari,
        exact: true,
        attribution: BrowserAttribution::GenericGate,
    },
];

/// Select the browsers whose tabs the AppleScript meeting probe may inspect,
/// given a lowercased snapshot of running process names.
fn browsers_to_probe(running_lower: &[String]) -> Vec<&'static BrowserSpec> {
    BROWSERS
        .iter()
        .filter(|spec| {
            if spec.exact {
                running_lower.iter().any(|p| p == spec.fragment)
            } else {
                running_lower.iter().any(|p| p.contains(spec.fragment))
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserKind {
    ChromeLike,
    Safari,
}

#[derive(Debug, Clone)]
struct BrowserTab {
    url: String,
    title: String,
}

enum AppleScriptProbe {
    Tabs(Vec<BrowserTab>),
    PermissionDenied,
    Error { stderr: String },
}

fn query_browser_tabs(app_name: &str, kind: BrowserKind) -> AppleScriptProbe {
    // Chromium tabs expose `title`; Safari tabs expose `name`. The output is
    // line-pairs of URL + title, parsed by `run_applescript_tabs` below.
    // `windows` is resolved by index as the loop runs, so a window that
    // closes mid-walk raises -1719 ("Can't get item N of every window").
    // The per-window `try` skips that window instead of failing the probe.
    let title_property = match kind {
        BrowserKind::ChromeLike => "title",
        BrowserKind::Safari => "name",
    };
    let script = format!(
        r#"tell application "{app_name}"
set output to ""
repeat with w in windows
  try
    repeat with t in tabs of w
      set tabUrl to ""
      set tabTitle to ""
      try
        set tabUrl to (URL of t as text)
      end try
      try
        set tabTitle to ({title_property} of t as text)
      end try
      set output to output & tabUrl & linefeed & tabTitle & linefeed
    end repeat
  end try
end repeat
return output
end tell"#
    );
    run_applescript_tabs(&script)
}

fn run_applescript_tabs(script: &str) -> AppleScriptProbe {
    let output = match std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
    {
        Ok(output) => output,
        Err(e) => {
            return AppleScriptProbe::Error {
                stderr: format!("osascript spawn failed: {e}"),
            }
        }
    };

    if output.status.success() {
        let text = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = text.lines().collect();
        let mut tabs = Vec::with_capacity(lines.len() / 2);
        for chunk in lines.chunks(2) {
            let url = chunk
                .first()
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let title = chunk
                .get(1)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if url.is_empty() && title.is_empty() {
                continue;
            }
            tabs.push(BrowserTab { url, title });
        }
        return AppleScriptProbe::Tabs(tabs);
    }

    let stderr_raw = String::from_utf8_lossy(&output.stderr).to_string();
    let stderr_lc = stderr_raw.to_lowercase();
    if stderr_lc.contains("not authorized")
        || stderr_lc.contains("not permitted")
        || stderr_lc.contains("(-1743)")
    {
        AppleScriptProbe::PermissionDenied
    } else {
        AppleScriptProbe::Error {
            stderr: stderr_raw.trim().to_string(),
        }
    }
}

fn looks_like_google_meet_meeting_url(url: &str) -> bool {
    let lower = url.trim().to_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);

    let Some(rest) = without_scheme.strip_prefix("meet.google.com/") else {
        return false;
    };
    // Meet also serves meetings at `meet.google.com/meet/<code>`.
    let rest = rest.strip_prefix("meet/").unwrap_or(rest);

    let first_segment = rest
        .split(['?', '#', '/'])
        .next()
        .unwrap_or_default()
        .trim();

    looks_like_google_meet_meeting_code(first_segment)
}

fn looks_like_google_meet_meeting_code(segment: &str) -> bool {
    let parts: Vec<&str> = segment.split('-').collect();
    if parts.len() != 3 {
        return false;
    }

    let expected_lengths = [3, 4, 3];
    parts
        .iter()
        .zip(expected_lengths)
        .all(|(part, expected_len)| {
            part.len() == expected_len && part.chars().all(|ch| ch.is_ascii_lowercase())
        })
}

/// Localized title prefixes the Teams web client sets on `document.title`
/// when the tab is in a meeting or 1:1 call. Chat/calendar/activity tabs use
/// other prefixes (e.g. "Czat | …"), so a prefix match disambiguates the
/// otherwise opaque `teams.*/v2/` URL.
///
/// The list is intentionally small — extend as new locales are reported.
/// All entries must be lowercase; matching is performed against
/// `title.to_lowercase().starts_with(prefix)`.
const TEAMS_MEETING_TITLE_PREFIXES: &[&str] = &[
    // English
    "meeting",
    "call ",
    "calling",
    // Polish
    "spotkanie",
    "połączenie",
    "trwa połączenie",
    // Spanish
    "reunión",
    "reunion",
    "llamada",
    // French
    "réunion",
    "appel",
    // German
    "besprechung",
    "anruf",
    // Portuguese
    "reunião",
    "chamada",
    // Italian
    "riunione",
    "chiamata",
    // Dutch
    "vergadering",
    "gesprek",
    // Russian
    "собрание",
    "встреча",
    "вызов",
    // Czech
    "schůzka",
    "hovor",
    // Hungarian
    "értekezlet",
    "hívás",
    // Romanian
    "ședință",
    "apel",
    // Turkish
    "toplantı",
    "arama",
    // CJK
    "会議",
    "会议",
    "會議",
    "회의",
];

fn title_indicates_teams_meeting(title: &str) -> bool {
    let lower = title.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    TEAMS_MEETING_TITLE_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

/// `teams.cloud.microsoft` (where Microsoft now redirects work/school
/// `teams.microsoft.com`) serves only the v2 client, so any path there counts.
fn is_teams_v2_root(url: &str) -> bool {
    let lower = url.trim().to_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    without_scheme.starts_with("teams.live.com/v2/")
        || without_scheme.starts_with("teams.microsoft.com/v2/")
        || without_scheme.starts_with("teams.cloud.microsoft/")
        || without_scheme == "teams.live.com/v2"
        || without_scheme == "teams.microsoft.com/v2"
        || without_scheme == "teams.cloud.microsoft"
}

/// Combined Teams meeting check: URL pattern OR (Teams v2 root + meeting-y
/// tab title). The title fallback exists because the Teams web SPA does not
/// surface the in-meeting hash route via AppleScript's `URL of t`.
fn looks_like_teams_meeting_tab(url: &str, title: &str) -> bool {
    if looks_like_teams_meeting_url(url) {
        return true;
    }
    is_teams_v2_root(url) && title_indicates_teams_meeting(title)
}

/// Match a Microsoft Teams in-browser meeting URL.
///
/// Accepts the specific paths used for active meeting sessions and rejects the
/// Teams chat / calendar home URLs — matching those would false-positive every
/// time a user leaves Teams open in a tab. The Live v2 web client puts both
/// chat and meetings under `/v2/`, so we cannot accept the bare `/v2/` root.
fn looks_like_teams_meeting_url(url: &str) -> bool {
    let lower = url.trim().to_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);

    // Personal Teams (teams.live.com).
    if let Some(rest) = without_scheme.strip_prefix("teams.live.com/") {
        if rest.starts_with("meet/") {
            return true;
        }
        // Hash- or query-routed meeting markers, including under /v2/.
        return rest.contains("pre-join-calling/")
            || rest.contains("meetup-join/")
            || rest.contains("modern-calling/")
            || rest.contains("calling-screen/")
            || rest.contains("meet/");
    }

    // Work/school Teams; `teams.cloud.microsoft` is its new web domain.
    let Some(rest) = without_scheme
        .strip_prefix("teams.microsoft.com/")
        .or_else(|| without_scheme.strip_prefix("teams.cloud.microsoft/"))
    else {
        return false;
    };

    // Classic join links: /l/meetup-join/... and /meetup-join/...
    if rest.starts_with("l/meetup-join/") || rest.starts_with("meetup-join/") {
        return true;
    }

    // Hash-routed pre-join / in-meeting screens on both the legacy and v2
    // clients. Example: _#/pre-join-calling/..., v2/_#/pre-join-calling/...,
    // v2/#/meetup-join/..., v2/#/modern-calling/...
    if rest.contains("pre-join-calling/")
        || rest.contains("meetup-join/")
        || rest.contains("modern-calling/")
        || rest.contains("calling-screen/")
    {
        return true;
    }

    false
}

// ── macOS-specific detection ──────────────────────────────────

fn binary_name_from_command(command: &str) -> String {
    let trimmed = command.trim();
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
}

/// Get list of running process names via `ps`. Fast (~2ms), no permissions
/// needed, no osascript overhead.
#[cfg(test)]
fn running_process_names() -> Vec<String> {
    let output = std::process::Command::new("ps")
        .args(["-eo", "comm="])
        .output();

    match output {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            process_names_from_ps_output(&text)
        }
        _ => Vec::new(),
    }
}

fn running_processes() -> Vec<RunningProcess> {
    let output = std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid=,comm="])
        .output();

    match output {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            process_snapshots_from_ps_output(&text)
        }
        _ => Vec::new(),
    }
}

fn process_names_from_snapshot(processes: &[RunningProcess]) -> Vec<String> {
    processes
        .iter()
        .map(|process| process.name.clone())
        .collect()
}

#[cfg(test)]
fn process_names_from_ps_output(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            // ps returns full paths like /Applications/zoom.us.app/Contents/MacOS/zoom.us.
            // Extract just the binary name.
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some(binary_name_from_command(trimmed))
        })
        .collect()
}

fn split_first_field(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim_start();
    let end = trimmed.find(char::is_whitespace)?;
    Some((&trimmed[..end], &trimmed[end..]))
}

fn process_snapshots_from_ps_output(text: &str) -> Vec<RunningProcess> {
    text.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (pid_text, rest) = split_first_field(trimmed)?;
            let (ppid_text, command) = split_first_field(rest)?;
            let pid = pid_text.parse().ok()?;
            let ppid = ppid_text.parse().ok()?;
            Some(RunningProcess {
                pid,
                ppid,
                name: binary_name_from_command(command),
            })
        })
        .collect()
}

/// Device state plus bounded attribution, shared by self-audio and detection.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioInputSnapshot {
    mic_live: bool,
    device_active: Option<bool>,
    active_input_pids: Option<HashSet<u32>>,
}

impl AudioInputSnapshot {
    fn inactive() -> Self {
        Self {
            mic_live: false,
            device_active: Some(false),
            // No candidate app needs attribution. This also lets a vanished
            // call clear normally while Minutes is holding the microphone.
            active_input_pids: Some(HashSet::new()),
        }
    }
}

// Attribution can provoke TCC checks for every CoreAudio process object.
// Keep device checks on the configured cadence, but bound that expensive
// query to once per five seconds for an unchanged app process family.
const INPUT_ATTRIBUTION_INTERVAL: Duration = Duration::from_secs(5);

struct CachedAudioInput {
    candidates: Vec<RunningProcess>,
    sampled_at: Instant,
    input: AudioInputSnapshot,
}

fn call_candidate_processes(
    config: &CallDetectionConfig,
    processes: &[RunningProcess],
) -> Vec<RunningProcess> {
    let mut pids = HashSet::new();
    for app in &config.apps {
        if !matches!(app.as_str(), "google-meet" | "teams-web") {
            pids.extend(native_app_candidate_process_pids(app, processes));
        }
    }
    if config
        .apps
        .iter()
        .any(|app| matches!(app.as_str(), "google-meet" | "teams-web"))
    {
        let lower: Vec<String> = processes.iter().map(|p| p.name.to_lowercase()).collect();
        for browser in browsers_to_probe(&lower) {
            pids.extend(native_app_candidate_process_pids(
                browser.app_name,
                processes,
            ));
        }
    }
    let mut candidates: Vec<_> = processes
        .iter()
        .filter(|p| pids.contains(&p.pid))
        .cloned()
        .collect();
    candidates.sort_by_key(|p| p.pid);
    candidates
}

fn call_input_snapshot(
    config: &CallDetectionConfig,
    processes: &[RunningProcess],
    cache: &mut Option<CachedAudioInput>,
    now: Instant,
    probe: impl FnOnce(bool) -> Option<AudioInputSnapshot>,
) -> AudioInputSnapshot {
    let candidates = call_candidate_processes(config, processes);
    if candidates.is_empty() {
        *cache = None;
        return AudioInputSnapshot::inactive();
    }
    let attribution_due = cache.as_ref().is_none_or(|cached| {
        cached.candidates != candidates
            || now.duration_since(cached.sampled_at) >= INPUT_ATTRIBUTION_INTERVAL
    });
    let sampled = probe(attribution_due);
    if attribution_due {
        let input = sampled.unwrap_or_default();
        *cache = (input.device_active != Some(false)).then(|| CachedAudioInput {
            candidates,
            sampled_at: now,
            input: input.clone(),
        });
        return input;
    }
    if sampled
        .as_ref()
        .is_some_and(|input| input.device_active == Some(false))
    {
        // A definitely idle device ends a call immediately and invalidates
        // attribution. The next active input gets a fresh sample, even
        // inside the five-second window.
        *cache = None;
        return AudioInputSnapshot::inactive();
    }
    // Unknown device state does not invent a call end. Reuse only the
    // bounded, unchanged-family sample, then retry attribution when due.
    cache.as_ref().unwrap().input.clone()
}

/// A persistent CoreAudio client avoids the TCC checks caused by initializing
/// a fresh helper every second. Requests and replies remain bounded: a stuck
/// helper is killed after two seconds and a later poll may start a new one.
#[derive(Default)]
struct AudioInputProbe {
    client: Option<AudioInputClient>,
}

struct AudioInputClient {
    child: std::process::Child,
    replies: std::sync::mpsc::Receiver<std::io::Result<String>>,
}

impl Drop for AudioInputClient {
    fn drop(&mut self) {
        // Only the child we spawned is in scope. Close stdin on app exit and
        // kill on explicit disable, timeout, malformed reply, or transport EOF.
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl AudioInputProbe {
    fn sample(&mut self, attribution: bool) -> Option<AudioInputSnapshot> {
        let result = self.request(attribution);
        if result.is_none() {
            self.client = None;
        }
        result
    }

    fn request(&mut self, attribution: bool) -> Option<AudioInputSnapshot> {
        use std::io::Write;
        if self.client.is_none() {
            self.client = Some(AudioInputClient::spawn()?);
        }
        let client = self.client.as_mut()?;
        let stdin = client.child.stdin.as_mut()?;
        stdin
            .write_all(if attribution { b"full\n" } else { b"device\n" })
            .ok()?;
        stdin.flush().ok()?;
        let line = client
            .replies
            .recv_timeout(Duration::from_secs(2))
            .ok()?
            .ok()?;
        if attribution {
            serde_json::from_str(&line).ok()
        } else {
            match line.trim() {
                "0" => Some(AudioInputSnapshot::inactive()),
                "1" => Some(AudioInputSnapshot {
                    mic_live: true,
                    device_active: Some(true),
                    active_input_pids: None,
                }),
                // Unknown device state preserves only the bounded previous
                // attribution sample, and does not restart a healthy helper.
                "unknown" => Some(AudioInputSnapshot::default()),
                _ => None,
            }
        }
    }
}

impl AudioInputClient {
    fn spawn() -> Option<Self> {
        let mut command = if let Some(helper) = find_mic_check_binary() {
            std::process::Command::new(helper)
        } else {
            let mut command = std::process::Command::new("swift");
            command
                .arg("-e")
                .arg(include_str!("mic_check.swift"))
                .arg("--");
            command
        };
        command.arg("--serve-call-input");
        Self::spawn_command(&mut command)
    }

    fn spawn_command(command: &mut std::process::Command) -> Option<Self> {
        use std::io::BufRead;
        use std::process::Stdio;
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let (sender, replies) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Some(Self { child, replies })
    }
}

/// Find the pre-compiled mic_check binary.
/// Checks next to the app binary first, then the source tree location.
fn find_mic_check_binary() -> Option<std::path::PathBuf> {
    // In the bundled app: same directory as the main binary
    if let Ok(exe) = std::env::current_exe() {
        let beside_exe = exe.parent().unwrap_or(exe.as_ref()).join("mic_check");
        if beside_exe.exists() {
            return Some(beside_exe);
        }
    }

    // In development: check the source tree
    let dev_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bin/mic_check");
    if dev_path.exists() {
        return Some(dev_path);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teams_executable_alias_requires_its_own_input_family() {
        let processes = vec![
            RunningProcess {
                pid: 10,
                ppid: 1,
                name: "MSTeams".into(),
            },
            RunningProcess {
                pid: 11,
                ppid: 10,
                name: "TeamsAudioHelper".into(),
            },
            RunningProcess {
                pid: 20,
                ppid: 1,
                name: "Dictation".into(),
            },
        ];
        assert!(native_app_has_active_input(
            "Microsoft Teams",
            &processes,
            &HashSet::from([11])
        ));
        assert!(!native_app_has_active_input(
            "Microsoft Teams",
            &processes,
            &HashSet::from([20])
        ));
        assert!(!process_name_matches_config_app(
            "Microsoft Teams",
            "MSTeams impostor"
        ));
    }

    fn test_call_detection_config(apps: Vec<String>) -> CallDetectionConfig {
        CallDetectionConfig {
            enabled: true,
            poll_interval_secs: 1,
            cooldown_minutes: 5,
            apps,
            auto_record: false,
            show_window_on_auto_record: true,
            auto_record_apps: vec!["MSTeams".into(), "zoom.us".into()],
            stop_when_call_ends: false,
            call_end_stop_countdown_secs: 30,
        }
    }

    fn browser_spec(app_name: &str) -> &'static BrowserSpec {
        BROWSERS
            .iter()
            .find(|spec| spec.app_name == app_name)
            .unwrap_or_else(|| panic!("no browser spec named {app_name}"))
    }

    fn probe_names(running: &[String]) -> Vec<(&'static str, BrowserKind)> {
        browsers_to_probe(running)
            .into_iter()
            .map(|spec| (spec.app_name, spec.kind))
            .collect()
    }

    #[test]
    fn safari_background_agents_alone_do_not_select_safari_for_probe() {
        // macOS runs Safari-named agents even when Safari itself is closed;
        // a substring hit on one of them would make the tab probe launch
        // Safari via AppleScript.
        let running: Vec<String> = [
            "safaribookmarkssyncagent",
            "safarilaunchagent",
            "com.apple.safari.history",
            "com.apple.safari.safebrowsing.service",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert!(browsers_to_probe(&running).is_empty());
    }

    #[test]
    fn safari_app_process_selects_safari_for_probe() {
        let running = vec!["safari".to_string()];
        assert_eq!(probe_names(&running), vec![("Safari", BrowserKind::Safari)]);
    }

    #[test]
    fn chrome_helper_processes_still_select_chrome() {
        // Chrome helper processes contain the parent name; the substring
        // match is intentional for the ChromeLike entries.
        let running = vec!["google chrome helper (renderer)".to_string()];
        assert_eq!(
            probe_names(&running),
            vec![("Google Chrome", BrowserKind::ChromeLike)]
        );
    }

    #[test]
    fn call_session_rearms_when_process_changes_or_ends() {
        let detector = CallDetector::new(test_call_detection_config(vec!["zoom.us".into()]));

        assert!(matches!(
            detector.note_active_call("zoom.us", "Zoom"),
            DetectionTransition::NewSession
        ));
        assert!(matches!(
            detector.note_active_call("zoom.us", "Zoom"),
            DetectionTransition::Noop
        ));
        detector.clear_active_call();
        assert!(matches!(
            detector.note_active_call("zoom.us", "Zoom"),
            DetectionTransition::NewSession
        ));
        assert!(matches!(
            detector.note_active_call("face.time", "FaceTime"),
            DetectionTransition::NewSession
        ));
    }

    #[test]
    fn display_names() {
        assert_eq!(display_name_for("zoom.us"), "Zoom");
        assert_eq!(display_name_for("Microsoft Teams"), "Teams");
        assert_eq!(display_name_for("FaceTime"), "FaceTime");
        assert_eq!(display_name_for("google-meet"), "Google Meet");
        assert_eq!(display_name_for("SomeOtherApp"), "SomeOtherApp");
    }

    #[test]
    fn google_meet_detection_is_opt_in_via_sentinel() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "zoom.us".into(),
            "google-meet".into(),
        ]));

        assert!(detector
            .current_config()
            .apps
            .iter()
            .any(|app| app == "google-meet"));
    }

    #[test]
    fn browser_probe_is_skipped_when_no_browser_processes_exist() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let running: Vec<String> = vec!["Finder".into(), "launchd".into()];
        assert!(matches!(
            detector.detect_browser_meeting(&running, true, false, |_| true),
            BrowserMeetProbe::NoBrowserProcesses
        ));
    }

    #[test]
    fn meet_url_requires_real_meeting_code() {
        assert!(looks_like_google_meet_meeting_url(
            "https://meet.google.com/abc-defg-hij"
        ));
        assert!(looks_like_google_meet_meeting_url(
            "https://meet.google.com/abc-defg-hij?authuser=1"
        ));
        assert!(!looks_like_google_meet_meeting_url(
            "https://meet.google.com/"
        ));
        assert!(!looks_like_google_meet_meeting_url(
            "https://meet.google.com/new"
        ));
        assert!(!looks_like_google_meet_meeting_url(
            "https://meet.google.com/landing"
        ));
        assert!(!looks_like_google_meet_meeting_url(
            "https://example.com/abc-defg-hij"
        ));
        assert!(looks_like_google_meet_meeting_url(
            "https://meet.google.com/meet/abc-defg-hij"
        ));
        assert!(looks_like_google_meet_meeting_url(
            "https://meet.google.com/meet/abc-defg-hij?authuser=0"
        ));
        assert!(!looks_like_google_meet_meeting_url(
            "https://meet.google.com/meet/"
        ));
        assert!(!looks_like_google_meet_meeting_url(
            "https://meet.google.com/meet/landing"
        ));
    }

    #[test]
    fn malformed_applescript_fails_gracefully() {
        assert!(matches!(
            run_applescript_tabs("this is not valid applescript @@@@"),
            AppleScriptProbe::Error { .. }
        ));
    }

    #[test]
    fn call_detect_events_from_tests_stay_out_of_the_real_log() {
        // This binary is not minutes-core's own unit-test build, so cfg(test)
        // in core does not apply here. The log must still be redirected.
        let _lock = minutes_core::test_support::home_env_lock();
        let temp_root = std::env::temp_dir();
        let runtime_dir = minutes_core::Config::minutes_dir().join("logs");
        let marker = format!("call-detect-isolation-{}", std::process::id());

        log_call_detect_event("info", &marker, None, None, serde_json::json!({}));

        let log_path = minutes_core::logging::log_path();
        assert!(
            log_path.starts_with(&temp_root),
            "test log {} must live under {}",
            log_path.display(),
            temp_root.display()
        );
        let written = std::fs::read_to_string(&log_path).unwrap();
        assert!(written.contains(&marker));
        if !runtime_dir.starts_with(&temp_root) {
            let real_log =
                std::fs::read_to_string(runtime_dir.join("minutes.log")).unwrap_or_default();
            assert!(
                !real_log.contains(&marker),
                "a test entry reached the real log at {}",
                runtime_dir.display()
            );
        }
    }

    #[test]
    fn browser_probe_backoff_resets_after_expiry() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));

        detector.defer_browser_probe_for("Google Chrome", "test");
        assert!(!detector.browser_probe_allowed_for("Google Chrome"));
        assert!(detector.browser_probe_allowed_for("Safari"));

        {
            let mut backoff = detector.browser_probe_backoff_until.lock().unwrap();
            backoff.insert(
                "Google Chrome".into(),
                Instant::now() - Duration::from_secs(1),
            );
        }

        assert!(detector.browser_probe_allowed_for("Google Chrome"));
    }

    #[test]
    fn browser_probe_global_interval_resets_after_expiry() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));

        detector.schedule_next_browser_probe();
        assert!(!detector.browser_probe_due());

        {
            let mut next_probe = detector.browser_probe_next_allowed_at.lock().unwrap();
            *next_probe = Some(Instant::now() - Duration::from_secs(1));
        }

        assert!(detector.browser_probe_due());
    }

    #[test]
    fn sticky_google_meet_detection_survives_between_browser_probes() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "Slack".into(),
            "google-meet".into(),
        ]));

        remember_sticky(
            &detector.recent_google_meet_until,
            MeetingProvider::GoogleMeet.sticky_duration(),
            browser_spec("Google Chrome"),
        );
        assert!(sticky_alive(&detector.recent_google_meet_until).is_some());

        {
            let mut sticky = detector.recent_google_meet_until.lock().unwrap();
            *sticky = Some(BrowserSticky {
                until: Instant::now() - Duration::from_secs(1),
                browser: browser_spec("Google Chrome"),
            });
        }

        assert!(sticky_alive(&detector.recent_google_meet_until).is_none());
    }

    #[test]
    fn native_app_does_not_fall_back_to_process_match_after_browser_no_match() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "zoom.us".into(),
            "google-meet".into(),
        ]));
        let config = detector.current_config();
        let processes = vec![
            RunningProcess {
                pid: 100,
                ppid: 1,
                name: "zoom.us".into(),
            },
            RunningProcess {
                pid: 200,
                ppid: 1,
                name: "Google Chrome".into(),
            },
        ];

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            None,
            false,
            |_detector, _running, want_meet, want_teams| {
                assert!(want_meet);
                assert!(!want_teams);
                Some(BrowserMeetProbe::NoMatch)
            },
        );

        assert_eq!(result, DetectActiveCallResult::None);
    }

    #[test]
    fn first_google_meet_detection_beats_always_running_slack() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "Slack".into(),
            "google-meet".into(),
        ]));
        let config = detector.current_config();
        let running = vec!["Slack".into(), "Google Chrome".into()];

        let result = detector.detect_active_call_from_snapshot(
            &config,
            true,
            &running,
            false,
            |_detector, _running, want_meet, want_teams| {
                assert!(want_meet);
                assert!(!want_teams);
                Some(BrowserMeetProbe::Detected {
                    provider: MeetingProvider::GoogleMeet,
                    browser: browser_spec("Google Chrome"),
                })
            },
        );

        assert_eq!(result, detected_for(MeetingProvider::GoogleMeet));
    }

    #[test]
    fn browser_meeting_probe_beats_loose_native_process_match() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "zoom.us".into(),
            "google-meet".into(),
        ]));
        let config = detector.current_config();
        let running = vec!["zoom.us".into(), "Google Chrome".into()];

        let result = detector.detect_active_call_from_snapshot(
            &config,
            true,
            &running,
            false,
            |_detector, _running, want_meet, want_teams| {
                assert!(want_meet);
                assert!(!want_teams);
                Some(BrowserMeetProbe::Detected {
                    provider: MeetingProvider::GoogleMeet,
                    browser: browser_spec("Google Chrome"),
                })
            },
        );

        assert_eq!(result, detected_for(MeetingProvider::GoogleMeet));
    }

    #[test]
    fn high_confidence_native_app_falls_back_after_browser_no_match() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "zoom.us".into(),
            "google-meet".into(),
        ]));
        let config = detector.current_config();
        let processes = vec![
            RunningProcess {
                pid: 100,
                ppid: 1,
                name: "zoom.us".into(),
            },
            RunningProcess {
                pid: 200,
                ppid: 1,
                name: "Google Chrome".into(),
            },
        ];
        let active_input_pids = HashSet::from([100]);

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            |_detector, _running, _want_meet, _want_teams| Some(BrowserMeetProbe::NoMatch),
        );

        assert_eq!(
            result,
            DetectActiveCallResult::Detected {
                display_name: "Zoom".into(),
                process_name: "zoom.us".into(),
            }
        );
    }

    #[test]
    fn low_confidence_native_app_falls_back_after_browser_no_match() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "Slack".into(),
            "google-meet".into(),
        ]));
        let config = detector.current_config();
        let processes = vec![
            RunningProcess {
                pid: 100,
                ppid: 1,
                name: "Slack".into(),
            },
            RunningProcess {
                pid: 200,
                ppid: 1,
                name: "Google Chrome".into(),
            },
        ];
        let active_input_pids = HashSet::from([100]);

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            |_detector, _running, _want_meet, _want_teams| Some(BrowserMeetProbe::NoMatch),
        );

        assert_eq!(
            result,
            DetectActiveCallResult::Detected {
                display_name: "Slack".into(),
                process_name: "Slack".into(),
            }
        );
    }

    #[test]
    fn idle_zoom_does_not_detect_when_another_app_has_input() {
        let detector = CallDetector::new(test_call_detection_config(vec!["zoom.us".into()]));
        let config = detector.current_config();
        let processes = vec![
            RunningProcess {
                pid: 100,
                ppid: 1,
                name: "zoom.us".into(),
            },
            RunningProcess {
                pid: 200,
                ppid: 1,
                name: "superwhisper".into(),
            },
        ];
        let active_input_pids = HashSet::from([200]);

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            |_detector, _running, _want_meet, _want_teams| None,
        );

        assert_eq!(result, DetectActiveCallResult::None);
    }

    #[test]
    fn idle_zoom_does_not_detect_when_active_input_attribution_is_unavailable() {
        let detector = CallDetector::new(test_call_detection_config(vec!["zoom.us".into()]));
        let config = detector.current_config();
        let processes = vec![
            RunningProcess {
                pid: 100,
                ppid: 1,
                name: "zoom.us".into(),
            },
            RunningProcess {
                pid: 200,
                ppid: 1,
                name: "superwhisper".into(),
            },
        ];

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            None,
            false,
            |_detector, _running, _want_meet, _want_teams| None,
        );

        assert_eq!(result, DetectActiveCallResult::None);
    }

    #[test]
    fn zoom_helper_input_detects_zoom_call() {
        let detector = CallDetector::new(test_call_detection_config(vec!["zoom.us".into()]));
        let config = detector.current_config();
        let processes = vec![
            RunningProcess {
                pid: 100,
                ppid: 1,
                name: "zoom.us".into(),
            },
            RunningProcess {
                pid: 110,
                ppid: 100,
                name: "ZoomHybridConf".into(),
            },
        ];
        let active_input_pids = HashSet::from([110]);

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            |_detector, _running, _want_meet, _want_teams| None,
        );

        assert_eq!(
            result,
            DetectActiveCallResult::Detected {
                display_name: "Zoom".into(),
                process_name: "zoom.us".into(),
            }
        );
    }

    #[test]
    fn unrooted_zoom_helper_input_does_not_detect_zoom_call() {
        let detector = CallDetector::new(test_call_detection_config(vec!["zoom.us".into()]));
        let config = detector.current_config();
        let processes = vec![RunningProcess {
            pid: 110,
            ppid: 1,
            name: "ZoomHybridConf".into(),
        }];
        let active_input_pids = HashSet::from([110]);

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            |_detector, _running, _want_meet, _want_teams| None,
        );

        assert_eq!(result, DetectActiveCallResult::None);
    }

    #[test]
    fn child_process_input_detects_native_call_app() {
        let detector =
            CallDetector::new(test_call_detection_config(vec!["Microsoft Teams".into()]));
        let config = detector.current_config();
        let processes = vec![
            RunningProcess {
                pid: 300,
                ppid: 1,
                name: "Microsoft Teams".into(),
            },
            RunningProcess {
                pid: 301,
                ppid: 300,
                name: "Microsoft Teams Helper".into(),
            },
        ];
        let active_input_pids = HashSet::from([301]);

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            |_detector, _running, _want_meet, _want_teams| None,
        );

        assert_eq!(
            result,
            DetectActiveCallResult::Detected {
                display_name: "Teams".into(),
                process_name: "Microsoft Teams".into(),
            }
        );
    }

    #[test]
    fn mic_activation_forces_browser_probe_before_slack_even_when_rate_limited() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "Slack".into(),
            "google-meet".into(),
        ]));
        detector.schedule_next_browser_probe();
        let config = detector.current_config();
        let running = vec!["Slack".into(), "Google Chrome".into()];

        let result = detector.detect_active_call_from_snapshot(
            &config,
            true,
            &running,
            true,
            |_detector, _running, want_meet, want_teams| {
                assert!(want_meet);
                assert!(!want_teams);
                Some(BrowserMeetProbe::Detected {
                    provider: MeetingProvider::GoogleMeet,
                    browser: browser_spec("Google Chrome"),
                })
            },
        );

        assert_eq!(result, detected_for(MeetingProvider::GoogleMeet));
    }

    #[test]
    fn arc_exact_match_does_not_fire_on_system_processes() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        // These macOS system processes contain "arc" as a substring but must
        // not be treated as the Arc browser.
        let running: Vec<String> = vec![
            "searchpartyd".into(),
            "searchpartyuseragent".into(),
            "TrialArchivingService".into(),
        ];
        assert!(matches!(
            detector.detect_browser_meeting(&running, true, false, |_| true),
            BrowserMeetProbe::NoBrowserProcesses
        ));
    }

    #[test]
    fn arc_exact_match_fires_on_arc_process() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        // Defer the probe so `detect_browser_meeting` skips the real
        // AppleScript call to Arc but still records `saw_browser`.
        detector.defer_browser_probe_for("Arc", "test");

        // "Arc" (the browser) must be recognised; "searchpartyd" must not
        // accidentally satisfy the check on its own.
        // A backed-off Arc holding input is unreadable, not absent.
        let running: Vec<String> = vec!["searchpartyd".into(), "Arc".into()];
        assert!(matches!(
            detector.detect_browser_meeting(&running, true, false, |_| true),
            BrowserMeetProbe::Inconclusive { browser } if browser.app_name == "Arc"
        ));
        assert!(matches!(
            detector.detect_browser_meeting(&running, true, false, |_| false),
            BrowserMeetProbe::NoMatch
        ));
    }

    #[test]
    fn sticky_google_meet_still_wins_when_no_native_app_is_active() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "zoom.us".into(),
            "google-meet".into(),
        ]));

        remember_sticky(
            &detector.recent_google_meet_until,
            MeetingProvider::GoogleMeet.sticky_duration(),
            browser_spec("Google Chrome"),
        );
        let running = ["Safari".into()];
        let config = detector.current_config();
        let native_apps: Vec<&String> = config
            .apps
            .iter()
            .filter(|app| app.as_str() != "google-meet")
            .collect();

        let native_detected = native_apps.iter().any(|config_app| {
            let config_lower = config_app.to_lowercase();
            running.iter().any(|p: &String| {
                let p_lower = p.to_lowercase();
                p_lower == config_lower
                    || p_lower.starts_with(&format!("{}.", config_lower))
                    || p_lower.starts_with(&format!("{} ", config_lower))
            })
        });

        assert!(!native_detected);
        assert!(sticky_alive(&detector.recent_google_meet_until).is_some());
    }

    #[test]
    fn process_list_parser_extracts_binary_names() {
        let procs = process_names_from_ps_output(
            "\n/Applications/zoom.us.app/Contents/MacOS/zoom.us\nSafari\n  \n",
        );

        assert_eq!(procs, vec!["zoom.us", "Safari"]);
    }

    #[test]
    fn process_snapshot_parser_preserves_paths_with_spaces() {
        let procs = process_snapshots_from_ps_output(
            "\n  100     1 /Applications/zoom.us.app/Contents/MacOS/zoom.us\n  200   100 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome\n",
        );

        assert_eq!(
            procs,
            vec![
                RunningProcess {
                    pid: 100,
                    ppid: 1,
                    name: "zoom.us".into(),
                },
                RunningProcess {
                    pid: 200,
                    ppid: 100,
                    name: "Google Chrome".into(),
                },
            ]
        );
    }

    #[test]
    fn process_list_probe_does_not_panic() {
        let _procs = running_process_names();
    }

    #[test]
    fn no_candidate_never_probes_core_audio() {
        let config = test_call_detection_config(vec!["zoom.us".into(), "google-meet".into()]);
        for processes in [
            vec![],
            vec![process(1, 0, "com.apple.FaceTime.FTConversationService")],
            vec![process(2, 0, "SafariBookmarksSyncAgent")],
            vec![process(3, 0, "zoomish"), process(4, 0, "dictation-tool")],
        ] {
            let input = call_input_snapshot(&config, &processes, &mut None, Instant::now(), |_| {
                panic!("unexpected audio probe")
            });
            assert!(!input.mic_live);
            assert_eq!(input.active_input_pids, Some(HashSet::new()));
        }
    }

    #[test]
    fn browsers_only_trigger_audio_probe_for_enabled_web_providers() {
        let chrome = vec![process(1, 0, "Google Chrome")];
        let native_only = test_call_detection_config(vec!["zoom.us".into()]);
        call_input_snapshot(&native_only, &chrome, &mut None, Instant::now(), |_| {
            panic!("web detection is disabled")
        });
        for provider in ["google-meet", "teams-web"] {
            let config = test_call_detection_config(vec![provider.into()]);
            let calls = std::cell::Cell::new(0);
            let input = call_input_snapshot(&config, &chrome, &mut None, Instant::now(), |_| {
                calls.set(calls.get() + 1);
                Some(AudioInputSnapshot::inactive())
            });
            assert_eq!(calls.get(), 1);
            assert!(!input.mic_live);
        }
    }

    #[test]
    fn one_audio_probe_is_shared_with_live_and_native_detection() {
        let config = test_call_detection_config(vec!["zoom.us".into()]);
        let detector = CallDetector::new(config.clone());
        let processes = vec![process(1, 0, "zoom.us"), process(2, 1, "audio-child")];
        let calls = std::cell::Cell::new(0);
        let input = call_input_snapshot(&config, &processes, &mut None, Instant::now(), |_| {
            calls.set(calls.get() + 1);
            Some(AudioInputSnapshot {
                mic_live: true,
                device_active: Some(true),
                active_input_pids: Some(HashSet::from([2])),
            })
        });
        assert_eq!(
            decide_minutes_audio_poll_policy(
                false,
                true,
                false,
                false,
                input.active_input_pids.is_some()
            ),
            MinutesAudioPollPolicy::Detect
        );
        assert_eq!(
            detector.detect_active_call(&config, &processes, &input),
            DetectActiveCallResult::Detected {
                display_name: "Zoom".into(),
                process_name: "zoom.us".into()
            }
        );
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn idle_device_sample_ends_detection_without_reusing_old_attribution() {
        let config = test_call_detection_config(vec!["zoom.us".into()]);
        let detector = CallDetector::new(config.clone());
        let processes = vec![process(1, 0, "zoom.us")];
        let active = AudioInputSnapshot {
            mic_live: true,
            device_active: Some(true),
            active_input_pids: Some(HashSet::from([1])),
        };
        assert!(matches!(
            detector.detect_active_call(&config, &processes, &active),
            DetectActiveCallResult::Detected { .. }
        ));
        assert_eq!(
            detector.detect_active_call(&config, &processes, &AudioInputSnapshot::inactive()),
            DetectActiveCallResult::None
        );
    }

    #[test]
    fn failed_attribution_does_not_retry_or_validate_native_app() {
        let config = test_call_detection_config(vec!["zoom.us".into()]);
        let detector = CallDetector::new(config.clone());
        let processes = vec![process(1, 0, "zoom.us")];
        let calls = std::cell::Cell::new(0);
        let input = call_input_snapshot(&config, &processes, &mut None, Instant::now(), |_| {
            calls.set(calls.get() + 1);
            Some(AudioInputSnapshot {
                mic_live: true,
                device_active: Some(true),
                active_input_pids: None,
            })
        });
        assert_eq!(
            decide_minutes_audio_poll_policy(
                false,
                true,
                false,
                false,
                input.active_input_pids.is_some()
            ),
            MinutesAudioPollPolicy::SkipKeepingActiveCall
        );
        assert_eq!(
            detector.detect_active_call(&config, &processes, &input),
            DetectActiveCallResult::None
        );
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn unchanged_family_limits_attribution_to_once_per_five_seconds() {
        let config = test_call_detection_config(vec!["zoom.us".into()]);
        let processes = vec![process(1, 0, "zoom.us")];
        let mut cache = None;
        let now = Instant::now();
        let mut full_queries = 0;
        for seconds in 0..11 {
            let input = call_input_snapshot(
                &config,
                &processes,
                &mut cache,
                now + Duration::from_secs(seconds),
                |attribution| {
                    if attribution {
                        full_queries += 1;
                    }
                    Some(AudioInputSnapshot {
                        mic_live: true,
                        device_active: Some(true),
                        active_input_pids: attribution.then(|| HashSet::from([1])),
                    })
                },
            );
            assert_eq!(input.active_input_pids, Some(HashSet::from([1])));
        }
        assert_eq!(full_queries, 3);
    }

    #[test]
    fn changed_call_family_refreshes_but_unrelated_process_does_not() {
        let config = test_call_detection_config(vec!["zoom.us".into()]);
        let mut processes = vec![process(1, 0, "zoom.us")];
        let mut cache = None;
        let now = Instant::now();
        call_input_snapshot(&config, &processes, &mut cache, now, |full| {
            assert!(full);
            Some(AudioInputSnapshot {
                mic_live: true,
                device_active: Some(true),
                active_input_pids: Some(HashSet::from([1])),
            })
        });
        processes.push(process(2, 0, "another-tool"));
        call_input_snapshot(&config, &processes, &mut cache, now, |full| {
            assert!(!full);
            Some(AudioInputSnapshot {
                mic_live: true,
                device_active: Some(true),
                active_input_pids: None,
            })
        });
        processes.push(process(3, 1, "audio-child"));
        call_input_snapshot(&config, &processes, &mut cache, now, |full| {
            assert!(full);
            Some(AudioInputSnapshot {
                mic_live: true,
                device_active: Some(true),
                active_input_pids: Some(HashSet::from([3])),
            })
        });
    }

    #[test]
    fn device_idle_invalidates_attribution_and_next_input_refreshes_immediately() {
        let config = test_call_detection_config(vec!["zoom.us".into()]);
        let processes = vec![process(1, 0, "zoom.us")];
        let mut cache = None;
        let now = Instant::now();
        for active in [true, false, true] {
            let had_cache = cache.is_some();
            let input = call_input_snapshot(&config, &processes, &mut cache, now, |full| {
                assert_eq!(full, !had_cache);
                Some(if active {
                    AudioInputSnapshot {
                        mic_live: true,
                        device_active: Some(true),
                        active_input_pids: full.then(|| HashSet::from([1])),
                    }
                } else {
                    AudioInputSnapshot::inactive()
                })
            });
            assert_eq!(input.mic_live, active);
            assert_eq!(cache.is_some(), active);
        }
        // An initially idle device also leaves no stale attribution behind.
        cache = None;
        call_input_snapshot(&config, &processes, &mut cache, now, |_| {
            Some(AudioInputSnapshot::inactive())
        });
        assert!(cache.is_none());
    }

    #[test]
    fn unknown_device_state_keeps_only_a_bounded_sample_and_app_exit_clears_it() {
        let config = test_call_detection_config(vec!["zoom.us".into()]);
        let processes = vec![process(1, 0, "zoom.us")];
        let mut cache = None;
        let now = Instant::now();
        call_input_snapshot(&config, &processes, &mut cache, now, |_| {
            Some(AudioInputSnapshot {
                mic_live: true,
                device_active: Some(true),
                active_input_pids: Some(HashSet::from([1])),
            })
        });
        assert!(
            call_input_snapshot(&config, &processes, &mut cache, now, |full| {
                assert!(!full);
                None
            })
            .mic_live
        );
        assert!(
            !call_input_snapshot(
                &config,
                &processes,
                &mut cache,
                now + INPUT_ATTRIBUTION_INTERVAL,
                |full| {
                    assert!(full);
                    None
                }
            )
            .mic_live
        );
        call_input_snapshot(&config, &[], &mut cache, now, |_| panic!("no call app"));
        assert!(cache.is_none());
    }

    #[cfg(unix)]
    fn transport_probe(script: &str) -> AudioInputProbe {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", script]);
        AudioInputProbe {
            client: AudioInputClient::spawn_command(&mut command),
        }
    }

    #[cfg(unix)]
    #[test]
    fn input_helper_reuses_one_process_for_multiple_requests() {
        let mut probe = transport_probe(
            r#"while read mode; do
            if [ "$mode" = full ]; then
                printf '%s\n' '{"mic_live":true,"device_active":true,"active_input_pids":[42]}'
            else printf '1\n'; fi
        done"#,
        );
        let pid = probe.client.as_ref().unwrap().child.id();
        for attribution in [true, false, true] {
            let input = probe.sample(attribution).unwrap();
            assert!(input.mic_live);
            assert_eq!(input.active_input_pids.is_some(), attribution);
            assert_eq!(probe.client.as_ref().unwrap().child.id(), pid);
        }
    }

    #[cfg(unix)]
    #[test]
    fn stalled_input_helper_is_killed_and_reaped_after_deadline() {
        let mut probe = transport_probe("exec sleep 30");
        let pid = probe.client.as_ref().unwrap().child.id();
        let start = Instant::now();
        assert!(probe.sample(true).is_none());
        assert!(probe.client.is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
    }

    #[cfg(unix)]
    #[test]
    fn malformed_input_reply_and_transport_eof_discard_client() {
        for script in ["read mode; printf 'bad-json\\n'; exec sleep 30", "exit 0"] {
            let mut probe = transport_probe(script);
            assert!(probe.sample(true).is_none());
            assert!(probe.client.is_none());
        }
    }

    #[test]
    fn mic_check_does_not_panic() {
        // Just verify the function returns without crashing.
        // Will return false unless something is using the mic right now.
        let _result = AudioInputProbe::default().sample(true);
    }

    #[test]
    fn bundled_mic_check_detects_non_default_input_activity() {
        let swift_source = include_str!("mic_check.swift");

        assert!(
            swift_source.contains("kAudioHardwarePropertyProcessObjectList"),
            "mic_check should query CoreAudio process objects for input activity"
        );
        assert!(
            swift_source.contains("kAudioProcessPropertyIsRunningInput"),
            "mic_check should prefer process-level input activity over device-global running state"
        );
        assert!(
            swift_source.contains("kAudioProcessPropertyPID"),
            "mic_check should expose active input PIDs for call-app attribution"
        );
        assert!(
            swift_source.contains("--active-input-pids"),
            "mic_check should support attributed active-input PID output"
        );
        assert!(
            swift_source.contains("kAudioHardwarePropertyDevices"),
            "mic_check must still enumerate devices as a fallback for non-default inputs"
        );
        assert!(
            swift_source.contains("kAudioDevicePropertyScopeInput"),
            "mic_check must limit activity checks to input-capable devices"
        );
        assert!(
            !swift_source.contains("kAudioHardwarePropertyDefaultInputDevice"),
            "mic_check must not regress to default-input-only detection"
        );
    }

    #[test]
    fn call_end_fires_once_per_session() {
        let detector = CallDetector::new(test_call_detection_config(vec!["zoom.us".into()]));

        assert!(matches!(
            detector.note_active_call("zoom.us", "Zoom"),
            DetectionTransition::NewSession
        ));

        let snap = detector.active_call_snapshot().unwrap();
        assert_eq!(snap.0, "zoom.us");
        assert_eq!(snap.1, "Zoom");
        assert!(!snap.2, "call_end_fired should start false");

        detector.mark_call_end_fired();
        let snap = detector.active_call_snapshot().unwrap();
        assert!(snap.2, "call_end_fired must flip to true");

        detector.clear_active_call();
        assert!(
            detector.active_call_snapshot().is_none(),
            "clearing the call must reset the snapshot"
        );

        assert!(matches!(
            detector.note_active_call("zoom.us", "Zoom"),
            DetectionTransition::NewSession
        ));
        let snap = detector.active_call_snapshot().unwrap();
        assert!(!snap.2);
    }

    #[test]
    fn active_countdown_defers_state_transitions() {
        // Regression for issue #129 follow-up (athal7): once the call-end
        // countdown is armed, subsequent "no active call" polls must not
        // clear active_call or re-arm. Only the countdown thread (or a
        // re-detected call) should end the countdown.
        //
        // Before the fix, any transient flip of `is_recording` /
        // `started_by_call_detect` during the 30s window sent the poll into
        // ClearIfStale, which wiped active_call and orphaned the countdown.

        // Happy path: recording + call-detect + stop_when_call_ends, no
        // countdown yet → arm one.
        assert_eq!(
            decide_no_call_action(
                true,
                true,
                true,
                false,
                false,
                crate::commands::CallEndCountdownTerminalState::None,
            ),
            NoCallDecision::ArmCountdown
        );

        // Countdown now active. Same inputs → defer, don't re-arm.
        assert_eq!(
            decide_no_call_action(
                true,
                true,
                true,
                true,
                true,
                crate::commands::CallEndCountdownTerminalState::None,
            ),
            NoCallDecision::DeferToCountdown
        );

        // Countdown active AND is_recording flipped false mid-countdown
        // (e.g. native call capture's target disappeared when Zoom quit).
        // Before the fix this returned ClearIfStale and wiped active_call.
        // After the fix it must defer, leaving the countdown thread to
        // observe `!recording_flag` and shut itself down cleanly.
        assert_eq!(
            decide_no_call_action(
                false,
                true,
                true,
                true,
                true,
                crate::commands::CallEndCountdownTerminalState::None,
            ),
            NoCallDecision::DeferToCountdown
        );

        // Countdown active AND started_by flipped false (e.g. stray
        // cmd_start_recording) — same invariant: defer, don't wipe state.
        assert_eq!(
            decide_no_call_action(
                true,
                false,
                true,
                true,
                true,
                crate::commands::CallEndCountdownTerminalState::None,
            ),
            NoCallDecision::DeferToCountdown
        );

        // Regression for the v0.14.0 follow-up: call_ended already fired,
        // but countdown_active was unexpectedly cleared before the timer
        // emitted call_end_auto_stop_fired. Re-arm rather than logging
        // `cleared` and leaving the recording running forever.
        assert_eq!(
            decide_no_call_action(
                true,
                true,
                true,
                false,
                true,
                crate::commands::CallEndCountdownTerminalState::None,
            ),
            NoCallDecision::RearmCountdown
        );

        // Explicit cancellation ("Keep recording" / "Stop now") and true
        // terminal countdown completion are real terminal transitions. Do not
        // re-arm after the countdown is intentionally done.
        assert_eq!(
            decide_no_call_action(
                true,
                true,
                true,
                false,
                true,
                crate::commands::CallEndCountdownTerminalState::UserCancelled,
            ),
            NoCallDecision::ClearIfStale
        );
        assert_eq!(
            decide_no_call_action(
                true,
                true,
                true,
                false,
                true,
                crate::commands::CallEndCountdownTerminalState::AutoStopFired,
            ),
            NoCallDecision::ClearIfStale
        );

        // Regression for the reopened v0.14.1 report: if the generic cancel
        // bit flipped but no terminal state was recorded, treat it as an
        // orphaned countdown and re-arm instead of clearing the call session.
        assert_eq!(
            decide_no_call_action(
                true,
                true,
                true,
                false,
                true,
                crate::commands::CallEndCountdownTerminalState::None,
            ),
            NoCallDecision::RearmCountdown
        );

        // No countdown + no recording in scope → free to clear stale state.
        assert_eq!(
            decide_no_call_action(
                false,
                false,
                true,
                false,
                false,
                crate::commands::CallEndCountdownTerminalState::None,
            ),
            NoCallDecision::ClearIfStale
        );
        assert_eq!(
            decide_no_call_action(
                true,
                false,
                true,
                false,
                false,
                crate::commands::CallEndCountdownTerminalState::None,
            ),
            NoCallDecision::ClearIfStale
        );
        assert_eq!(
            decide_no_call_action(
                true,
                true,
                false,
                false,
                false,
                crate::commands::CallEndCountdownTerminalState::None,
            ),
            NoCallDecision::ClearIfStale
        );
    }

    #[test]
    fn live_session_keeps_detecting_calls_when_input_is_attributed() {
        // #1110: a Meet call was detected, then Go Live started. The detector
        // must keep observing the call instead of clearing it, because Live
        // captures only the microphone.
        assert_eq!(
            decide_minutes_audio_poll_policy(false, true, false, true, true),
            MinutesAudioPollPolicy::Detect
        );
    }

    #[test]
    fn live_session_without_attribution_skips_new_hits_but_keeps_the_call() {
        assert_eq!(
            decide_minutes_audio_poll_policy(false, true, false, true, false),
            MinutesAudioPollPolicy::SkipKeepingActiveCall
        );
    }

    #[test]
    fn recordings_keep_their_existing_poll_policy() {
        assert_eq!(
            decide_minutes_audio_poll_policy(true, false, false, true, true),
            MinutesAudioPollPolicy::SkipForRecording
        );
        assert_eq!(
            decide_minutes_audio_poll_policy(true, true, false, false, false),
            MinutesAudioPollPolicy::SkipForRecording
        );
        assert_eq!(
            decide_minutes_audio_poll_policy(true, false, true, true, false),
            MinutesAudioPollPolicy::Detect
        );
        assert_eq!(
            decide_minutes_audio_poll_policy(false, false, false, false, false),
            MinutesAudioPollPolicy::Detect
        );
    }

    #[test]
    fn self_audio_skip_logs_once_per_stretch() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        detector.note_active_call("google-meet", "Google Meet");

        assert!(!detector.note_self_audio_skip());
        assert!(detector.note_self_audio_skip());
        // Skipping never touches the detected call.
        assert!(detector.active_call_snapshot().is_some());

        detector.reset_self_audio_skip();
        assert!(!detector.note_self_audio_skip());
    }

    #[test]
    fn new_session_after_process_change_resets_call_end_fired() {
        // Ending Zoom, auto-stopping, then joining a Teams call must let the
        // Teams session auto-stop too. The "already fired" flag is per-session,
        // not per-detector.
        let detector = CallDetector::new(test_call_detection_config(vec![
            "zoom.us".into(),
            "Microsoft Teams".into(),
        ]));

        detector.note_active_call("zoom.us", "Zoom");
        detector.mark_call_end_fired();

        assert!(matches!(
            detector.note_active_call("Microsoft Teams", "Teams"),
            DetectionTransition::NewSession
        ));
        let snap = detector.active_call_snapshot().unwrap();
        assert_eq!(snap.0, "Microsoft Teams");
        assert!(!snap.2, "new session must reset call_end_fired");
    }

    #[test]
    fn teams_url_requires_real_meeting_path() {
        // Positive cases — these are live meeting URL shapes.
        assert!(looks_like_teams_meeting_url(
            "https://teams.microsoft.com/l/meetup-join/19%3ameeting_abc%40thread.v2/0?context=x"
        ));
        assert!(looks_like_teams_meeting_url(
            "https://teams.microsoft.com/meetup-join/19%3ameeting_abc%40thread.v2/0"
        ));
        assert!(looks_like_teams_meeting_url(
            "https://teams.live.com/meet/9876543210"
        ));
        assert!(looks_like_teams_meeting_url(
            "https://teams.live.com/v2/#/modern-calling/19:meeting_x@thread.v2/0"
        ));
        assert!(looks_like_teams_meeting_url(
            "https://teams.live.com/v2/#/calling-screen/19:meeting_y@thread.v2"
        ));
        // Teams Live v2 chat / home — must NOT match.
        assert!(!looks_like_teams_meeting_url("https://teams.live.com/v2/"));
        assert!(!looks_like_teams_meeting_url(
            "https://teams.live.com/v2/#/conversations/19:abc@thread.v2"
        ));
        assert!(looks_like_teams_meeting_url(
            "https://teams.microsoft.com/_#/pre-join-calling/19:meeting_abc@thread.v2"
        ));
        assert!(looks_like_teams_meeting_url(
            "https://teams.microsoft.com/v2/#/meetup-join/19:meeting_xyz@thread.v2/0"
        ));
        assert!(looks_like_teams_meeting_url(
            "https://teams.cloud.microsoft/l/meetup-join/19%3ameeting_abc%40thread.v2/0?context=x"
        ));
        assert!(looks_like_teams_meeting_url(
            "https://teams.cloud.microsoft/_#/pre-join-calling/19:meeting_abc@thread.v2"
        ));

        // Negative cases — these are Teams UI pages, not meetings.
        assert!(!looks_like_teams_meeting_url(
            "https://teams.microsoft.com/"
        ));
        assert!(!looks_like_teams_meeting_url(
            "https://teams.microsoft.com/_#/conversations/foo"
        ));
        assert!(!looks_like_teams_meeting_url(
            "https://teams.microsoft.com/_#/calendarv2"
        ));
        assert!(!looks_like_teams_meeting_url("https://teams.live.com/"));
        assert!(!looks_like_teams_meeting_url(
            "https://teams.cloud.microsoft/"
        ));
        assert!(!looks_like_teams_meeting_url(
            "https://example.com/l/meetup-join/abc"
        ));
        assert!(!looks_like_teams_meeting_url(
            "https://teams.cloud.microsoft.example.com/l/meetup-join/abc"
        ));
    }

    #[test]
    fn teams_v2_root_with_meeting_title_matches() {
        // Real-world example pulled from the user's Teams Live tab while in a
        // meeting — URL is opaque, title carries the localized "Spotkanie" prefix.
        assert!(looks_like_teams_meeting_tab(
            "https://teams.live.com/v2/",
            "Spotkanie | Meeting with Romuald Członkowski | Microsoft Teams"
        ));
        assert!(looks_like_teams_meeting_tab(
            "https://teams.live.com/v2/",
            "Meeting | Standup | Microsoft Teams"
        ));
        assert!(looks_like_teams_meeting_tab(
            "https://teams.microsoft.com/v2/",
            "Calling Romuald | Microsoft Teams"
        ));
        // New work/school web domain: the client lives at the bare root.
        assert!(looks_like_teams_meeting_tab(
            "https://teams.cloud.microsoft/",
            "Meeting | Standup | Microsoft Teams"
        ));
        assert!(!looks_like_teams_meeting_tab(
            "https://teams.cloud.microsoft/",
            "Chat | Project Apollo | Microsoft Teams"
        ));
        assert!(!looks_like_teams_meeting_tab(
            "https://teams.cloud.microsoft.example.com/",
            "Meeting | Standup | Microsoft Teams"
        ));
        // Chat tab on the same `/v2/` URL must not match — title prefix differs.
        assert!(!looks_like_teams_meeting_tab(
            "https://teams.live.com/v2/",
            "Czat | 🔒 GitHub Secure | Microsoft Teams"
        ));
        assert!(!looks_like_teams_meeting_tab(
            "https://teams.live.com/v2/",
            "Chat | Project Apollo | Microsoft Teams"
        ));
        // Off-Teams URL with a meeting-y title should still be rejected.
        assert!(!looks_like_teams_meeting_tab(
            "https://example.com/v2/",
            "Meeting notes | Example"
        ));
    }

    #[test]
    fn sticky_teams_web_detection_survives_between_browser_probes() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "Slack".into(),
            "teams-web".into(),
        ]));

        remember_sticky(
            &detector.recent_teams_web_until,
            MeetingProvider::TeamsWeb.sticky_duration(),
            browser_spec("Google Chrome"),
        );
        assert!(sticky_alive(&detector.recent_teams_web_until).is_some());

        {
            let mut sticky = detector.recent_teams_web_until.lock().unwrap();
            *sticky = Some(BrowserSticky {
                until: Instant::now() - Duration::from_secs(1),
                browser: browser_spec("Google Chrome"),
            });
        }

        assert!(sticky_alive(&detector.recent_teams_web_until).is_none());
    }

    // --- #244: browser-tab hits are gated on the browser that produced them ---

    fn process(pid: u32, ppid: u32, name: &str) -> RunningProcess {
        RunningProcess {
            pid,
            ppid,
            name: name.into(),
        }
    }

    /// Chrome with its sandboxed Audio Service child (the pid CoreAudio
    /// attributes the capture to) plus a dictation tool.
    fn chrome_and_dictation_tool() -> Vec<RunningProcess> {
        vec![
            process(100, 1, "Google Chrome"),
            process(110, 100, "Google Chrome Helper"),
            process(200, 1, "superwhisper"),
        ]
    }

    fn meet_hit_from(
        browser: &'static BrowserSpec,
    ) -> impl FnMut(&CallDetector, &[String], bool, bool) -> Option<BrowserMeetProbe> {
        move |_detector, _running, _want_meet, _want_teams| {
            Some(BrowserMeetProbe::Detected {
                provider: MeetingProvider::GoogleMeet,
                browser,
            })
        }
    }

    fn no_probe(
        _detector: &CallDetector,
        _running: &[String],
        _want_meet: bool,
        _want_teams: bool,
    ) -> Option<BrowserMeetProbe> {
        None
    }

    #[test]
    fn chrome_audio_service_input_with_meet_tab_detects_meet() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let config = detector.current_config();
        let processes = chrome_and_dictation_tool();
        let active_input_pids = HashSet::from([110]);

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            meet_hit_from(browser_spec("Google Chrome")),
        );

        assert_eq!(result, detected_for(MeetingProvider::GoogleMeet));
        let sticky = sticky_alive(&detector.recent_google_meet_until).expect("sticky armed");
        assert_eq!(sticky.browser.app_name, "Google Chrome");
    }

    #[test]
    fn stale_meet_tab_with_dictation_tool_input_is_rejected_on_fresh_probe() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let config = detector.current_config();
        let processes = chrome_and_dictation_tool();
        // superwhisper holds the mic; Chrome only has a leftover Meet tab.
        let active_input_pids = HashSet::from([200]);

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            meet_hit_from(browser_spec("Google Chrome")),
        );

        assert_eq!(result, DetectActiveCallResult::None);
        assert!(sticky_alive(&detector.recent_google_meet_until).is_none());
    }

    #[test]
    fn stale_meet_tab_with_dictation_tool_input_is_rejected_on_live_sticky() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let config = detector.current_config();
        remember_sticky(
            &detector.recent_google_meet_until,
            MeetingProvider::GoogleMeet.sticky_duration(),
            browser_spec("Google Chrome"),
        );
        let processes = chrome_and_dictation_tool();
        let active_input_pids = HashSet::from([200]);

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            no_probe,
        );

        assert_eq!(result, DetectActiveCallResult::None);
        // The window is left to expire on its own; only the gate said no.
        assert!(sticky_alive(&detector.recent_google_meet_until).is_some());
    }

    #[test]
    fn arc_input_does_not_validate_a_chrome_tab_hit() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let config = detector.current_config();
        let processes = vec![
            process(100, 1, "Google Chrome"),
            process(300, 1, "Arc"),
            process(310, 300, "Arc Helper"),
        ];
        // Arc is on the call; the tab hit came from Chrome.
        let active_input_pids = HashSet::from([310]);

        let fresh = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            meet_hit_from(browser_spec("Google Chrome")),
        );
        assert_eq!(fresh, DetectActiveCallResult::None);

        remember_sticky(
            &detector.recent_google_meet_until,
            MeetingProvider::GoogleMeet.sticky_duration(),
            browser_spec("Google Chrome"),
        );
        let sticky = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            no_probe,
        );
        assert_eq!(sticky, DetectActiveCallResult::None);
    }

    #[test]
    fn meet_tab_hit_falls_back_to_generic_gate_without_attribution() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let config = detector.current_config();
        let processes = chrome_and_dictation_tool();

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            None,
            false,
            meet_hit_from(browser_spec("Google Chrome")),
        );

        assert_eq!(result, detected_for(MeetingProvider::GoogleMeet));
    }

    #[test]
    fn safari_webkit_input_follows_generic_gate() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let config = detector.current_config();
        // WebKit content processes are reparented to launchd, so pid/ppid
        // cannot tie the capture back to Safari; the generic gate applies.
        let processes = vec![
            process(500, 1, "Safari"),
            process(501, 1, "com.apple.WebKit.WebContent"),
        ];
        let active_input_pids = HashSet::from([501]);

        let live = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&active_input_pids),
            false,
            meet_hit_from(browser_spec("Safari")),
        );
        assert_eq!(live, detected_for(MeetingProvider::GoogleMeet));
        assert_eq!(
            sticky_alive(&detector.recent_google_meet_until)
                .expect("sticky armed")
                .browser
                .app_name,
            "Safari"
        );

        // Same sticky, mic released: the generic gate is the only gate.
        let idle = detector.detect_active_call_from_process_snapshot(
            &config,
            false,
            &processes,
            Some(&HashSet::new()),
            false,
            no_probe,
        );
        assert_eq!(idle, DetectActiveCallResult::None);
    }

    #[test]
    fn chrome_family_root_does_not_absorb_canary() {
        let processes = vec![
            process(100, 1, "Google Chrome"),
            process(400, 1, "Google Chrome Canary"),
            process(410, 400, "Google Chrome Canary Helper"),
        ];

        assert_eq!(
            browser_family_pids("Google Chrome", &processes),
            HashSet::from([100])
        );
        assert_eq!(
            browser_family_pids("Google Chrome Canary", &processes),
            HashSet::from([400, 410])
        );

        // Consequence: Canary holding the mic does not validate a Chrome hit.
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let config = detector.current_config();
        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&HashSet::from([410])),
            false,
            meet_hit_from(browser_spec("Google Chrome")),
        );
        assert_eq!(result, DetectActiveCallResult::None);
    }

    #[test]
    fn browser_probe_consults_the_input_gate_before_querying_tabs() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let running: Vec<String> = vec!["Google Chrome".into(), "Arc".into()];
        let offered = std::cell::RefCell::new(Vec::new());

        // Rejecting every browser must keep the probe away from AppleScript
        // (which would launch the app) while still reporting that browsers
        // were seen.
        let result = detector.detect_browser_meeting(&running, true, false, |spec| {
            offered.borrow_mut().push(spec.app_name);
            false
        });

        assert!(matches!(result, BrowserMeetProbe::NoMatch));
        assert_eq!(offered.into_inner(), vec!["Google Chrome", "Arc"]);
    }

    fn inconclusive_from(
        browser: &'static BrowserSpec,
    ) -> impl FnMut(&CallDetector, &[String], bool, bool) -> Option<BrowserMeetProbe> {
        move |_detector, _running, _want_meet, _want_teams| {
            Some(BrowserMeetProbe::Inconclusive { browser })
        }
    }

    /// 2026-11-24: a Meet call recorded for 25 minutes was auto-stopped
    /// because one Chrome tab probe failed with -1719 while a window closed.
    /// The failure was read as "no meeting tab" and armed the call-end
    /// countdown; the 300 s probe backoff then hid the call past the 30 s
    /// countdown.
    #[test]
    fn unreadable_browser_keeps_a_tracked_meet_call() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let config = detector.current_config();
        detector.note_active_call("google-meet", "Google Meet");
        let processes = chrome_and_dictation_tool();

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&HashSet::from([110])),
            true,
            inconclusive_from(browser_spec("Google Chrome")),
        );

        assert_eq!(result, detected_for(MeetingProvider::GoogleMeet));
    }

    #[test]
    fn unreadable_browser_does_not_keep_a_call_after_it_releases_input() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let config = detector.current_config();
        detector.note_active_call("google-meet", "Google Meet");
        let processes = chrome_and_dictation_tool();

        // Hanging up releases Chrome's input; only the dictation tool holds it.
        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&HashSet::from([200])),
            true,
            inconclusive_from(browser_spec("Google Chrome")),
        );

        assert_eq!(result, DetectActiveCallResult::None);
    }

    #[test]
    fn unreadable_browser_never_starts_a_call() {
        let detector = CallDetector::new(test_call_detection_config(vec!["google-meet".into()]));
        let config = detector.current_config();
        let processes = chrome_and_dictation_tool();

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&HashSet::from([110])),
            true,
            inconclusive_from(browser_spec("Google Chrome")),
        );

        assert_eq!(result, DetectActiveCallResult::None);
    }

    #[test]
    fn unreadable_browser_does_not_keep_a_tracked_native_call() {
        let detector = CallDetector::new(test_call_detection_config(vec![
            "zoom.us".into(),
            "google-meet".into(),
        ]));
        let config = detector.current_config();
        detector.note_active_call("zoom.us", "Zoom");
        let processes = chrome_and_dictation_tool();

        let result = detector.detect_active_call_from_process_snapshot(
            &config,
            true,
            &processes,
            Some(&HashSet::from([110])),
            true,
            inconclusive_from(browser_spec("Google Chrome")),
        );

        assert_eq!(result, DetectActiveCallResult::None);
    }
}
