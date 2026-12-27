//! Turns what the loopback streams report into an even flow of call chunks.
//!
//! The engine has no threads, no Windows types and no clock of its own. The
//! worker gives it events and the time, so tests can replay hours of a call.

use super::lane::{GaveUp, Lane, Role, StreamId};
use super::recovery::{OpenError, Phase};
use super::timeline::{LoopbackPacket, LoopbackTimeline};
use crate::streaming::{compute_rms, AudioChunk, ChunkAccumulator, SourceRole};
use crate::system_audio_backend::AudioSink;
use std::time::{Duration, Instant};

/// Pause before a device is tried again after it was given up. A device can come
/// back at any time, so this is no longer than the pause between other attempts.
const LOST_RETRY: Duration = Duration::from_secs(1);

/// News from a stream.
pub(crate) enum LoopbackEvent {
    Opened {
        stream: StreamId,
        device: String,
    },
    OpenFailed {
        stream: StreamId,
        error: OpenError,
    },
    /// Comes after `NoOutputDevice`: now there is one.
    DeviceAppeared {
        stream: StreamId,
    },
    Packet {
        stream: StreamId,
        packet: LoopbackPacket,
    },
    StreamFailed {
        stream: StreamId,
        reason: String,
    },
    /// Windows dropped audio because it was not read in time.
    Overrun {
        stream: StreamId,
    },
    /// Comes before `Opened`: the stream records another device than the one to follow.
    StandsIn {
        stream: StreamId,
    },
}

/// Something the user must be able to find out about the recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Notice {
    Interrupted {
        reason: String,
    },
    Following {
        device: String,
    },
    /// The default device cannot be recorded, and this one is recorded in its place.
    /// The call may still play on the default one, so it can be missing.
    StandIn {
        device: String,
    },
    /// Call apps play on another device than the default, and it is recorded too.
    AlsoFollowing {
        device: String,
    },
    NoOutputDevice,
    Lost {
        reason: String,
    },
    CommunicationsLost {
        reason: String,
    },
    /// The computer slept for so long until now. The recording does not have that time.
    Slept {
        length: Duration,
    },
    ChunksDropped {
        count: u64,
    },
    Overruns {
        count: u64,
    },
}

pub(crate) struct LoopbackEngine {
    default: Lane,
    communications: Lane,
    /// Whether the communications device takes part in the mix.
    joined: bool,
    mixed_samples: u64,
    chunks: ChunkAccumulator,
    sink: AudioSink,
    dropped_chunks: u64,
    overruns: u64,
    interrupted: bool,
    without_device: bool,
    default_lost: bool,
    communications_lost: bool,
    /// The origin at the last tick. It moves when the computer sleeps.
    awake_origin: Instant,
    notices: Vec<Notice>,
}

impl LoopbackEngine {
    pub(crate) fn new(now: Instant, sink: AudioSink) -> Self {
        let lane = |role| Lane::new(role, now, LoopbackTimeline::new(now));
        Self {
            default: lane(Role::Default),
            communications: lane(Role::Communications),
            joined: false,
            mixed_samples: 0,
            chunks: ChunkAccumulator::new(),
            sink,
            dropped_chunks: 0,
            overruns: 0,
            interrupted: false,
            without_device: false,
            default_lost: false,
            communications_lost: false,
            awake_origin: now,
            notices: Vec::new(),
        }
    }

    pub(crate) fn handle(&mut self, event: LoopbackEvent, now: Instant) {
        match event {
            LoopbackEvent::Packet { stream, packet } => {
                if stream.role == Role::Default || self.joined {
                    let lost_audio = self.lane(stream).push(stream.generation, &packet);
                    self.overruns += u64::from(lost_audio);
                }
            }
            LoopbackEvent::Opened { stream, device } => {
                if self.lane(stream).opened(stream.generation, device, now) {
                    self.follow_opened(stream);
                }
            }
            LoopbackEvent::OpenFailed { stream, error } => {
                let lane = self.lane(stream);
                let wanted = lane.open_failed(stream.generation, &error, now);
                if wanted && stream.role == Role::Default && error == OpenError::NoOutputDevice {
                    self.interrupted = true;
                    if !std::mem::replace(&mut self.without_device, true) {
                        self.notices.push(Notice::NoOutputDevice);
                    }
                }
            }
            LoopbackEvent::DeviceAppeared { stream } => {
                let recovery = &mut self.lane(stream).recovery;
                recovery.device_appeared(stream.generation, now);
            }
            LoopbackEvent::StreamFailed { stream, reason } => {
                let lane = self.lane(stream);
                let wanted = lane.stream_failed(stream.generation, &reason, now);
                // The communications device often ends because it became the
                // default. Only a failure to open the next one is news.
                if wanted
                    && stream.role == Role::Default
                    && !std::mem::replace(&mut self.interrupted, true)
                {
                    self.notices.push(Notice::Interrupted { reason });
                }
            }
            LoopbackEvent::StandsIn { stream } => {
                self.lane(stream).stand_in = Some(stream.generation);
            }
            LoopbackEvent::Overrun { stream } => {
                self.lane(stream).overrun(stream.generation);
            }
        }
        self.mix();
    }

    /// Fill time that passed with no audio. Returns the streams to open now.
    ///
    /// Give all events that arrived before `now` to `handle` first.
    pub(crate) fn tick(&mut self, now: Instant) -> Vec<StreamId> {
        self.default
            .timeline
            .advance(now, &mut self.default.samples);
        if self.joined {
            let lane = &mut self.communications;
            lane.timeline.advance(now, &mut lane.samples);
        }
        self.mix();

        let length = self.origin().saturating_duration_since(self.awake_origin);
        if !length.is_zero() {
            self.awake_origin = self.origin();
            self.notices.push(Notice::Slept { length });
        }

        let mut opens = Vec::new();
        match self.default.poll(now) {
            Some(Ok(stream)) => opens.push(stream),
            Some(Err(GaveUp)) => {
                // The microphone may still record, so the recording goes on.
                self.default.recovery.start_over(now + LOST_RETRY);
                self.interrupted = true;
                if !std::mem::replace(&mut self.default_lost, true) {
                    self.notices.push(Notice::Lost {
                        reason: self.default.last_failure.clone(),
                    });
                }
            }
            None => {}
        }
        match self.communications.poll(now) {
            Some(Ok(stream)) => opens.push(stream),
            Some(Err(GaveUp)) => {
                // The default device still records, so the recording goes on.
                self.communications.recovery.start_over(now + LOST_RETRY);
                if !std::mem::replace(&mut self.communications_lost, true) {
                    self.notices.push(Notice::CommunicationsLost {
                        reason: self.communications.last_failure.clone(),
                    });
                }
            }
            None => {}
        }
        if self.joined && self.communications.is_drained(now) {
            self.joined = false;
        }
        opens
    }

    pub(crate) fn finish(&mut self) {
        if self.dropped_chunks > 0 {
            self.notices.push(Notice::ChunksDropped {
                count: self.dropped_chunks,
            });
        }
        if self.overruns > 0 {
            self.notices.push(Notice::Overruns {
                count: self.overruns,
            });
        }
    }

    /// The time of the first sample. See `LoopbackTimeline::origin`.
    pub(crate) fn origin(&self) -> Instant {
        self.default.timeline.origin()
    }

    /// The attempts to open this role that failed since a stream last worked.
    pub(crate) fn failures(&self, role: Role) -> u32 {
        match role {
            Role::Default => self.default.recovery.failures(),
            Role::Communications => self.communications.recovery.failures(),
        }
    }

    /// Whether `stream` takes long to open, and can still take over from a stand-in.
    pub(crate) fn is_late(&mut self, stream: StreamId) -> bool {
        self.lane(stream).recovery.is_late(stream.generation)
    }

    /// Whether `stream` is open and in use.
    pub(crate) fn is_running(&mut self, stream: StreamId) -> bool {
        let recovery = &self.lane(stream).recovery;
        recovery.is_current(stream.generation) && matches!(recovery.phase(), Phase::Running { .. })
    }

    /// The state of the default device.
    pub(crate) fn phase(&self) -> Phase {
        self.default.recovery.phase()
    }

    /// Whether the default device could not be opened for a long time.
    pub(crate) fn has_given_up(&self) -> bool {
        self.default_lost
    }

    /// The devices that are recorded now.
    pub(crate) fn device(&self) -> Option<String> {
        let communications = self.communications.device.as_ref().filter(|_| self.joined);
        match (&self.default.device, communications) {
            (Some(default), Some(other)) => Some(format!("{default} + {other}")),
            (default, other) => default.as_ref().or(other).cloned(),
        }
    }

    pub(crate) fn last_failure(&self) -> &str {
        &self.default.last_failure
    }

    pub(crate) fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    fn lane(&mut self, stream: StreamId) -> &mut Lane {
        match stream.role {
            Role::Default => &mut self.default,
            Role::Communications => &mut self.communications,
        }
    }

    fn follow_opened(&mut self, stream: StreamId) {
        let device = self.lane_device(stream.role);
        match stream.role {
            Role::Default if self.default.stand_in == Some(stream.generation) => {
                self.without_device = false;
                self.interrupted = true;
                self.notices.push(Notice::StandIn { device });
            }
            Role::Default => {
                self.without_device = false;
                self.default_lost = false;
                if std::mem::take(&mut self.interrupted) {
                    self.notices.push(Notice::Following { device });
                }
            }
            Role::Communications => {
                self.communications_lost = false;
                if !std::mem::replace(&mut self.joined, true) {
                    let lane = &mut self.communications;
                    lane.timeline = self.default.timeline.fork_at(self.mixed_samples);
                    lane.samples.clear();
                }
                self.notices.push(Notice::AlsoFollowing { device });
            }
        }
    }

    fn lane_device(&self, role: Role) -> String {
        let lane = match role {
            Role::Default => &self.default,
            Role::Communications => &self.communications,
        };
        lane.device.clone().unwrap_or_default()
    }

    /// Sum the time that both devices have reached, and cut it into chunks.
    ///
    /// An idle or lost device is silence on its timeline, so it never holds the
    /// other one back for longer than the timeline waits for late packets.
    fn mix(&mut self) {
        let mut ready = self.default.samples.len();
        if self.joined {
            ready = ready.min(self.communications.samples.len());
        }
        if ready == 0 {
            return;
        }
        let mut mixed: Vec<f32> = self.default.samples.drain(..ready).collect();
        if self.joined {
            let other = self.communications.samples.drain(..ready);
            for (sample, other) in mixed.iter_mut().zip(other) {
                *sample = (*sample + other).clamp(-1.0, 1.0);
            }
        }
        self.mixed_samples += ready as u64;
        self.send_chunks(&mixed);
    }

    fn send_chunks(&mut self, samples: &[f32]) {
        let Self {
            chunks,
            sink,
            dropped_chunks,
            ..
        } = self;
        chunks.push(samples, |index, samples| {
            let chunk = AudioChunk {
                rms: compute_rms(&samples),
                samples,
                timestamp: Instant::now(),
                index,
                source: SourceRole::Call,
            };
            // Never wait for the mixer. The index keeps later chunks in place.
            if sink.try_send(chunk).is_err() {
                *dropped_chunks += 1;
            }
        });
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
