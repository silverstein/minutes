//! Live silent-microphone capture detection (`minutes-9bc8`).
//!
//! A recording can start cleanly at the OS API layer while still capturing
//! near-total silence — for example when a freshly re-signed app lost its
//! macOS Microphone TCC grant, the wrong input device is selected, or a
//! hardware mute switch is engaged. Post-processing detects silent recordings
//! after stop, which is too late to save the meeting.
//!
//! This module provides a pure, time-injected state machine mirroring
//! [`crate::remote_silence`] that runs on **both** plain/dual-source mic
//! recordings (`capture.rs`) and native call recordings (`commands.rs`),
//! surfacing an unmistakable warning within ~45 seconds while avoiding false
//! positives on normal pauses, quiet rooms, or intentional mutes.
//!
//! ```text
//!           mic < audible_level for `never_heard_window` (45s) while unmuted
//!   Armed ───────────────────────────────────────────────────────────────────▶ Alerted
//!     ▲     (or exact digital zero for `dropout_window` (120s) on plain mic)      │
//!     │                                                                           │
//!     └────────────── mic audible again for `rearm_audible` (3s) ─────────────────┘
//!                        (emits Recovered; next alert waits `renotify_cooldown`)
//! ```

use serde::Serialize;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Tunables for [`MicSilenceDetector`]. [`Default`] holds the shipped values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicSilenceThresholds {
    /// Mic level (0..=100, `min(100, rms * 2000)`) at or above which the
    /// microphone counts as audible. Level 2 is roughly -60 dBFS; denied TCC,
    /// muted hardware, or disconnected inputs read 0..=1.
    pub mic_audible_level: u32,
    /// Consecutive silent duration from recording start before warning when no
    /// audible microphone signal has ever been heard.
    pub never_heard_window: Duration,
    /// Consecutive exact-digital-zero (`mic_level == 0`) duration before
    /// warning after audible mic signal was heard earlier (plain recordings
    /// only — skipped while remote call audio is active so listening muted on
    /// a presentation never false-positives).
    pub dropout_window: Duration,
    /// Cumulative audible mic duration within one window required to mark the
    /// microphone as heard and reset the `NeverHeard` timer.
    pub mic_heard_audible: Duration,
    /// Consecutive audible mic duration after an alert that emits `Recovered`.
    pub rearm_audible: Duration,
    /// Minimum time between repeated alerts in one recording.
    pub renotify_cooldown: Duration,
    /// Largest time step credited for a single observation (clamps sleep/stalls).
    pub max_step: Duration,
}

impl Default for MicSilenceThresholds {
    fn default() -> Self {
        Self {
            mic_audible_level: 2,
            never_heard_window: Duration::from_secs(45),
            dropout_window: Duration::from_secs(120),
            mic_heard_audible: Duration::from_secs(1),
            rearm_audible: Duration::from_secs(3),
            renotify_cooldown: Duration::from_secs(10 * 60),
            max_step: Duration::from_secs(1),
        }
    }
}

/// One live microphone level observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicLevelSample {
    /// Local microphone level, 0..=100 (`min(100, rms * 2000)`).
    pub mic_level: u32,
    /// True while the user intentionally muted the mic inside Minutes.
    pub mic_muted: bool,
    /// True when a call recording is actively receiving remote/system audio.
    /// Used after the mic has already been heard once so long listening pauses
    /// on calls do not trigger false `Lost` alerts.
    pub remote_audio_active: bool,
}

/// Why a live microphone silence alert fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicSilenceAlertKind {
    /// No audible microphone signal has been heard since recording started.
    NeverHeard,
    /// Microphone delivered audio earlier, then dropped to exact digital zero.
    Lost,
}

impl MicSilenceAlertKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NeverHeard => "never-heard",
            Self::Lost => "lost",
        }
    }
}

/// Details of a fired microphone silence alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicSilenceAlert {
    pub kind: MicSilenceAlertKind,
    pub silent_secs: u64,
}

/// State transition emitted by [`MicSilenceDetector::observe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicSilenceEvent {
    Alert(MicSilenceAlert),
    Recovered,
}

/// User-facing notification / banner title for a mic silence alert.
pub fn alert_title(kind: MicSilenceAlertKind) -> &'static str {
    match kind {
        MicSilenceAlertKind::NeverHeard => "Microphone is capturing silence",
        MicSilenceAlertKind::Lost => "Microphone went silent",
    }
}

/// User-facing actionable fix guidance naming the microphone stem and likely fixes.
pub fn alert_body(kind: MicSilenceAlertKind, device: Option<&str>) -> String {
    let device_note = device
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(|d| format!(" ({d})"))
        .unwrap_or_default();
    match kind {
        MicSilenceAlertKind::NeverHeard => format!(
            "No microphone audio heard yet{device_note}. Check Microphone permission in System Settings, your selected input device, or hardware mute."
        ),
        MicSilenceAlertKind::Lost => format!(
            "Your microphone{device_note} stopped delivering audio. Check if the input device disconnected or muted."
        ),
    }
}

/// Serializable live warning surfaced by `cmd_status` to the desktop UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveMicSilenceAlert {
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub silent_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

static LIVE_MIC_SILENCE: OnceLock<Mutex<Option<LiveMicSilenceAlert>>> = OnceLock::new();

fn live_slot() -> &'static Mutex<Option<LiveMicSilenceAlert>> {
    LIVE_MIC_SILENCE.get_or_init(|| Mutex::new(None))
}

/// Publish or clear the live silent-mic alert visible to the desktop UI.
pub fn set_live_mic_silence(alert: Option<LiveMicSilenceAlert>) {
    match live_slot().lock() {
        Ok(mut guard) => *guard = alert,
        Err(poisoned) => *poisoned.into_inner() = alert,
    }
}

/// Read the active live silent-mic alert, if any.
pub fn current_live_mic_silence() -> Option<LiveMicSilenceAlert> {
    match live_slot().lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// RAII guard that clears any stale live silent-mic alert on start and drop.
pub struct LiveMicSilenceGuard;

impl LiveMicSilenceGuard {
    pub fn new() -> Self {
        set_live_mic_silence(None);
        Self
    }
}

impl Default for LiveMicSilenceGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LiveMicSilenceGuard {
    fn drop(&mut self) {
        set_live_mic_silence(None);
    }
}

/// Pure, time-injected detector for a dead or silent microphone stem.
#[derive(Debug)]
pub struct MicSilenceDetector {
    thresholds: MicSilenceThresholds,
    last_observed: Option<Instant>,
    heard_mic: bool,
    silent_accum: Duration,
    audible_accum: Duration,
    alerting: bool,
    last_alert_at: Option<Instant>,
}

impl Default for MicSilenceDetector {
    fn default() -> Self {
        Self::new(MicSilenceThresholds::default())
    }
}

impl MicSilenceDetector {
    pub fn new(thresholds: MicSilenceThresholds) -> Self {
        Self {
            thresholds,
            last_observed: None,
            heard_mic: false,
            silent_accum: Duration::ZERO,
            audible_accum: Duration::ZERO,
            alerting: false,
            last_alert_at: None,
        }
    }

    pub fn is_alerting(&self) -> bool {
        self.alerting
    }

    pub fn heard_mic(&self) -> bool {
        self.heard_mic
    }

    /// Observe one microphone level sample at timestamp `now`.
    pub fn observe(&mut self, now: Instant, sample: MicLevelSample) -> Option<MicSilenceEvent> {
        let Some(prev) = self.last_observed else {
            self.last_observed = Some(now);
            return None;
        };
        let raw_step = now.saturating_duration_since(prev);
        self.last_observed = Some(now);
        if raw_step.is_zero() {
            return None;
        }
        let step = raw_step.min(self.thresholds.max_step);

        // Explicit in-app mute pauses silence accumulation without clearing
        // an existing alert until real unmuted audio arrives.
        if sample.mic_muted {
            self.silent_accum = Duration::ZERO;
            self.audible_accum = Duration::ZERO;
            return None;
        }

        let audible = sample.mic_level >= self.thresholds.mic_audible_level;

        if self.alerting {
            if audible {
                self.audible_accum += step;
                if self.audible_accum >= self.thresholds.rearm_audible {
                    self.alerting = false;
                    self.heard_mic = true;
                    self.silent_accum = Duration::ZERO;
                    self.audible_accum = Duration::ZERO;
                    return Some(MicSilenceEvent::Recovered);
                }
            } else {
                self.audible_accum = Duration::ZERO;
            }
            return None;
        }

        if audible {
            self.audible_accum += step;
            self.silent_accum = Duration::ZERO;
            if self.audible_accum >= self.thresholds.mic_heard_audible {
                self.heard_mic = true;
            }
            return None;
        }

        self.audible_accum = Duration::ZERO;

        if !self.heard_mic {
            // Before any mic audio has ever been heard: any level below
            // `mic_audible_level` (e.g. -60 dBFS / TCC-blocked / muted HW)
            // counts toward the 45s NeverHeard window.
            self.silent_accum += step;
            if self.silent_accum >= self.thresholds.never_heard_window {
                return self.try_fire(now, MicSilenceAlertKind::NeverHeard);
            }
            return None;
        }

        // After mic audio was heard earlier: only exact digital zero on a
        // non-remote-active stream triggers `Lost`, so quiet rooms and normal
        // call listening pauses never false-positive.
        if sample.mic_level == 0 && !sample.remote_audio_active {
            self.silent_accum += step;
            if self.silent_accum >= self.thresholds.dropout_window {
                return self.try_fire(now, MicSilenceAlertKind::Lost);
            }
        } else {
            self.silent_accum = Duration::ZERO;
        }
        None
    }

    fn try_fire(&mut self, now: Instant, kind: MicSilenceAlertKind) -> Option<MicSilenceEvent> {
        if let Some(last) = self.last_alert_at {
            if now.saturating_duration_since(last) < self.thresholds.renotify_cooldown {
                return None;
            }
        }
        let silent_secs = self.silent_accum.as_secs();
        self.alerting = true;
        self.last_alert_at = Some(now);
        self.silent_accum = Duration::ZERO;
        self.audible_accum = Duration::ZERO;
        Some(MicSilenceEvent::Alert(MicSilenceAlert {
            kind,
            silent_secs,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_ticks(
        detector: &mut MicSilenceDetector,
        start: Instant,
        start_sec: u64,
        count_secs: u64,
        sample: MicLevelSample,
    ) -> Vec<(u64, MicSilenceEvent)> {
        let mut events = Vec::new();
        for offset in 0..count_secs {
            let sec = start_sec + offset;
            if let Some(ev) = detector.observe(start + Duration::from_secs(sec), sample) {
                events.push((sec, ev));
            }
        }
        events
    }

    #[test]
    fn silent_mic_from_start_alerts_within_60s_and_recovers_when_audible() {
        let start = Instant::now();
        let mut det = MicSilenceDetector::default();
        let silent = MicLevelSample {
            mic_level: 0,
            mic_muted: false,
            remote_audio_active: false,
        };
        let events = run_ticks(&mut det, start, 0, 50, silent);
        assert_eq!(events.len(), 1, "should alert once within 60s");
        assert!(events[0].0 <= 60, "alert fired at {}s > 60s", events[0].0);
        assert!(matches!(
            events[0].1,
            MicSilenceEvent::Alert(MicSilenceAlert {
                kind: MicSilenceAlertKind::NeverHeard,
                ..
            })
        ));
        assert!(det.is_alerting());

        // Speaking for 3s clears the alert cleanly.
        let audible = MicLevelSample {
            mic_level: 25,
            mic_muted: false,
            remote_audio_active: false,
        };
        let rec = run_ticks(&mut det, start, 50, 5, audible);
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].1, MicSilenceEvent::Recovered);
        assert!(!det.is_alerting());
        assert!(det.heard_mic());
    }

    #[test]
    fn healthy_recording_with_normal_pauses_or_quiet_room_never_false_positives() {
        let start = Instant::now();
        let mut det = MicSilenceDetector::default();
        // Speak for 3 seconds at start.
        let speaking = MicLevelSample {
            mic_level: 30,
            mic_muted: false,
            remote_audio_active: false,
        };
        assert!(run_ticks(&mut det, start, 0, 4, speaking).is_empty());
        assert!(det.heard_mic());

        // Quiet room floor (level 1, not digital zero) for 5 minutes: no alert.
        let quiet_room = MicLevelSample {
            mic_level: 1,
            mic_muted: false,
            remote_audio_active: false,
        };
        assert!(run_ticks(&mut det, start, 4, 300, quiet_room).is_empty());

        // Muted listening on an active call (remote audio active, mic 0) for 5 minutes: no alert.
        let listening_on_call = MicLevelSample {
            mic_level: 0,
            mic_muted: false,
            remote_audio_active: true,
        };
        assert!(run_ticks(&mut det, start, 304, 300, listening_on_call).is_empty());
        assert!(!det.is_alerting());
    }

    #[test]
    fn explicit_in_app_mute_does_not_alert() {
        let start = Instant::now();
        let mut det = MicSilenceDetector::default();
        let muted = MicLevelSample {
            mic_level: 0,
            mic_muted: true,
            remote_audio_active: false,
        };
        assert!(run_ticks(&mut det, start, 0, 120, muted).is_empty());
        assert!(!det.is_alerting());
    }

    #[test]
    fn digital_zero_dropout_on_plain_mic_alerts_lost_and_names_stem_and_fixes() {
        let start = Instant::now();
        let mut det = MicSilenceDetector::default();
        let speaking = MicLevelSample {
            mic_level: 24,
            mic_muted: false,
            remote_audio_active: false,
        };
        assert!(run_ticks(&mut det, start, 0, 5, speaking).is_empty());

        let dead = MicLevelSample {
            mic_level: 0,
            mic_muted: false,
            remote_audio_active: false,
        };
        let events = run_ticks(&mut det, start, 5, 130, dead);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0].1,
            MicSilenceEvent::Alert(MicSilenceAlert {
                kind: MicSilenceAlertKind::Lost,
                ..
            })
        ));

        let never_body = alert_body(MicSilenceAlertKind::NeverHeard, Some("Shure MV7+"));
        assert!(never_body.contains("Shure MV7+"));
        assert!(never_body.contains("Microphone permission"));
        assert!(never_body.contains("input device"));
        assert!(never_body.contains("mute"));
    }

    #[test]
    fn live_mic_silence_guard_clears_state_on_start_and_drop() {
        set_live_mic_silence(Some(LiveMicSilenceAlert {
            kind: "never-heard".into(),
            title: alert_title(MicSilenceAlertKind::NeverHeard).into(),
            detail: alert_body(MicSilenceAlertKind::NeverHeard, None),
            silent_secs: 45,
            device: None,
        }));
        {
            let _guard = LiveMicSilenceGuard::new();
            assert!(current_live_mic_silence().is_none());
            set_live_mic_silence(Some(LiveMicSilenceAlert {
                kind: "never-heard".into(),
                title: alert_title(MicSilenceAlertKind::NeverHeard).into(),
                detail: alert_body(MicSilenceAlertKind::NeverHeard, None),
                silent_secs: 45,
                device: None,
            }));
            assert!(current_live_mic_silence().is_some());
        }
        assert!(current_live_mic_silence().is_none());
    }

    // ── Blood-inspired exhaustive BFS model check for MicSilenceDetector ─

    use crate::verify::{explore_bfs, ExploreConfig, InvariantFailure, Model};

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct MicModelState {
        heard_mic: bool,
        alerting: bool,
        silent_s: u8,
        audible_s: u8,
        cooldown_elapsed_s: Option<u8>,
        violation: Option<(&'static str, String)>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum MicAction {
        Audible,
        QuietFloor,
        DigitalZeroNoRemote,
        DigitalZeroRemoteActive,
        Muted,
    }

    struct MicSilenceModel {
        thresholds: MicSilenceThresholds,
    }

    impl MicSilenceModel {
        fn compact() -> Self {
            Self {
                thresholds: MicSilenceThresholds {
                    mic_audible_level: 2,
                    never_heard_window: Duration::from_secs(2),
                    dropout_window: Duration::from_secs(3),
                    mic_heard_audible: Duration::from_secs(1),
                    rearm_audible: Duration::from_secs(2),
                    renotify_cooldown: Duration::from_secs(3),
                    max_step: Duration::from_secs(1),
                },
            }
        }

        fn hydrate(&self, state: &MicModelState, base: Instant) -> (MicSilenceDetector, Instant) {
            let now = base + Duration::from_secs(100);
            let last_alert_at = state
                .cooldown_elapsed_s
                .map(|elapsed| now - Duration::from_secs(elapsed as u64));
            let detector = MicSilenceDetector {
                thresholds: self.thresholds,
                last_observed: Some(now),
                heard_mic: state.heard_mic,
                silent_accum: Duration::from_secs(state.silent_s as u64),
                audible_accum: Duration::from_secs(state.audible_s as u64),
                alerting: state.alerting,
                last_alert_at,
            };
            (detector, now + Duration::from_secs(1))
        }
    }

    impl Model for MicSilenceModel {
        type State = MicModelState;
        type Action = MicAction;

        fn init(&self) -> Vec<Self::State> {
            vec![MicModelState {
                heard_mic: false,
                alerting: false,
                silent_s: 0,
                audible_s: 0,
                cooldown_elapsed_s: None,
                violation: None,
            }]
        }

        fn actions(&self, state: &Self::State, out: &mut Vec<Self::Action>) {
            if state.violation.is_some() {
                return;
            }
            out.extend_from_slice(&[
                MicAction::Audible,
                MicAction::QuietFloor,
                MicAction::DigitalZeroNoRemote,
                MicAction::DigitalZeroRemoteActive,
                MicAction::Muted,
            ]);
        }

        fn step(&self, state: &Self::State, action: &Self::Action) -> Option<Self::State> {
            let base = Instant::now();
            let (mut det, next_now) = self.hydrate(state, base);
            let sample = match action {
                MicAction::Audible => MicLevelSample {
                    mic_level: 25,
                    mic_muted: false,
                    remote_audio_active: false,
                },
                MicAction::QuietFloor => MicLevelSample {
                    mic_level: 1,
                    mic_muted: false,
                    remote_audio_active: false,
                },
                MicAction::DigitalZeroNoRemote => MicLevelSample {
                    mic_level: 0,
                    mic_muted: false,
                    remote_audio_active: false,
                },
                MicAction::DigitalZeroRemoteActive => MicLevelSample {
                    mic_level: 0,
                    mic_muted: false,
                    remote_audio_active: true,
                },
                MicAction::Muted => MicLevelSample {
                    mic_level: 0,
                    mic_muted: true,
                    remote_audio_active: false,
                },
            };

            let ev = det.observe(next_now, sample);
            let mut violation = None;

            match ev {
                Some(MicSilenceEvent::Alert(alert)) => {
                    if state.alerting {
                        violation = Some((
                            "alert_only_when_not_alerting",
                            "Alert fired while already alerting".into(),
                        ));
                    } else if matches!(action, MicAction::Muted | MicAction::Audible) {
                        violation = Some((
                            "muted_or_audible_never_alerts",
                            format!("Alert fired on {action:?}"),
                        ));
                    } else if state.heard_mic && alert.kind != MicSilenceAlertKind::Lost {
                        violation = Some((
                            "lost_after_heard_mic",
                            "fired NeverHeard after mic was already heard".into(),
                        ));
                    } else if !state.heard_mic && alert.kind != MicSilenceAlertKind::NeverHeard {
                        violation = Some((
                            "never_heard_before_heard_mic",
                            "fired Lost before mic was ever heard".into(),
                        ));
                    } else if state.heard_mic
                        && matches!(
                            action,
                            MicAction::QuietFloor | MicAction::DigitalZeroRemoteActive
                        )
                    {
                        violation = Some((
                            "quiet_room_and_remote_call_never_trigger_lost",
                            format!("Lost fired on {action:?}"),
                        ));
                    } else if let Some(cd) = state.cooldown_elapsed_s {
                        if (cd as u64 + 1) < self.thresholds.renotify_cooldown.as_secs() {
                            violation = Some((
                                "cooldown_respected",
                                format!("re-alerted after {}s < cooldown", cd + 1),
                            ));
                        }
                    }
                }
                Some(MicSilenceEvent::Recovered) => {
                    if !state.alerting {
                        violation = Some((
                            "recovered_only_when_alerting",
                            "Recovered fired while not alerting".into(),
                        ));
                    } else if !matches!(action, MicAction::Audible) {
                        violation = Some((
                            "recovered_requires_audible_unmuted_mic",
                            format!("Recovered fired on {action:?}"),
                        ));
                    } else if !det.heard_mic() {
                        violation = Some((
                            "recovered_sets_heard_mic",
                            "Recovered did not set heard_mic=true".into(),
                        ));
                    }
                }
                None => {}
            }

            let cooldown_elapsed_s = det.last_alert_at.map(|at| {
                next_now
                    .saturating_duration_since(at)
                    .as_secs()
                    .min(self.thresholds.renotify_cooldown.as_secs()) as u8
            });
            let max_silent = self.thresholds.dropout_window.as_secs();
            let max_audible = self.thresholds.rearm_audible.as_secs();

            Some(MicModelState {
                heard_mic: det.heard_mic(),
                alerting: det.is_alerting(),
                silent_s: det.silent_accum.as_secs().min(max_silent) as u8,
                audible_s: det.audible_accum.as_secs().min(max_audible) as u8,
                cooldown_elapsed_s,
                violation,
            })
        }

        fn check(&self, state: &Self::State, broken: &mut Vec<InvariantFailure>) {
            if let Some((inv, detail)) = &state.violation {
                broken.push(InvariantFailure::new(inv, detail.clone()));
            }
        }
    }

    #[test]
    fn mic_silence_detector_is_exhaustively_proved_by_model_checker() {
        let verdict = explore_bfs(
            &MicSilenceModel::compact(),
            ExploreConfig {
                max_states: 20_000,
                max_depth: 25,
            },
        );
        verdict.assert_proved("mic_silence_detector");
    }
}
