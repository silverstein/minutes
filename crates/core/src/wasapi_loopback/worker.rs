//! Runs the engine on several threads.
//!
//! The *pump* gives the mixer its chunks at an even pace. Each stream has an
//! *opener*: a thread that opens it, watches it, and closes it. Opening an output
//! can take most of a second on Bluetooth, closing one can as well, and either can
//! hang inside Windows. No other device, and no later attempt, may wait for that.
//! A new thread for each attempt also has a COM apartment of its own, so an error
//! that belongs to one thread cannot come back.

use super::engine::{LoopbackEngine, LoopbackEvent, Notice};
use super::lane::{Role, StreamId};
use super::recovery::{OpenError, Phase};
use crate::system_audio_backend::AudioSink;
use crate::thread_limit::ThreadLimit;
use crossbeam_channel::{bounded, unbounded, Receiver, RecvTimeoutError, Sender};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const PUMP_TICK: Duration = Duration::from_millis(20);

/// How often a stream is compared with the device that it should follow. Windows
/// says nothing to a stream when another device becomes the default.
const ROUTE_CHECK: Duration = Duration::from_millis(250);

/// How often an opener looks for a device while there is none.
const DEVICE_CHECK: Duration = Duration::from_millis(500);

/// Opens one loopback stream. The tests use a source with no audio hardware.
pub(crate) trait LoopbackSource: Send + 'static {
    /// Dropping it ends the capture.
    type Stream;

    /// Open the output to follow, and send its audio and errors to `events`.
    /// Returns the stream and the name of the device.
    fn open(
        &mut self,
        stream: StreamId,
        events: Sender<LoopbackEvent>,
    ) -> Result<(Self::Stream, String), OpenError>;

    /// Whether there is an output to follow now.
    fn has_device(&mut self) -> bool;

    /// Whether `stream` still captures the output to follow.
    fn is_current(&mut self, stream: &mut Self::Stream) -> bool;
}

/// What to do when a capture starts and no output device can be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MissingDevice {
    /// The start of a recording: fail with the reason.
    Refuse,
    /// During a recording: send silence, and keep trying.
    WaitForOne,
}

/// A running capture. Drop it to stop.
#[derive(Debug)]
pub(crate) struct LoopbackCapture {
    shared: Arc<Shared>,
    started_at: Instant,
    pump: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct Shared {
    stop: AtomicBool,
    device: Mutex<Option<String>>,
    origin: Mutex<Option<Instant>>,
}

impl LoopbackCapture {
    /// The first chunk begins at `origin`, and the time to open the device becomes
    /// silence. With `Refuse`, this returns when the first stream is open, or when
    /// none will be. With `WaitForOne`, it returns at once.
    pub(crate) fn start<S: LoopbackSource>(
        source: impl Fn(Role) -> S + Send + 'static,
        sink: AudioSink,
        origin: Instant,
        missing: MissingDevice,
        report: impl Fn(&Notice) + Send + 'static,
    ) -> Result<Self, OpenError> {
        let engine = LoopbackEngine::new(origin, sink);
        let (new_events, events) = unbounded();
        let (started, startup) = bounded(1);
        let shared = Arc::new(Shared::default());

        let pump = Pump {
            engine,
            events,
            new_events,
            source,
            default: RoleOpener::new(),
            communications: RoleOpener::new(),
            shared: Arc::clone(&shared),
        };
        let pump = spawn("minutes-loopback-pump", move || {
            pump.run(missing, &started, &report);
        })?;

        let capture = Self {
            shared,
            started_at: origin,
            pump: Some(pump),
        };
        match startup.recv() {
            Ok(Ok(())) => Ok(capture),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(OpenError::Failed("the capture thread stopped".into())),
        }
    }

    /// Whether the capture died, so that only a new capture can help.
    /// A device that cannot be recorded does not count, because it is tried again.
    pub(crate) fn is_lost(&self) -> bool {
        self.pump.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// The time of the first sample. It moves by the time that the computer slept.
    pub(crate) fn origin(&self) -> Instant {
        self.shared.origin().unwrap_or(self.started_at)
    }

    /// The output device in use now, or `None` while Windows has none.
    pub(crate) fn device(&self) -> Option<String> {
        self.shared.device().clone()
    }
}

/// Drop invariant: no chunk is sent after this returns, and it returns at once.
/// The pump never blocks. An opener can be inside Windows, so it is left to close
/// its stream by itself.
impl Drop for LoopbackCapture {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if self.pump.take().is_some_and(|pump| pump.join().is_err()) {
            tracing::error!("the WASAPI loopback pump panicked");
        }
    }
}

impl Shared {
    fn device(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.device.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn origin(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.origin.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Pump<F> {
    engine: LoopbackEngine,
    events: Receiver<LoopbackEvent>,
    new_events: Sender<LoopbackEvent>,
    source: F,
    /// Apart, so that one dead device does not stop the other role.
    default: RoleOpener,
    communications: RoleOpener,
    shared: Arc<Shared>,
}

impl<S: LoopbackSource, F: Fn(Role) -> S> Pump<F> {
    fn run(
        mut self,
        missing: MissingDevice,
        started: &Sender<Result<(), OpenError>>,
        report: &dyn Fn(&Notice),
    ) {
        let mut starting = true;
        while !self.shared.stop.load(Ordering::Acquire) {
            self.step();
            if starting {
                let Some(outcome) = self.startup_outcome(missing) else {
                    continue;
                };
                starting = false;
                let refused = outcome.is_err();
                if started.send(outcome).is_err() || refused {
                    return;
                }
            }
            self.engine.take_notices().iter().for_each(report);
        }
        self.engine.finish();
        self.engine.take_notices().iter().for_each(report);
    }

    fn step(&mut self) {
        // Read the clock first. Audio that arrives during this step is then newer
        // than the time that `tick` fills with silence.
        let now = Instant::now();
        if let Ok(event) = self.events.recv_timeout(PUMP_TICK) {
            self.engine.handle(event, Instant::now());
        }
        while let Ok(event) = self.events.try_recv() {
            self.engine.handle(event, Instant::now());
        }
        for stream in self.engine.tick(now) {
            self.open(stream);
        }
        let openers = [&self.default.current, &self.communications.current];
        for opener in openers.into_iter().flatten() {
            if opener.thread.is_finished() && self.engine.is_running(opener.stream) {
                let stream = opener.stream;
                let reason = "the capture thread stopped".into();
                let event = LoopbackEvent::StreamFailed { stream, reason };
                self.engine.handle(event, Instant::now());
            }
        }
        *self.shared.device() = self.engine.device();
        *self.shared.origin() = Some(self.engine.origin());
    }

    /// Replaces the opener of this role. The old one closes its stream then.
    fn open(&mut self, stream: StreamId) {
        let role = match stream.role {
            Role::Default => &mut self.default,
            Role::Communications => &mut self.communications,
        };
        let opener = match role.limit.permit(Instant::now()) {
            None => Err(OpenError::Failed("the audio driver does not answer".into())),
            Some(permit) => {
                let source = (self.source)(stream.role);
                Opener::start(source, stream, self.new_events.clone(), permit)
            }
        };
        match opener {
            Ok(opener) => role.current = Some(opener),
            Err(error) => {
                let event = LoopbackEvent::OpenFailed { stream, error };
                self.engine.handle(event, Instant::now());
            }
        }
    }

    fn startup_outcome(&self, missing: MissingDevice) -> Option<Result<(), OpenError>> {
        if missing == MissingDevice::WaitForOne {
            return Some(Ok(()));
        }
        match self.engine.phase() {
            Phase::Running { .. } => Some(Ok(())),
            Phase::WithoutDevice { .. } => Some(Err(OpenError::NoOutputDevice)),
            _ if self.engine.has_given_up() => {
                Some(Err(OpenError::Failed(self.engine.last_failure().into())))
            }
            _ => None,
        }
    }
}

/// What the pump keeps for one role.
struct RoleOpener {
    current: Option<Opener>,
    limit: ThreadLimit,
}

impl RoleOpener {
    fn new() -> Self {
        Self {
            current: None,
            limit: ThreadLimit::new(),
        }
    }
}

/// The thread of one stream. Drop it to close the stream.
struct Opener {
    stream: StreamId,
    thread: JoinHandle<()>,
    _in_use: Sender<()>,
}

impl Opener {
    fn start<S: LoopbackSource>(
        mut source: S,
        stream: StreamId,
        events: Sender<LoopbackEvent>,
        permit: Arc<()>,
    ) -> Result<Self, OpenError> {
        let (in_use, closing) = bounded(0);
        let thread = spawn("minutes-loopback-open", move || {
            let _permit = permit;
            // cpal panics when a driver does not answer as it should.
            let open = AssertUnwindSafe(|| source.open(stream, events.clone()));
            let opened = catch_unwind(open).unwrap_or_else(|_| {
                let reason = "the audio driver failed unexpectedly";
                Err(OpenError::Failed(reason.into()))
            });
            let mut capture = match opened {
                Ok((capture, device)) => {
                    let _ = events.send(LoopbackEvent::Opened { stream, device });
                    capture
                }
                Err(error) => {
                    let without_device = error == OpenError::NoOutputDevice;
                    if !without_device {
                        tracing::debug!(?stream, ?error, "no loopback stream");
                    }
                    let _ = events.send(LoopbackEvent::OpenFailed { stream, error });
                    while without_device
                        && closing.recv_timeout(DEVICE_CHECK) == Err(RecvTimeoutError::Timeout)
                    {
                        if source.has_device() {
                            let _ = events.send(LoopbackEvent::DeviceAppeared { stream });
                            return;
                        }
                    }
                    return;
                }
            };
            while closing.recv_timeout(ROUTE_CHECK) == Err(RecvTimeoutError::Timeout) {
                if !source.is_current(&mut capture) {
                    let reason = "the output device changed".into();
                    let _ = events.send(LoopbackEvent::StreamFailed { stream, reason });
                }
            }
        })?;
        Ok(Self {
            stream,
            thread,
            _in_use: in_use,
        })
    }
}

fn spawn(name: &str, body: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>, OpenError> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(body)
        .map_err(|error| OpenError::Failed(format!("could not start a thread: {error}")))
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
