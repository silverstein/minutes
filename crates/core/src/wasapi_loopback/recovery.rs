//! Decides when to open a loopback stream again, and when to give up.
//!
//! Windows ends a loopback stream when the default output changes, and the old
//! stream then reports a second, late error. Each stream therefore has a
//! generation number, and only news from the current generation counts.
//!
//! Nothing here ends a recording. After a time a device counts as lost, which the
//! user must know, and the engine then starts over. With no output device there is
//! no call audio to lose, so that is not the same as a device that fails.

use std::time::{Duration, Instant};

/// How long capture may fail before it counts as lost. A Bluetooth headset can
/// need several seconds to settle after it connects.
const REBUILD_BUDGET: Duration = Duration::from_secs(15);

/// The caller waits for the first stream while the microphone already records.
/// Its queue holds 6.4 s, so the answer must come sooner.
const START_BUDGET: Duration = Duration::from_secs(5);

/// A stream that lives this long is healthy, and earlier failures are forgotten.
const STABLE: Duration = Duration::from_secs(2);

const FIRST_RETRY: Duration = Duration::from_millis(100);
const SLOWEST_RETRY: Duration = Duration::from_secs(1);

/// An open call that takes longer hangs inside Windows, and a new one may work. A
/// Bluetooth output normally needs less than a second.
const HANGS: Duration = Duration::from_secs(4);

/// During a recording another output stands in after this time. A slow one takes over
/// when it opens after all.
const FIRST_HANGS: Duration = Duration::from_secs(2);

/// After this many failures another output stands in for the wanted one. A Bluetooth
/// headset needs a moment to settle, and another output may play nothing. The attempts
/// take about two seconds, and so does one that hangs.
pub(crate) const PATIENCE: u32 = 4;

/// The opener that found no device waits for one, and says when it comes. This is only
/// for an opener that hangs.
const DEVICE_CHECK: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OpenError {
    /// There is nothing to capture: Windows has no output device, or none for
    /// communications apart from the default one.
    NoOutputDevice,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Open a stream with this generation number.
    Open(u64),
    GiveUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Opening,
    Running { since: Instant },
    Waiting { until: Instant },
    WithoutDevice { until: Instant },
    Lost,
}

pub(crate) struct Recovery {
    generation: u64,
    /// The last number that a stream got.
    newest: u64,
    /// The first attempt to open the wanted device takes long, and it can still win.
    late: Option<u64>,
    phase: Phase,
    trouble_since: Option<Instant>,
    failures: u32,
    budget: Duration,
    opening_since: Instant,
}

impl Recovery {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            generation: 0,
            newest: 0,
            late: None,
            phase: Phase::Waiting { until: now },
            trouble_since: Some(now),
            failures: 0,
            budget: START_BUDGET,
            opening_since: now,
        }
    }

    pub(crate) fn phase(&self) -> Phase {
        self.phase
    }

    /// The attempts that failed since a stream last worked.
    pub(crate) fn failures(&self) -> u32 {
        self.failures
    }

    pub(crate) fn is_current(&self, generation: u64) -> bool {
        generation == self.generation
            && matches!(self.phase, Phase::Opening | Phase::Running { .. })
    }

    /// Whether this attempt takes long, but is still wanted.
    pub(crate) fn is_late(&self, generation: u64) -> bool {
        self.late == Some(generation)
    }

    /// The wanted device is open, so no late attempt is needed.
    pub(crate) fn forget_late(&mut self) {
        self.late = None;
    }

    /// Returns false for a stream that is no longer wanted.
    pub(crate) fn opened(&mut self, generation: u64, now: Instant) -> bool {
        if self.is_late(generation) {
            self.generation = generation;
            self.late = None;
        } else if !self.is_opening(generation) {
            return false;
        }
        self.phase = Phase::Running { since: now };
        self.budget = REBUILD_BUDGET;
        true
    }

    /// Returns false for an attempt that is no longer wanted.
    pub(crate) fn open_failed(&mut self, generation: u64, error: &OpenError, now: Instant) -> bool {
        self.late.take_if(|late| *late == generation);
        if !self.is_opening(generation) {
            return false;
        }
        if *error == OpenError::NoOutputDevice {
            self.forget_trouble();
            self.late = None;
            self.phase = Phase::WithoutDevice {
                until: now + DEVICE_CHECK,
            };
        } else {
            self.retry_later(now);
        }
        true
    }

    /// There was no device for this attempt, and now there is one.
    pub(crate) fn device_appeared(&mut self, generation: u64, now: Instant) {
        if generation == self.generation && matches!(self.phase, Phase::WithoutDevice { .. }) {
            self.phase = Phase::Waiting { until: now };
        }
    }

    /// Returns false for a stale error, or a second one from the same stream.
    pub(crate) fn stream_failed(&mut self, generation: u64, now: Instant) -> bool {
        if !self.is_current(generation) {
            return false;
        }
        self.retry_later(now);
        true
    }

    /// Try again at `at`, although this was given up.
    pub(crate) fn start_over(&mut self, at: Instant) {
        self.forget_trouble();
        self.phase = Phase::Waiting { until: at };
    }

    /// What to do now, if anything. Call this many times per second.
    pub(crate) fn poll(&mut self, now: Instant) -> Option<Step> {
        match self.phase {
            Phase::Lost => return None,
            Phase::Running { since } => {
                if now.saturating_duration_since(since) >= STABLE {
                    self.forget_trouble();
                }
                return None;
            }
            Phase::Opening | Phase::Waiting { .. } | Phase::WithoutDevice { .. } => {}
        }
        if self.is_out_of_time(now) {
            self.phase = Phase::Lost;
            self.late = None;
            return Some(Step::GiveUp);
        }
        let first = self.failures < PATIENCE;
        // Nothing stands in while a recording starts, so a slow device gets more time.
        let hangs = if first && self.budget != START_BUDGET {
            FIRST_HANGS
        } else {
            HANGS
        };
        if self.phase == Phase::Opening
            && now.saturating_duration_since(self.opening_since) >= hangs
        {
            if first {
                self.late.get_or_insert(self.generation);
            }
            self.failures = self.failures.max(PATIENCE - 1);
            self.retry_later(now);
        }
        match self.phase {
            Phase::Waiting { until } | Phase::WithoutDevice { until } if now >= until => {
                self.newest += 1;
                self.generation = self.newest;
                self.phase = Phase::Opening;
                self.opening_since = now;
                // An open call that never returns must run out of time as well.
                self.trouble_since.get_or_insert(now);
                Some(Step::Open(self.generation))
            }
            _ => None,
        }
    }

    fn is_opening(&self, generation: u64) -> bool {
        generation == self.generation && self.phase == Phase::Opening
    }

    fn is_out_of_time(&self, now: Instant) -> bool {
        self.trouble_since
            .is_some_and(|since| now.saturating_duration_since(since) >= self.budget)
    }

    fn retry_later(&mut self, now: Instant) {
        self.trouble_since.get_or_insert(now);
        self.phase = Phase::Waiting {
            until: now + self.retry_delay(),
        };
        self.failures += 1;
    }

    /// The first retry is immediate, because a device change needs just one.
    fn retry_delay(&self) -> Duration {
        match self.failures {
            0 => Duration::ZERO,
            failures => FIRST_RETRY
                .saturating_mul(1 << (failures - 1).min(8))
                .min(SLOWEST_RETRY),
        }
    }

    fn forget_trouble(&mut self) {
        self.trouble_since = None;
        self.failures = 0;
    }
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
