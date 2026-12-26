//! One output device that the recording follows: its stream, its place on the
//! clock, and the samples that wait to be mixed.

use super::recovery::{OpenError, Phase, Recovery, Step};
use super::timeline::{LoopbackPacket, LoopbackTimeline};
use std::time::{Duration, Instant};

/// Windows has two default output devices. Most apps play on the first. Call apps
/// can play on the second, and the first then delivers zeros with no error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Default,
    /// Used only while it is another device than the default.
    Communications,
}

/// Says which stream an event is from. Generations count up within a role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamId {
    pub role: Role,
    pub generation: u64,
}

/// After this long without a stream, everything it captured is mixed.
const DRAINED: Duration = Duration::from_secs(1);

pub(crate) struct Lane {
    role: Role,
    pub recovery: Recovery,
    pub timeline: LoopbackTimeline,
    /// 16 kHz mono samples that are not mixed yet.
    pub samples: Vec<f32>,
    pub device: Option<String>,
    pub last_failure: String,
    last_running: Instant,
    /// The stream that records another device than the wanted one.
    pub stand_in: Option<u64>,
    /// Windows said that audio is missing before the next packet.
    overrun: bool,
}

impl Lane {
    pub(crate) fn new(role: Role, now: Instant, timeline: LoopbackTimeline) -> Self {
        Self {
            role,
            recovery: Recovery::new(now),
            timeline,
            samples: Vec::new(),
            device: None,
            last_failure: "the output device did not respond".into(),
            last_running: now,
            stand_in: None,
            overrun: false,
        }
    }

    /// Returns true when Windows dropped audio before this packet.
    pub(crate) fn push(&mut self, generation: u64, packet: &LoopbackPacket) -> bool {
        if !self.recovery.is_current(generation) {
            return false;
        }
        let gap = self.timeline.push(packet, &mut self.samples);
        std::mem::take(&mut self.overrun) && gap
    }

    /// The first packet of each stream has this mark, and a Bluetooth headset sets
    /// it on nearly every packet. It counts only with a gap in the timestamps.
    pub(crate) fn overrun(&mut self, generation: u64) {
        self.overrun |= self.recovery.is_current(generation);
    }

    /// Returns false for a stream that is no longer wanted.
    pub(crate) fn opened(&mut self, generation: u64, device: String, now: Instant) -> bool {
        let replaces = matches!(self.recovery.phase(), Phase::Running { .. });
        let wanted = self.recovery.opened(generation, now);
        if wanted {
            if replaces {
                self.timeline.realign();
            }
            if self.stand_in != Some(generation) {
                self.recovery.forget_late();
            }
            self.device = Some(device);
        }
        wanted
    }

    /// Returns false for an attempt that is no longer wanted.
    pub(crate) fn open_failed(&mut self, generation: u64, error: &OpenError, now: Instant) -> bool {
        let wanted = self.recovery.open_failed(generation, error, now);
        if wanted {
            match error {
                OpenError::NoOutputDevice => self.device = None,
                OpenError::Failed(reason) => self.last_failure.clone_from(reason),
            }
        }
        wanted
    }

    /// Returns false for a stale error.
    pub(crate) fn stream_failed(&mut self, generation: u64, reason: &str, now: Instant) -> bool {
        let wanted = self.recovery.stream_failed(generation, now);
        if wanted {
            self.timeline.realign();
            self.last_failure = reason.into();
        }
        wanted
    }

    /// The stream to open now, if any.
    pub(crate) fn poll(&mut self, now: Instant) -> Option<Result<StreamId, GaveUp>> {
        if matches!(self.recovery.phase(), Phase::Running { .. }) {
            self.last_running = now;
        }
        Some(match self.recovery.poll(now)? {
            Step::Open(generation) => Ok(StreamId {
                role: self.role,
                generation,
            }),
            Step::GiveUp => Err(GaveUp),
        })
    }

    pub(crate) fn is_drained(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_running) >= DRAINED
    }
}

/// Capture from this device failed for too long.
pub(crate) struct GaveUp;
