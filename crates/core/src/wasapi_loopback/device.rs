//! The WASAPI side of loopback capture, through cpal.

use super::endpoints::communications_output_id;
use super::engine::LoopbackEvent;
use super::lane::{Role, StreamId};
use super::notices::report;
use super::recovery::OpenError;
use super::timeline::{mono_mix, LoopbackPacket};
use super::worker::{LoopbackCapture, LoopbackSource, MissingDevice};
use crate::error::CaptureError;
use crate::system_audio_backend::AudioSink;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample, StreamInstant};
use crossbeam_channel::Sender;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How often a quiet stream is compared with the format of its device.
const FORMAT_CHECK: Duration = Duration::from_secs(2);

/// Start to capture what Windows plays, and send it to `sink` as call chunks. The
/// first chunk begins at `origin`.
pub(crate) fn start(
    sink: AudioSink,
    origin: Instant,
    missing: MissingDevice,
) -> Result<LoopbackCapture, CaptureError> {
    let source = |role| WasapiSource { role };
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

/// The description of a device. cpal panics when a driver does not answer as it should.
fn describe(device: &cpal::Device) -> Option<cpal::DeviceDescription> {
    let ask = std::panic::AssertUnwindSafe(|| device.description().ok());
    std::panic::catch_unwind(ask).ok()?
}

fn device_name(device: &cpal::Device) -> Option<String> {
    Some(describe(device)?.name().to_string())
}

struct WasapiSource {
    role: Role,
}

struct WasapiStream {
    _stream: cpal::Stream,
    route: Route,
    /// Set by each packet, and cleared by each check of the route.
    active: Arc<AtomicBool>,
    format_checked: Instant,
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
        events: Sender<LoopbackEvent>,
    ) -> Result<(WasapiStream, String), OpenError> {
        WasapiStream::open(&followed_output(self.role)?, stream, events)
    }

    fn has_device(&mut self) -> bool {
        followed_id(self.role).is_ok()
    }

    fn is_current(&mut self, stream: &mut WasapiStream) -> bool {
        let Ok(id) = followed_id(self.role) else {
            return false;
        };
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
            || crate::capture::cached_default_host()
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
            _stream: stream,
            route,
            active,
            format_checked: Instant::now(),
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
