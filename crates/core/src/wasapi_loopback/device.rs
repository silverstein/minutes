//! The WASAPI side of loopback capture, through cpal.

use super::endpoints::communications_output_id;
use super::engine::{LoopbackEvent, Notice};
use super::lane::{Role, StreamId};
use super::notices::Reporter;
use super::recovery::{OpenError, PATIENCE};
use super::timeline::{mono_mix, LoopbackPacket};
use super::worker::{LoopbackCapture, LoopbackSource, MissingDevice};
use crate::background_open::{stand_in, BackgroundOpen};
use crate::error::CaptureError;
use crate::system_audio_backend::AudioSink;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample, StreamInstant};
use crossbeam_channel::{unbounded, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How often a quiet stream is compared with the format of its device.
const FORMAT_CHECK: Duration = Duration::from_secs(2);

/// A stand-in is recorded for at least this long. It is longer than the time after
/// which a stream counts as stable, so the failures before it are forgotten.
const STAND_IN_LEAST: Duration = Duration::from_millis(2_500);

/// Pause between two attempts to return from a stand-in to the device to follow.
const RETURN_RETRY: Duration = Duration::from_secs(1);

/// A device sends no error for this long before it takes over from a stand-in. Some
/// devices open and die at once.
const TRIAL: Duration = Duration::from_millis(700);

/// Start to capture what Windows plays, and send it to `sink` as call chunks. The
/// first chunk begins at `origin`.
pub(crate) fn start(
    sink: AudioSink,
    origin: Instant,
    missing: MissingDevice,
) -> Result<LoopbackCapture, CaptureError> {
    let source = |role| WasapiSource { role };
    let reporter = Reporter::default();
    let report = move |notice: &Notice| reporter.report(notice);
    LoopbackCapture::start(source, sink, origin, missing, report).map_err(|error| match error {
        OpenError::NoOutputDevice => CaptureError::DeviceNotFound,
        OpenError::Failed(reason) => CaptureError::Io(std::io::Error::other(format!(
            "could not capture system audio from the default output device: {reason}"
        ))),
    })
}

/// The name of the output that a capture would follow now.
pub(crate) fn followed_output_name() -> Option<String> {
    device_name(&followed_output(Role::Default).ok()?)
}

/// The one place that chooses which outputs to record.
///
/// `NoOutputDevice` for the communications role means that Windows gives call
/// apps the default device, so its own stream would record everything twice.
fn followed_id(role: Role) -> Result<cpal::DeviceId, OpenError> {
    let host = crate::capture::cached_default_host();
    let default = host
        .default_output_device()
        .ok_or(OpenError::NoOutputDevice)?;
    let default = default.id().map_err(failed)?;
    if role == Role::Default {
        return Ok(default);
    }
    let id = communications_output_id()
        .map_err(|error| OpenError::Failed(format!("no communications device: {error}")))?
        .ok_or(OpenError::NoOutputDevice)?;
    let id = cpal::DeviceId::new(host.id(), id);
    if default == id {
        return Err(OpenError::NoOutputDevice);
    }
    Ok(id)
}

/// Always a device by its own id. `capture::listed_device` says why.
fn followed_output(role: Role) -> Result<cpal::Device, OpenError> {
    let id = followed_id(role)?;
    crate::capture::cached_default_host()
        .device_by_id(&id)
        .ok_or_else(|| OpenError::Failed("the output device is not available".into()))
}

/// Another output, for when the default one cannot be recorded. It is not opened here:
/// one dead driver among them must not hold up the others.
fn other_output(index: usize) -> Option<cpal::Device> {
    let followed = [Role::Default, Role::Communications].map(|role| followed_id(role).ok());
    let devices = crate::capture::cached_default_host().devices().ok()?;
    let mut others: Vec<_> = devices
        .filter(|device| device.id().is_ok_and(|id| !followed.contains(&Some(id))))
        .filter(|device| {
            crate::capture::describe(device)
                .is_some_and(|about| about.direction() == cpal::DeviceDirection::Output)
        })
        .collect();
    let index = index.checked_rem(others.len())?;
    Some(others.swap_remove(index))
}

/// Records the device to follow for a moment, and throws the audio away.
fn works(role: Role, stream: StreamId) -> Result<(), OpenError> {
    let (sender, events) = unbounded();
    let _recording = WasapiStream::open(&followed_output(role)?, stream, sender)?;
    let end = Instant::now() + TRIAL;
    while let Ok(event) = events.recv_deadline(end) {
        if let LoopbackEvent::StreamFailed { reason, .. } = event {
            return Err(OpenError::Failed(reason));
        }
    }
    Ok(())
}

fn device_name(device: &cpal::Device) -> Option<String> {
    Some(crate::capture::describe(device)?.name().to_string())
}

struct WasapiSource {
    role: Role,
}

struct WasapiStream {
    id: StreamId,
    _stream: cpal::Stream,
    route: Route,
    /// Set by each packet, and cleared by each check of the route.
    active: Arc<AtomicBool>,
    opened: Instant,
    format_checked: Instant,
    /// Tries the device to follow, while this stream stands in for it.
    stands_in: Option<BackgroundOpen<()>>,
}

/// What a stream was built for. A stream on another route records nothing useful.
#[derive(Clone, PartialEq)]
struct Route {
    id: cpal::DeviceId,
    config: cpal::SupportedStreamConfig,
}

impl LoopbackSource for WasapiSource {
    type Stream = WasapiStream;

    fn open(
        &mut self,
        stream: StreamId,
        failures: u32,
        events: Sender<LoopbackEvent>,
    ) -> Result<(WasapiStream, String), OpenError> {
        let followed = followed_output(self.role);
        // The default device is recorded anyway, so nothing stands in for the other.
        let other = match (&followed, self.role) {
            (Err(OpenError::NoOutputDevice), _) | (_, Role::Communications) => None,
            _ => stand_in(failures, PATIENCE).and_then(other_output),
        };
        match other {
            Some(other) => {
                let _ = events.send(LoopbackEvent::StandsIn { stream });
                let (mut opened, name) = WasapiStream::open(&other, stream, events)?;
                opened.stands_in = Some(BackgroundOpen::new());
                Ok((opened, name))
            }
            None => WasapiStream::open(&followed?, stream, events),
        }
    }

    fn followed(&mut self) -> Option<String> {
        followed_id(self.role).ok().map(|id| id.to_string())
    }

    fn is_current(&mut self, stream: &mut WasapiStream) -> bool {
        let Ok(id) = followed_id(self.role) else {
            return false;
        };
        let host = crate::capture::cached_default_host();
        if let Some(attempts) = &mut stream.stands_in {
            // This thread also watches the stand-in, so it does not wait for the answer.
            let (role, stream_id) = (self.role, stream.id);
            let retry = stream.opened.elapsed() >= STAND_IN_LEAST;
            let retry = retry.then_some(RETURN_RETRY);
            let answer = attempts.poll(Instant::now(), retry, |_| {
                move || {
                    works(role, stream_id).map_err(|error| {
                        CaptureError::Io(std::io::Error::other(format!("{error:?}")))
                    })
                }
            });
            return !matches!(answer, Some(Ok(())))
                && host.device_by_id(&stream.route.id).is_some();
        }
        if id != stream.route.id {
            return false;
        }
        if stream.format_checked.elapsed() < FORMAT_CHECK {
            return true;
        }
        stream.format_checked = Instant::now();
        // A stream with packets works. A quiet one can be idle, or it can be left
        // over from before a change of the device format.
        stream.active.swap(false, Ordering::Relaxed)
            || host
                .device_by_id(&id)
                .and_then(|device| device.default_output_config().ok())
                .is_some_and(|config| config == stream.route.config)
    }
}

impl WasapiStream {
    fn open(
        device: &cpal::Device,
        id: StreamId,
        events: Sender<LoopbackEvent>,
    ) -> Result<(Self, String), OpenError> {
        let name = device_name(device).unwrap_or_else(|| "default output".into());
        let route = Route {
            id: device.id().map_err(failed)?,
            config: device.default_output_config().map_err(failed)?,
        };
        let callbacks = Callbacks {
            stream: id,
            events,
            clock: Arc::default(),
            active: Arc::default(),
        };
        let clock = Arc::clone(&callbacks.clock);
        let active = Arc::clone(&callbacks.active);
        let config = route.config;
        // Shared-mode WASAPI mixes in 32-bit float. The others are for drivers
        // that report something else.
        let stream = match config.sample_format() {
            SampleFormat::F32 => callbacks.build::<f32>(device, config),
            SampleFormat::I16 => callbacks.build::<i16>(device, config),
            SampleFormat::I32 => callbacks.build::<i32>(device, config),
            format => Err(OpenError::Failed(format!(
                "{name} uses the sample format {format}, which is not supported"
            ))),
        }?;
        let _ = clock.set(StreamClock::read(&stream));
        stream.play().map_err(failed)?;
        tracing::info!(device = %name, ?config, "WASAPI loopback stream opened");
        let stream = Self {
            id,
            _stream: stream,
            route,
            active,
            opened: Instant::now(),
            format_checked: Instant::now(),
            stands_in: None,
        };
        Ok((stream, name))
    }
}

/// What the callbacks of one stream need.
struct Callbacks {
    stream: StreamId,
    events: Sender<LoopbackEvent>,
    clock: Arc<OnceLock<StreamClock>>,
    active: Arc<AtomicBool>,
}

impl Callbacks {
    fn build<T>(
        self,
        device: &cpal::Device,
        config: cpal::SupportedStreamConfig,
    ) -> Result<cpal::Stream, OpenError>
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        let Self {
            stream,
            events,
            clock,
            active,
        } = self;
        let errors = events.clone();
        let channels = usize::from(config.channels());
        let sample_rate = config.sample_rate();
        device
            .build_input_stream(
                config.into(),
                move |data: &[T], info: &cpal::InputCallbackInfo| {
                    let received_at = Instant::now();
                    active.store(true, Ordering::Relaxed);
                    let captured_at = clock.get().map_or(received_at, |clock| {
                        clock.to_instant(info.timestamp().capture)
                    });
                    let samples = data.iter().map(|sample| f32::from_sample(*sample));
                    let packet = LoopbackPacket {
                        captured_at,
                        received_at,
                        sample_rate,
                        samples: mono_mix(samples, channels),
                    };
                    let _ = events.send(LoopbackEvent::Packet { stream, packet });
                },
                move |error: cpal::Error| {
                    if error.kind() == ErrorKind::Xrun {
                        let _ = errors.send(LoopbackEvent::Overrun { stream });
                    } else if ends_the_stream(error.kind()) {
                        let _ = errors.send(LoopbackEvent::StreamFailed {
                            stream,
                            reason: in_words(&error),
                        });
                    }
                },
                None,
            )
            .map_err(failed)
    }
}

/// Every loopback stream reports an overrun on its first packet, and the timeline
/// fills a real one. The other two do not stop the audio either.
fn ends_the_stream(kind: ErrorKind) -> bool {
    !matches!(
        kind,
        ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged
    )
}

/// Relates the timestamps of a stream to `Instant`. Both count the Windows
/// performance counter, so the distance between them never changes.
#[derive(Debug, Clone, Copy)]
struct StreamClock {
    instant: Instant,
    stream: StreamInstant,
}

impl StreamClock {
    fn read(stream: &cpal::Stream) -> Self {
        Self {
            instant: Instant::now(),
            stream: stream.now(),
        }
    }

    fn to_instant(self, time: StreamInstant) -> Instant {
        match time.checked_duration_since(self.stream) {
            Some(later) => self.instant + later,
            None => self
                .instant
                .checked_sub(self.stream.duration_since(time))
                .unwrap_or(self.instant),
        }
    }
}

fn failed(error: cpal::Error) -> OpenError {
    OpenError::Failed(in_words(&error))
}

fn in_words(error: &cpal::Error) -> String {
    match error.kind() {
        ErrorKind::DeviceBusy => "another app uses the output device in exclusive mode, and Windows then lets no other app record it".into(),
        ErrorKind::StreamInvalidated => "the output device changed".into(),
        ErrorKind::DeviceNotAvailable => "the output device went away".into(),
        _ => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stream_times_convert_to_instants_in_both_directions() {
        let clock = StreamClock {
            instant: Instant::now(),
            stream: StreamInstant::new(1_000, 0),
        };
        let later = clock.to_instant(StreamInstant::new(1_001, 500));
        assert_eq!(later, clock.instant + Duration::new(1, 500));
        let earlier = clock.to_instant(StreamInstant::new(999, 0));
        assert_eq!(earlier, clock.instant - Duration::from_secs(1));
    }

    /// A real call lost most of its audio through cpal's virtual default device.
    /// `capture::listed_device` has the details. CI has no output device.
    #[test]
    fn the_followed_output_is_never_the_virtual_default_device() {
        let virtual_default = crate::capture::cached_default_host().default_output_device();
        let Some(virtual_default) = virtual_default else {
            return;
        };
        let followed = followed_output(Role::Default).unwrap();
        assert!(followed != virtual_default);
        assert_eq!(followed.id().unwrap(), virtual_default.id().unwrap());
    }

    #[test]
    fn an_output_in_exclusive_mode_is_explained_in_words() {
        let busy = failed(ErrorKind::DeviceBusy.into());
        assert!(matches!(busy, OpenError::Failed(reason) if reason.contains("exclusive mode")));
        let changed = in_words(&ErrorKind::StreamInvalidated.into());
        assert_eq!(changed, "the output device changed");
        let gone = in_words(&ErrorKind::DeviceNotAvailable.into());
        assert_eq!(gone, "the output device went away");
    }

    #[test]
    fn an_overrun_does_not_rebuild_the_stream_but_a_lost_device_does() {
        assert!(!ends_the_stream(ErrorKind::Xrun));
        assert!(!ends_the_stream(ErrorKind::RealtimeDenied));
        assert!(ends_the_stream(ErrorKind::StreamInvalidated));
        assert!(ends_the_stream(ErrorKind::DeviceNotAvailable));
        assert!(ends_the_stream(ErrorKind::BackendError));
    }
}
