//! Keeps the microphone of a call recording alive while devices come and go.
//!
//! A Bluetooth headset that is switched off takes its microphone with it, and it
//! can come back a second later or never. The call side keeps recording all that
//! time, so nothing here waits: each question to Windows runs on another thread.
//!
//! A microphone that opens does not work for that reason alone. It can fall silent or
//! die at once, again and again. So it must prove itself: failures are forgotten only
//! after some seconds of audio, and a microphone that works is given up for a better
//! one only when that one has sent audio for a moment.

pub(crate) use crate::background_open::stand_in;
use crate::background_open::BackgroundOpen;
#[cfg(test)]
use crate::background_open::HANGS;
use crate::capture::log_lost_part;
use crate::error::CaptureError;
use chrono::{DateTime, Local};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Pause between two attempts while no microphone works.
const RETRY: Duration = Duration::from_millis(250);

/// Pause between two attempts to move away from a microphone that works. It doubles
/// each time that the better one does not last, because each attempt switches a
/// Bluetooth headset to its low sound quality and back.
const MOVE_RETRY: Duration = Duration::from_secs(2);
const SLOWEST_MOVE_RETRY: Duration = Duration::from_secs(16);

/// How often the microphone in use is compared with the one that Windows prefers. Each
/// question takes a thread, and the old microphone is recorded until then.
const ROUTE_CHECK: Duration = Duration::from_secs(2);

/// A microphone always sends packets, also while nobody speaks.
const NO_AUDIO: Duration = Duration::from_secs(2);

/// No device buffer holds this much, so a longer break is lost audio.
const BREAK: Duration = Duration::from_millis(400);

/// The first packet of a Bluetooth headset can take several seconds.
pub(crate) const NO_FIRST_AUDIO: Duration = Duration::from_secs(10);

/// A microphone that has sent audio for this long works.
const PROVEN: Duration = Duration::from_secs(5);

/// A better microphone sends audio for this long before it replaces one that works.
const TRIAL: Duration = Duration::from_millis(700);

/// The wanted microphone gets this many attempts before another one stands in.
pub(crate) const PATIENCE: u32 = 2;

/// Silence that a file has in place of lost audio: when it begins, and its length.
pub(crate) type Silence = (Instant, Duration);

/// The time of day at `at`, which is not later than `now`.
fn time_of_day(at: Instant, now: Instant) -> DateTime<Local> {
    Local::now() - now.saturating_duration_since(at)
}

/// A microphone that is recorded.
pub(crate) trait Microphone: Send + 'static {
    fn has_error(&self) -> bool;
    /// The packets that arrived until now.
    fn packets(&self) -> u64;
    fn id(&self) -> Option<&cpal::DeviceId>;
    fn name(&self) -> &str;
    /// When the first audio was captured, if the microphone knows it.
    fn first_audio(&self) -> Option<Instant> {
        None
    }
}

/// Where microphones come from. The tests use a source with no audio hardware.
pub(crate) trait MicrophoneSource: Send + Sync + 'static {
    type Microphone: Microphone;

    /// The device that the recording should use now, if there is one.
    fn preferred(&self) -> Option<cpal::DeviceId>;

    /// Opens a microphone and waits for its first audio. The audio is cut into
    /// chunks that begin at `origin` plus whole chunks.
    fn open(&self, attempt: u32, origin: Instant) -> Result<Self::Microphone, CaptureError>;
}

/// A better microphone that must show that it works.
struct Candidate<M> {
    microphone: M,
    since: Instant,
    packets: u64,
    opened_for: Instant,
}

pub(crate) struct MicrophoneRecovery<S: MicrophoneSource> {
    source: Arc<S>,
    /// Opens microphones, each with the origin that it was opened for.
    opening: BackgroundOpen<(S::Microphone, Instant)>,
    candidate: Option<Candidate<S::Microphone>>,
    move_retry: Duration,
    /// Asks for the device that Windows prefers.
    asking: BackgroundOpen<Option<cpal::DeviceId>>,
    preferred: Option<cpal::DeviceId>,
    /// The packets of the microphone in use, and when their number last changed.
    heard: (u64, Instant),
    opened: Instant,
    proven: bool,
    /// The microphone in use is not the one that the recording began with.
    changed: bool,
    came_back: bool,
    /// The origin at the last poll.
    origin: Option<Instant>,
    polled: Instant,
    /// The time of day at the last poll. A long time since then was sleep.
    awake_at: DateTime<Local>,
    lost_since: Option<DateTime<Local>>,
    last_error: String,
}

impl<S: MicrophoneSource> MicrophoneRecovery<S> {
    pub(crate) fn new(source: S, now: Instant) -> Self {
        Self {
            source: Arc::new(source),
            opening: BackgroundOpen::new(),
            candidate: None,
            move_retry: MOVE_RETRY,
            asking: BackgroundOpen::new(),
            preferred: None,
            heard: (0, now),
            opened: now,
            proven: false,
            changed: false,
            came_back: false,
            origin: None,
            polled: now,
            awake_at: Local::now(),
            lost_since: None,
            last_error: String::new(),
        }
    }

    /// Takes a dead microphone out of `current`, or puts a better one in. Returns
    /// the one it had before when it changed. Call this many times per second.
    ///
    /// `origin` is the time of the first sample of the other side. It stays the same for
    /// the whole recording, except that it moves forward by the time that the computer
    /// slept. A microphone that was opened for another origin is not used.
    pub(crate) fn poll(
        &mut self,
        current: &mut Option<S::Microphone>,
        origin: Instant,
        now: Instant,
    ) -> Option<Option<S::Microphone>> {
        self.ask_for_the_preferred_device(now);
        self.leave_out_the_sleep();
        // The origin moves when the computer slept. Audio from before has no place then.
        let stale = |candidate: &mut Candidate<_>| candidate.opened_for != origin;
        if let Some(candidate) = self.candidate.take_if(stale) {
            self.close(candidate.microphone);
            self.opening.start_over();
        }
        let slept = self
            .origin
            .replace(origin)
            .is_some_and(|last| last != origin);
        if slept && current.is_some() {
            self.opening.start_over();
            self.asking.start_over();
            self.lost_since = Some(Local::now());
            return Some(current.take());
        }
        if let Some(microphone) = current {
            if self.is_dead(microphone, now) {
                self.count_the_loss(microphone, now);
                // A better one can be there already.
                if let Some(next) = self.candidate.take() {
                    if !next.microphone.has_error() {
                        return self.adopt(next.microphone, current, now);
                    }
                    self.close(next.microphone);
                }
                return Some(current.take());
            }
            if !self.proven && now.saturating_duration_since(self.opened) >= PROVEN {
                self.proven = true;
                self.came_back = self.changed;
                // This says nothing about the wanted one, if another stands in for it.
                if self.is_wanted(microphone) {
                    self.opening.start_over();
                    self.move_retry = MOVE_RETRY;
                }
            }
        }

        // While a microphone works, only a better one is of interest.
        let better = current.as_ref().map(|microphone| {
            let preferred = self.preferred.as_ref();
            preferred.is_some_and(|preferred| microphone.id() != Some(preferred))
        });
        if let Some(candidate) = self.candidate.take() {
            return self.judge(candidate, better == Some(true), current, now);
        }
        let retry = match better {
            Some(better) => better.then_some(self.move_retry),
            None => Some(RETRY),
        };
        let source = Arc::clone(&self.source);
        let result = self.opening.poll(now, retry, |failures| {
            let attempt = if better.is_some() { 0 } else { failures };
            move || Ok((source.open(attempt, origin)?, origin))
        })?;
        match result {
            Ok((microphone, opened_for)) if opened_for != origin => {
                self.close(microphone);
                self.opening.start_over();
                None
            }
            Ok((microphone, _)) => match (better, current.as_ref()) {
                (None, _) => self.adopt(microphone, current, now),
                (Some(true), Some(old)) if old.id() != microphone.id() => {
                    self.candidate = Some(Candidate {
                        packets: microphone.packets(),
                        microphone,
                        since: now,
                        opened_for: origin,
                    });
                    None
                }
                _ => {
                    self.close(microphone);
                    None
                }
            },
            Err(error) => {
                // The same error can come back four times per second.
                let error = error.to_string();
                tracing::debug!(%error, "no microphone");
                if error != self.last_error {
                    tracing::warn!(%error, "the microphone is not available yet");
                    self.last_error = error;
                }
                None
            }
        }
    }

    /// True once for each new microphone, when it works. One that opens and dies again and
    /// again says nothing about the call.
    pub(crate) fn has_come_back(&mut self) -> bool {
        std::mem::take(&mut self.came_back)
    }

    /// Closes a microphone that is not in use any more. That can take half a second with
    /// a Bluetooth headset, and it can hang, so nothing waits for it.
    pub(crate) fn close<T: Send + 'static>(&self, microphone: T) {
        self.opening.close(microphone);
    }

    fn ask_for_the_preferred_device(&mut self, now: Instant) {
        let source = Arc::clone(&self.source);
        let answer = self
            .asking
            .poll(now, Some(ROUTE_CHECK), |_| move || Ok(source.preferred()));
        let Some(Ok(preferred)) = answer else {
            return;
        };
        if preferred != self.preferred {
            // What was learned about the old device says nothing about this one.
            self.preferred = preferred;
            self.move_retry = MOVE_RETRY;
            self.opening.start_over();
        }
    }

    /// Whether a better microphone may replace the one in use.
    fn judge(
        &mut self,
        candidate: Candidate<S::Microphone>,
        wanted: bool,
        current: &mut Option<S::Microphone>,
        now: Instant,
    ) -> Option<Option<S::Microphone>> {
        let microphone = &candidate.microphone;
        let failed = microphone.has_error();
        let packets = microphone.packets();
        if wanted && !failed && now.saturating_duration_since(candidate.since) < TRIAL {
            self.candidate = Some(candidate);
            return None;
        }
        if wanted && !failed && packets > candidate.packets {
            return self.adopt(candidate.microphone, current, now);
        }
        self.close(candidate.microphone);
        if wanted {
            self.move_later(now);
        }
        None
    }

    fn move_later(&mut self, now: Instant) {
        self.move_retry = (self.move_retry * 2).min(SLOWEST_MOVE_RETRY);
        self.opening.failed_with(self.opening.failures(), now);
    }

    fn adopt(
        &mut self,
        microphone: S::Microphone,
        current: &mut Option<S::Microphone>,
        now: Instant,
    ) -> Option<Option<S::Microphone>> {
        crate::capture::report_call_capture(
            "info",
            "microphone_opened",
            &format!("Your side is now recorded from \"{}\".", microphone.name()),
        );
        // The one before can stop at the moment when a better one appears.
        let last_audio = self.heard.1;
        if current.is_some() && now.saturating_duration_since(last_audio) >= BREAK {
            self.lost_since
                .get_or_insert_with(|| time_of_day(last_audio, now));
        }
        self.heard = (0, now);
        self.opened = now;
        self.proven = false;
        self.changed = true;
        self.last_error.clear();
        self.end_lost_part(microphone.first_audio().unwrap_or(now), now);
        Some(current.replace(microphone))
    }

    fn is_dead(&mut self, microphone: &S::Microphone, now: Instant) -> bool {
        let packets = microphone.packets();
        // Nothing arrives while the computer sleeps, and that is no fault.
        let slept = now.saturating_duration_since(self.polled) >= NO_AUDIO;
        self.polled = now;
        if slept || packets != self.heard.0 {
            self.heard = (packets, now);
        }
        let limit = if packets == 0 {
            NO_FIRST_AUDIO
        } else {
            NO_AUDIO
        };
        microphone.has_error() || now.saturating_duration_since(self.heard.1) >= limit
    }

    fn count_the_loss(&mut self, microphone: &S::Microphone, now: Instant) {
        crate::capture::report_call_capture(
            "warn",
            "microphone_lost",
            &format!(
            "The microphone \"{}\" stopped. Your side is silent until a microphone works again.",
            microphone.name()
        ),
        );
        let last_audio = self.heard.1;
        self.lost_since = Some(time_of_day(last_audio, now));
        if self.proven {
            self.opening.start_over();
        } else {
            self.move_later(now);
            let wanted = self.is_wanted(microphone);
            // Silence takes two seconds to notice, so there is no second attempt for it.
            let silent = !microphone.has_error();
            let mut failures = self.opening.failures() + 1;
            let other = wanted && (silent || failures >= PATIENCE);
            // The wanted one and the others take turns.
            while stand_in(failures, PATIENCE).is_some() != other && (other || !wanted) {
                failures += 1;
            }
            self.opening.failed_with(failures, now);
        }
        // Windows may prefer another device now.
        self.asking.start_over();
    }

    /// The recording does not have the time that the computer slept, so a lost part that
    /// goes on over it is two parts.
    fn leave_out_the_sleep(&mut self) {
        let now = Local::now();
        let before = std::mem::replace(&mut self.awake_at, now);
        let slept = (now - before).to_std().is_ok_and(|time| time >= NO_AUDIO);
        if let Some(from) = self.lost_since.take_if(|_| slept) {
            log_lost_part("microphone", from, before, None);
            self.lost_since = Some(now);
        }
    }

    /// Writes down that a pause of the microphone in use has lost audio. Only its clock
    /// knows this, because audio that is late is not lost.
    pub(crate) fn log_silence(&self, (from, length): Silence) {
        let from = time_of_day(from, Instant::now());
        log_lost_part("microphone", from, from + length, None);
    }

    fn is_wanted(&self, microphone: &S::Microphone) -> bool {
        self.preferred.is_none() || microphone.id() == self.preferred.as_ref()
    }

    fn end_lost_part(&mut self, at: Instant, now: Instant) {
        if let Some(from) = self.lost_since.take() {
            log_lost_part("microphone", from, time_of_day(at, now), None);
        }
    }
}

/// The recording can end while no microphone works.
impl<S: MicrophoneSource> Drop for MicrophoneRecovery<S> {
    fn drop(&mut self) {
        if let Some(candidate) = self.candidate.take() {
            self.close(candidate.microphone);
        }
        if let Some(from) = self.lost_since.take() {
            log_lost_part("microphone", from, Local::now(), None);
        }
    }
}

#[cfg(test)]
#[path = "microphone_recovery_tests.rs"]
mod tests;
