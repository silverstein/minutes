use crate::error::CaptureError;
use crate::microphone_clock::{chunk_time, MicrophoneClock};
use crate::microphone_recovery::Silence;
use crossbeam_channel::{bounded, Receiver, Sender};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

// ──────────────────────────────────────────────────────────────
// Streaming audio capture — channel-based alternative to record_to_wav.
//
//   Microphone ──▶ cpal callback ──▶ mono 16kHz f32
//        │
//        ├──▶ AudioChunk channel (for VAD, whisper, or any consumer)
//        └──▶ audio level (atomic, for UI meter)
//
// The existing record_to_wav blocks and writes to a file.
// AudioStream is non-blocking: consumers pull chunks via a
// crossbeam channel at their own pace. If the channel fills,
// oldest chunks are dropped (bounded channel) — consumers
// need fresh data, not stale audio.
//
// Mono-downmix + decimation resampling is shared with capture.rs
// via `resample::build_resampled_input_stream`.
//
// MultiAudioStream wraps two AudioStreams for multi-source capture,
// tagging each chunk with its source role for speaker attribution.
// ──────────────────────────────────────────────────────────────

/// Which logical source produced a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceRole {
    /// The user's microphone (voice).
    Voice,
    /// System/call audio (remote participants).
    Call,
    /// Single source (no multi-source capture).
    Default,
}

/// A chunk of 16kHz mono f32 audio samples (~100ms each).
#[derive(Clone)]
pub struct AudioChunk {
    /// 16kHz mono f32 samples, typically 1600 samples (100ms).
    pub samples: Vec<f32>,
    /// RMS energy of this chunk (0.0–1.0 scale).
    pub rms: f32,
    /// Wall-clock timestamp when this chunk was captured.
    pub timestamp: Instant,
    /// Monotonic per-stream chunk index (0, 1, 2, ...). Each AudioStream
    /// increments independently. Useful for debugging chunk ordering and
    /// stream-local diagnostics.
    pub index: u64,
    /// Which source produced this chunk.
    pub source: SourceRole,
}

/// Samples in one `AudioChunk`: 100 ms of 16 kHz mono audio.
///
/// Every producer of `AudioChunk` must emit exactly this many samples per
/// chunk. Dual-source capture derives its mixer slots from
/// `AudioChunk::index` and pads each slot out to this length, so a producer
/// that forwards whatever its driver callback happened to deliver both
/// zero-stuffs its own stem and inflates the slot count for every other
/// source sharing the mixer. Use `ChunkAccumulator` rather than chunking by
/// hand. See issue #792.
pub const CHUNK_SAMPLES: usize = 1600;

/// Buffers a producer's resampled 16 kHz mono samples into fixed-size
/// `CHUNK_SAMPLES` chunks carrying a monotonic per-producer index.
///
/// Driver callbacks deliver whatever their IO buffer size dictates — a Core
/// Audio process tap on a 48 kHz output device hands over 512 frames per
/// callback, which is 170.67 samples once decimated to 16 kHz. Emitting that
/// directly as an `AudioChunk` is what produced the zero-stuffed system stems
/// in #792: the dual-source mixer padded each 171-sample chunk out to a
/// 1600-sample slot, leaving ~89% zeros, and advanced the slot counter ~9.4x
/// faster than the microphone did.
///
/// The trailing partial chunk stays buffered rather than being emitted short.
/// At most `CHUNK_SAMPLES - 1` samples (<100 ms) are dropped when a stream
/// stops, matching what the microphone path has always done.
pub struct ChunkAccumulator {
    buf: Vec<f32>,
    next_index: u64,
}

impl Default for ChunkAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkAccumulator {
    pub fn new() -> Self {
        Self {
            // Two chunks of headroom: a callback can straddle a boundary and
            // leave a remainder without forcing a realloc.
            buf: Vec::with_capacity(CHUNK_SAMPLES * 2),
            next_index: 0,
        }
    }

    /// Append `samples`, invoking `emit(index, chunk)` once per complete
    /// `CHUNK_SAMPLES`-sample chunk. Called from real-time audio callbacks,
    /// so it allocates only the emitted chunks themselves.
    pub fn push<F>(&mut self, samples: &[f32], mut emit: F)
    where
        F: FnMut(u64, Vec<f32>),
    {
        self.buf.extend_from_slice(samples);
        while self.buf.len() >= CHUNK_SAMPLES {
            let chunk: Vec<f32> = self.buf.drain(..CHUNK_SAMPLES).collect();
            let index = self.next_index;
            self.next_index += 1;
            emit(index, chunk);
        }
    }

    /// Samples held back awaiting a full chunk.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

/// Shared audio level (0–100) for UI visualization.
/// Separate from capture.rs AUDIO_LEVEL to allow both APIs to coexist.
static STREAM_AUDIO_LEVEL: AtomicU32 = AtomicU32::new(0);

/// Get the current streaming audio input level (0–100).
pub fn stream_audio_level() -> u32 {
    STREAM_AUDIO_LEVEL.load(Ordering::Relaxed)
}

// ──────────────────────────────────────────────────────────────
// Mic mute — Minutes-local toggle that drops the user's microphone
// from the recording while system audio keeps flowing. Only meaningful
// when dual-source capture is active; single-source mic recording with
// mute on would produce a silent file.
//
// AtomicBool is the fast per-process check. Cross-process signaling
// (CLI toggles a Tauri-initiated recording, or vice versa) goes through
// a sentinel file at ~/.minutes/mic_mute — record loops call
// `refresh_mic_mute_from_sentinel` once per iteration to sync the flag.
// ──────────────────────────────────────────────────────────────

static MIC_MUTED: AtomicBool = AtomicBool::new(false);

/// Returns true if the mic is currently muted (recording-local).
pub fn is_mic_muted() -> bool {
    MIC_MUTED.load(Ordering::Relaxed)
}

/// Set the in-process mic-mute flag. Does not touch the sentinel file.
/// Use `set_mic_muted_with_sentinel` when the change should also be
/// visible to other processes (Tauri vs CLI).
pub fn set_mic_muted(muted: bool) {
    MIC_MUTED.store(muted, Ordering::Relaxed);
}

/// Path to the mute sentinel file. Presence means "mic muted for the
/// current recording". Absence means normal capture.
pub fn mic_mute_sentinel_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".minutes")
        .join("mic_mute")
}

/// Set the mute flag and write/remove the sentinel so other processes
/// (e.g. the CLI toggling a Tauri recording) see the change. Returns
/// the new muted state. Emits a `MicMuted`/`MicUnmuted` event only when
/// the state actually changes. Failures to touch the sentinel or event
/// log are logged but non-fatal — the in-process flag is still updated.
///
/// "Previous state" is derived from the sentinel file, not the in-process
/// flag. This matters for short-lived CLI subcommands (`minutes mic-toggle`)
/// whose AtomicBool starts at false every invocation — without this, a
/// `mic-toggle --state off` right after a previous mute would not emit a
/// `MicUnmuted` event because the fresh process sees "false → false".
pub fn set_mic_muted_with_sentinel(muted: bool) -> bool {
    let path = mic_mute_sentinel_path();
    let previous = path.exists();
    MIC_MUTED.store(muted, Ordering::Relaxed);
    if muted {
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::warn!(error = %e, "failed to create mic_mute sentinel parent dir");
            }
        }
        if let Err(e) = std::fs::write(&path, b"") {
            tracing::warn!(error = %e, "failed to write mic_mute sentinel");
        }
    } else if path.exists() {
        if let Err(e) = std::fs::remove_file(&path) {
            tracing::warn!(error = %e, "failed to remove mic_mute sentinel");
        }
    }
    if previous != muted {
        append_mic_mute_event(muted, "toggle");
    }
    muted
}

/// Toggle the mute flag (and sentinel) atomically. Returns the new state.
/// Uses sentinel presence as the source of truth so toggles work correctly
/// from fresh CLI subprocesses that don't have in-memory state.
pub fn toggle_mic_mute_with_sentinel() -> bool {
    let currently_muted = mic_mute_sentinel_path().exists();
    set_mic_muted_with_sentinel(!currently_muted)
}

fn append_mic_mute_event(muted: bool, source: &str) {
    let event = if muted {
        crate::events::MinutesEvent::MicMuted {
            source: source.to_string(),
        }
    } else {
        crate::events::MinutesEvent::MicUnmuted {
            source: source.to_string(),
        }
    };
    crate::events::append_event(event);
}

/// Sync the in-process flag to the sentinel file. Called once per
/// iteration of a record loop so CLI toggles reach Tauri-initiated
/// recordings (and vice versa). Absence of the sentinel always clears
/// the flag — there is no "mute without sentinel" state.
pub fn refresh_mic_mute_from_sentinel() {
    let present = mic_mute_sentinel_path().exists();
    MIC_MUTED.store(present, Ordering::Relaxed);
}

/// Clear both the in-process flag and the sentinel. Called at the start
/// of every new recording so mute state never leaks between sessions.
pub fn clear_mic_mute_for_new_recording() {
    MIC_MUTED.store(false, Ordering::Relaxed);
    let path = mic_mute_sentinel_path();
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
}

/// The audio of a microphone that keeps to the clock, on its way to the recording. The
/// callback of the stream puts it in, and the recording reads the state and ends it.
pub(crate) struct ClockedInput {
    clock: MicrophoneClock,
    accumulator: ChunkAccumulator,
    tx: Sender<AudioChunk>,
    /// The packets that arrived until now.
    pub(crate) packets: u64,
    /// When the first sample was captured.
    pub(crate) first_sample: Option<Instant>,
    /// The silences for audio that pauses have lost. The callback writes no log.
    lost: Vec<Silence>,
}

impl ClockedInput {
    /// With `grid`, the chunks begin a whole number of chunks after that time.
    pub(crate) fn new(tx: Sender<AudioChunk>, grid: Option<Instant>) -> Self {
        Self {
            clock: MicrophoneClock::new(grid),
            accumulator: ChunkAccumulator::new(),
            tx,
            packets: 0,
            first_sample: None,
            lost: Vec::new(),
        }
    }

    /// Returns false when the microphone must be opened again, as `MicrophoneClock::push`.
    pub(crate) fn push(&mut self, samples: &[f32], now: Instant) -> bool {
        self.packets += 1;
        let (clock, mut send) = self.parts();
        let in_step = clock.push(samples, now, &mut send);
        drop(send);
        self.lost.extend(self.clock.take_lost());
        in_step
    }

    /// Sends the audio that still waits after a stall, because no more will be read.
    pub(crate) fn finish(&mut self, now: Instant) {
        let (clock, mut send) = self.parts();
        clock.finish(now, &mut send);
        drop(send);
        self.lost.extend(self.clock.take_lost());
    }

    fn parts(&mut self) -> (&mut MicrophoneClock, impl FnMut(&[f32], Instant) + '_) {
        let Self {
            clock,
            accumulator,
            tx,
            first_sample,
            ..
        } = self;
        let send = |samples: &[f32], origin: Instant| {
            first_sample.get_or_insert(origin);
            accumulator.push(samples, |index, samples| {
                let rms = compute_rms(&samples);
                let level = (rms * 2000.0).min(100.0) as u32;
                STREAM_AUDIO_LEVEL.store(level, Ordering::Relaxed);
                let _ = tx.try_send(AudioChunk {
                    samples,
                    rms,
                    timestamp: chunk_time(origin, index),
                    index,
                    source: SourceRole::Default,
                });
            });
        };
        (clock, send)
    }
}

/// Handle to a running audio stream. Drop to stop capture.
pub struct AudioStream {
    _stream: cpal::Stream,
    stop: Arc<AtomicBool>,
    err_flag: Arc<AtomicBool>,
    diagnostics: Arc<crate::resample::InputStreamDiagnostics>,
    /// Receive audio chunks from this channel.
    pub receiver: Receiver<AudioChunk>,
    /// The sample rate of output chunks (always 16000).
    pub sample_rate: u32,
    /// Name of the audio input device being used.
    pub device_name: String,
    /// Only for a stream that keeps to the clock.
    clocked: Option<Arc<Mutex<ClockedInput>>>,
    device_id: Option<cpal::DeviceId>,
}

impl AudioStream {
    /// Start capturing from the specified (or default) input device.
    /// Returns a stream handle with a channel receiver for audio chunks.
    /// Chunks arrive at ~10Hz (100ms each at 16kHz = 1600 samples).
    pub fn start(device_override: Option<&str>) -> Result<Self, CaptureError> {
        let host = crate::capture::cached_default_host();
        let device = crate::capture::select_input_device(host, device_override)?;

        // Bounded channel: 64 chunks = ~6.4 seconds of buffered audio.
        let (tx, rx): (Sender<AudioChunk>, Receiver<AudioChunk>) = bounded(64);

        let stop = Arc::new(AtomicBool::new(false));
        let err_flag = Arc::new(AtomicBool::new(false));

        let mut accumulator = ChunkAccumulator::new();

        let (stream, device_name, config) = crate::resample::build_resampled_input_stream(
            &device,
            &stop,
            &err_flag,
            move |resampled: &[f32]| {
                accumulator.push(resampled, |index, samples| {
                    let rms = compute_rms(&samples);
                    let level = (rms * 2000.0).min(100.0) as u32;
                    STREAM_AUDIO_LEVEL.store(level, Ordering::Relaxed);
                    let _ = tx.try_send(AudioChunk {
                        samples,
                        rms,
                        timestamp: Instant::now(),
                        index,
                        source: SourceRole::Default,
                    });
                });
            },
        )?;

        tracing::info!(device = %device_name, "streaming audio capture started");

        Ok(AudioStream {
            _stream: stream,
            stop,
            err_flag,
            diagnostics: config.diagnostics,
            receiver: rx,
            sample_rate: 16000,
            device_name,
            clocked: None,
            device_id: None,
        })
    }

    /// Like `start`, but silence takes the place of audio that the device lost. Use
    /// it when another source of the recording is placed by the clock. With `grid`,
    /// the chunks begin a whole number of chunks after that time.
    pub(crate) fn start_on_clock(
        device: &cpal::Device,
        grid: Option<Instant>,
    ) -> Result<Self, CaptureError> {
        let (tx, rx) = bounded(64);
        let stop = Arc::new(AtomicBool::new(false));
        let err_flag = Arc::new(AtomicBool::new(false));
        let clocked = Arc::new(Mutex::new(ClockedInput::new(tx, grid)));

        let input = Arc::clone(&clocked);
        let out_of_step = Arc::clone(&err_flag);
        let (stream, device_name, config) = crate::resample::build_resampled_input_stream(
            device,
            &stop,
            &err_flag,
            move |resampled: &[f32]| {
                // The recording holds this lock only to read a value, or at the end.
                if !lock(&input).push(resampled, Instant::now()) {
                    out_of_step.store(true, Ordering::Relaxed);
                }
            },
        )?;
        tracing::info!(device = %device_name, "streaming audio capture started on the clock");

        Ok(AudioStream {
            _stream: stream,
            stop,
            err_flag,
            diagnostics: config.diagnostics,
            receiver: rx,
            sample_rate: 16000,
            device_name,
            clocked: Some(clocked),
            device_id: cpal::traits::DeviceTrait::id(device).ok(),
        })
    }

    /// Sets the grid of a microphone that has sent nothing yet.
    pub(crate) fn join(&self, grid: Instant) {
        if let Some(input) = &self.clocked {
            lock(input).clock.join(grid);
        }
    }

    /// The silences since the last call, in place of audio that pauses have lost.
    pub(crate) fn take_lost(&self) -> impl Iterator<Item = Silence> {
        let lost = self.clocked.as_ref();
        lost.map(|input| std::mem::take(&mut lock(input).lost))
            .into_iter()
            .flatten()
    }

    /// When the first sample was captured, if there is one already.
    pub(crate) fn first_sample(&self) -> Option<Instant> {
        lock(self.clocked.as_ref()?).first_sample
    }

    /// Sends the audio that still waits after a stall. Call it before the last read.
    pub(crate) fn finish(&self) {
        if let Some(input) = &self.clocked {
            lock(input).finish(Instant::now());
        }
    }

    /// Returns true if the audio stream has encountered an error.
    pub fn has_error(&self) -> bool {
        self.diagnostics.report_pending();
        self.err_flag.load(Ordering::Relaxed)
    }

    /// Stop the audio stream.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn lock(input: &Mutex<ClockedInput>) -> MutexGuard<'_, ClockedInput> {
    input.lock().unwrap_or_else(PoisonError::into_inner)
}

impl crate::microphone_recovery::Microphone for AudioStream {
    fn has_error(&self) -> bool {
        self.has_error()
    }

    fn packets(&self) -> u64 {
        self.clocked.as_ref().map_or(0, |input| lock(input).packets)
    }

    fn id(&self) -> Option<&cpal::DeviceId> {
        self.device_id.as_ref()
    }

    fn name(&self) -> &str {
        &self.device_name
    }

    fn first_audio(&self) -> Option<Instant> {
        self.first_sample()
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        self.stop();
        self.diagnostics.report_pending();
    }
}

pub(crate) fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum / samples.len() as f64).sqrt() as f32
}

/// Handle to two running audio streams (voice + call) for multi-source capture.
/// Produces tagged chunks from both sources on a single merged receiver.
pub struct MultiAudioStream {
    voice: AudioStream,
    call: AudioStream,
    _merge_thread: std::thread::JoinHandle<()>,
    stop: Arc<AtomicBool>,
    /// Receive tagged audio chunks from both sources.
    pub receiver: Receiver<AudioChunk>,
}

impl MultiAudioStream {
    /// Start capturing from two devices: one for voice (microphone) and one for
    /// call/system audio. Chunks from both sources arrive on a single receiver,
    /// tagged with their `SourceRole`.
    pub fn start(voice_device: Option<&str>, call_device: &str) -> Result<Self, CaptureError> {
        let voice = AudioStream::start(voice_device)?;
        let call = AudioStream::start(Some(call_device))?;

        let (tx, rx): (Sender<AudioChunk>, Receiver<AudioChunk>) = bounded(128);
        let stop = Arc::new(AtomicBool::new(false));

        let voice_rx = voice.receiver.clone();
        let call_rx = call.receiver.clone();
        let stop_clone = Arc::clone(&stop);
        let tx_clone = tx.clone();

        let merge_thread = std::thread::spawn(move || {
            let timeout = std::time::Duration::from_millis(50);
            while !stop_clone.load(Ordering::Relaxed) {
                // Drain voice chunks. If mic is muted, zero the samples in
                // place so downstream timing stays intact (slot alignment,
                // stem writers) but no voice energy reaches the transcript.
                while let Ok(mut chunk) = voice_rx.try_recv() {
                    chunk.source = SourceRole::Voice;
                    if MIC_MUTED.load(Ordering::Relaxed) {
                        for s in chunk.samples.iter_mut() {
                            *s = 0.0;
                        }
                        chunk.rms = 0.0;
                    }
                    let _ = tx.try_send(chunk);
                }
                // Drain call chunks — always forwarded regardless of mute
                // (the whole point is to keep system audio flowing).
                while let Ok(mut chunk) = call_rx.try_recv() {
                    chunk.source = SourceRole::Call;
                    let _ = tx_clone.try_send(chunk);
                }
                std::thread::sleep(timeout);
            }
        });

        tracing::info!(
            voice = %voice.device_name,
            call = %call.device_name,
            "multi-source audio capture started"
        );

        Ok(MultiAudioStream {
            voice,
            call,
            _merge_thread: merge_thread,
            stop,
            receiver: rx,
        })
    }

    /// Returns true if either audio stream has encountered an error.
    pub fn has_error(&self) -> bool {
        self.voice.has_error() || self.call.has_error()
    }

    /// Name of the voice (microphone) device.
    pub fn voice_device_name(&self) -> &str {
        &self.voice.device_name
    }

    /// Name of the call (system audio) device.
    pub fn call_device_name(&self) -> &str {
        &self.call.device_name
    }
}

impl Drop for MultiAudioStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.voice.stop();
        self.call.stop();
    }
}

#[cfg(test)]
mod chunk_accumulator_tests {
    use super::*;

    /// A Core Audio process tap on a 48 kHz output device delivers 512 frames
    /// per IO callback; decimated to 16 kHz that is 512/3 samples. This is the
    /// callback size measured on the recordings in #792.
    const TAP_CALLBACK_SAMPLES: usize = 171;

    fn drain(accumulator: &mut ChunkAccumulator, samples: &[f32]) -> Vec<(u64, Vec<f32>)> {
        let mut out = Vec::new();
        accumulator.push(samples, |index, chunk| out.push((index, chunk)));
        out
    }

    #[test]
    fn emits_nothing_until_a_full_chunk_is_available() {
        let mut accumulator = ChunkAccumulator::new();
        let almost_a_chunk = vec![0.5; CHUNK_SAMPLES - 1];
        let emitted = drain(&mut accumulator, &almost_a_chunk);
        assert!(emitted.is_empty());
        assert_eq!(accumulator.buffered(), CHUNK_SAMPLES - 1);

        let emitted = drain(&mut accumulator, &[0.5]);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].1.len(), CHUNK_SAMPLES);
        assert_eq!(accumulator.buffered(), 0);
    }

    #[test]
    fn every_emitted_chunk_is_exactly_chunk_samples_long() {
        let mut accumulator = ChunkAccumulator::new();
        for size in [1usize, 171, 512, 1600, 4801] {
            let callback = vec![0.25; size];
            for (_, chunk) in drain(&mut accumulator, &callback) {
                assert_eq!(chunk.len(), CHUNK_SAMPLES);
            }
        }
    }

    #[test]
    fn indices_are_monotonic_and_gapless() {
        let mut accumulator = ChunkAccumulator::new();
        let mut indices = Vec::new();
        let callback = vec![0.1; TAP_CALLBACK_SAMPLES];
        for _ in 0..100 {
            for (index, _) in drain(&mut accumulator, &callback) {
                indices.push(index);
            }
        }
        assert!(!indices.is_empty());
        assert_eq!(indices, (0..indices.len() as u64).collect::<Vec<_>>());
    }

    /// Regression for #792. Feeding tap-sized callbacks used to produce one
    /// `AudioChunk` per callback, which the dual-source mixer then padded out
    /// to a full slot — yielding a system stem that was ~89% zero samples and
    /// a slot counter running ~9.4x too fast. Chunks must now be dense.
    #[test]
    fn tap_sized_callbacks_produce_dense_chunks_not_zero_stuffed_ones() {
        let mut accumulator = ChunkAccumulator::new();
        let mut chunks = Vec::new();
        // ~10 seconds of tap callbacks carrying continuously nonzero audio.
        let callback = vec![0.3; TAP_CALLBACK_SAMPLES];
        for _ in 0..1000 {
            for (_, chunk) in drain(&mut accumulator, &callback) {
                chunks.push(chunk);
            }
        }

        assert!(!chunks.is_empty());
        let total: usize = chunks.iter().map(Vec::len).sum();
        let nonzero: usize = chunks
            .iter()
            .flatten()
            .filter(|sample| **sample != 0.0)
            .count();
        assert_eq!(
            nonzero, total,
            "every sample from a continuously-nonzero source must survive chunking"
        );

        // No slot inflation: emitted samples must account for the input,
        // minus at most one partial chunk still buffered.
        let pushed = 1000 * TAP_CALLBACK_SAMPLES;
        assert_eq!(total + accumulator.buffered(), pushed);
    }

    /// A callback larger than one chunk must be split, not truncated. The
    /// mixer's `padded_slot` silently drops anything past a slot boundary, so
    /// an oversized chunk would lose audio outright.
    #[test]
    fn oversized_callbacks_are_split_rather_than_truncated() {
        let mut accumulator = ChunkAccumulator::new();
        let pushed = CHUNK_SAMPLES * 3 + 7;
        let oversized = vec![0.75; pushed];
        let emitted = drain(&mut accumulator, &oversized);
        assert_eq!(emitted.len(), 3);
        let total: usize = emitted.iter().map(|(_, chunk)| chunk.len()).sum();
        assert_eq!(total + accumulator.buffered(), pushed);
        assert_eq!(accumulator.buffered(), 7);
    }
}

#[cfg(test)]
mod mic_mute_tests {
    use super::*;
    use std::sync::Mutex;

    // Tests in this module mutate the process-global MIC_MUTED flag and the
    // sentinel file on disk. Serialize them so parallel test runs don't stomp
    // on each other's assertions.
    static GUARD: Mutex<()> = Mutex::new(());

    fn reset() {
        let _ = std::fs::remove_file(mic_mute_sentinel_path());
        MIC_MUTED.store(false, Ordering::Relaxed);
    }

    #[test]
    fn set_and_read_flag() {
        let _g = GUARD.lock().unwrap();
        reset();
        assert!(!is_mic_muted());
        set_mic_muted(true);
        assert!(is_mic_muted());
        set_mic_muted(false);
        assert!(!is_mic_muted());
        reset();
    }

    #[test]
    fn sentinel_round_trip() {
        let _g = GUARD.lock().unwrap();
        reset();
        assert!(!mic_mute_sentinel_path().exists());
        set_mic_muted_with_sentinel(true);
        assert!(is_mic_muted());
        assert!(mic_mute_sentinel_path().exists());
        set_mic_muted_with_sentinel(false);
        assert!(!is_mic_muted());
        assert!(!mic_mute_sentinel_path().exists());
        reset();
    }

    #[test]
    fn refresh_syncs_from_sentinel() {
        let _g = GUARD.lock().unwrap();
        reset();
        // Sentinel absent -> flag cleared
        MIC_MUTED.store(true, Ordering::Relaxed);
        refresh_mic_mute_from_sentinel();
        assert!(!is_mic_muted());
        // Sentinel present -> flag set
        std::fs::create_dir_all(mic_mute_sentinel_path().parent().unwrap()).unwrap();
        std::fs::write(mic_mute_sentinel_path(), b"").unwrap();
        refresh_mic_mute_from_sentinel();
        assert!(is_mic_muted());
        reset();
    }

    #[test]
    fn clear_for_new_recording_removes_sentinel_and_flag() {
        let _g = GUARD.lock().unwrap();
        reset();
        set_mic_muted_with_sentinel(true);
        assert!(is_mic_muted());
        assert!(mic_mute_sentinel_path().exists());
        clear_mic_mute_for_new_recording();
        assert!(!is_mic_muted());
        assert!(!mic_mute_sentinel_path().exists());
        reset();
    }

    #[test]
    fn toggle_flips_state() {
        let _g = GUARD.lock().unwrap();
        reset();
        assert!(toggle_mic_mute_with_sentinel());
        assert!(is_mic_muted());
        assert!(!toggle_mic_mute_with_sentinel());
        assert!(!is_mic_muted());
        reset();
    }
}
