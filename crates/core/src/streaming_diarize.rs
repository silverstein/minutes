//! Live speaker attribution via the external `minutes-diarize-sidecar` process.
//!
//! Behind the optional `streaming-diarize` feature. This module is the
//! live-path *consumer* side: it spawns the sidecar binary, feeds it the same
//! 16 kHz mono PCM the live loop already captures over a bounded non-blocking
//! channel (RFC 0004 failure-isolation boundary), and reads back NDJSON speaker
//! segments. It deliberately has NO `parakeet-rs` / `ort` dependency: the
//! `ort rc.12` / `ndarray 0.17` those need conflicts with Minutes' `pyannote-rs`
//! (`ort rc.10` / `ndarray 0.16`), so the diarizer lives in its own cargo
//! workspace (`sidecars/diarize-streaming`) and is reached only across the
//! process boundary.
//!
//! With NVIDIA's low-latency Sortformer v2.1 export (`chunk_len=6`,
//! `right_context=7`, ~1.04 s algorithmic lag), most utterances already have
//! diarizer coverage by the time VAD silence + ASR finalize, so `speaker` can
//! be populated inline on `TranscriptLine`. For fast
//! utterances finalized before the diarizer catches up, [`LiveSpeakerTracker`]
//! retains a bounded queue and emits append-only `live.speaker.assigned` events
//! once segments arrive (never mutating JSONL lines in place).

use crossbeam_channel::{bounded, Sender, TrySendError};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Preferred quantized low-latency Sortformer v2.1 model (~141 MB, ~1.04 s lag).
pub const SORTFORMER_LL_INT8_FILENAME: &str = "diar_streaming_sortformer_4spk-v2.1-ll-int8.onnx";
/// Full-precision low-latency Sortformer v2.1 model (~492 MB, ~1.04 s lag).
pub const SORTFORMER_LL_FILENAME: &str = "diar_streaming_sortformer_4spk-v2.1-ll.onnx";
/// Standard high-latency Sortformer v2.1 model (~492 MB, ~10.0 s lag).
pub const SORTFORMER_HQ_FILENAME: &str = "diar_streaming_sortformer_4spk-v2.1.onnx";
/// Public Hugging Face download URL for the low-latency Sortformer v2.1 ONNX export
/// (NVIDIA Open Model License, commercial use permitted with attribution).
pub const SORTFORMER_LL_URL: &str =
    "https://huggingface.co/skymoore/diar_streaming_sortformer_4spk-v2.1-ll-onnx/resolve/main/diar_streaming_sortformer_4spk-v2.1-ll.onnx";
/// Verified SHA-256 of `SORTFORMER_LL_URL` (`diar_streaming_sortformer_4spk-v2.1-ll.onnx`).
pub const SORTFORMER_LL_SHA256: &str =
    "e8a1ad4933337df011e13eb905c44b57e6df9a4b702cac0e66a457720fb96b58";
/// Sidecar executable name (without platform `.exe` suffix).
pub const SIDECAR_BINARY_NAME: &str = "minutes-diarize-sidecar";
/// Environment variable override for locating `minutes-diarize-sidecar`.
pub const SIDECAR_BIN_ENV: &str = "MINUTES_DIARIZE_SIDECAR";
/// Default Sortformer post-processing preset. Benchmarks on Sortformer v2.1-LL
/// showed `callhome` avoids the ~19% missed-speech penalty seen with `dihard3`.
pub const DEFAULT_SIDECAR_PRESET: &str = "callhome";
/// Supported Sortformer post-processing presets accepted by `minutes-diarize-sidecar`.
pub const VALID_SIDECAR_PRESETS: &[&str] = &["callhome", "dihard3"];

/// Bounded channel depth between the live audio loop and the sidecar stdin
/// feeder thread. Keeps memory bounded and guarantees `feed_audio` never blocks
/// capture even if the sidecar wedges.
const FEED_QUEUE_CAPACITY: usize = 64;
/// Upper bound on waiting for the sidecar to flush and exit on `finish()`.
const FINISH_TIMEOUT: Duration = Duration::from_secs(5);
/// Minimum overlap (ms) required before attributing an utterance to a speaker.
const MIN_OVERLAP_MS: u64 = 80;
/// Maximum number of unassigned utterances held for delayed speaker backfill.
const MAX_PENDING_BACKFILLS: usize = 64;
/// Longest run of silence written in one frame to stand in for dropped audio.
const SILENCE_FRAME_SAMPLES: usize = 16_000;

/// One diarized speaker segment, in milliseconds from session start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiarSegment {
    /// Segment start, ms from session start (absolute).
    pub start_ms: u64,
    /// Segment end, ms from session start (absolute).
    pub end_ms: u64,
    /// Diarizer speaker id (0..=3 for the 4-speaker Sortformer model).
    pub speaker: u32,
}

/// Format a 0-based Sortformer speaker slot as a Minutes speaker label
/// (`0 -> "SPEAKER_1"`, matching the `SPEAKER_1` convention across Minutes).
pub fn format_speaker_label(speaker: u32) -> String {
    format!("SPEAKER_{}", speaker + 1)
}

/// Normalize a configured Sortformer post-processing preset to a valid sidecar
/// `--config` argument.
pub fn normalize_preset(preset: &str) -> &'static str {
    if preset.eq_ignore_ascii_case("dihard3") {
        "dihard3"
    } else {
        DEFAULT_SIDECAR_PRESET
    }
}

/// Locate the `minutes-diarize-sidecar` executable.
///
/// Search order:
/// 1. Explicit configured path (`live_transcript.streaming_diarize_bin`)
/// 2. `MINUTES_DIARIZE_SIDECAR` environment variable
/// 3. Sibling binary next to the current executable
/// 4. `~/.minutes/bin/minutes-diarize-sidecar`
/// 5. `PATH` via `which`
pub fn resolve_sidecar_binary(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    if let Some(env_path) = std::env::var_os(SIDECAR_BIN_ENV) {
        if !env_path.is_empty() {
            let p = PathBuf::from(env_path);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let bin_name = format!("{}{}", SIDECAR_BINARY_NAME, std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(&bin_name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let minutes_bin = crate::config::Config::minutes_dir()
        .join("bin")
        .join(&bin_name);
    if minutes_bin.is_file() {
        return Some(minutes_bin);
    }
    which::which(SIDECAR_BINARY_NAME).ok()
}

/// Verify a downloaded Sortformer ONNX model file against an expected lowercase
/// hex SHA-256 digest using buffered streaming IO (never buffers the full model
/// in RAM).
pub fn verify_model_sha256(path: &Path, expected_hex: &str) -> std::io::Result<bool> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = format!("{:x}", hasher.finalize());
    Ok(digest.eq_ignore_ascii_case(expected_hex))
}

/// Locate a Sortformer ONNX model file.
///
/// Search order:
/// 1. Explicit configured path (`live_transcript.streaming_diarize_model`)
/// 2. `model_dir/diar_streaming_sortformer_4spk-v2.1-ll-int8.onnx` (141 MB, 1.04 s lag)
/// 3. `model_dir/diar_streaming_sortformer_4spk-v2.1-ll.onnx` (492 MB, 1.04 s lag)
/// 4. `model_dir/diar_streaming_sortformer_4spk-v2.1.onnx` (492 MB, 10.0 s lag)
pub fn resolve_sortformer_model(explicit: Option<&Path>, model_dir: &Path) -> Option<PathBuf> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    for candidate in [
        SORTFORMER_LL_INT8_FILENAME,
        SORTFORMER_LL_FILENAME,
        SORTFORMER_HQ_FILENAME,
    ] {
        let path = model_dir.join(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

/// Audio for the sidecar, and how many samples were dropped just before it.
struct FeedChunk {
    skipped_before: u64,
    samples: Vec<f32>,
}

/// Lock-free, cloneable non-blocking audio feeder handle for a running
/// [`StreamingDiarizeSidecar`].
///
/// Audio consumer threads can hold a [`StreamingDiarizeFeeder`] and feed PCM
/// chunks without locking the transcript writer or blocking on sidecar IO.
/// All clones must be dropped before [`StreamingDiarizeSidecar::finish`] so the
/// channel closes and signals EOF to the sidecar.
#[derive(Clone)]
pub struct StreamingDiarizeFeeder {
    tx: Sender<FeedChunk>,
    dropped_chunks: Arc<AtomicU64>,
    /// Dropped samples that no queued chunk accounts for yet.
    skipped_samples: Arc<AtomicU64>,
    disconnected: Arc<AtomicBool>,
}

impl StreamingDiarizeFeeder {
    /// Best-effort non-blocking feed of 16 kHz mono f32 PCM.
    ///
    /// RFC 0004 failure-isolation invariant: this NEVER blocks the caller. If
    /// the sidecar falls behind and the bounded queue fills, the chunk is
    /// dropped, and the next one that fits says how much is missing. The sidecar
    /// tells time by counting samples, so an unreported drop would move every
    /// later segment onto someone else's words. If the sidecar has exited,
    /// feeding becomes a no-op.
    pub fn feed_audio(&self, samples: &[f32]) {
        if samples.is_empty() || self.disconnected.load(Ordering::Relaxed) {
            return;
        }
        let skipped_before = self.skipped_samples.swap(0, Ordering::Relaxed);
        match self.tx.try_send(FeedChunk {
            skipped_before,
            samples: samples.to_vec(),
        }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.skipped_samples
                    .fetch_add(skipped_before + samples.len() as u64, Ordering::Relaxed);
                self.dropped_chunks.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.disconnected.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Number of PCM chunks dropped because the sidecar could not keep up.
    pub fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks.load(Ordering::Relaxed)
    }
}

/// What the diarizer knows at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiarSnapshot {
    /// Segments so far.
    pub segments: Vec<DiarSegment>,
    /// Everything before this has been diarized. `u64::MAX` once the sidecar
    /// has flushed the end of the stream.
    pub covered_ms: u64,
    /// `[start_ms, end_ms)` of audio the diarizer never heard.
    pub gaps: Vec<(u64, u64)>,
}

/// Who said an utterance, as far as a [`DiarSnapshot`] can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attribution {
    /// The diarizer has not reached the end of the utterance.
    NotYet,
    /// It has, and there is no clear answer.
    Unclear,
    Speaker(u32),
}

impl DiarSnapshot {
    fn attribute(&self, start_ms: u64, end_ms: u64) -> Attribution {
        // A partial view can name whoever spoke first, not whoever spoke most.
        if self.covered_ms < end_ms {
            return Attribution::NotYet;
        }
        let missed_some = self
            .gaps
            .iter()
            .any(|&(from, to)| overlap_ms(start_ms, end_ms, from, to) > 0);
        if missed_some {
            return Attribution::Unclear;
        }
        match assign_speaker_for_interval(start_ms, end_ms, &self.segments) {
            Some(speaker) => Attribution::Speaker(speaker),
            None => Attribution::Unclear,
        }
    }
}

fn samples_to_ms(samples: u64) -> u64 {
    samples / 16
}

/// Write queued audio to the sidecar, with silence in place of dropped audio.
/// Returns the samples written, silence included.
fn write_feed(
    chunks: impl IntoIterator<Item = FeedChunk>,
    out: &mut impl Write,
    state: &Mutex<DiarSnapshot>,
) -> u64 {
    fn write_frame(out: &mut impl Write, samples: &[f32]) -> std::io::Result<()> {
        let byte_len = u32::try_from(samples.len() * 4).map_err(std::io::Error::other)?;
        let mut frame = Vec::with_capacity(4 + samples.len() * 4);
        frame.extend_from_slice(&byte_len.to_le_bytes());
        for s in samples {
            frame.extend_from_slice(&s.to_le_bytes());
        }
        out.write_all(&frame)?;
        out.flush()
    }

    let mut written = 0u64;
    for chunk in chunks {
        if chunk.skipped_before > 0 {
            // Before the silence goes out, so no snapshot covers it unmarked.
            add_gap(state, written, chunk.skipped_before);
        }
        let mut silence = chunk.skipped_before;
        while silence > 0 {
            let n = silence.min(SILENCE_FRAME_SAMPLES as u64);
            if write_frame(out, &[0.0; SILENCE_FRAME_SAMPLES][..n as usize]).is_err() {
                return written;
            }
            silence -= n;
            written += n;
        }
        if write_frame(out, &chunk.samples).is_err() {
            return written;
        }
        written += chunk.samples.len() as u64;
    }
    written
}

fn add_gap(state: &Mutex<DiarSnapshot>, start_sample: u64, samples: u64) {
    if let Ok(mut state) = state.lock() {
        let end = (start_sample + samples).div_ceil(16);
        state.gaps.push((samples_to_ms(start_sample), end));
    }
}

/// A running diarization sidecar process plus bounded non-blocking feeder and
/// background reader threads. Drop kills and reaps the child; `finish` closes
/// stdin, waits up to [`FINISH_TIMEOUT`] for flush, and returns all segments.
pub struct StreamingDiarizeSidecar {
    child: Child,
    feed: Option<StreamingDiarizeFeeder>,
    feeder: Option<JoinHandle<u64>>,
    reader: Option<JoinHandle<()>>,
    state: Arc<Mutex<DiarSnapshot>>,
    dropped_chunks: Arc<AtomicU64>,
    skipped_samples: Arc<AtomicU64>,
    ready_latency_ms: Arc<AtomicU64>,
}

impl StreamingDiarizeSidecar {
    /// Spawn the sidecar binary against `model` (a Sortformer `.onnx`) using
    /// the default `callhome` preset.
    pub fn spawn(bin: &Path, model: &Path) -> std::io::Result<Self> {
        Self::spawn_with_preset(bin, model, DEFAULT_SIDECAR_PRESET)
    }

    /// Spawn the sidecar binary against `model` with an explicit post-processing
    /// preset (`callhome` or `dihard3`).
    pub fn spawn_with_preset(bin: &Path, model: &Path, preset: &str) -> std::io::Result<Self> {
        let mut child = crate::engine_process::command(bin)
            .arg("--model")
            .arg(model)
            .arg("--config")
            .arg(normalize_preset(preset))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("sidecar stdin not piped"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("sidecar stdout not piped"))?;

        let state = Arc::new(Mutex::new(DiarSnapshot::default()));
        let (feed_tx, feed_rx) = bounded::<FeedChunk>(FEED_QUEUE_CAPACITY);
        let feed_state = Arc::clone(&state);
        // When this returns it drops `stdin`, which tells the sidecar to flush
        // and exit.
        let feeder = std::thread::Builder::new()
            .name("live-diarize-feeder".into())
            .spawn(move || write_feed(feed_rx, &mut stdin, &feed_state))?;

        let sink = Arc::clone(&state);
        let ready_latency_ms = Arc::new(AtomicU64::new(0));
        let latency_sink = Arc::clone(&ready_latency_ms);

        // Dedicated reader thread: satisfies the sidecar's full-duplex contract
        // (stdout must be drained concurrently with feeding stdin).
        let reader = std::thread::Builder::new()
            .name("live-diarize-reader".into())
            .spawn(move || {
                let buf = BufReader::new(stdout);
                // An older sidecar only shows how far it got by its segments.
                let mut reports_progress = false;
                for line in buf.lines() {
                    let Ok(line) = line else { break };
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                        continue;
                    };
                    if let Some(ev) = v.get("event").and_then(serde_json::Value::as_str) {
                        if ev == "ready" {
                            reports_progress = v
                                .get("progress")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            if let Some(lat_s) =
                                v.get("latency_s").and_then(serde_json::Value::as_f64)
                            {
                                if lat_s.is_finite() && lat_s >= 0.0 {
                                    latency_sink
                                        .store((lat_s * 1000.0).round() as u64, Ordering::Relaxed);
                                }
                            }
                        }
                        let covered = match ev {
                            "progress" => v
                                .get("processed_ms")
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or(0),
                            "flush_done" => u64::MAX,
                            _ => 0,
                        };
                        if let Ok(mut state) = sink.lock() {
                            state.covered_ms = state.covered_ms.max(covered);
                        }
                        continue;
                    }
                    if let (Some(s), Some(e), Some(sp)) = (
                        v.get("start_ms").and_then(serde_json::Value::as_u64),
                        v.get("end_ms").and_then(serde_json::Value::as_u64),
                        v.get("speaker").and_then(serde_json::Value::as_u64),
                    ) {
                        if let Ok(mut state) = sink.lock() {
                            state.segments.push(DiarSegment {
                                start_ms: s,
                                end_ms: e,
                                speaker: sp as u32,
                            });
                            if !reports_progress {
                                state.covered_ms = state.covered_ms.max(e);
                            }
                        }
                    }
                }
            })?;

        let dropped_chunks = Arc::new(AtomicU64::new(0));
        let skipped_samples = Arc::new(AtomicU64::new(0));
        Ok(Self {
            child,
            feed: Some(StreamingDiarizeFeeder {
                tx: feed_tx,
                dropped_chunks: Arc::clone(&dropped_chunks),
                skipped_samples: Arc::clone(&skipped_samples),
                disconnected: Arc::new(AtomicBool::new(false)),
            }),
            feeder: Some(feeder),
            reader: Some(reader),
            state,
            dropped_chunks,
            skipped_samples,
            ready_latency_ms,
        })
    }

    /// Return a lock-free, cloneable feeder handle so a capture/audio thread
    /// can push PCM chunks without locking the owner of the sidecar.
    pub fn feeder_handle(&self) -> Option<StreamingDiarizeFeeder> {
        self.feed.clone()
    }

    /// Feed audio from the thread that owns the sidecar. Never blocks: see
    /// [`StreamingDiarizeFeeder::feed_audio`].
    pub fn feed_audio(&mut self, samples: &[f32]) {
        if let Some(feed) = &self.feed {
            feed.feed_audio(samples);
        }
    }

    /// Number of PCM chunks dropped because the sidecar could not keep up.
    pub fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks.load(Ordering::Relaxed)
    }

    /// Algorithmic latency (ms) reported by the sidecar's `ready` event, or `0`
    /// if `ready` has not arrived yet.
    pub fn ready_latency_ms(&self) -> u64 {
        self.ready_latency_ms.load(Ordering::Relaxed)
    }

    /// What the sidecar has reported so far (it lags real time by roughly the
    /// model's latency, e.g. ~1.04 s for Sortformer v2.1-LL).
    pub fn snapshot(&self) -> DiarSnapshot {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Close stdin (signals the sidecar to flush + exit), wait up to
    /// [`FINISH_TIMEOUT`], and return everything including the flushed tail. If
    /// the sidecar did not get that far, `covered_ms` says where it stopped.
    pub fn finish(self) -> DiarSnapshot {
        self.finish_with_timeout(FINISH_TIMEOUT)
    }

    fn finish_with_timeout(mut self, timeout: Duration) -> DiarSnapshot {
        // Closing the channel lets the feeder drain queued chunks and drop ChildStdin.
        self.feed = None;
        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
        // Only join IO threads on clean exit: if the sidecar wedged (or a
        // grandchild inherited pipe FDs), detaching guarantees `finish()` never
        // blocks `minutes stop` past `timeout`.
        if !timed_out {
            if let Some(feeder) = self.feeder.take() {
                if let Ok(written) = feeder.join() {
                    // Audio dropped at the very end, with no chunk after it.
                    let skipped = self.skipped_samples.load(Ordering::Relaxed);
                    if skipped > 0 {
                        add_gap(&self.state, written, skipped);
                    }
                }
            }
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
        }
        self.snapshot()
    }
}

impl Drop for StreamingDiarizeSidecar {
    fn drop(&mut self) {
        self.feed = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Assign a single utterance `[start_ms, end_ms)` to its dominant speaker,
/// abstaining (`None`) when coverage is below [`MIN_OVERLAP_MS`] or when two
/// speakers overlap nearly equally (crosstalk dominance < 1.5x).
pub fn assign_speaker_for_interval(
    start_ms: u64,
    end_ms: u64,
    segments: &[DiarSegment],
) -> Option<u32> {
    if end_ms <= start_ms {
        return None;
    }
    let mut by_speaker: HashMap<u32, u64> = HashMap::new();
    for seg in segments {
        let ov = overlap_ms(start_ms, end_ms, seg.start_ms, seg.end_ms);
        if ov > 0 {
            *by_speaker.entry(seg.speaker).or_insert(0) += ov;
        }
    }
    let mut ranked: Vec<(u32, u64)> = by_speaker.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let (best_spk, best_ms) = *ranked.first()?;
    if best_ms < MIN_OVERLAP_MS {
        return None;
    }
    let second_ms = ranked.get(1).map(|&(_, ms)| ms).unwrap_or(0);
    // Require >= 1.5x dominance over runner-up so near-50/50 crosstalk abstains
    // instead of attributing a mixed utterance to the wrong speaker.
    if second_ms > 0 && best_ms.saturating_mul(2) < second_ms.saturating_mul(3) {
        return None;
    }
    Some(best_spk)
}

/// Assign each utterance the speaker whose diarized segments overlap it most.
///
/// `utterances` is `(line, start_ms, end_ms)`; returns `(line, speaker)` only for
/// utterances with any overlapping segment (others stay unassigned until more
/// segments arrive). Pure function: the live loop calls this against the current
/// segment snapshot and emits the new assignments as append-only events.
pub fn assign_speakers(
    utterances: &[(u64, u64, u64)],
    segments: &[DiarSegment],
) -> Vec<(u64, u32)> {
    let mut out = Vec::new();
    for &(line, u_start, u_end) in utterances {
        let mut by_speaker: HashMap<u32, u64> = HashMap::new();
        for seg in segments {
            let ov = overlap_ms(u_start, u_end, seg.start_ms, seg.end_ms);
            if ov > 0 {
                *by_speaker.entry(seg.speaker).or_insert(0) += ov;
            }
        }
        // Pick the speaker with the most overlap; ties break to the lower id for
        // determinism.
        let best = by_speaker
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)));
        if let Some((speaker, _)) = best {
            out.push((line, speaker));
        }
    }
    out
}

#[derive(Debug, Clone)]
struct PendingUtterance {
    line: usize,
    start_ms: u64,
    end_ms: u64,
    offset_ms: u64,
    duration_ms: u64,
    /// The line already has this voiceprint name, which is waiting to be bound
    /// to a slot.
    voiceprint: Option<String>,
}

/// Delayed speaker assignment resolved after the utterance line was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfilledSpeaker {
    pub line: usize,
    pub speaker: String,
    pub offset_ms: u64,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SlotBinding {
    Named(String),
    Conflicted,
}

/// Tracks utterances that were finalized before Sortformer emitted segments
/// covering their audio window, resolves them as append-only backfills once
/// segments arrive, and binds high-confidence voiceprint names to Sortformer
/// speaker slots (abstaining if conflicting names claim the same slot).
#[derive(Debug, Default)]
pub struct LiveSpeakerTracker {
    pending: VecDeque<PendingUtterance>,
    slot_names: HashMap<u32, SlotBinding>,
}

impl LiveSpeakerTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a high-confidence voiceprint name for the utterance covering
    /// `[start_ms, end_ms)`. If Sortformer has an unambiguous dominant slot on
    /// that interval, bind the slot to `name`, now or once it has covered the
    /// utterance. If a different name later claims the same slot, mark the slot
    /// conflicted and fall back to `SPEAKER_N` ("a wrong rewrite is worse than
    /// none").
    pub fn bind_voiceprint_name(
        &mut self,
        start_ms: u64,
        end_ms: u64,
        name: &str,
        diarized: &DiarSnapshot,
    ) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        match diarized.attribute(start_ms, end_ms) {
            Attribution::Speaker(slot) => self.bind_slot(slot, name),
            Attribution::Unclear => {}
            Attribution::NotYet => self.queue(PendingUtterance {
                line: 0,
                start_ms,
                end_ms,
                offset_ms: 0,
                duration_ms: 0,
                voiceprint: Some(name.to_string()),
            }),
        }
    }

    fn bind_slot(&mut self, slot: u32, name: &str) {
        let binding = match self.slot_names.get(&slot) {
            None => SlotBinding::Named(name.to_string()),
            Some(SlotBinding::Named(existing)) if existing == name => return,
            Some(_) => SlotBinding::Conflicted,
        };
        self.slot_names.insert(slot, binding);
    }

    fn queue(&mut self, utterance: PendingUtterance) {
        if utterance.end_ms <= utterance.start_ms {
            return;
        }
        if self.pending.len() >= MAX_PENDING_BACKFILLS {
            self.pending.pop_front();
        }
        self.pending.push_back(utterance);
    }

    /// Resolve the display label for a Sortformer speaker slot: the bound
    /// voiceprint name if unambiguously established, else `SPEAKER_1`..`SPEAKER_4`.
    pub fn label_for_slot(&self, slot: u32) -> String {
        match self.slot_names.get(&slot) {
            Some(SlotBinding::Named(name)) => name.clone(),
            _ => format_speaker_label(slot),
        }
    }

    /// Resolve speaker inline if the diarizer has covered `[start_ms, end_ms)`.
    /// Otherwise queue the utterance for delayed backfill and return `None`.
    pub fn resolve_or_queue(
        &mut self,
        line: usize,
        start_ms: u64,
        end_ms: u64,
        offset_ms: u64,
        duration_ms: u64,
        diarized: &DiarSnapshot,
    ) -> Option<String> {
        match diarized.attribute(start_ms, end_ms) {
            Attribution::Speaker(slot) => Some(self.label_for_slot(slot)),
            Attribution::Unclear => None,
            Attribution::NotYet => {
                self.queue(PendingUtterance {
                    line,
                    start_ms,
                    end_ms,
                    offset_ms,
                    duration_ms,
                    voiceprint: None,
                });
                None
            }
        }
    }

    /// Settle the queued utterances that `diarized` now covers, and return the
    /// speaker assignments among them. The rest stay queued.
    pub fn drain_backfills(&mut self, diarized: &DiarSnapshot) -> Vec<BackfilledSpeaker> {
        let mut resolved = Vec::new();
        for u in std::mem::take(&mut self.pending) {
            match (diarized.attribute(u.start_ms, u.end_ms), &u.voiceprint) {
                (Attribution::NotYet, _) => self.pending.push_back(u),
                (Attribution::Unclear, _) => {}
                (Attribution::Speaker(slot), Some(name)) => self.bind_slot(slot, name),
                (Attribution::Speaker(slot), None) => resolved.push(BackfilledSpeaker {
                    line: u.line,
                    speaker: self.label_for_slot(slot),
                    offset_ms: u.offset_ms,
                    duration_ms: u.duration_ms,
                }),
            }
        }
        resolved
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// Overlap of `[a0, a1)` and `[b0, b1)` in ms (0 if disjoint).
fn overlap_ms(a0: u64, a1: u64, b0: u64, b1: u64) -> u64 {
    let lo = a0.max(b0);
    let hi = a1.min(b1);
    hi.saturating_sub(lo)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(start_ms: u64, end_ms: u64, speaker: u32) -> DiarSegment {
        DiarSegment {
            start_ms,
            end_ms,
            speaker,
        }
    }

    /// A snapshot that has covered everything up to its last segment.
    fn heard(segments: &[DiarSegment]) -> DiarSnapshot {
        DiarSnapshot {
            segments: segments.to_vec(),
            covered_ms: segments.iter().map(|s| s.end_ms).max().unwrap_or(0),
            gaps: Vec::new(),
        }
    }

    #[test]
    fn overlap_basic() {
        assert_eq!(overlap_ms(0, 100, 50, 150), 50);
        assert_eq!(overlap_ms(0, 100, 100, 200), 0); // touching, not overlapping
        assert_eq!(overlap_ms(0, 100, 200, 300), 0); // disjoint
        assert_eq!(overlap_ms(50, 150, 0, 1000), 100); // contained
    }

    #[test]
    fn assigns_max_overlap_speaker() {
        // utterance [1000,3000): speaker 0 overlaps 500ms, speaker 1 overlaps 1500ms.
        let utts = [(7u64, 1000u64, 3000u64)];
        let segs = [seg(500, 1500, 0), seg(1500, 3200, 1)];
        assert_eq!(assign_speakers(&utts, &segs), vec![(7, 1)]);
    }

    #[test]
    fn unassigned_when_no_overlap() {
        let utts = [(1u64, 0u64, 1000u64)];
        let segs = [seg(5000, 6000, 2)];
        assert!(assign_speakers(&utts, &segs).is_empty());
    }

    #[test]
    fn tie_breaks_to_lower_speaker_id() {
        // equal overlap (500ms each) -> deterministic lower id wins.
        let utts = [(3u64, 0u64, 1000u64)];
        let segs = [seg(0, 500, 2), seg(500, 1000, 1)];
        assert_eq!(assign_speakers(&utts, &segs), vec![(3, 1)]);
    }

    #[test]
    fn interval_assignment_abstains_on_near_equal_crosstalk() {
        // 1100ms vs 1000ms -> ratio 1.1x < 1.5x -> abstain rather than misattribute.
        let segs = [seg(0, 1100, 0), seg(1000, 2000, 1)];
        assert_eq!(assign_speaker_for_interval(0, 2000, &segs), None);
        // Dominant speaker (3000ms vs 400ms backchannel) -> assigns speaker 0.
        let segs_dom = [seg(0, 3000, 0), seg(2000, 2400, 1)];
        assert_eq!(assign_speaker_for_interval(0, 3000, &segs_dom), Some(0));
    }

    #[test]
    fn interval_assignment_requires_minimum_overlap() {
        let segs = [seg(0, 50, 0)];
        assert_eq!(assign_speaker_for_interval(0, 1000, &segs), None);
    }

    #[test]
    fn tracker_resolves_inline_and_backfills_delayed_lines() {
        let mut tracker = LiveSpeakerTracker::new();
        // Line 1 finalized before Sortformer emits -> queued.
        assert_eq!(
            tracker.resolve_or_queue(1, 0, 2000, 2100, 2000, &heard(&[])),
            None
        );
        assert_eq!(tracker.pending_len(), 1);

        // Sortformer catches up past 4s.
        let segs = heard(&[seg(100, 2100, 0), seg(2400, 4200, 2)]);
        // Line 2 resolves inline immediately.
        assert_eq!(
            tracker.resolve_or_queue(2, 2400, 4100, 4200, 1700, &segs),
            Some("SPEAKER_3".into())
        );
        // Line 1 drains cleanly as a backfill.
        let backfills = tracker.drain_backfills(&segs);
        assert_eq!(
            backfills,
            vec![BackfilledSpeaker {
                line: 1,
                speaker: "SPEAKER_1".into(),
                offset_ms: 2100,
                duration_ms: 2000,
            }]
        );
        assert_eq!(tracker.pending_len(), 0);
    }

    #[test]
    fn tracker_binds_voiceprint_name_and_abstains_on_conflict() {
        let mut tracker = LiveSpeakerTracker::new();
        let segs = heard(&[seg(0, 3000, 0), seg(3200, 5000, 1)]);
        // Bind slot 0 to Mat from a voiceprint-identified utterance.
        tracker.bind_voiceprint_name(0, 3000, "Mat", &segs);
        assert_eq!(
            tracker.resolve_or_queue(1, 500, 1500, 1600, 1000, &segs),
            Some("Mat".into())
        );
        // Unbound slot 1 still renders as SPEAKER_2.
        assert_eq!(
            tracker.resolve_or_queue(2, 3300, 4800, 4900, 1500, &segs),
            Some("SPEAKER_2".into())
        );
        // Conflicting name on slot 0 clears binding back to anonymous SPEAKER_1.
        tracker.bind_voiceprint_name(0, 3000, "Alex", &segs);
        assert_eq!(
            tracker.resolve_or_queue(3, 500, 1500, 5000, 1000, &segs),
            Some("SPEAKER_1".into())
        );
    }

    #[test]
    fn resolve_sortformer_model_prefers_int8_then_ll_then_hq() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(resolve_sortformer_model(None, dir.path()), None);

        let hq = dir.path().join(SORTFORMER_HQ_FILENAME);
        std::fs::write(&hq, b"hq").unwrap();
        assert_eq!(resolve_sortformer_model(None, dir.path()), Some(hq));

        let ll = dir.path().join(SORTFORMER_LL_FILENAME);
        std::fs::write(&ll, b"ll").unwrap();
        assert_eq!(resolve_sortformer_model(None, dir.path()), Some(ll));

        let int8 = dir.path().join(SORTFORMER_LL_INT8_FILENAME);
        std::fs::write(&int8, b"int8").unwrap();
        assert_eq!(resolve_sortformer_model(None, dir.path()), Some(int8));
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_streams_segments_and_never_blocks_on_slow_child() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mock-sidecar.sh");
        // Emits ready + two segments when EOF arrives; ignores stdin payload size.
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             echo '{\"event\":\"ready\",\"latency_s\":1.04,\"chunk_len\":6}'\n\
             cat > /dev/null\n\
             echo '{\"start_ms\":100,\"end_ms\":1900,\"speaker\":0}'\n\
             echo '{\"start_ms\":2200,\"end_ms\":3800,\"speaker\":1}'\n\
             echo '{\"event\":\"flush_done\",\"segments\":2}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_model = dir.path().join("model.onnx");
        std::fs::write(&fake_model, b"fake").unwrap();

        let mut sidecar = StreamingDiarizeSidecar::spawn(&script, &fake_model).unwrap();
        sidecar.feed_audio(&vec![0.1f32; 1600]);
        let done = sidecar.finish();
        assert_eq!(done.segments, [seg(100, 1900, 0), seg(2200, 3800, 1)]);
        assert_eq!(done.covered_ms, u64::MAX, "flushed to the end");
        assert!(done.gaps.is_empty());
    }

    #[test]
    fn a_label_waits_until_the_diarizer_has_heard_the_whole_utterance() {
        let mut tracker = LiveSpeakerTracker::new();
        // Speaker 0 finishes a word, then speaker 1 says the rest. After the
        // first stride only speaker 0 is known.
        let early = heard(&[seg(900, 1200, 0)]);
        assert_eq!(tracker.resolve_or_queue(1, 1000, 4000, 0, 0, &early), None);
        assert!(tracker.drain_backfills(&early).is_empty());

        let later = heard(&[seg(900, 1200, 0), seg(1200, 4100, 1)]);
        let backfills = tracker.drain_backfills(&later);
        assert_eq!(backfills.len(), 1);
        assert_eq!(backfills[0].speaker, "SPEAKER_2");
    }

    #[test]
    fn a_voiceprint_name_waits_for_coverage_before_it_claims_a_slot() {
        let mut tracker = LiveSpeakerTracker::new();
        let early = heard(&[seg(900, 1200, 0)]);
        tracker.bind_voiceprint_name(1000, 4000, "Mat", &early);
        assert_eq!(tracker.label_for_slot(0), "SPEAKER_1");

        let later = heard(&[seg(900, 1200, 0), seg(1200, 4100, 1)]);
        assert!(tracker.drain_backfills(&later).is_empty(), "already named");
        assert_eq!(tracker.label_for_slot(0), "SPEAKER_1");
        assert_eq!(tracker.label_for_slot(1), "Mat");
    }

    #[test]
    fn silence_after_an_utterance_counts_as_covered_with_progress() {
        let mut tracker = LiveSpeakerTracker::new();
        let mut snapshot = heard(&[seg(0, 1800, 0)]);
        assert_eq!(tracker.resolve_or_queue(1, 0, 2000, 0, 0, &snapshot), None);
        snapshot.covered_ms = 2400;
        assert_eq!(tracker.drain_backfills(&snapshot).len(), 1);
        // Covered and nobody spoke: settled, not kept forever.
        assert_eq!(
            tracker.resolve_or_queue(2, 2000, 2400, 0, 0, &snapshot),
            None
        );
        assert_eq!(tracker.pending_len(), 0);
    }

    #[test]
    fn an_utterance_with_dropped_audio_gets_no_speaker_and_binds_no_name() {
        let mut tracker = LiveSpeakerTracker::new();
        let mut snapshot = heard(&[seg(0, 2000, 0), seg(5000, 8000, 1)]);
        snapshot.gaps.push((2000, 5000));
        tracker.bind_voiceprint_name(1000, 4000, "Mat", &snapshot);
        assert_eq!(tracker.label_for_slot(0), "SPEAKER_1");
        assert_eq!(
            tracker.resolve_or_queue(1, 1000, 4000, 0, 0, &snapshot),
            None
        );
        assert_eq!(
            tracker.resolve_or_queue(2, 5500, 7000, 0, 0, &snapshot),
            Some("SPEAKER_2".into())
        );
    }

    #[test]
    fn dropped_chunks_become_silence_so_later_audio_keeps_its_time() {
        let (tx, rx) = bounded(2);
        let feeder = StreamingDiarizeFeeder {
            tx,
            dropped_chunks: Default::default(),
            skipped_samples: Default::default(),
            disconnected: Default::default(),
        };
        // Queue two chunks, drop the next eleven, then let one more in.
        for _ in 0..13 {
            feeder.feed_audio(&[0.5; 1600]);
        }
        let mut queued: Vec<FeedChunk> = rx.try_iter().collect();
        feeder.feed_audio(&[0.9; 1600]);
        queued.extend(rx.try_iter());
        assert_eq!(feeder.dropped_chunks(), 11);

        let state = Mutex::new(DiarSnapshot::default());
        let mut wire = Vec::new();
        let written = write_feed(queued, &mut wire, &state);

        let mut heard = Vec::new();
        let mut rest = &wire[..];
        while let Some((len, body)) = rest.split_first_chunk::<4>() {
            let (frame, tail) = body.split_at(u32::from_le_bytes(*len) as usize);
            assert!(frame.len() <= SILENCE_FRAME_SAMPLES * 4);
            heard.extend(
                frame
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes(b.try_into().unwrap())),
            );
            rest = tail;
        }
        assert_eq!(written, 14 * 1600);
        assert_eq!(heard.len(), 14 * 1600);
        assert!(heard[..3200].iter().all(|s| *s == 0.5));
        assert!(heard[3200..13 * 1600].iter().all(|s| *s == 0.0));
        assert!(heard[13 * 1600..].iter().all(|s| *s == 0.9));
        assert_eq!(state.into_inner().unwrap().gaps, [(200, 1300)]);
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_finish_kills_wedged_child_within_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hung-sidecar.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             echo '{\"event\":\"ready\",\"latency_s\":1.04,\"chunk_len\":6}'\n\
             exec sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_model = dir.path().join("model.onnx");
        std::fs::write(&fake_model, b"fake").unwrap();

        let mut sidecar = StreamingDiarizeSidecar::spawn(&script, &fake_model).unwrap();
        // Hammer more than FEED_QUEUE_CAPACITY chunks to verify feed_audio never blocks.
        let t_feed = Instant::now();
        for _ in 0..200 {
            sidecar.feed_audio(&vec![0.0f32; 4096]);
        }
        assert!(
            t_feed.elapsed() < Duration::from_secs(2),
            "feed_audio must remain non-blocking even when sidecar is wedged"
        );

        let t_finish = Instant::now();
        let partial = sidecar.finish_with_timeout(Duration::from_millis(200));
        assert!(partial.segments.is_empty());
        assert_eq!(partial.covered_ms, 0, "a killed sidecar covered nothing");
        assert!(
            t_finish.elapsed() < Duration::from_secs(2),
            "finish must bound shutdown time when sidecar wedges"
        );
    }
}
