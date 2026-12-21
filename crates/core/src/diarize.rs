use crate::config::Config;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
#[cfg(any(feature = "diarize", test))]
use zeroize::Zeroize;

const DIARIZATION_WORKER_DEADLINE: Duration = Duration::from_secs(15 * 60);
const MAX_DIARIZATION_SECONDS: u64 = 2 * 60 * 60;
const MAX_DIARIZATION_SAMPLES: usize = 16_000 * MAX_DIARIZATION_SECONDS as usize;
#[cfg(feature = "diarize")]
const MAX_DIARIZATION_SEGMENTS: usize = 100_000;
#[cfg(feature = "diarize")]
const MAX_SPEAKER_TEMPLATES: usize = 64;
#[cfg(feature = "diarize")]
#[path = "diarize_legacy.rs"]
mod legacy_regions;
#[cfg(any(feature = "diarize", test))]
#[path = "diarize_tracks.rs"]
mod speaker_tracks;
static DIARIZATION_WORKER_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static DIARIZATION_GLOBAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn max_diarization_source_frames(sample_rate: u32) -> std::io::Result<u64> {
    (sample_rate as u64)
        .checked_mul(MAX_DIARIZATION_SECONDS)
        .ok_or_else(|| std::io::Error::other("diarization source duration budget overflowed"))
}

fn check_diarization_source_frame(frame_count: u64, sample_rate: u32) -> std::io::Result<()> {
    if frame_count > max_diarization_source_frames(sample_rate)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "decoded audio exceeds the diarization duration budget",
        ));
    }
    Ok(())
}

struct DiarizationWorkerLease(&'static AtomicBool);

impl DiarizationWorkerLease {
    fn acquire(active: &'static AtomicBool) -> Result<Self, &'static str> {
        active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self(active))
            .map_err(|_| "a previous diarization worker is still active")
    }
}

impl Drop for DiarizationWorkerLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DiarizationWorkerError {
    Busy,
    Panicked,
    TimedOut,
}

#[derive(Clone)]
struct DiarizationCancellation {
    cancelled: std::sync::Arc<AtomicBool>,
    deadline: Instant,
}

impl DiarizationCancellation {
    fn new(duration: Duration) -> Self {
        Self {
            cancelled: std::sync::Arc::new(AtomicBool::new(false)),
            deadline: Instant::now() + duration,
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || Instant::now() >= self.deadline
    }

    fn check(&self) -> std::io::Result<()> {
        if self.is_cancelled() {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "diarization deadline exceeded",
            ))
        } else {
            Ok(())
        }
    }

    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

fn run_bounded_diarization_worker<T, F>(
    deadline: Duration,
    work: F,
) -> Result<T, DiarizationWorkerError>
where
    T: Send + 'static,
    F: FnOnce(DiarizationCancellation) -> T + Send + 'static,
{
    // Unit tests exercise several public entry points concurrently. Serialize
    // their use of the production-global lease so unrelated test scheduling
    // cannot turn an expected source-aware result into a synthetic Busy result.
    #[cfg(test)]
    let _test_guard = DIARIZATION_GLOBAL_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    run_bounded_diarization_worker_with_active(&DIARIZATION_WORKER_ACTIVE, deadline, work)
}

fn run_bounded_diarization_worker_with_active<T, F>(
    active: &'static AtomicBool,
    deadline: Duration,
    work: F,
) -> Result<T, DiarizationWorkerError>
where
    T: Send + 'static,
    F: FnOnce(DiarizationCancellation) -> T + Send + 'static,
{
    let lease =
        DiarizationWorkerLease::acquire(active).map_err(|_| DiarizationWorkerError::Busy)?;
    let cancellation = DiarizationCancellation::new(deadline);
    let worker_cancellation = cancellation.clone();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _lease = lease;
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(worker_cancellation)));
        let _ = sender.send(result);
    });
    match receiver.recv_timeout(deadline) {
        Ok(Ok(value)) if !cancellation.is_cancelled() => Ok(value),
        Ok(Ok(_)) => {
            cancellation.cancel();
            Err(DiarizationWorkerError::TimedOut)
        }
        Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(DiarizationWorkerError::Panicked)
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            cancellation.cancel();
            Err(DiarizationWorkerError::TimedOut)
        }
    }
}

// ──────────────────────────────────────────────────────────────
// Speaker diarization.
//
// Engines:
//   "pyannote-rs" → Native Rust via pyannote-rs crate (recommended)
//   "pyannote"    → Python pyannote.audio subprocess (legacy)
//   "none"        → Skip diarization (default)
//
// The pyannote-rs engine supports two ONNX model sets:
//   - legacy (default): segmentation-3.0 + CAM++
//   - community-1 (opt-in): community-1 segmentation + WeSpeaker ResNet34
//
// Download with: minutes setup --diarization
// ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerSegment {
    pub speaker: String,
    pub start: f64,
    pub end: f64,
}

/// One reliable, normalized segment embedding retained for identity safety.
///
/// This stays in memory only. Meeting diagnostics summarize counts and
/// decisions; they never serialize the embedding itself.
#[derive(Debug, Clone)]
pub struct SpeakerEmbeddingSegment {
    pub embedding: Vec<f32>,
    /// Amount of audio the embedding model actually evaluated.
    pub embedding_seconds: f64,
    /// Amount of diarized speech this evidence is being asked to represent.
    pub speech_seconds: f64,
}

#[derive(Debug, Clone)]
pub struct DiarizationResult {
    pub segments: Vec<SpeakerSegment>,
    pub num_speakers: usize,
    /// Fraction of active stem-energy windows where the system stem dominated.
    pub system_dominant_ratio: f32,
    /// Fraction of active stem-energy windows where the voice stem dominated.
    pub voice_dominant_ratio: f32,
    /// Structured capture degradation evidence, populated by later recovery PRs.
    pub degraded_capture: Option<DegradedCapture>,
    /// Whether transcript attribution should use the wider stem-timing tolerance.
    pub from_stems: bool,
    /// Whether the result came from source-aware capture and still has a stable
    /// local-vs-remote distinction available to downstream attribution.
    pub source_aware: bool,
    /// Per-speaker averaged embeddings (for Level 3 confirmed learning).
    /// Empty when using the Python subprocess engine.
    pub speaker_embeddings: std::collections::HashMap<String, Vec<f32>>,
    /// Reliable segment embeddings grouped by their final speaker label.
    ///
    /// A cluster centroid alone cannot establish that every segment in the
    /// cluster belongs to the same enrolled person (issue #753). Retaining the
    /// inputs that formed it lets attribution require consistent evidence and
    /// abstain before a wrong High-confidence rewrite.
    pub speaker_embedding_segments: std::collections::HashMap<String, Vec<SpeakerEmbeddingSegment>>,
}

impl Default for DiarizationResult {
    fn default() -> Self {
        Self {
            segments: Vec::new(),
            num_speakers: 0,
            system_dominant_ratio: 0.0,
            voice_dominant_ratio: 0.0,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DegradedCapture {
    pub failure_kind: FailureKind,
    pub capture_backend: String,
    pub capture_source: CaptureSource,
    pub voice_active_ratio: Option<f32>,
    pub system_active_ratio: Option<f32>,
    pub observed_signal: ObservedSignal,
    pub diagnostic_confidence: DiagnosticConfidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FailureKind {
    Silent,
    Sparse,
    Missing,
    BackendUnavailable,
    StreamError,
    SourceStarved,
    UnsupportedFormat,
    MisconfiguredRoute,
    PermissionDenied,
    RouteUnavailable,
    Other { code: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum CaptureSource {
    Voice,
    System,
    Both,
    Backend,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ObservedSignal {
    pub frames_captured: usize,
    pub max_rms: f32,
    pub avg_rms: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticConfidence {
    High,
    Inferred,
}

type EnergyWindow = (f64, f32);
const STEM_PROBE_SECS: usize = 5;
pub const STEM_PROBE_RMS_FLOOR: f32 = 0.001;
const PRIMARY_DEGRADED_MIN_DURATION_SECS: f64 = 60.0;
const DEGRADED_ML_FALLBACK_MIN_DURATION_SECS: f64 = 120.0;

// ── Speaker attribution ──────────────────────────────────────

/// How confident we are that a speaker label maps to a real person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

/// How the attribution was determined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AttributionSource {
    Deterministic,
    Llm,
    Enrollment,
    Manual,
    #[serde(rename = "ml-bleed-degraded")]
    MlBleedDegraded,
    #[serde(rename = "stem-recovery")]
    StemRecovery,
    /// A provenance label this build does not know, preserved verbatim.
    ///
    /// Hand-edited files and `minutes import text` archives are supported
    /// inputs, so an unrecognized label must not make a meeting unreadable
    /// (#595). The raw string round-trips untouched rather than being
    /// normalized away, so provenance survives a rewrite by a command that
    /// never consumed it.
    #[serde(untagged)]
    Unknown(String),
}

/// A mapping from an anonymous speaker label to a real person.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SpeakerAttribution {
    pub speaker_label: String,
    pub name: String,
    pub confidence: Confidence,
    pub source: AttributionSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiarizationPurpose {
    PrimaryMeeting,
    Auxiliary,
}

#[derive(Debug, Clone, Copy)]
pub struct DiarizationContext<'a> {
    pub purpose: DiarizationPurpose,
    pub transcript_windows: Option<&'a [TranscriptWindow]>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TranscriptWindow {
    pub start_secs: f32,
    pub end_secs: f32,
}

/// Why a diarization attempt produced no speaker labels.
///
/// `DiarizationOutcome::NotConfigured` used to be reason-free, which made
/// "the operator set `engine = \"none\"`" indistinguishable in the logs from
/// "this recording is longer than `MAX_DIARIZATION_SECONDS` so the decode
/// refused it". Both shipped a transcript with no speaker labels and logged
/// the same bare `{"skipped": true}`. Carrying the reason is what lets the
/// pipeline both log it and write a `ProcessingWarning`, the same way #633
/// did for transcription-engine fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiarizationUnavailable {
    /// `[diarization] engine = "none"`.
    Disabled,
    /// No engine resolved: models are not downloaded, or this build has no
    /// `diarize` feature compiled in.
    EngineUnresolved,
    /// The engine ran and returned an error. The string is the only place the
    /// `MAX_DIARIZATION_SECONDS` refusal is currently visible.
    EngineFailed(String),
    /// Source-aware diarization over a system-stem-only capture failed and
    /// there was no full-audio path to fall back to.
    SystemStemOnlyFailed,
    /// A previous diarization worker still held the process-global lease.
    WorkerBusy,
    /// The worker outlived `DIARIZATION_WORKER_DEADLINE`.
    WorkerTimedOut,
    /// The worker thread panicked.
    WorkerPanicked,
    /// A private-audio capability failed revalidation before any work began.
    CapabilityRejected,
}

impl DiarizationUnavailable {
    /// Stable, greppable token for structured logs and frontmatter.
    pub fn reason_code(&self) -> &'static str {
        match self {
            DiarizationUnavailable::Disabled => "disabled",
            DiarizationUnavailable::EngineUnresolved => "engine_unresolved",
            DiarizationUnavailable::EngineFailed(_) => "engine_failed",
            DiarizationUnavailable::SystemStemOnlyFailed => "system_stem_only_failed",
            DiarizationUnavailable::WorkerBusy => "worker_busy",
            DiarizationUnavailable::WorkerTimedOut => "worker_timed_out",
            DiarizationUnavailable::WorkerPanicked => "worker_panicked",
            DiarizationUnavailable::CapabilityRejected => "capability_rejected",
        }
    }

    /// Human-readable detail for `ProcessingWarning::message`.
    pub fn detail(&self) -> String {
        match self {
            DiarizationUnavailable::Disabled => {
                "diarization is disabled (`[diarization] engine = \"none\"`)".to_string()
            }
            DiarizationUnavailable::EngineUnresolved => {
                "no diarization engine is available (models not downloaded, or this build has no `diarize` feature)"
                    .to_string()
            }
            DiarizationUnavailable::EngineFailed(error) => {
                format!("the diarization engine failed: {error}")
            }
            DiarizationUnavailable::SystemStemOnlyFailed => {
                "source-aware diarization failed on a system-stem-only capture".to_string()
            }
            DiarizationUnavailable::WorkerBusy => {
                "a previous diarization worker still held the process-global lease".to_string()
            }
            DiarizationUnavailable::WorkerTimedOut => format!(
                "diarization exceeded its {}s deadline",
                DIARIZATION_WORKER_DEADLINE.as_secs()
            ),
            DiarizationUnavailable::WorkerPanicked => "the diarization worker panicked".to_string(),
            DiarizationUnavailable::CapabilityRejected => {
                "the private-audio capability failed revalidation".to_string()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum DiarizationOutcome {
    Result(DiarizationResult),
    Skipped { reason: DegradedCapture },
    NotConfigured { reason: DiarizationUnavailable },
}

impl DiarizationOutcome {
    pub fn result_for_auxiliary_use(&self) -> Option<&DiarizationResult> {
        match self {
            DiarizationOutcome::Result(result) => Some(result),
            DiarizationOutcome::Skipped { .. } | DiarizationOutcome::NotConfigured { .. } => None,
        }
    }

    /// The reason no labels were produced, when there is one.
    pub fn unavailable_reason(&self) -> Option<&DiarizationUnavailable> {
        match self {
            DiarizationOutcome::NotConfigured { reason } => Some(reason),
            _ => None,
        }
    }
}

/// Rewrite speaker labels in a transcript for high-confidence attributions only.
pub fn apply_confirmed_names(transcript: &str, attributions: &[SpeakerAttribution]) -> String {
    let high_map: std::collections::HashMap<&str, &str> = attributions
        .iter()
        .filter(|a| a.confidence == Confidence::High)
        .map(|a| (a.speaker_label.as_str(), a.name.as_str()))
        .collect();

    if high_map.is_empty() {
        return transcript.to_string();
    }

    let mut output = String::new();
    for line in transcript.lines() {
        let mut replaced = false;
        if let Some(rest) = line.strip_prefix('[') {
            if let Some(bracket_end) = rest.find(']') {
                let inside = &rest[..bracket_end];
                if let Some(space_pos) = inside.find(' ') {
                    let label = &inside[..space_pos];
                    let text = rest[bracket_end + 1..].trim();
                    if let Some(name) = high_map.get(label) {
                        if !is_non_lexical_event_text(text) {
                            let after = &rest[bracket_end..];
                            output.push_str(&format!(
                                "[{} {}{}\n",
                                name,
                                &inside[space_pos + 1..],
                                after
                            ));
                            replaced = true;
                        }
                    }
                }
            }
        }
        if !replaced {
            output.push_str(line);
            output.push('\n');
        }
    }
    output
}

fn is_non_lexical_event_text(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with('[') && trimmed.ends_with(']')
}

pub const DIARIZATION_MODEL_LEGACY: &str = "legacy";
pub const DIARIZATION_MODEL_COMMUNITY_1: &str = "community-1";
pub const DIARIZATION_MODEL_NAMES: &[&str] =
    &[DIARIZATION_MODEL_LEGACY, DIARIZATION_MODEL_COMMUNITY_1];

/// Legacy model filenames expected by pyannote-rs.
pub const SEGMENTATION_MODEL: &str = "segmentation-3.0.onnx";

pub const SEGMENTATION_MODEL_URL: &str =
    "https://github.com/thewh1teagle/pyannote-rs/releases/download/v0.1.0/segmentation-3.0.onnx";

pub const COMMUNITY_1_SEGMENTATION_MODEL: &str = "segmentation-community-1.onnx";
pub const COMMUNITY_1_SEGMENTATION_MODEL_URL: &str =
    "https://huggingface.co/altunenes/speaker-diarization-community-1-onnx/resolve/main/segmentation-community-1.onnx";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmbeddingContract {
    LegacyCamPlusPlus,
    Community1ResNet34,
}

/// Descriptor for a speaker embedding ONNX model.
#[cfg_attr(not(feature = "diarize"), allow(dead_code))]
pub struct EmbeddingModelInfo {
    pub filename: &'static str,
    pub url: &'static str,
    pub version: &'static str,
    input_name: &'static str,
    output_name: &'static str,
    contract: EmbeddingContract,
}

static CAM_PP: EmbeddingModelInfo = EmbeddingModelInfo {
    filename: "wespeaker_en_voxceleb_CAM++.onnx",
    url: "https://github.com/thewh1teagle/pyannote-rs/releases/download/v0.1.0/wespeaker_en_voxceleb_CAM++.onnx",
    // v0.4: disables ORT 1.22 Level1/Level3 Pad->AveragePool fusion that
    // silently corrupted Legacy CAM++ embeddings at 3 s / 5 s / 13 s lengths
    // (bead minutes-04fi). Bumping from v0.3 keeps prior corrupted voices.db
    // profiles isolated and triggers clean re-enrollment guidance.
    version: "wespeaker_en_voxceleb_CAM++_v0.4",
    input_name: "feats",
    output_name: "embs",
    contract: EmbeddingContract::LegacyCamPlusPlus,
};

static CAM_PP_LM: EmbeddingModelInfo = EmbeddingModelInfo {
    filename: "voxceleb_CAM++_LM.onnx",
    url: "https://huggingface.co/Wespeaker/wespeaker-voxceleb-campplus-LM/resolve/main/voxceleb_CAM%2B%2B_LM.onnx",
    version: "wespeaker_voxceleb_CAM++_LM_v0.4",
    input_name: "feats",
    output_name: "embs",
    contract: EmbeddingContract::LegacyCamPlusPlus,
};

static COMMUNITY_1_RESNET34: EmbeddingModelInfo = EmbeddingModelInfo {
    filename: "embedding-community-1.onnx",
    url: "https://huggingface.co/altunenes/speaker-diarization-community-1-onnx/resolve/main/embedding_model.onnx",
    version: "pyannote_community-1_wespeaker_resnet34_v1",
    input_name: "fbank_features",
    output_name: "embeddings",
    contract: EmbeddingContract::Community1ResNet34,
};

/// Segmentation-side contract for one selectable diarization model set.
#[cfg_attr(not(feature = "diarize"), allow(dead_code))]
pub struct DiarizationModelInfo {
    pub name: &'static str,
    pub segmentation_filename: &'static str,
    pub segmentation_url: &'static str,
    segmentation_input_name: &'static str,
    segmentation_output_name: &'static str,
}

static LEGACY_MODEL_SET: DiarizationModelInfo = DiarizationModelInfo {
    name: DIARIZATION_MODEL_LEGACY,
    segmentation_filename: SEGMENTATION_MODEL,
    segmentation_url: SEGMENTATION_MODEL_URL,
    segmentation_input_name: "input",
    segmentation_output_name: "output",
};

static COMMUNITY_1_MODEL_SET: DiarizationModelInfo = DiarizationModelInfo {
    name: DIARIZATION_MODEL_COMMUNITY_1,
    segmentation_filename: COMMUNITY_1_SEGMENTATION_MODEL,
    segmentation_url: COMMUNITY_1_SEGMENTATION_MODEL_URL,
    segmentation_input_name: "input_values",
    segmentation_output_name: "logits",
};

pub fn diarization_model_info(name: &str) -> Option<&'static DiarizationModelInfo> {
    match name {
        DIARIZATION_MODEL_LEGACY => Some(&LEGACY_MODEL_SET),
        DIARIZATION_MODEL_COMMUNITY_1 => Some(&COMMUNITY_1_MODEL_SET),
        _ => None,
    }
}

/// Resolve config while preserving the historical model set for absent or
/// unrecognized values.
pub fn diarization_model_for_config(config: &Config) -> &'static DiarizationModelInfo {
    diarization_model_info(&config.diarization.model).unwrap_or(&LEGACY_MODEL_SET)
}

/// Resolve the configured embedding model name to its ONNX file, download URL,
/// and version tag stored alongside voice profiles.
pub fn embedding_model_info(name: &str) -> Option<&'static EmbeddingModelInfo> {
    match name {
        "cam++" => Some(&CAM_PP),
        "cam++-lm" => Some(&CAM_PP_LM),
        _ => None,
    }
}

/// All recognized embedding model names (for help / error messages).
pub const EMBEDDING_MODEL_NAMES: &[&str] = &["cam++", "cam++-lm"];

/// Resolve from config, falling back to the default (cam++).
pub fn embedding_model_for_config(config: &Config) -> &'static EmbeddingModelInfo {
    if diarization_model_for_config(config).name == DIARIZATION_MODEL_COMMUNITY_1 {
        return &COMMUNITY_1_RESNET34;
    }
    embedding_model_info(&config.diarization.embedding_model)
        .unwrap_or_else(|| embedding_model_info("cam++").unwrap())
}

/// Select a safe ONNX Runtime graph optimization level for the embedding model.
///
/// ONNX Runtime 1.22 (`ort 2.0.0-rc.10`) `Level1`/`Level3` `PadFusion` silently
/// corrupts `wespeaker_en_voxceleb_CAM++.onnx`'s 52 `Pad -> AveragePool(ceil_mode=1,
/// kernel_shape=100, strides=100)` blocks whenever post-stride-2 frames have a
/// partial 100-frame tail (e.g., 3.0 s `T=298`, 5.0 s `T=498`, 13.0 s `T=1298`),
/// exploding embedding norm from ~22 to 55-84 and collapsing distinct speakers
/// to >0.85 cosine similarity. `Disable` avoids that fusion bug while matching
/// reference ORT 1.32 outputs. Community-1 ResNet34 has no `Pad`/`AveragePool`
/// ops and stays on `Level3`.
#[cfg(feature = "diarize")]
fn embedding_graph_optimization_level(
    contract: EmbeddingContract,
) -> ort::session::builder::GraphOptimizationLevel {
    use ort::session::builder::GraphOptimizationLevel;

    match contract {
        EmbeddingContract::LegacyCamPlusPlus => GraphOptimizationLevel::Disable,
        EmbeddingContract::Community1ResNet34 => GraphOptimizationLevel::Level3,
    }
}

#[cfg(feature = "diarize")]
fn embedding_fbank_features(
    samples: &[i16],
    contract: EmbeddingContract,
) -> Result<ndarray::Array3<f32>, Box<dyn std::error::Error>> {
    use ndarray::Axis;

    let mut samples_f32 = zeroize::Zeroizing::new(vec![0.0; samples.len()]);
    knf_rs::convert_integer_to_float_audio(samples, &mut samples_f32);
    if contract == EmbeddingContract::Community1ResNet34 {
        for sample in samples_f32.iter_mut() {
            *sample *= 32768.0;
        }
    }
    Ok(knf_rs::compute_fbank(&samples_f32)?.insert_axis(Axis(0)))
}

/// Warm, reusable speaker-embedding extractor session for batch and live speaker ID.
///
/// Loads the configured ONNX embedding model once (`LegacyCamPlusPlus` or
/// `Community1ResNet34`) so per-utterance extraction takes ~15 ms without
/// reloading the model on every turn.
#[cfg(feature = "diarize")]
pub struct SpeakerEmbeddingSession {
    session: ort::session::Session,
    info: &'static EmbeddingModelInfo,
}

#[cfg(feature = "diarize")]
impl SpeakerEmbeddingSession {
    /// Load and validate the configured speaker embedding model once.
    pub fn load(config: &Config) -> Result<Self, Box<dyn std::error::Error>> {
        let info = embedding_model_for_config(config);
        let model_path = config.diarization.model_path.join(info.filename);
        if !model_path.exists() {
            return Err(format!(
                "Embedding model not found at {}. Run `minutes setup --diarization` to download.",
                model_path.display()
            )
            .into());
        }
        let session = ort::session::Session::builder()?
            .with_optimization_level(embedding_graph_optimization_level(info.contract))?
            .with_intra_threads(1)?
            .with_inter_threads(1)?
            .commit_from_file(&model_path)?;
        validate_embedding_contract(&session, info)?;
        Ok(Self { session, info })
    }

    /// Compute one raw speaker embedding for a pre-normalized 16 kHz mono PCM window.
    pub fn extract_window(
        &mut self,
        window: &[i16],
    ) -> Result<Vec<f32>, Box<dyn std::error::Error>> {
        use ort::value::Tensor;

        let features = embedding_fbank_features(window, self.info.contract)?;
        let outputs = match self.info.contract {
            EmbeddingContract::LegacyCamPlusPlus => self
                .session
                .run(ort::inputs!["feats" => Tensor::from_array(features)?])?,
            EmbeddingContract::Community1ResNet34 => self
                .session
                .run(ort::inputs!["fbank_features" => Tensor::from_array(features)?])?,
        };
        let embedding = outputs
            .get(self.info.output_name)
            .ok_or("embedding model output is missing")?
            .try_extract_tensor::<f32>()?;
        Ok(embedding.1.to_vec())
    }
}

/// Compute raw speaker embeddings for pre-normalized 16 kHz PCM windows.
///
/// Voice enrollment owns windowing and quality gates; this wrapper only shares
/// the existing model resolution and `pyannote-rs` extractor without invoking
/// segmentation or clustering.
#[cfg(feature = "diarize")]
pub fn extract_speaker_embeddings(
    windows: &[Vec<i16>],
    config: &Config,
) -> Result<Vec<Vec<f32>>, Box<dyn std::error::Error>> {
    let mut session = SpeakerEmbeddingSession::load(config)?;
    windows
        .iter()
        .map(|window| session.extract_window(window))
        .collect()
}

/// Check if diarization models are installed.
pub fn models_installed(config: &Config) -> bool {
    let dir = &config.diarization.model_path;
    let model = diarization_model_for_config(config);
    let emb = embedding_model_for_config(config);
    dir.join(model.segmentation_filename).exists() && dir.join(emb.filename).exists()
}

/// Pre-process audio to 16kHz mono PCM via ffmpeg (if available).
/// Returns the effective path plus an RAII capability that keeps the private
/// temporary output alive for the diarization worker.
/// pyannote-rs works best with 16kHz mono s16 WAV. Live recordings from cpal
/// are often 44.1kHz F32 and need a bounded conversion before native loading.
fn ffmpeg_preprocess_command(ffmpeg: &Path, input: &str) -> crate::bounded_child::BoundedCommand {
    let mut command = crate::bounded_child::BoundedCommand::new(ffmpeg);
    command.args([
        "-i",
        input,
        "-ar",
        "16000",
        "-ac",
        "1",
        "-sample_fmt",
        "s16",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]);
    command
}

/// Decode a compressed container into bounded 16 kHz mono WAV for diarization
/// when ffmpeg is unavailable.
///
/// `load_audio` accepts only WAV, so without this a compressed import loses its
/// speaker labels with no user-visible explanation. The bounded decode worker
/// already produces exactly the canonical PCM this path needs.
///
/// TEST COVERAGE. This lists the properties this function was GATED on, not an
/// exhaustive audit of everything it does; read it as "the mutation-surviving
/// gaps two review rounds found", which is what it is.
///
/// Covered, each verified by applying the mutation alone and watching the named
/// test fail: the availability check, the config source, the PRECEDENCE of the
/// cancellation error over the availability refusal and over decode failures,
/// and the call site in [`preprocess_audio`]. Note precedence, not ordering: no
/// test here can see whether the availability probe ran before the cancellation
/// error was returned.
///
/// One scope caveat on that list: the call-site test is `cfg(unix)`, so on
/// Windows the routing item is uncovered too.
///
/// NOT covered, four things, none of which any test here would catch. A reviewer
/// applied all four simultaneously and the suite stayed green, which establishes
/// that each of the four is genuinely uncovered. It does NOT establish that no
/// fifth exists, and an earlier version of this sentence claimed it did, one
/// paragraph after disclaiming exhaustiveness:
/// 1. the post-decode cancellation check, which needs a cancel to land during a
///    decode;
/// 2. the diarization wall clock handed to the child, which needs a decode
///    slower than a deadline chosen in advance;
/// 3. the `MAX_DIARIZATION_SAMPLES` cap, which needs an input past two hours;
/// 4. the zero-remaining guard below, which needs the availability probe's
///    executable copy to outlast the remaining budget.
///
/// The shared lease this preprocessing runs under is acquired by
/// `run_bounded_diarization_worker`, not here, so it is that function's property
/// rather than an undisclosed one of this list.
///
/// All four are races or multi-hour inputs rather than assertions. Listing them
/// is not a plan to leave them; it is so the next reader does not mistake this
/// function for fully covered because four of its properties are.
fn preprocess_compressed_without_ffmpeg(
    audio_path: &Path,
    config: &Config,
    cancellation: &DiarizationCancellation,
) -> Result<
    (
        std::path::PathBuf,
        Option<crate::pipeline::PrivateAudioTempFile>,
    ),
    String,
> {
    // Cancellation is checked before availability, not after. Resolving the
    // worker executable copies this process's whole image in order to bind it,
    // so asking whether the fallback is available after the caller has already
    // given up spends real I/O producing an answer nobody reads. `preprocess_audio`
    // checks in this order for the same reason.
    cancellation.check().map_err(|error| error.to_string())?;
    // Use the config the pipeline is running under rather than re-reading from
    // disk, so the diarization decision cannot diverge from the transcription
    // decision for the same file, and so no CONFIGURATION file is read here. The
    // worker obviously reads the input; an earlier version of this line said "no
    // disk I/O happens inside the worker", which is not what is meant or true.
    if !crate::audio_decode_worker::bounded_decode_fallback_available(config) {
        return Err("the bounded decode fallback is unavailable".into());
    }
    // Preprocessing belongs to the same lease and deadline as decode and
    // inference. Handing the child the 30-minute transcription deadline let it
    // outlive the 15-minute diarization deadline: the parent returned TimedOut,
    // the detached child kept the process-global worker lease, and every later
    // file in the batch failed Busy and shipped unlabeled.
    //
    // The zero check is not dead code behind the check above: the availability
    // probe between them copies the executable, so a budget with little left can
    // reach here exhausted. Untested, item 4 of the coverage list on this
    // function.
    let remaining = cancellation.remaining();
    if remaining.is_zero() {
        return Err("diarization deadline elapsed before decoding began".into());
    }
    // Cap the decode at diarization's own sample budget rather than
    // transcription's. Decoding four hours only for `load_wav_audio` to refuse
    // anything past two is guaranteed wasted work, and it materialises the
    // samples in this process, which has no address-space ceiling.
    let max_output_bytes =
        (MAX_DIARIZATION_SAMPLES as u64).saturating_mul(std::mem::size_of::<i16>() as u64);

    let mut pcm = crate::pipeline::PrivateAudioTempFile::new("minutes-diarize-fallback-", ".s16le")
        .map_err(|error| format!("private diarization temp file unavailable: {error}"))?;
    crate::audio_decode_worker::decode_to_private_pcm(
        audio_path,
        &mut pcm,
        max_output_bytes,
        remaining,
    )?;
    cancellation.check().map_err(|error| error.to_string())?;
    let samples = crate::transcribe::load_pcm_s16le_for_diarization(&mut pcm)?;

    let mut wav = crate::pipeline::PrivateAudioTempFile::new("minutes-diarize-fallback-", ".wav")
        .map_err(|error| format!("private diarization WAV unavailable: {error}"))?;
    crate::transcribe::write_wav_16k_mono_to_writer(
        wav.prepare_for_write()
            .map_err(|error| format!("private diarization WAV is not writable: {error}"))?,
        &samples,
    )
    .map_err(|error| format!("private diarization WAV could not be written: {error}"))?;
    wav.finish_write()
        .map_err(|error| format!("private diarization WAV could not be sealed: {error}"))?;
    let path = wav.processing_path();
    Ok((path, Some(wav)))
}

fn preprocess_audio(
    audio_path: &Path,
    config: &Config,
    cancellation: &DiarizationCancellation,
) -> Result<
    (
        std::path::PathBuf,
        Option<crate::pipeline::PrivateAudioTempFile>,
    ),
    String,
> {
    cancellation.check().map_err(|error| error.to_string())?;
    // Never pipe an authorized capability through an ordinary post-exec
    // child. On Linux, exec resets dumpability and a same-UID process can
    // inspect the child's pipe descriptors through procfs. Native diarization
    // decodes the admitted WAV capability with the bounded streaming reader,
    // so retain that stronger boundary even when ffmpeg is installed.
    match crate::pipeline::authorized_audio_stdin(audio_path) {
        Ok(Some(_)) => {
            cancellation.check().map_err(|error| error.to_string())?;
            return Ok((audio_path.to_path_buf(), None));
        }
        Ok(None) => {}
        Err(error) => {
            return Err(format!(
                "authorized audio unavailable for diarization preprocessing: {error}"
            ));
        }
    }
    let ffmpeg = match crate::ffmpeg::resolve_launchable_ffmpeg() {
        Ok(path) => path,
        Err(error) => {
            // Returning the original path here means `load_audio` rejects any
            // non-WAV container, the error is swallowed to `NotConfigured`, and
            // the meeting silently ships with no speaker labels and nothing in
            // the markdown saying why. origin/main decoded these containers and
            // produced labels, so decode the compressed input through the
            // bounded worker before giving up.
            if crate::watch::compressed_audio_requires_ffmpeg(audio_path) {
                match preprocess_compressed_without_ffmpeg(audio_path, config, cancellation) {
                    Ok(prepared) => return Ok(prepared),
                    Err(fallback) => {
                        tracing::warn!(
                            error = %fallback,
                            "diarization could not decode this compressed input without ffmpeg"
                        );
                    }
                }
            }
            tracing::debug!(error = %error, "ffmpeg not available for preprocessing, using original audio");
            return Ok((audio_path.to_path_buf(), None));
        }
    };
    let mut raw_pcm = match crate::pipeline::PrivateAudioTempFile::new(
        "minutes-diarize-preprocessed-pcm-",
        ".s16le",
    ) {
        Ok(temp_file) => temp_file,
        Err(error) => {
            tracing::debug!(%error, "private diarization temp file unavailable");
            return Ok((audio_path.to_path_buf(), None));
        }
    };
    let ffmpeg_input = audio_path.to_str().unwrap_or("");
    let mut command = ffmpeg_preprocess_command(&ffmpeg, ffmpeg_input);

    let max_output_bytes =
        (MAX_DIARIZATION_SAMPLES as u64).saturating_mul(std::mem::size_of::<i16>() as u64);
    cancellation.check().map_err(|error| error.to_string())?;
    let remaining = cancellation.remaining();
    if remaining.is_zero() {
        return Err("diarization deadline exceeded".into());
    }
    match crate::pipeline::output_with_authorized_audio_stdin_to_private_file_with_budget(
        &mut command,
        None,
        &mut raw_pcm,
        max_output_bytes,
        remaining,
    ) {
        Ok(output) if output.status.success() => {
            cancellation.check().map_err(|error| error.to_string())?;
            let temp_file = crate::pipeline::private_pcm_s16le_mono_to_wav(&raw_pcm, 16_000)
                .map_err(|error| format!("diarization PCM could not be wrapped as WAV: {error}"))?;
            tracing::info!(ffmpeg = %ffmpeg.display(), "audio preprocessed to 16kHz mono via ffmpeg");
            Ok((temp_file.processing_path(), Some(temp_file)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            Err("diarization deadline exceeded during preprocessing".into())
        }
        _ => {
            cancellation.check().map_err(|error| error.to_string())?;
            tracing::debug!("ffmpeg not available for preprocessing, using original audio");
            Ok((audio_path.to_path_buf(), None))
        }
    }
}

pub fn audio_duration_secs(audio_path: &Path) -> Result<f64, String> {
    if crate::pipeline::is_reserved_private_audio_path(audio_path) {
        return Err("private audio tokens require the typed authorized entry point".into());
    }
    if audio_path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("wav"))
    {
        let reader = hound::WavReader::open(audio_path).map_err(|error| {
            format!(
                "failed to open audio {}: {error}",
                crate::pipeline::private_audio_diagnostic_label(audio_path)
            )
        })?;
        return wav_duration_secs(reader);
    }

    // Symphonia 0.5.5 can allocate attacker-declared container tables during
    // probing, before the decoded-audio budget is able to run. Keep duration
    // inspection on the bounded WAV parser; callers must first convert ambient
    // compressed input through the bounded ffmpeg path.
    Err("safe audio duration probing requires bounded WAV input".into())
}

pub(crate) fn audio_duration_secs_authorized(
    input: &crate::pipeline::AuthorizedProcessAudioInput,
) -> Result<f64, String> {
    input
        .verify_pipeline_binding()
        .map_err(|error| error.to_string())?;
    if input.format_extension() != "wav" {
        return Err("authorized private duration currently supports bounded WAV input only".into());
    }
    let reader = crate::pipeline::authorized_audio_stdin(input.processing_path())
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "authorized private audio capability is unavailable".to_string())?;
    let reader = hound::WavReader::new(reader).map_err(|error| error.to_string())?;
    wav_duration_secs(reader)
}

fn wav_duration_secs<R: std::io::Read>(reader: hound::WavReader<R>) -> Result<f64, String> {
    let sample_rate = reader.spec().sample_rate;
    if sample_rate == 0 {
        return Err("audio has zero sample rate".into());
    }
    Ok(reader.duration() as f64 / sample_rate as f64)
}

/// Paths to per-source audio stems from a multi-source call capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StemPaths {
    pub voice: std::path::PathBuf,
    pub system: std::path::PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceAwareDiarizationPlan {
    FullStems(StemPaths),
    SystemStemOnly(std::path::PathBuf),
    SilentSystemStem(StemPaths),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvalidStemSibling {
    pub source: CaptureSource,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckedStemPlan {
    pub plan: Option<SourceAwareDiarizationPlan>,
    pub invalid_sibling: Option<InvalidStemSibling>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExistingStemState {
    Signal,
    Silence,
    Invalid(String),
}

enum BoundedSourceAwareAttempt {
    NoPlan,
    FullStems {
        stems: StemPaths,
        result: Option<DiarizationResult>,
    },
    SystemStemOnly {
        system_stem: std::path::PathBuf,
        result: Option<DiarizationResult>,
    },
    SilentSystemStem {
        stems: StemPaths,
        observed_signal: ObservedSignal,
    },
}

/// Typed result for the capture-critical whole-stem signal scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StemSignal {
    Signal,
    Silence,
    Invalid(String),
}

/// Capture-critical classifier that keeps invalid/resource failure distinct
/// from digital silence. Callers deciding whether to preserve or queue a
/// recording must use this typed result rather than a lossy bool.
pub fn classify_stem_signal(path: &Path) -> StemSignal {
    if !path.exists() {
        return StemSignal::Silence;
    }
    let cancellation = DiarizationCancellation::new(DIARIZATION_WORKER_DEADLINE);
    match stem_has_audio_with_cancellation(path, &cancellation) {
        Ok(true) => StemSignal::Signal,
        Ok(false) => StemSignal::Silence,
        Err(error) => StemSignal::Invalid(error),
    }
}

/// Return true when a WAV stem contains detectable signal in any one-second
/// window. Non-critical legacy callers use this convenience projection; any
/// preservation decision must use `classify_stem_signal` so an invalid or
/// over-budget input is not confused with digital silence.
pub fn stem_has_audio(path: &Path) -> bool {
    // This classifier is part of the capture-preservation gate. It must not
    // share the single ML-diarization lease: a previous meeting still being
    // diarized is not evidence that a newly captured stem is silent. The
    // synchronous scanner below is independently deadline-, duration-, and
    // memory-bounded, so it remains safe without turning lease contention into
    // a false negative.
    let cancellation = DiarizationCancellation::new(DIARIZATION_WORKER_DEADLINE);
    stem_has_audio_with_cancellation(path, &cancellation).unwrap_or(false)
}

fn stem_has_audio_with_cancellation(
    path: &Path,
    cancellation: &DiarizationCancellation,
) -> Result<bool, String> {
    cancellation.check().map_err(|error| error.to_string())?;
    if crate::pipeline::is_reserved_private_audio_path(path) {
        return Ok(false);
    }
    match crate::pipeline::authorized_audio_stdin(path) {
        Ok(Some(file)) => hound::WavReader::new(file)
            .map_err(|error| error.to_string())
            .and_then(|reader| stem_reader_has_audio(reader, cancellation)),
        Ok(None) => hound::WavReader::open(path)
            .map_err(|error| error.to_string())
            .and_then(|reader| stem_reader_has_audio(reader, cancellation)),
        Err(error) => Err(error.to_string()),
    }
}

fn stem_reader_has_audio<R: std::io::Read>(
    reader: hound::WavReader<R>,
    cancellation: &DiarizationCancellation,
) -> Result<bool, String> {
    let spec = reader.spec();
    if spec.sample_rate == 0 || spec.channels == 0 {
        return Ok(false);
    }
    let budget = crate::audio_budget::AudioWorkBudget::new();
    budget
        .validate_stream(spec.sample_rate, usize::from(spec.channels))
        .map_err(|error| error.to_string())?;

    match spec.sample_format {
        hound::SampleFormat::Float => probe_stem_samples(
            reader.into_samples::<f32>(),
            spec.sample_rate,
            spec.channels,
            budget,
            cancellation,
            |sample| sample,
        ),
        hound::SampleFormat::Int => {
            let bits = spec.bits_per_sample.clamp(1, 32);
            let max_value = (1_i64 << (bits - 1)) as f32;
            probe_stem_samples(
                reader.into_samples::<i32>(),
                spec.sample_rate,
                spec.channels,
                budget,
                cancellation,
                move |sample| sample as f32 / max_value,
            )
        }
    }
}

#[cfg(test)]
fn stem_probe_observed_signal(path: &Path) -> ObservedSignal {
    let cancellation = DiarizationCancellation::new(DIARIZATION_WORKER_DEADLINE);
    stem_probe_observed_signal_with_cancellation(path, &cancellation)
}

fn stem_probe_observed_signal_with_cancellation(
    path: &Path,
    cancellation: &DiarizationCancellation,
) -> ObservedSignal {
    match crate::pipeline::authorized_audio_stdin(path) {
        Ok(Some(file)) => hound::WavReader::new(file)
            .map(|reader| stem_reader_observed_signal(reader, cancellation))
            .unwrap_or_default(),
        Ok(None) => hound::WavReader::open(path)
            .map(|reader| stem_reader_observed_signal(reader, cancellation))
            .unwrap_or_default(),
        Err(_) => ObservedSignal::default(),
    }
}

fn stem_reader_observed_signal<R: std::io::Read>(
    reader: hound::WavReader<R>,
    cancellation: &DiarizationCancellation,
) -> ObservedSignal {
    let spec = reader.spec();
    if spec.sample_rate == 0 || spec.channels == 0 {
        return ObservedSignal {
            frames_captured: 0,
            max_rms: 0.0,
            avg_rms: 0.0,
        };
    }
    let budget = crate::audio_budget::AudioWorkBudget::new();
    if budget
        .validate_stream(spec.sample_rate, usize::from(spec.channels))
        .is_err()
    {
        return ObservedSignal::default();
    }

    match spec.sample_format {
        hound::SampleFormat::Float => probe_stem_observed_signal(
            reader.into_samples::<f32>(),
            spec.sample_rate,
            spec.channels,
            budget,
            cancellation,
            |sample| sample,
        ),
        hound::SampleFormat::Int => {
            let bits = spec.bits_per_sample.clamp(1, 32);
            let max_value = (1_i64 << (bits - 1)) as f32;
            probe_stem_observed_signal(
                reader.into_samples::<i32>(),
                spec.sample_rate,
                spec.channels,
                budget,
                cancellation,
                move |sample| sample as f32 / max_value,
            )
        }
    }
}

fn probe_stem_samples<T>(
    samples: impl Iterator<Item = Result<T, hound::Error>>,
    sample_rate: u32,
    channels: u16,
    budget: crate::audio_budget::AudioWorkBudget,
    cancellation: &DiarizationCancellation,
    normalize: impl Fn(T) -> f32,
) -> Result<bool, String> {
    let channels = channels as usize;
    let window_frames = sample_rate as usize;
    if window_frames == 0 || channels == 0 {
        return Ok(false);
    }

    // Scan the WHOLE stem in 1-second RMS windows. This intentionally does not stop after a
    // fixed opening probe: a far-field / AEC-equipped mic (USB conference
    // speakerphones, e.g. Jabra Speak2) can open quiet while the far end
    // speaks first, so a short opening window misreads a stem that has real
    // speech later as "empty" and discards a fully recoverable recording
    // (#280). A positive classification is returned only after the decoder
    // reaches EOF cleanly, so an authenticated-reader error later in the stem
    // cannot turn a partial prefix into trusted audio.
    let mut channel_index = 0usize;
    let mut frame_sum = 0.0_f64;
    let mut window_frames_read = 0usize;
    let mut window_sum_sq = 0.0_f64;
    let mut observed_signal = false;
    // Signal classification is capture-critical, not optional diarization.
    // Align it with the four-hour transcription budget so a valid long call
    // cannot be reclassified as digital silence at the two-hour diarization
    // ceiling.
    let max_frames =
        crate::audio_budget::max_source_frames(sample_rate).map_err(|error| error.to_string())?;
    let mut frames_read = 0_u64;

    for sample in samples {
        let sample = sample.map_err(|error| error.to_string())?;
        let sample = normalize(sample);
        if !sample.is_finite() {
            return Err("non-finite WAV sample rejected during stem analysis".into());
        }

        frame_sum += sample as f64;
        channel_index += 1;
        if channel_index < channels {
            continue;
        }

        frames_read = frames_read
            .checked_add(1)
            .ok_or_else(|| "stem frame count overflowed".to_string())?;
        if frames_read > max_frames {
            return Err("stem audio exceeds the capture signal duration budget".into());
        }
        if frames_read & 0x0fff == 0 {
            budget.check_deadline().map_err(|error| error.to_string())?;
            cancellation.check().map_err(|error| error.to_string())?;
        }

        let mono = (frame_sum / channels as f64) as f32;
        if !mono.is_finite() {
            return Err("non-finite mono sample rejected during stem analysis".into());
        }
        window_sum_sq += (mono as f64) * (mono as f64);
        window_frames_read += 1;
        channel_index = 0;
        frame_sum = 0.0;

        if window_frames_read >= window_frames {
            let rms = (window_sum_sq / window_frames_read as f64).sqrt() as f32;
            if rms > STEM_PROBE_RMS_FLOOR {
                observed_signal = true;
            }
            window_frames_read = 0;
            window_sum_sq = 0.0;
        }
    }

    if window_frames_read > 0 {
        let rms = (window_sum_sq / window_frames_read as f64).sqrt() as f32;
        observed_signal |= rms > STEM_PROBE_RMS_FLOOR;
    }

    if channel_index != 0 {
        return Err("WAV ended inside an interleaved frame".into());
    }
    cancellation.check().map_err(|error| error.to_string())?;
    Ok(observed_signal)
}

fn probe_stem_observed_signal<T>(
    mut samples: impl Iterator<Item = Result<T, hound::Error>>,
    sample_rate: u32,
    channels: u16,
    budget: crate::audio_budget::AudioWorkBudget,
    cancellation: &DiarizationCancellation,
    normalize: impl Fn(T) -> f32,
) -> ObservedSignal {
    let channels = channels as usize;
    let Some(max_frames) = (sample_rate as usize).checked_mul(STEM_PROBE_SECS) else {
        return ObservedSignal::default();
    };
    let Some(max_samples) = max_frames.checked_mul(channels) else {
        return ObservedSignal::default();
    };
    if max_frames == 0 || channels == 0 {
        return ObservedSignal {
            frames_captured: 0,
            max_rms: 0.0,
            avg_rms: 0.0,
        };
    }

    let mut samples_read = 0usize;
    let mut frames_read = 0usize;
    let mut channel_index = 0usize;
    let mut frame_sum = 0.0_f64;
    let mut sum_sq = 0.0_f64;
    let mut max_abs = 0.0_f32;

    while samples_read < max_samples && frames_read < max_frames {
        let Some(sample) = samples.next() else {
            break;
        };
        samples_read += 1;
        let Ok(sample) = sample else {
            return ObservedSignal::default();
        };

        let sample = normalize(sample);
        if !sample.is_finite() {
            return ObservedSignal::default();
        }
        frame_sum += sample as f64;
        channel_index += 1;
        if channel_index < channels {
            continue;
        }

        let mono = (frame_sum / channels as f64) as f32;
        if !mono.is_finite() {
            return ObservedSignal::default();
        }
        max_abs = max_abs.max(mono.abs());
        sum_sq += (mono as f64) * (mono as f64);
        frames_read += 1;
        if frames_read & 0x0fff == 0
            && (budget.check_deadline().is_err() || cancellation.check().is_err())
        {
            return ObservedSignal::default();
        }
        channel_index = 0;
        frame_sum = 0.0;
    }

    let avg_rms = if frames_read == 0 {
        0.0
    } else {
        (sum_sq / frames_read as f64).sqrt() as f32
    };

    ObservedSignal {
        frames_captured: frames_read,
        max_rms: max_abs,
        avg_rms,
    }
}

pub(crate) fn discover_stem_plan(audio_path: &Path) -> Option<SourceAwareDiarizationPlan> {
    // Discovery feeds transcription selection before ML diarization starts.
    // Keep it independent from the ML worker lease for the same reason as
    // `stem_has_audio`: Busy must never be interpreted as missing/silent stems
    // and reopen an unsafe native-call container fallback.
    let cancellation = DiarizationCancellation::new(DIARIZATION_WORKER_DEADLINE);
    discover_stem_plan_with_cancellation(audio_path, &cancellation)
}

/// Capture-processing variant of stem discovery. Invalid or over-budget WAV
/// input is distinct from silence so the background worker fails recoverably
/// instead of reopening the known-broken native `.mov` container.
pub(crate) fn discover_stem_plan_checked(audio_path: &Path) -> Result<CheckedStemPlan, String> {
    let cancellation = DiarizationCancellation::new(DIARIZATION_WORKER_DEADLINE);
    discover_stem_plan_checked_with_cancellation(audio_path, &cancellation)
}

fn discover_stem_plan_with_cancellation(
    audio_path: &Path,
    cancellation: &DiarizationCancellation,
) -> Option<SourceAwareDiarizationPlan> {
    match discover_stem_plan_checked_with_cancellation(audio_path, cancellation) {
        Ok(checked) => checked.plan,
        Err(error) => {
            tracing::warn!(error = %error, "stem discovery failed closed");
            None
        }
    }
}

fn discover_stem_plan_checked_with_cancellation(
    audio_path: &Path,
    cancellation: &DiarizationCancellation,
) -> Result<CheckedStemPlan, String> {
    if cancellation.check().is_err() {
        return Err("stem discovery deadline expired".into());
    }
    // A signal-aware native-call queue may hand the surviving system stem to
    // the background worker directly (#463). Preserve the established
    // system-stem-only diarization path instead of treating that WAV as an
    // unrelated single-source recording.
    if audio_path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".system.wav"))
    {
        return match existing_stem_state_with_cancellation(audio_path, cancellation) {
            ExistingStemState::Signal => {
                tracing::warn!(
                    system = %crate::pipeline::private_audio_diagnostic_label(audio_path),
                    "processing surviving native-call system stem with system-only diarization"
                );
                Ok(CheckedStemPlan {
                    plan: Some(SourceAwareDiarizationPlan::SystemStemOnly(
                        audio_path.to_path_buf(),
                    )),
                    invalid_sibling: None,
                })
            }
            ExistingStemState::Silence => Ok(CheckedStemPlan {
                plan: None,
                invalid_sibling: None,
            }),
            ExistingStemState::Invalid(reason) => Err(reason),
        };
    }

    let Some(stem) = audio_path.file_stem().and_then(|stem| stem.to_str()) else {
        return Ok(CheckedStemPlan {
            plan: None,
            invalid_sibling: None,
        });
    };
    let Some(dir) = audio_path.parent() else {
        return Ok(CheckedStemPlan {
            plan: None,
            invalid_sibling: None,
        });
    };
    let voice = dir.join(format!("{}.voice.wav", stem));
    let system = dir.join(format!("{}.system.wav", stem));

    let voice_state = existing_stem_state_with_cancellation(&voice, cancellation);
    let system_state = existing_stem_state_with_cancellation(&system, cancellation);

    match (voice_state, system_state) {
        (ExistingStemState::Signal, ExistingStemState::Signal) => {
            tracing::info!(
                voice = %voice.display(),
                system = %system.display(),
                "discovered per-source audio stems"
            );
            Ok(CheckedStemPlan {
                plan: Some(SourceAwareDiarizationPlan::FullStems(StemPaths {
                    voice,
                    system,
                })),
                invalid_sibling: None,
            })
        }
        (ExistingStemState::Silence, ExistingStemState::Signal) => {
            tracing::warn!(
                system = %system.display(),
                voice = %voice.display(),
                "voice stem missing or empty; falling back to system-stem-only diarization"
            );
            Ok(CheckedStemPlan {
                plan: Some(SourceAwareDiarizationPlan::SystemStemOnly(system)),
                invalid_sibling: None,
            })
        }
        (ExistingStemState::Signal, ExistingStemState::Silence) => {
            if system.exists() {
                tracing::warn!(
                    voice = %voice.display(),
                    system = %system.display(),
                    "system stem exists but has no detected audio"
                );
                Ok(CheckedStemPlan {
                    plan: Some(SourceAwareDiarizationPlan::SilentSystemStem(StemPaths {
                        voice,
                        system,
                    })),
                    invalid_sibling: None,
                })
            } else {
                tracing::warn!(
                    voice = %voice.display(),
                    system = %system.display(),
                    "system stem missing; skipping source-aware diarization"
                );
                Ok(CheckedStemPlan {
                    plan: None,
                    invalid_sibling: None,
                })
            }
        }
        (ExistingStemState::Invalid(reason), ExistingStemState::Signal) => {
            tracing::warn!(voice = %voice.display(), system = %system.display(), %reason, "voice stem is invalid; recovering valid system stem");
            Ok(CheckedStemPlan {
                plan: Some(SourceAwareDiarizationPlan::SystemStemOnly(system)),
                invalid_sibling: Some(InvalidStemSibling {
                    source: CaptureSource::Voice,
                    reason,
                }),
            })
        }
        (ExistingStemState::Signal, ExistingStemState::Invalid(reason)) => {
            tracing::warn!(voice = %voice.display(), system = %system.display(), %reason, "system stem is invalid; recovering valid voice stem");
            Ok(CheckedStemPlan {
                plan: Some(SourceAwareDiarizationPlan::SilentSystemStem(StemPaths {
                    voice,
                    system,
                })),
                invalid_sibling: Some(InvalidStemSibling {
                    source: CaptureSource::System,
                    reason,
                }),
            })
        }
        (voice_state, system_state) => {
            let invalid = [
                (CaptureSource::Voice, voice_state),
                (CaptureSource::System, system_state),
            ]
            .into_iter()
            .filter_map(|(source, state)| match state {
                ExistingStemState::Invalid(reason) => Some(format!("{source:?}: {reason}")),
                ExistingStemState::Signal | ExistingStemState::Silence => None,
            })
            .collect::<Vec<_>>();
            if invalid.is_empty() {
                Ok(CheckedStemPlan {
                    plan: None,
                    invalid_sibling: None,
                })
            } else {
                Err(format!(
                    "native call has no valid survivor; invalid stems: {}",
                    invalid.join("; ")
                ))
            }
        }
    }
}

fn existing_stem_state_with_cancellation(
    path: &Path,
    cancellation: &DiarizationCancellation,
) -> ExistingStemState {
    match existing_stem_has_audio_with_cancellation(path, cancellation) {
        Ok(true) => ExistingStemState::Signal,
        Ok(false) => ExistingStemState::Silence,
        Err(reason) => ExistingStemState::Invalid(reason),
    }
}

fn existing_stem_has_audio_with_cancellation(
    path: &Path,
    cancellation: &DiarizationCancellation,
) -> Result<bool, String> {
    let metadata = match path.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    if metadata.len() == 0 {
        return Ok(false);
    }
    stem_has_audio_with_cancellation(path, cancellation)
}

/// Discover stem files alongside an audio file.
/// The native call helper writes `{basename}.voice.wav` and `{basename}.system.wav`
/// next to the main recording. Returns Some only if both files exist and are non-empty.
pub fn discover_stems(audio_path: &Path) -> Option<StemPaths> {
    match discover_stem_plan(audio_path) {
        Some(SourceAwareDiarizationPlan::FullStems(stems)) => Some(stems),
        _ => None,
    }
}

/// Compute RMS energy per time window from a WAV file.
/// Returns a vec of (start_secs, rms) tuples, one per window.
struct SensitiveEnergyWindows(Vec<EnergyWindow>);

impl SensitiveEnergyWindows {
    fn as_slice(&self) -> &[EnergyWindow] {
        &self.0
    }
}

impl Drop for SensitiveEnergyWindows {
    fn drop(&mut self) {
        for (start, rms) in &mut self.0 {
            *start = 0.0;
            *rms = 0.0;
        }
        self.0.clear();
    }
}

fn compute_energy_windows(
    wav_path: &Path,
    window_secs: f64,
    cancellation: &DiarizationCancellation,
) -> Result<SensitiveEnergyWindows, String> {
    cancellation.check().map_err(|error| error.to_string())?;
    let reader = hound::WavReader::open(wav_path)
        .map_err(|e| format!("failed to open stem {}: {}", wav_path.display(), e))?;
    let spec = reader.spec();
    let sample_rate = spec.sample_rate;
    let channels = usize::from(spec.channels);
    let budget = crate::audio_budget::AudioWorkBudget::new();
    budget
        .validate_stream(sample_rate, channels)
        .map_err(|error| error.to_string())?;
    if !window_secs.is_finite() || window_secs <= 0.0 {
        return Err("window duration must be finite and positive".into());
    }
    let window_frames = (sample_rate as f64 * window_secs) as usize;

    if window_frames == 0 {
        return Err("window too small".into());
    }
    if spec.bits_per_sample == 0 || spec.bits_per_sample > 32 {
        return Err("WAV bit depth exceeds the diarization resource budget".into());
    }

    match spec.sample_format {
        hound::SampleFormat::Float => compute_energy_windows_from_samples(
            reader.into_samples::<f32>(),
            sample_rate,
            channels,
            window_frames,
            window_secs,
            budget,
            cancellation,
            |sample| sample,
        ),
        hound::SampleFormat::Int => {
            let bits = spec.bits_per_sample;
            let max_val = (1i64 << (bits - 1)) as f32;
            compute_energy_windows_from_samples(
                reader.into_samples::<i32>(),
                sample_rate,
                channels,
                window_frames,
                window_secs,
                budget,
                cancellation,
                move |sample| sample as f32 / max_val,
            )
        }
    }
    .map_err(|error| format!("failed to decode stem {}: {error}", wav_path.display()))
}

#[allow(clippy::too_many_arguments)]
fn compute_energy_windows_from_samples<T>(
    samples: impl Iterator<Item = Result<T, hound::Error>>,
    sample_rate: u32,
    channels: usize,
    window_frames: usize,
    window_secs: f64,
    budget: crate::audio_budget::AudioWorkBudget,
    cancellation: &DiarizationCancellation,
    normalize: impl Fn(T) -> f32,
) -> Result<SensitiveEnergyWindows, String> {
    let max_frames =
        max_diarization_source_frames(sample_rate).map_err(|error| error.to_string())?;
    let max_windows = max_frames
        .checked_add(window_frames as u64 - 1)
        .ok_or_else(|| "stem energy window count overflowed".to_string())?
        / window_frames as u64;
    let max_windows = usize::try_from(max_windows)
        .map_err(|_| "stem energy window count overflowed".to_string())?;
    let mut windows = SensitiveEnergyWindows(Vec::new());
    let mut channel_index = 0_usize;
    let mut frame_sum = 0.0_f64;
    let mut frames_read = 0_u64;
    let mut window_frames_read = 0_usize;
    let mut window_sum_sq = 0.0_f64;

    for sample in samples {
        let sample = normalize(sample.map_err(|error| error.to_string())?);
        if !sample.is_finite() {
            return Err("non-finite WAV sample rejected during stem analysis".into());
        }
        frame_sum += sample as f64;
        channel_index += 1;
        if channel_index < channels {
            continue;
        }

        frames_read = frames_read
            .checked_add(1)
            .ok_or_else(|| "stem frame count overflowed".to_string())?;
        check_diarization_source_frame(frames_read, sample_rate)
            .map_err(|error| error.to_string())?;
        if frames_read & 0x0fff == 0 {
            budget.check_deadline().map_err(|error| error.to_string())?;
            cancellation.check().map_err(|error| error.to_string())?;
        }

        let mono = (frame_sum / channels as f64) as f32;
        if !mono.is_finite() {
            return Err("non-finite mono sample rejected during stem analysis".into());
        }
        window_sum_sq += mono as f64 * mono as f64;
        window_frames_read += 1;
        channel_index = 0;
        frame_sum = 0.0;

        if window_frames_read == window_frames {
            push_energy_window(
                &mut windows.0,
                max_windows,
                window_secs,
                window_sum_sq,
                window_frames_read,
            )?;
            window_frames_read = 0;
            window_sum_sq = 0.0;
        }
    }

    if channel_index != 0 {
        return Err("WAV ended inside an interleaved frame".into());
    }
    if window_frames_read > 0 {
        push_energy_window(
            &mut windows.0,
            max_windows,
            window_secs,
            window_sum_sq,
            window_frames_read,
        )?;
    }
    cancellation.check().map_err(|error| error.to_string())?;
    Ok(windows)
}

fn push_energy_window(
    windows: &mut Vec<EnergyWindow>,
    max_windows: usize,
    window_secs: f64,
    sum_sq: f64,
    frame_count: usize,
) -> Result<(), String> {
    if windows.len() >= max_windows {
        return Err("stem energy window budget exceeded".into());
    }
    if windows.len() == windows.capacity() {
        let remaining = max_windows - windows.len();
        windows
            .try_reserve(remaining.min(1024))
            .map_err(|_| "stem energy window allocation failed".to_string())?;
    }
    let rms = (sum_sq / frame_count as f64).sqrt() as f32;
    if !rms.is_finite() {
        return Err("non-finite stem RMS rejected".into());
    }
    windows.push((windows.len() as f64 * window_secs, rms));
    Ok(())
}

fn read_stem_energy_windows(
    stems: &StemPaths,
    window_secs: f64,
    cancellation: &DiarizationCancellation,
) -> Result<(SensitiveEnergyWindows, SensitiveEnergyWindows), String> {
    let voice_energy = compute_energy_windows(&stems.voice, window_secs, cancellation)
        .map_err(|error| format!("failed to read voice stem: {error}"))?;
    let system_energy = compute_energy_windows(&stems.system, window_secs, cancellation)
        .map_err(|error| format!("failed to read system stem: {error}"))?;
    Ok((voice_energy, system_energy))
}

fn correlation_coefficient(xs: &[f32], ys: &[f32]) -> Option<f32> {
    if xs.len() != ys.len() || xs.len() < 2 {
        return None;
    }

    let n = xs.len() as f64;
    let mean_x = xs.iter().map(|&x| x as f64).sum::<f64>() / n;
    let mean_y = ys.iter().map(|&y| y as f64).sum::<f64>() / n;

    let mut num = 0.0;
    let mut den_x = 0.0;
    let mut den_y = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let dx = x as f64 - mean_x;
        let dy = y as f64 - mean_y;
        num += dx * dy;
        den_x += dx * dx;
        den_y += dy * dy;
    }

    let denom = (den_x * den_y).sqrt();
    if denom <= f64::EPSILON {
        None
    } else {
        Some((num / denom) as f32)
    }
}

fn merge_or_push_segment(segments: &mut Vec<SpeakerSegment>, speaker: &str, start: f64, end: f64) {
    if let Some(last) = segments.last_mut() {
        if last.speaker == speaker && (start - last.end).abs() < 0.01 {
            last.end = end;
            return;
        }
    }

    segments.push(SpeakerSegment {
        speaker: speaker.to_string(),
        start,
        end,
    });
}

fn collapse_to_single_speaker_segments(
    voice_energy: &[(f64, f32)],
    system_energy: &[(f64, f32)],
    window_secs: f64,
    silence_threshold: f32,
    speaker_label: &str,
) -> Vec<SpeakerSegment> {
    let mut segments = Vec::new();
    let window_count = voice_energy.len().min(system_energy.len());

    for i in 0..window_count {
        let (start, voice_rms) = voice_energy[i];
        let (_, system_rms) = system_energy[i];
        let end = start + window_secs;
        let voice_active = voice_rms > silence_threshold;
        let system_active = system_rms > silence_threshold;

        if voice_active || system_active {
            merge_or_push_segment(&mut segments, speaker_label, start, end);
        }
    }

    segments
}

fn maybe_relabel_single_call_speaker_to_voice(
    segments: &mut [SpeakerSegment],
    voice_values: &[f32],
    system_values: &[f32],
    silence_threshold: f32,
    stem_correlation_threshold: f32,
) {
    if segments.len() != 1 || segments[0].speaker != "SPEAKER_1" {
        return;
    }

    let active_voice_windows = voice_values
        .iter()
        .filter(|&&rms| rms > silence_threshold)
        .count();
    let active_voice_ratio = active_voice_windows as f32 / voice_values.len().max(1) as f32;
    let correlated = correlation_coefficient(voice_values, system_values)
        .is_some_and(|value| value >= stem_correlation_threshold);

    // If the microphone stem is active for most of the recording, this is
    // likely the local speaker bleeding into the system stem rather than a
    // true remote-only single speaker, but only when the two stems also move
    // together strongly. Mere mic-side noise should not relabel remote audio
    // as the local speaker.
    //
    // Shares stem_correlation_threshold with the primary collapse path.
    // Raising the threshold (e.g. to 1.0) disables both correlation-driven
    // collapses, which is what open-speaker-mic users need (issue #157).
    if active_voice_ratio >= 0.6 && correlated {
        segments[0].speaker = "SPEAKER_0".into();
    }
}

fn stem_dominant_ratios(
    voice_values: &[f32],
    system_values: &[f32],
    silence_threshold: f32,
) -> (f32, f32) {
    let mut active = 0usize;
    let mut voice_dominant = 0usize;
    let mut system_dominant = 0usize;

    for (voice_rms, system_rms) in voice_values.iter().zip(system_values.iter()) {
        let voice_active = *voice_rms > silence_threshold;
        let system_active = *system_rms > silence_threshold;
        if !voice_active && !system_active {
            continue;
        }

        active += 1;
        if voice_active && !system_active {
            voice_dominant += 1;
        } else if system_active && !voice_active {
            system_dominant += 1;
        } else if voice_rms >= system_rms {
            voice_dominant += 1;
        } else {
            system_dominant += 1;
        }
    }

    if active == 0 {
        return (0.0, 0.0);
    }

    (
        system_dominant as f32 / active as f32,
        voice_dominant as f32 / active as f32,
    )
}

fn active_ratio(values: &[f32], silence_threshold: f32) -> Option<f32> {
    if values.is_empty() {
        return None;
    }
    let active = values
        .iter()
        .filter(|&&rms| rms > silence_threshold)
        .count();
    Some(active as f32 / values.len() as f32)
}

fn observed_signal(values: &[f32]) -> ObservedSignal {
    let frames_captured = values.len();
    let max_rms = values.iter().copied().fold(0.0_f32, f32::max);
    let avg_rms = if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f32>() / values.len() as f32
    };

    ObservedSignal {
        frames_captured,
        max_rms,
        avg_rms,
    }
}

fn stem_degraded_capture_evidence(
    voice_values: &[f32],
    system_values: &[f32],
    silence_threshold: f32,
    system_dominant_ratio: f32,
) -> Option<DegradedCapture> {
    let system_signal = observed_signal(system_values);
    let system_active_ratio = active_ratio(system_values, silence_threshold);
    let failure_kind = if system_signal.max_rms <= STEM_PROBE_RMS_FLOOR {
        FailureKind::Silent
    } else if system_active_ratio.unwrap_or(0.0) < 0.02 || system_dominant_ratio < 0.02 {
        FailureKind::Sparse
    } else {
        return None;
    };

    Some(DegradedCapture {
        failure_kind,
        capture_backend: "cpal".into(),
        capture_source: CaptureSource::System,
        voice_active_ratio: active_ratio(voice_values, silence_threshold),
        system_active_ratio,
        observed_signal: system_signal,
        diagnostic_confidence: DiagnosticConfidence::Inferred,
    })
}

fn diarization_from_energy_windows(
    voice_energy: &[(f64, f32)],
    system_energy: &[(f64, f32)],
    window_secs: f64,
    stem_correlation_threshold: f32,
) -> Option<DiarizationResult> {
    // Energy threshold: below this RMS, the source is considered silent.
    // Typical speech RMS is 0.01-0.1; noise floor is <0.001.
    let silence_threshold = 0.005_f32;

    let voice_label = "SPEAKER_0";
    let call_label = "SPEAKER_1";
    let window_count = voice_energy.len().min(system_energy.len());

    let voice_values: Vec<f32> = voice_energy
        .iter()
        .take(window_count)
        .map(|(_, rms)| *rms)
        .collect();
    let system_values: Vec<f32> = system_energy
        .iter()
        .take(window_count)
        .map(|(_, rms)| *rms)
        .collect();
    let active_windows = voice_values
        .iter()
        .zip(system_values.iter())
        .filter(|(voice_rms, system_rms)| {
            **voice_rms > silence_threshold || **system_rms > silence_threshold
        })
        .count();
    let (system_dominant_ratio, voice_dominant_ratio) =
        stem_dominant_ratios(&voice_values, &system_values, silence_threshold);
    let degraded_capture = stem_degraded_capture_evidence(
        &voice_values,
        &system_values,
        silence_threshold,
        system_dominant_ratio,
    );
    let correlation = correlation_coefficient(&voice_values, &system_values);

    // When both stems move together for most windows, we're likely seeing the
    // same person bleeding into both sources (for example your own voice plus
    // system echo / self-monitor). Treat that as one human, not two speakers.
    //
    // This heuristic misfires for open-speaker mic setups where the mic
    // acoustically picks up multi-speaker system audio. Users hitting that
    // case can raise stem_correlation_threshold (config: diarization section)
    // to 1.0 or higher to disable the collapse.
    if active_windows >= 3 && correlation.is_some_and(|value| value >= stem_correlation_threshold) {
        let segments = collapse_to_single_speaker_segments(
            voice_energy,
            system_energy,
            window_secs,
            silence_threshold,
            voice_label,
        );
        if segments.is_empty() {
            return None;
        }

        tracing::info!(
            active_windows,
            correlation = correlation,
            threshold = stem_correlation_threshold,
            "stem energies strongly correlated — collapsing to one speaker"
        );

        return Some(DiarizationResult {
            segments,
            num_speakers: 1,
            system_dominant_ratio,
            voice_dominant_ratio,
            degraded_capture: degraded_capture.clone(),
            from_stems: true,
            source_aware: true,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        });
    }

    let mut segments: Vec<SpeakerSegment> = Vec::new();

    for i in 0..window_count {
        let (start, voice_rms) = voice_energy[i];
        let (_, system_rms) = system_energy[i];
        let end = start + window_secs;

        let voice_active = voice_rms > silence_threshold;
        let system_active = system_rms > silence_threshold;

        let speaker = if voice_active && !system_active {
            voice_label
        } else if system_active && !voice_active {
            call_label
        } else if voice_active && system_active {
            if voice_rms >= system_rms {
                voice_label
            } else {
                call_label
            }
        } else {
            continue;
        };

        merge_or_push_segment(&mut segments, speaker, start, end);
    }

    let num_speakers = segments
        .iter()
        .map(|s| s.speaker.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len();

    if num_speakers == 1 {
        maybe_relabel_single_call_speaker_to_voice(
            &mut segments,
            &voice_values,
            &system_values,
            silence_threshold,
            stem_correlation_threshold,
        );
    }

    if segments.is_empty() {
        None
    } else {
        let num_speakers = segments
            .iter()
            .map(|s| s.speaker.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len();
        Some(DiarizationResult {
            segments,
            num_speakers,
            system_dominant_ratio,
            voice_dominant_ratio,
            degraded_capture,
            from_stems: true,
            source_aware: true,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        })
    }
}

/// Speaker attribution from per-source audio stems (no ML diarization).
/// Compares energy levels between voice and system stems per time window,
/// assigning "SPEAKER_0" (you) or "SPEAKER_1" (remote) to each window.
pub fn diarize_from_stems(stems: &StemPaths, config: &Config) -> Option<DiarizationResult> {
    let stems = stems.clone();
    let config = config.clone();
    match run_bounded_diarization_worker(DIARIZATION_WORKER_DEADLINE, move |cancellation| {
        diarize_from_stems_inner(&stems, &config, &cancellation)
    }) {
        Ok(result) => result,
        Err(error) => {
            tracing::warn!(?error, "bounded stem diarization worker failed");
            None
        }
    }
}

fn diarize_from_stems_inner(
    stems: &StemPaths,
    config: &Config,
    cancellation: &DiarizationCancellation,
) -> Option<DiarizationResult> {
    let window_secs = 1.0; // 1-second energy windows

    let (voice_energy, system_energy) = match read_stem_energy_windows(
        stems,
        window_secs,
        cancellation,
    ) {
        Ok(energies) => energies,
        Err(error) => {
            tracing::warn!(error = %error, "failed to read source-aware stems, falling back to ML diarization");
            return None;
        }
    };

    let stem_correlation_threshold = config.diarization.stem_correlation_threshold;
    let Some(result) = diarization_from_energy_windows(
        voice_energy.as_slice(),
        system_energy.as_slice(),
        window_secs,
        stem_correlation_threshold,
    ) else {
        tracing::warn!("stem-based diarization produced no segments (all silent), falling back");
        return None;
    };

    tracing::info!(
        speakers = result.num_speakers,
        segments = result.segments.len(),
        voice_stem = %stems.voice.display(),
        system_stem = %stems.system.display(),
        "stem-based diarization complete"
    );

    Some(result)
}

fn resolve_diarization_engine(config: &Config) -> Option<&str> {
    match config.diarization.engine.as_str() {
        "none" => None,
        "auto" => {
            if models_installed(config) {
                tracing::info!("diarization models found — auto-enabling pyannote-rs");
                Some("pyannote-rs")
            } else {
                tracing::debug!(
                    "diarization models not found — skipping (run `minutes setup --diarization` to enable)"
                );
                None
            }
        }
        other => Some(other),
    }
}

fn run_diarization_engine(
    audio_path: &Path,
    config: &Config,
    resolved_engine: &str,
) -> Result<DiarizationResult, DiarizationUnavailable> {
    tracing::info!(
        engine = %resolved_engine,
        file = %crate::pipeline::private_audio_diagnostic_label(audio_path),
        "running diarization"
    );

    // Run diarization in a single leased worker. A timed-out ONNX call cannot
    // be forcibly cancelled safely, so its lease stays active until it really
    // exits; callers fail closed instead of accumulating detached workers.
    let source_path = audio_path.to_path_buf();
    #[allow(unused_variables)] // config_clone is used only when the diarize feature is enabled
    let config_clone = config.clone();
    let engine_owned = resolved_engine.to_string();
    let result = run_bounded_diarization_worker(DIARIZATION_WORKER_DEADLINE, move |cancellation| {
        run_diarization_engine_inner(&source_path, &config_clone, &engine_owned, &cancellation)
    });

    match result {
        Ok(Ok(result)) => {
            tracing::info!(
                speakers = result.num_speakers,
                segments = result.segments.len(),
                "diarization complete"
            );
            Ok(result)
        }
        Ok(Err(e)) => {
            tracing::error!(error = %e, "diarization failed, continuing without speaker labels");
            Err(DiarizationUnavailable::EngineFailed(e))
        }
        Err(DiarizationWorkerError::Busy) => {
            tracing::error!("diarization skipped because a previous worker is still active");
            Err(DiarizationUnavailable::WorkerBusy)
        }
        Err(DiarizationWorkerError::TimedOut) => {
            tracing::error!("diarization exceeded its bounded deadline; worker remains isolated");
            Err(DiarizationUnavailable::WorkerTimedOut)
        }
        Err(DiarizationWorkerError::Panicked) => {
            tracing::error!("diarization thread panicked");
            Err(DiarizationUnavailable::WorkerPanicked)
        }
    }
}

#[allow(unused_variables)] // config is consumed only by feature-gated native inference.
fn run_diarization_engine_inner(
    source_path: &Path,
    config: &Config,
    engine: &str,
    cancellation: &DiarizationCancellation,
) -> Result<DiarizationResult, String> {
    // Preprocessing belongs to the same lease and deadline as decode and
    // inference. Keep its private capability alive through the entire worker,
    // including after a caller-side timeout.
    let preprocessed = if engine == "pyannote" {
        Ok((source_path.to_path_buf(), None))
    } else {
        preprocess_audio(source_path, config, cancellation)
    };
    let (effective_path, _temp_file) =
        preprocessed.map_err(|error| format!("diarization preprocessing failed: {error}"))?;
    cancellation.check().map_err(|error| error.to_string())?;
    let result = match engine {
        #[cfg(feature = "diarize")]
        "pyannote-rs" => diarize_with_pyannote_rs(&effective_path, config, cancellation),
        #[cfg(not(feature = "diarize"))]
        "pyannote-rs" => {
            Err("pyannote-rs engine requires the 'diarize' feature. Rebuild with: cargo build --features diarize".into())
        }
        "pyannote" => diarize_with_pyannote(&effective_path, cancellation),
        other => Err(format!("unknown diarization engine: {other}").into()),
    };
    result.map_err(|error| error.to_string())
}

fn remap_diarization_labels(
    result: &DiarizationResult,
    starting_label: usize,
) -> DiarizationResult {
    let mut label_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut next_label = starting_label;

    let mut remap_label = |raw: &str| {
        label_map
            .entry(raw.to_string())
            .or_insert_with(|| {
                let label = format!("SPEAKER_{}", next_label);
                next_label += 1;
                label
            })
            .clone()
    };

    let segments = result
        .segments
        .iter()
        .map(|segment| SpeakerSegment {
            speaker: remap_label(&segment.speaker),
            start: segment.start,
            end: segment.end,
        })
        .collect();

    let mut embedding_keys: Vec<String> = result.speaker_embeddings.keys().cloned().collect();
    embedding_keys.sort();

    let mut speaker_embeddings = std::collections::HashMap::new();
    for raw_label in embedding_keys {
        let remapped_label = remap_label(&raw_label);
        if let Some(embedding) = result.speaker_embeddings.get(&raw_label) {
            speaker_embeddings.insert(remapped_label, embedding.clone());
        }
    }

    let mut speaker_embedding_segments = std::collections::HashMap::new();
    let mut evidence_keys: Vec<String> =
        result.speaker_embedding_segments.keys().cloned().collect();
    evidence_keys.sort();
    for raw_label in evidence_keys {
        let remapped_label = remap_label(&raw_label);
        if let Some(evidence) = result.speaker_embedding_segments.get(&raw_label) {
            speaker_embedding_segments.insert(remapped_label, evidence.clone());
        }
    }

    DiarizationResult {
        segments,
        num_speakers: label_map.len(),
        system_dominant_ratio: result.system_dominant_ratio,
        voice_dominant_ratio: result.voice_dominant_ratio,
        degraded_capture: result.degraded_capture.clone(),
        from_stems: result.from_stems,
        source_aware: result.source_aware,
        speaker_embeddings,
        speaker_embedding_segments,
    }
}

fn merge_remote_diarization_into_stem_result(
    stem_result: &DiarizationResult,
    remote_result: &DiarizationResult,
) -> DiarizationResult {
    let mut base_segments = stem_result.segments.clone();
    base_segments.sort_by(|a, b| {
        a.start
            .partial_cmp(&b.start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut remote_segments = remote_result.segments.clone();
    remote_segments.sort_by(|a, b| {
        a.start
            .partial_cmp(&b.start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut merged = Vec::new();
    let mut remote_cursor = 0usize;

    for segment in base_segments {
        if segment.speaker != "SPEAKER_1" {
            merge_or_push_segment(&mut merged, &segment.speaker, segment.start, segment.end);
            continue;
        }

        while remote_cursor < remote_segments.len()
            && remote_segments[remote_cursor].end <= segment.start
        {
            remote_cursor += 1;
        }

        let mut idx = remote_cursor;
        let mut cursor = segment.start;
        while idx < remote_segments.len() && remote_segments[idx].start < segment.end {
            let remote = &remote_segments[idx];
            let start = segment.start.max(remote.start).max(cursor);
            let end = segment.end.min(remote.end);
            if start > cursor {
                merge_or_push_segment(&mut merged, "SPEAKER_1", cursor, start);
            }
            if end > start {
                merge_or_push_segment(&mut merged, &remote.speaker, start, end);
                cursor = end;
            }
            idx += 1;
        }

        if cursor < segment.end {
            merge_or_push_segment(&mut merged, "SPEAKER_1", cursor, segment.end);
        }
    }

    let present_labels: std::collections::HashSet<String> = merged
        .iter()
        .map(|segment| segment.speaker.clone())
        .collect();
    let speaker_embeddings = remote_result
        .speaker_embeddings
        .iter()
        .filter(|(label, _)| present_labels.contains(*label))
        .map(|(label, embedding)| (label.clone(), embedding.clone()))
        .collect();
    let speaker_embedding_segments = remote_result
        .speaker_embedding_segments
        .iter()
        .filter(|(label, _)| present_labels.contains(*label))
        .map(|(label, evidence)| (label.clone(), evidence.clone()))
        .collect();

    DiarizationResult {
        num_speakers: present_labels.len(),
        segments: merged,
        system_dominant_ratio: stem_result.system_dominant_ratio,
        voice_dominant_ratio: stem_result.voice_dominant_ratio,
        degraded_capture: stem_result.degraded_capture.clone(),
        from_stems: false,
        source_aware: true,
        speaker_embeddings,
        speaker_embedding_segments,
    }
}

/// Speakers a diarization result actually attributes speech to.
///
/// Descriptive, not a safety gate: it reports what the diarizer found so the
/// attribution debug record can say how many people were in a stem. Diagnosing
/// issue #169 needed a code trace to establish that nothing anywhere reported
/// this, which is why it is recorded even when it changes no decision.
pub(crate) fn attributed_speaker_count(result: &DiarizationResult) -> usize {
    meaningful_speaker_count_excluding(result, &[])
}

fn meaningful_speaker_count_excluding(result: &DiarizationResult, ignored: &[&str]) -> usize {
    let mut speaker_durations: std::collections::HashMap<&str, f64> =
        std::collections::HashMap::new();
    for segment in &result.segments {
        if ignored.contains(&segment.speaker.as_str()) {
            continue;
        }

        let duration = (segment.end - segment.start).max(0.0);
        if duration > 0.0 {
            *speaker_durations
                .entry(segment.speaker.as_str())
                .or_insert(0.0) += duration;
        }
    }

    speaker_durations
        .values()
        .filter(|&&duration| duration >= 0.5)
        .count()
}

fn has_meaningful_remote_structure(result: &DiarizationResult) -> bool {
    meaningful_speaker_count_excluding(result, &["SPEAKER_0"]) >= 1
}

fn has_meaningful_system_stem_labels(result: &DiarizationResult) -> bool {
    meaningful_speaker_count_excluding(result, &["SPEAKER_0", "SPEAKER_1"]) >= 1
}

fn run_bounded_source_aware_attempt(
    audio_path: &Path,
    config: &Config,
    resolved_engine: Option<&str>,
) -> BoundedSourceAwareAttempt {
    let audio_path = audio_path.to_path_buf();
    let config = config.clone();
    let resolved_engine = resolved_engine.map(str::to_owned);
    match run_bounded_diarization_worker(DIARIZATION_WORKER_DEADLINE, move |cancellation| {
        match discover_stem_plan_with_cancellation(&audio_path, &cancellation) {
            Some(SourceAwareDiarizationPlan::FullStems(stems)) => {
                let result = diarize_from_source_aware_stems_inner(
                    &stems,
                    &config,
                    resolved_engine.as_deref(),
                    &cancellation,
                );
                BoundedSourceAwareAttempt::FullStems { stems, result }
            }
            Some(SourceAwareDiarizationPlan::SystemStemOnly(system_stem)) => {
                let result = resolved_engine.as_deref().and_then(|engine| {
                    run_diarization_engine_inner(
                        &system_stem,
                        &config,
                        engine,
                        &cancellation,
                    )
                    .map_err(|error| {
                        tracing::warn!(
                            error = %error,
                            system_stem = %system_stem.display(),
                            "system-stem-only diarization failed inside bounded source-aware worker"
                        );
                    })
                    .ok()
                });
                BoundedSourceAwareAttempt::SystemStemOnly {
                    system_stem,
                    result,
                }
            }
            Some(SourceAwareDiarizationPlan::SilentSystemStem(stems)) => {
                let observed_signal =
                    stem_probe_observed_signal_with_cancellation(&stems.system, &cancellation);
                BoundedSourceAwareAttempt::SilentSystemStem {
                    stems,
                    observed_signal,
                }
            }
            None => BoundedSourceAwareAttempt::NoPlan,
        }
    }) {
        Ok(attempt) => attempt,
        Err(error) => {
            tracing::warn!(?error, "bounded source-aware diarization worker failed");
            BoundedSourceAwareAttempt::NoPlan
        }
    }
}

fn diarize_from_source_aware_stems_inner(
    stems: &StemPaths,
    config: &Config,
    resolved_engine: Option<&str>,
    cancellation: &DiarizationCancellation,
) -> Option<DiarizationResult> {
    let window_secs = 1.0;
    let (voice_energy, system_energy) = match read_stem_energy_windows(
        stems,
        window_secs,
        cancellation,
    ) {
        Ok(energies) => energies,
        Err(error) => {
            tracing::warn!(error = %error, "failed to read source-aware stems, falling back to ML diarization");
            return None;
        }
    };

    let stem_result = diarization_from_energy_windows(
        voice_energy.as_slice(),
        system_energy.as_slice(),
        window_secs,
        config.diarization.stem_correlation_threshold,
    )?;
    let local_only_collapse = stem_result.num_speakers == 1
        && !stem_result.segments.is_empty()
        && stem_result
            .segments
            .iter()
            .all(|segment| segment.speaker == "SPEAKER_0");
    let non_collapsed_stem_result = diarization_from_energy_windows(
        voice_energy.as_slice(),
        system_energy.as_slice(),
        window_secs,
        2.0,
    );

    let Some(resolved_engine) = resolved_engine else {
        return Some(stem_result);
    };

    let remote_result =
        match run_diarization_engine_inner(&stems.system, config, resolved_engine, cancellation) {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    system_stem = %stems.system.display(),
                    "system-stem diarization failed, keeping stem-only attribution"
                );
                return Some(stem_result);
            }
        };

    let remapped_remote = remap_diarization_labels(&remote_result, 2);
    if !has_meaningful_remote_structure(&remapped_remote) {
        tracing::info!(
            remote_speakers = remapped_remote.num_speakers,
            "system-stem diarization did not find stable remote structure, keeping stem-only attribution"
        );
        return Some(stem_result);
    }

    let merge_base = if local_only_collapse {
        non_collapsed_stem_result.as_ref().unwrap_or(&stem_result)
    } else {
        &stem_result
    };
    let merged = merge_remote_diarization_into_stem_result(merge_base, &remapped_remote);

    if !has_meaningful_system_stem_labels(&merged) {
        tracing::info!(
            stem_speakers = stem_result.num_speakers,
            merged_speakers = merged.num_speakers,
            "system-stem diarization did not contribute stable remote speaker labels, keeping stem-only attribution"
        );
        return Some(stem_result);
    }

    tracing::info!(
        stem_speakers = stem_result.num_speakers,
        merged_speakers = merged.num_speakers,
        "hybrid source-aware diarization complete"
    );

    Some(merged)
}

#[cfg(test)]
fn diarize_system_stem_with_full_audio_fallback(
    system_stem: &Path,
    audio_path: &Path,
    config: &Config,
    resolved_engine: &str,
    mut run_engine: impl FnMut(&Path, &Config, &str) -> Option<DiarizationResult>,
) -> Option<DiarizationResult> {
    if let Some(result) = run_engine(system_stem, config, resolved_engine) {
        return Some(result);
    }

    // Single-stem native-call recovery deliberately passes the survivor as
    // both paths. Retrying the same PCM is pointless, and—more importantly—
    // callers must never substitute the known-broken dual-track `.mov` after
    // recovery selected a safe stem (#463).
    if system_stem == audio_path {
        tracing::warn!(
            system_stem = %crate::pipeline::private_audio_diagnostic_label(system_stem),
            "system-stem-only diarization failed; keeping the transcript unlabeled"
        );
        return None;
    }

    tracing::warn!(
        system_stem = %crate::pipeline::private_audio_diagnostic_label(system_stem),
        audio = %crate::pipeline::private_audio_diagnostic_label(audio_path),
        "system-stem-only diarization failed, falling back to full-audio ML diarization"
    );
    run_engine(audio_path, config, resolved_engine)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct RemoteSpeechRun {
    start_secs: f32,
    end_secs: f32,
}

impl RemoteSpeechRun {
    fn duration_secs(self) -> f32 {
        (self.end_secs - self.start_secs).max(0.0)
    }
}

fn system_dominant_runs(segments: &[SpeakerSegment]) -> Vec<RemoteSpeechRun> {
    let mut sorted = segments.to_vec();
    sorted.sort_by(|a, b| {
        a.start
            .partial_cmp(&b.start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut runs: Vec<RemoteSpeechRun> = Vec::new();
    for segment in sorted {
        if segment.speaker == "SPEAKER_0" || segment.end <= segment.start {
            continue;
        }

        let start_secs = segment.start as f32;
        let end_secs = segment.end as f32;
        if let Some(last) = runs.last_mut() {
            if start_secs <= last.end_secs + 0.25 {
                last.end_secs = last.end_secs.max(end_secs);
                continue;
            }
        }
        runs.push(RemoteSpeechRun {
            start_secs,
            end_secs,
        });
    }

    runs
}

fn run_overlaps_any_window(run: RemoteSpeechRun, windows: &[TranscriptWindow]) -> bool {
    windows.iter().any(|window| {
        window.end_secs > run.start_secs - 1.0 && window.start_secs < run.end_secs + 1.0
    })
}

pub(crate) fn has_sustained_remote_speech(
    result: &DiarizationResult,
    transcript_windows: Option<&[TranscriptWindow]>,
) -> bool {
    let Some(windows) = transcript_windows else {
        return false;
    };
    if windows.is_empty() {
        return false;
    }

    let speech_runs: Vec<_> = system_dominant_runs(&result.segments)
        .into_iter()
        .filter(|run| run_overlaps_any_window(*run, windows))
        .collect();
    let long_runs = speech_runs
        .iter()
        .filter(|run| run.duration_secs() >= 1.5)
        .count();
    let total_secs: f32 = speech_runs.iter().map(|run| run.duration_secs()).sum();

    long_runs >= 3 || total_secs >= 30.0
}

fn fallback_degraded_capture_from_result(result: &DiarizationResult) -> DegradedCapture {
    DegradedCapture {
        failure_kind: if result.system_dominant_ratio <= 0.001 {
            FailureKind::Silent
        } else {
            FailureKind::Sparse
        },
        capture_backend: "cpal".into(),
        capture_source: CaptureSource::System,
        voice_active_ratio: Some(result.voice_dominant_ratio),
        system_active_ratio: Some(result.system_dominant_ratio),
        observed_signal: ObservedSignal {
            frames_captured: result.segments.len(),
            max_rms: 0.0,
            avg_rms: 0.0,
        },
        diagnostic_confidence: DiagnosticConfidence::Inferred,
    }
}

fn dominant_ratio_degraded(result: &DiarizationResult) -> bool {
    result.from_stems
        && result.system_dominant_ratio < 0.10
        && result.voice_dominant_ratio > result.system_dominant_ratio
}

#[cfg(test)]
fn silent_system_stem_degraded_capture(system_stem: &Path) -> DegradedCapture {
    silent_system_stem_degraded_capture_from_signal(stem_probe_observed_signal(system_stem))
}

fn silent_system_stem_degraded_capture_from_signal(
    observed_signal: ObservedSignal,
) -> DegradedCapture {
    DegradedCapture {
        failure_kind: FailureKind::Silent,
        capture_backend: "cpal".into(),
        capture_source: CaptureSource::System,
        voice_active_ratio: Some(1.0),
        system_active_ratio: Some(0.0),
        observed_signal,
        diagnostic_confidence: DiagnosticConfidence::Inferred,
    }
}

fn degraded_capture_for_silent_system_stem(
    audio_path: &Path,
    observed_signal: ObservedSignal,
    ctx: DiarizationContext<'_>,
) -> Option<DegradedCapture> {
    if ctx.purpose != DiarizationPurpose::PrimaryMeeting {
        return None;
    }

    // If the duration probe fails, behave conservatively in the guard path:
    // primary source-aware diarization that cannot prove it is short is treated
    // as long enough for the degraded-capture guard.
    let duration_secs = audio_duration_secs(audio_path).unwrap_or(f64::INFINITY);
    if duration_secs <= PRIMARY_DEGRADED_MIN_DURATION_SECS {
        return None;
    }

    Some(silent_system_stem_degraded_capture_from_signal(
        observed_signal,
    ))
}

fn degraded_capture_for_primary_result(
    audio_path: &Path,
    result: &DiarizationResult,
    ctx: DiarizationContext<'_>,
) -> Option<DegradedCapture> {
    if ctx.purpose != DiarizationPurpose::PrimaryMeeting || !result.source_aware {
        return None;
    }

    let degraded_reason = result.degraded_capture.clone().or_else(|| {
        dominant_ratio_degraded(result).then(|| fallback_degraded_capture_from_result(result))
    })?;

    // If the duration probe fails, behave conservatively in the guard path:
    // primary source-aware diarization that cannot prove it is short is treated
    // as long enough for the degraded-capture guard.
    let duration_secs = audio_duration_secs(audio_path).unwrap_or(f64::INFINITY);
    if duration_secs <= PRIMARY_DEGRADED_MIN_DURATION_SECS {
        return None;
    }

    if has_sustained_remote_speech(result, ctx.transcript_windows) {
        return None;
    }

    Some(degraded_reason)
}

fn should_attempt_degraded_ml_fallback(audio_path: &Path, ctx: DiarizationContext<'_>) -> bool {
    if ctx.purpose != DiarizationPurpose::PrimaryMeeting {
        return false;
    }

    // If the duration probe fails, stay conservative: this path only runs
    // after the primary degraded-capture guard already decided the source-aware
    // result is unsafe, so unknown duration should not block recovery.
    let duration_secs = audio_duration_secs(audio_path).unwrap_or(f64::INFINITY);
    duration_secs > DEGRADED_ML_FALLBACK_MIN_DURATION_SECS
}

fn degraded_voice_stem_ml_fallback_with_runner(
    audio_path: &Path,
    voice_stem: &Path,
    config: &Config,
    resolved_engine: Option<&str>,
    reason: &DegradedCapture,
    ctx: DiarizationContext<'_>,
    mut run_engine: impl FnMut(&Path, &Config, &str) -> Option<DiarizationResult>,
) -> Option<DiarizationResult> {
    let resolved_engine = resolved_engine?;
    if !should_attempt_degraded_ml_fallback(audio_path, ctx) {
        return None;
    }

    let mut result = run_engine(voice_stem, config, resolved_engine)?;
    if result.num_speakers < 2 {
        tracing::warn!(
            failure_kind = ?reason.failure_kind,
            voice_stem = %voice_stem.display(),
            speakers = result.num_speakers,
            segments = result.segments.len(),
            "source-aware diarization degraded; voice-stem ML fallback did not recover multiple speakers"
        );
        return None;
    }

    result.degraded_capture = Some(reason.clone());
    result.from_stems = false;
    result.source_aware = false;

    tracing::warn!(
        failure_kind = ?reason.failure_kind,
        voice_stem = %voice_stem.display(),
        speakers = result.num_speakers,
        segments = result.segments.len(),
        "source-aware diarization degraded; recovered with low-confidence voice-stem ML diarization"
    );

    Some(result)
}

fn degraded_voice_stem_ml_fallback(
    audio_path: &Path,
    voice_stem: &Path,
    config: &Config,
    resolved_engine: Option<&str>,
    reason: &DegradedCapture,
    ctx: DiarizationContext<'_>,
) -> Option<DiarizationResult> {
    degraded_voice_stem_ml_fallback_with_runner(
        audio_path,
        voice_stem,
        config,
        resolved_engine,
        reason,
        ctx,
        // This fallback only needs "did it work"; the reason is reported by
        // the caller that owns the outcome, so adapt rather than widen the
        // runner bound (and its tests) to carry an error it discards.
        |path, config, engine| run_diarization_engine(path, config, engine).ok(),
    )
}

/// Run speaker diarization on an audio file.
/// Returns None if diarization is disabled or models are not available.
///
/// When per-source stems are available alongside the audio file,
/// prefers source-aware attribution and, when available, uses ML diarization
/// on the system stem to split remote participants without overriding local
/// voice-stem ownership.
///
/// Engine options:
/// - `"auto"` (default): use pyannote-rs if models are downloaded, otherwise skip
/// - `"pyannote-rs"`: native Rust diarization (requires `minutes setup --diarization`)
/// - `"pyannote"`: legacy Python subprocess (requires `pip install pyannote.audio`)
/// - `"none"`: explicitly disabled
pub fn diarize_with_context(
    audio_path: &Path,
    config: &Config,
    ctx: DiarizationContext<'_>,
) -> DiarizationOutcome {
    if crate::pipeline::is_reserved_private_audio_path(audio_path) {
        tracing::warn!("private audio token rejected by ordinary diarization entry point");
        return DiarizationOutcome::NotConfigured {
            reason: DiarizationUnavailable::CapabilityRejected,
        };
    }
    let engine = &config.diarization.engine;

    if engine == "none" {
        return DiarizationOutcome::NotConfigured {
            reason: DiarizationUnavailable::Disabled,
        };
    }

    let resolved_engine = resolve_diarization_engine(config);

    // Stem discovery, complete streaming RMS analysis, and optional system-stem
    // inference share one lease and deadline. No attacker-sized decode happens
    // before the bounded worker is active.
    match run_bounded_source_aware_attempt(audio_path, config, resolved_engine) {
        BoundedSourceAwareAttempt::FullStems { stems, result } => {
            if let Some(result) = result {
                if let Some(reason) = degraded_capture_for_primary_result(audio_path, &result, ctx)
                {
                    if let Some(recovered) = degraded_voice_stem_ml_fallback(
                        audio_path,
                        &stems.voice,
                        config,
                        resolved_engine,
                        &reason,
                        ctx,
                    ) {
                        return DiarizationOutcome::Result(recovered);
                    }
                    tracing::warn!(
                        failure_kind = ?reason.failure_kind,
                        system_dominant_ratio = result.system_dominant_ratio,
                        voice_dominant_ratio = result.voice_dominant_ratio,
                        "source-aware diarization degraded; leaving primary transcript unlabeled"
                    );
                    return DiarizationOutcome::Skipped { reason };
                }
                return DiarizationOutcome::Result(result);
            }
            if let Some(resolved_engine) = resolved_engine {
                tracing::warn!(
                    system_stem = %stems.system.display(),
                    "source-aware stem diarization failed, falling back to system-stem ML diarization"
                );
                if let Ok(result) = run_diarization_engine(&stems.system, config, resolved_engine) {
                    return DiarizationOutcome::Result(result);
                }
            }
            // Stem attribution failed, fall through to full-audio ML diarization.
            tracing::warn!("source-aware stem diarization failed, falling back to ML engine");
        }
        BoundedSourceAwareAttempt::SystemStemOnly {
            system_stem,
            result,
        } => {
            if let Some(result) = result {
                return DiarizationOutcome::Result(result);
            }
            if let Some(resolved_engine) = resolved_engine {
                if system_stem == audio_path {
                    tracing::warn!(
                        system_stem = %crate::pipeline::private_audio_diagnostic_label(&system_stem),
                        "system-stem-only diarization failed; keeping the transcript unlabeled"
                    );
                    return DiarizationOutcome::NotConfigured {
                        reason: DiarizationUnavailable::SystemStemOnlyFailed,
                    };
                }
                tracing::warn!(
                    system_stem = %crate::pipeline::private_audio_diagnostic_label(&system_stem),
                    audio = %crate::pipeline::private_audio_diagnostic_label(audio_path),
                    "system-stem-only diarization failed, falling back to full-audio ML diarization"
                );
                return match run_diarization_engine(audio_path, config, resolved_engine) {
                    Ok(result) => DiarizationOutcome::Result(result),
                    Err(reason) => DiarizationOutcome::NotConfigured { reason },
                };
            }
        }
        BoundedSourceAwareAttempt::SilentSystemStem {
            stems,
            observed_signal,
        } => {
            if let Some(reason) =
                degraded_capture_for_silent_system_stem(audio_path, observed_signal, ctx)
            {
                if let Some(recovered) = degraded_voice_stem_ml_fallback(
                    audio_path,
                    &stems.voice,
                    config,
                    resolved_engine,
                    &reason,
                    ctx,
                ) {
                    return DiarizationOutcome::Result(recovered);
                }
                tracing::warn!(
                    failure_kind = ?reason.failure_kind,
                    voice = %stems.voice.display(),
                    system = %stems.system.display(),
                    "system stem is silent; leaving primary transcript unlabeled"
                );
                return DiarizationOutcome::Skipped { reason };
            }
            tracing::warn!(
                voice = %stems.voice.display(),
                system = %stems.system.display(),
                "system stem is silent outside primary guard; skipping source-aware diarization"
            );
        }
        BoundedSourceAwareAttempt::NoPlan => {}
    }

    let Some(resolved_engine) = resolved_engine else {
        return DiarizationOutcome::NotConfigured {
            reason: DiarizationUnavailable::EngineUnresolved,
        };
    };
    match run_diarization_engine(audio_path, config, resolved_engine) {
        Ok(result) => DiarizationOutcome::Result(result),
        Err(reason) => DiarizationOutcome::NotConfigured { reason },
    }
}

/// Diarize an exact proof/descriptor-bound audio capability without looking
/// for sibling stems in the descriptor-path namespace. The live capability is
/// reverified here and supplies its own opaque processing token; callers
/// cannot assert proof-bound authority by passing an arbitrary pathname.
pub(crate) fn diarize_proof_bound_audio(
    input: &crate::pipeline::AuthorizedProcessAudioInput,
    config: &Config,
    _ctx: DiarizationContext<'_>,
) -> DiarizationOutcome {
    if let Err(error) = input.verify_pipeline_binding() {
        tracing::warn!(error = %error, "authorized diarization capability failed revalidation");
        return DiarizationOutcome::NotConfigured {
            reason: DiarizationUnavailable::CapabilityRejected,
        };
    }
    if config.diarization.engine == "none" {
        return DiarizationOutcome::NotConfigured {
            reason: DiarizationUnavailable::Disabled,
        };
    }
    let Some(resolved_engine) = resolve_diarization_engine(config) else {
        return DiarizationOutcome::NotConfigured {
            reason: DiarizationUnavailable::EngineUnresolved,
        };
    };
    match run_diarization_engine(input.processing_path(), config, resolved_engine) {
        Ok(result) => DiarizationOutcome::Result(result),
        Err(reason) => DiarizationOutcome::NotConfigured { reason },
    }
}

pub fn diarize(audio_path: &Path, config: &Config) -> Option<DiarizationResult> {
    match diarize_with_context(
        audio_path,
        config,
        DiarizationContext {
            purpose: DiarizationPurpose::Auxiliary,
            transcript_windows: None,
        },
    ) {
        DiarizationOutcome::Result(result) => Some(result),
        DiarizationOutcome::Skipped { .. } | DiarizationOutcome::NotConfigured { .. } => None,
    }
}

/// Apply diarization results to a transcript.
/// A speaker-attributed transcript segment produced by word- or interval-level
/// diarization alignment (#1413).
#[derive(Debug, Clone, PartialEq)]
pub struct AttributedSegment {
    /// Segment start in seconds.
    pub start: f64,
    /// Segment end in seconds.
    pub end: f64,
    /// Segment text without timestamp or speaker prefixes.
    pub text: String,
    /// Resolved speaker label, `"UNKNOWN"` on explicit abstention, or `None`
    /// when no diarization turn covered the interval.
    pub speaker: Option<String>,
}

fn format_timestamp_secs(secs: f64) -> String {
    let whole = secs.max(0.0).floor() as u64;
    format!("{}:{:02}", whole / 60, whole % 60)
}

/// Find the speaker observation for a single word span `[start, end]` against
/// exclusive (overlap-abstaining) diarization segments (#1413).
///
/// Returns `Some("UNKNOWN")` when the word primarily overlaps a multi-voice
/// interval or ties between speakers; returns `None` when no turn covers the
/// word within gap tolerance.
fn word_speaker_observation<'a>(
    start: f64,
    end: f64,
    exclusive_segments: &'a [SpeakerSegment],
    from_stems: bool,
) -> Option<&'a str> {
    if !start.is_finite() || !end.is_finite() || start < 0.0 {
        return None;
    }
    let clean_end = end.max(start);

    if clean_end > start {
        let mut overlaps: std::collections::BTreeMap<&'a str, f64> =
            std::collections::BTreeMap::new();
        let idx = exclusive_segments.partition_point(|seg| seg.end <= start);
        for seg in &exclusive_segments[idx..] {
            if seg.start >= clean_end {
                break;
            }
            let overlap = (seg.end.min(clean_end) - seg.start.max(start)).max(0.0);
            if overlap > 0.0 {
                *overlaps.entry(seg.speaker.as_str()).or_insert(0.0) += overlap;
            }
        }
        if !overlaps.is_empty() {
            let mut best_label: Option<&'a str> = None;
            let mut best_dur = 0.0_f64;
            let mut tied = false;
            for (label, dur) in overlaps {
                if dur > best_dur + 1e-9 {
                    best_dur = dur;
                    best_label = Some(label);
                    tied = false;
                } else if (dur - best_dur).abs() <= 1e-9 {
                    tied = true;
                }
            }
            if tied {
                return Some("UNKNOWN");
            }
            if let Some(label) = best_label {
                return Some(label);
            }
        }
    }

    // Zero-duration word or small inter-turn gap: check midpoint with the same
    // conservative gap tolerance as line-level attribution.
    let mid = start + (clean_end - start) * 0.5;
    speaker_observation(mid, exclusive_segments, from_stems)
}

struct WordRun {
    start: f64,
    end: f64,
    speaker: Option<String>,
    text: String,
}

struct TimedWordRun<'a> {
    speaker: Option<String>,
    words: Vec<&'a crate::word_timing::WordTiming>,
}

impl TimedWordRun<'_> {
    fn is_attributed_speaker(&self) -> bool {
        self.speaker.as_deref().is_some_and(|s| s != "UNKNOWN")
    }

    fn into_word_run(self) -> WordRun {
        let start = self.words.first().map(|w| w.start.max(0.0)).unwrap_or(0.0);
        let end = self
            .words
            .iter()
            .fold(start, |acc, w| acc.max(w.end.max(w.start.max(0.0))));
        let text = self
            .words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        WordRun {
            start,
            end,
            speaker: self.speaker,
            text,
        }
    }
}

fn ends_sentence(word: &str) -> bool {
    let trimmed = word.trim_end_matches(['"', '\'', ')', ']', '”', '’']);
    trimmed.ends_with(['.', '?', '!'])
}

fn starts_lowercase_word(word: &str) -> bool {
    word.trim_start_matches(['"', '\'', '(', '[', '“', '‘'])
        .chars()
        .next()
        .is_some_and(char::is_lowercase)
}

/// Smooth 1-word unpunctuated boundary bleed inside a single ASR segment.
///
/// Pyannote turn boundaries have ~100–250ms onset/offset lag relative to ASR
/// word timestamps. That shows up in two ways:
/// 1. At segment outer edges (typical for shorter Whisper segments), a single
///    unpunctuated leading/trailing word (`"I"`, `"Will"`) overlaps the prior
///    or next speaker's tail.
/// 2. At interior turn boundaries inside longer multi-turn windows (typical for
///    Parakeet/Sherpa VAD segments), pyannote's lag leaves the first word of a
///    new sentence hanging after the previous speaker's period/question mark
///    (`"... before 5. Will"` / `"do. Talk morning."`), where the next run
///    clearly continues mid-sentence with a lowercase word.
///
/// Real 1-word speaker turns with sentence punctuation (`"Yes."`, `"No!"`) and
/// explicit overlap abstentions (`"UNKNOWN"`) are preserved untouched.
fn smooth_segment_boundary_runs<'a>(mut runs: Vec<TimedWordRun<'a>>) -> Vec<WordRun> {
    if runs.len() < 2 {
        return runs.into_iter().map(TimedWordRun::into_word_run).collect();
    }

    // 1. Interior sentence-boundary lag: if run[i] finished a sentence and has
    //    one trailing unpunctuated word while run[i+1] (a different attributed
    //    speaker) starts with a lowercase continuation, shift that word forward.
    for i in 0..runs.len().saturating_sub(1) {
        let should_shift = {
            let cur = &runs[i];
            let next = &runs[i + 1];
            cur.is_attributed_speaker()
                && next.is_attributed_speaker()
                && cur.speaker != next.speaker
                && cur.words.len() >= 2
                && !next.words.is_empty()
                && ends_sentence(&cur.words[cur.words.len() - 2].text)
                && !ends_sentence(&cur.words[cur.words.len() - 1].text)
                && starts_lowercase_word(&next.words[0].text)
        };
        if should_shift {
            let moved = runs[i].words.pop().expect("len >= 2");
            runs[i + 1].words.insert(0, moved);
        }
    }

    // 2. Leading 1-word unpunctuated boundary bleed -> merge into following attributed run.
    let leading_is_bleed = {
        let first = &runs[0];
        let second = &runs[1];
        first.words.len() == 1
            && !ends_sentence(&first.words[0].text)
            && first.speaker.as_deref() != Some("UNKNOWN")
            && second.words.len() >= 2
            && second.is_attributed_speaker()
    };
    if leading_is_bleed {
        let first = runs.remove(0);
        let mut combined = first.words;
        combined.extend(runs[0].words.iter().copied());
        runs[0].words = combined;
    }

    // 3. Trailing 1-word unpunctuated boundary bleed -> merge into preceding attributed run
    //    (only when the preceding run hasn't already ended a sentence).
    if runs.len() >= 2 {
        let last_idx = runs.len() - 1;
        let trailing_is_bleed = {
            let prev = &runs[last_idx - 1];
            let last = &runs[last_idx];
            last.words.len() == 1
                && !ends_sentence(&last.words[0].text)
                && prev.words.last().is_some_and(|w| !ends_sentence(&w.text))
                && last.speaker.as_deref() != Some("UNKNOWN")
                && prev.words.len() >= 2
                && prev.is_attributed_speaker()
        };
        if trailing_is_bleed {
            let last = runs.pop().expect("len >= 2");
            let prev = runs.last_mut().expect("len >= 1");
            prev.words.extend(last.words);
        }
    }

    runs.into_iter().map(TimedWordRun::into_word_run).collect()
}

/// Group consecutive words with identical speaker observations into runs.
/// Returns `None` if `seg.words` is empty or fails the exact-rejoin check so
/// callers fall back cleanly without ever altering transcript text (#1413).
fn split_segment_by_word_speakers(
    seg: &crate::transcribe::TranscriptSegment,
    expected_text: &str,
    exclusive_segments: &[SpeakerSegment],
    from_stems: bool,
) -> Option<Vec<WordRun>> {
    if seg.words.is_empty()
        || !crate::word_timing::words_match_text(&seg.words, expected_text.trim())
    {
        return None;
    }

    let mut runs: Vec<TimedWordRun<'_>> = Vec::new();
    for word in &seg.words {
        let obs = word_speaker_observation(word.start, word.end, exclusive_segments, from_stems)
            .map(ToString::to_string);
        if let Some(last) = runs.last_mut() {
            if last.speaker == obs {
                last.words.push(word);
                continue;
            }
        }
        runs.push(TimedWordRun {
            speaker: obs,
            words: vec![word],
        });
    }

    Some(smooth_segment_boundary_runs(runs))
}

/// Attribute an ASR interval only when every intersecting raw observation agrees.
fn interval_speaker_conservative(
    start: f64,
    end: f64,
    segments: &[SpeakerSegment],
) -> Option<&str> {
    if !start.is_finite() || !end.is_finite() || start < 0.0 || start >= end {
        return None;
    }
    let mut speaker = None;
    for segment in segments.iter().filter(|segment| {
        segment.start.is_finite()
            && segment.end.is_finite()
            && segment.start >= 0.0
            && segment.start < segment.end
            && segment.start < end
            && segment.end > start
    }) {
        match speaker {
            Some(previous) if previous != segment.speaker.as_str() => return Some("UNKNOWN"),
            None => speaker = Some(segment.speaker.as_str()),
            _ => {}
        }
    }
    speaker
}

/// Attribute [`crate::transcribe::TranscriptSegment`]s for `minutes transcribe --diarize`,
/// splitting segments at mid-segment speaker changes when trustworthy word
/// timings are present (#1413).
pub fn attribute_transcript_segments(
    segments: &[crate::transcribe::TranscriptSegment],
    result: &DiarizationResult,
) -> Vec<AttributedSegment> {
    let exclusive = exclusive_transcript_segments(&result.segments);
    let mut out = Vec::with_capacity(segments.len());

    for seg in segments {
        if let Some(runs) =
            split_segment_by_word_speakers(seg, &seg.text, &exclusive, result.from_stems)
        {
            if runs.len() == 1 {
                out.push(AttributedSegment {
                    start: seg.start,
                    end: seg.end,
                    text: seg.text.clone(),
                    speaker: runs[0].speaker.clone(),
                });
            } else {
                for run in runs {
                    out.push(AttributedSegment {
                        start: run.start,
                        end: run.end,
                        text: run.text,
                        speaker: run.speaker,
                    });
                }
            }
            continue;
        }

        let speaker =
            interval_speaker_conservative(seg.start, seg.end, &result.segments).map(str::to_owned);
        out.push(AttributedSegment {
            start: seg.start,
            end: seg.end,
            text: seg.text.clone(),
            speaker,
        });
    }

    out
}

/// Apply diarization results to a transcript.
/// Replaces timestamp-only lines with speaker-labeled lines.
/// Segments are sorted by start time before matching.
pub fn apply_speakers(transcript: &str, result: &DiarizationResult) -> String {
    apply_speakers_with_segments(transcript, &[], result)
}

/// Apply diarization results to a transcript, using per-word timings from
/// `transcript_segments` to attribute words and split lines at mid-segment
/// speaker changes whenever the word tokens match the line text exactly (#1413).
pub fn apply_speakers_with_segments(
    transcript: &str,
    transcript_segments: &[crate::transcribe::TranscriptSegment],
    result: &DiarizationResult,
) -> String {
    // Preserve overlap in the diarization result. A transcript timestamp alone
    // cannot tell which of two simultaneous voices supplied its words, so use
    // an exclusive view that abstains in those intervals.
    let sorted_segments = exclusive_transcript_segments(&result.segments);

    // Index available word-timed segments by (formatted timestamp, trimmed text)
    // in document order so each matching segment is consumed at most once.
    let mut segment_queues: std::collections::HashMap<
        (String, String),
        std::collections::VecDeque<usize>,
    > = std::collections::HashMap::new();
    for (idx, seg) in transcript_segments.iter().enumerate() {
        if !seg.words.is_empty() {
            let key = (
                format_timestamp_secs(seg.start),
                seg.text.trim().to_string(),
            );
            segment_queues.entry(key).or_default().push_back(idx);
        }
    }

    enum OutputLine {
        Attributed {
            speaker: String,
            ts_str: String,
            text: String,
            preserve_unknown: bool,
        },
        Raw(String),
    }

    let mut lines: Vec<OutputLine> = Vec::new();
    let mut unknown_count = 0usize;
    let mut matched_count = 0usize;

    for line in transcript.lines() {
        // Parse timestamp from lines like "[0:00] text"
        if let Some(rest) = line.strip_prefix('[') {
            if let Some(bracket_end) = rest.find(']') {
                let ts_str = &rest[..bracket_end];
                let text = rest[bracket_end + 1..].trim();

                if let Some(secs) = parse_timestamp(ts_str) {
                    let seg_idx = segment_queues
                        .get_mut(&(ts_str.to_string(), text.to_string()))
                        .and_then(|q| q.pop_front());
                    if let Some(idx) = seg_idx {
                        if let Some(runs) = split_segment_by_word_speakers(
                            &transcript_segments[idx],
                            text,
                            &sorted_segments,
                            result.from_stems,
                        ) {
                            let single_run = runs.len() == 1;
                            for run in runs {
                                let preserve_unknown = run.speaker.as_deref() == Some("UNKNOWN");
                                let speaker = run.speaker.unwrap_or_else(|| "UNKNOWN".to_string());
                                if speaker == "UNKNOWN" {
                                    unknown_count += 1;
                                } else {
                                    matched_count += 1;
                                }
                                lines.push(OutputLine::Attributed {
                                    speaker,
                                    ts_str: if single_run {
                                        ts_str.to_string()
                                    } else {
                                        format_timestamp_secs(run.start)
                                    },
                                    text: if single_run {
                                        text.to_string()
                                    } else {
                                        run.text
                                    },
                                    preserve_unknown,
                                });
                            }
                            continue;
                        }
                    }

                    let speaker =
                        find_speaker(secs, &sorted_segments, result.from_stems).to_string();
                    let preserve_unknown = speaker == "UNKNOWN"
                        && speaker_observation(secs, &sorted_segments, result.from_stems).is_some();
                    if speaker == "UNKNOWN" {
                        unknown_count += 1;
                    } else {
                        matched_count += 1;
                    }
                    lines.push(OutputLine::Attributed {
                        speaker,
                        ts_str: ts_str.to_string(),
                        text: text.to_string(),
                        preserve_unknown,
                    });
                    continue;
                }
            }
        }
        lines.push(OutputLine::Raw(line.to_string()));
    }

    let dominant_speaker = dominant_speaker_label(&sorted_segments);

    // Hypothesis: Whisper often starts transcribing at t=0 while diarization
    // detects voice activity slightly later (VAD onset latency, mic warmup, or
    // leading silence). The first transcript segment therefore lands before the
    // first diarization segment, outside the 0.5s gap tolerance, and gets
    // labeled UNKNOWN. Since the opening words almost certainly belong to
    // whoever is about to speak, we inherit the speaker from the next
    // attributed segment rather than leaving it unresolved.
    let first_attr = lines
        .iter()
        .position(|l| matches!(l, OutputLine::Attributed { .. }));
    if let Some(first_idx) = first_attr {
        let is_unknown = matches!(&lines[first_idx], OutputLine::Attributed { speaker, preserve_unknown: false, .. } if speaker == "UNKNOWN");
        if is_unknown {
            let next_speaker = lines[first_idx + 1..].iter().find_map(|l| match l {
                OutputLine::Attributed { speaker, .. } if speaker != "UNKNOWN" => {
                    Some(speaker.clone())
                }
                _ => None,
            });
            if let Some(resolved) = next_speaker {
                if let OutputLine::Attributed { speaker, .. } = &mut lines[first_idx] {
                    *speaker = resolved;
                    unknown_count = unknown_count.saturating_sub(1);
                    matched_count += 1;
                }
            }
        }
    }

    // If every attributed line is still UNKNOWN but the diarization result has
    // one clearly dominant speaker, prefer that speaker over leaving the whole
    // clip unresolved. This is especially useful for short native-call clips
    // where the first transcript line starts before the first diarization
    // segment, but one speaker still dominates the clip overall.
    let all_unknown = !lines.is_empty()
        && lines.iter().all(|line| match line {
            OutputLine::Attributed { speaker, .. } => speaker == "UNKNOWN",
            OutputLine::Raw(_) => true,
        });
    if all_unknown {
        if let Some(dominant) = dominant_speaker {
            for line in &mut lines {
                if let OutputLine::Attributed {
                    speaker,
                    preserve_unknown,
                    ..
                } = line
                {
                    if speaker == "UNKNOWN" && !*preserve_unknown {
                        *speaker = dominant.clone();
                        unknown_count = unknown_count.saturating_sub(1);
                        matched_count += 1;
                    }
                }
            }
        }
    }

    let mut output = String::new();
    for line in &lines {
        match line {
            OutputLine::Attributed {
                speaker,
                ts_str,
                text,
                ..
            } => {
                output.push_str(&format!("[{} {}] {}\n", speaker, ts_str, text));
            }
            OutputLine::Raw(raw) => {
                output.push_str(raw);
                output.push('\n');
            }
        }
    }

    if unknown_count > 0 {
        tracing::warn!(
            unknown = unknown_count,
            matched = matched_count,
            "speaker attribution results — high unknown count may indicate timestamp/segment mismatch"
        );
    }

    output
}

fn dominant_speaker_label(segments: &[SpeakerSegment]) -> Option<String> {
    let mut durations: std::collections::HashMap<&str, f64> = std::collections::HashMap::new();
    for seg in segments {
        let dur = (seg.end - seg.start).max(0.0);
        *durations.entry(seg.speaker.as_str()).or_insert(0.0) += dur;
    }

    let total: f64 = durations.values().sum();
    if total <= f64::EPSILON {
        return None;
    }

    let (label, duration) = durations
        .into_iter()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))?;

    // Require a strong majority before overriding UNKNOWN lines. This avoids
    // inventing certainty when the clip is genuinely mixed.
    if label != "UNKNOWN" && duration / total >= 0.6 {
        Some(label.to_string())
    } else {
        None
    }
}

/// Find which speaker is talking at a given timestamp.
/// Segments MUST be sorted by start time.
///
/// 1. Exact containment: timestamp falls within [start, end)
/// 2. Gap fallback (0.5s tolerance): if the timestamp falls in a small gap
///    between segments, prefer the *next* speaker (who is about to talk)
///    over the previous one (who just stopped). This matches how whisper
///    floors timestamps to segment boundaries.
/// 3. Beyond tolerance: return "UNKNOWN" — don't fabricate attribution
///    for timestamps in silence.
fn find_speaker(time_secs: f64, segments: &[SpeakerSegment], from_stems: bool) -> &str {
    speaker_observation(time_secs, segments, from_stems).unwrap_or("UNKNOWN")
}

// Some("UNKNOWN") is an explicit abstention, including the existing boundary
// tolerance; None means no observation. Onset/dominance heuristics may only
// fill the latter, never erase uncertainty produced by the diarizer.
fn speaker_observation(
    time_secs: f64,
    segments: &[SpeakerSegment],
    from_stems: bool,
) -> Option<&str> {
    // Exact containment (binary search since segments are sorted)
    let idx = segments.partition_point(|seg| seg.end <= time_secs);
    if idx < segments.len() && time_secs >= segments[idx].start && time_secs < segments[idx].end {
        return Some(&segments[idx].speaker);
    }

    // Gap fallback: check the surrounding segments within 0.5s tolerance.
    // Prefer the next segment (speaker about to talk) over the previous one.
    let next_tolerance = if from_stems { 2.0 } else { 0.5 };
    let prev_tolerance = 0.5;

    // Next segment: idx (the one whose end is > time_secs)
    if idx < segments.len() {
        let gap = segments[idx].start - time_secs;
        if gap >= 0.0 && gap <= next_tolerance {
            return Some(&segments[idx].speaker);
        }
    }

    // Previous segment
    if idx > 0 {
        let prev = &segments[idx - 1];
        let gap = time_secs - prev.end;
        if gap >= 0.0 && gap <= prev_tolerance {
            return Some(&prev.speaker);
        }
    }

    None
}

fn exclusive_transcript_segments(segments: &[SpeakerSegment]) -> Vec<SpeakerSegment> {
    let mut events = Vec::with_capacity(segments.len().saturating_mul(2));
    for segment in segments {
        if segment.start.is_finite()
            && segment.end.is_finite()
            && segment.start >= 0.0
            && segment.start < segment.end
        {
            events.push((segment.start, segment.speaker.as_str(), 1_i32));
            events.push((segment.end, segment.speaker.as_str(), -1_i32));
        }
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut active: std::collections::BTreeMap<&str, i32> = std::collections::BTreeMap::new();
    let mut output: Vec<SpeakerSegment> = Vec::new();
    let mut previous = 0.0;
    for (time, speaker, change) in events {
        if time > previous && !active.is_empty() {
            let label = if active.len() == 1 {
                *active.first_key_value().expect("nonempty").0
            } else {
                "UNKNOWN"
            };
            if let Some(last) = output
                .last_mut()
                .filter(|last| last.end == previous && last.speaker == label)
            {
                last.end = time;
            } else {
                output.push(SpeakerSegment {
                    speaker: label.into(),
                    start: previous,
                    end: time,
                });
            }
        }
        let count = active.entry(speaker).or_default();
        *count += change;
        if *count == 0 {
            active.remove(speaker);
        }
        previous = time;
    }
    output
}

/// Parse a timestamp like "0:00" or "1:30" into seconds.
fn parse_timestamp(ts: &str) -> Option<f64> {
    let parts: Vec<&str> = ts.split(':').collect();
    match parts.len() {
        2 => {
            let mins: f64 = parts[0].parse().ok()?;
            let secs: f64 = parts[1].parse().ok()?;
            Some(mins * 60.0 + secs)
        }
        3 => {
            let hours: f64 = parts[0].parse().ok()?;
            let mins: f64 = parts[1].parse().ok()?;
            let secs: f64 = parts[2].parse().ok()?;
            Some(hours * 3600.0 + mins * 60.0 + secs)
        }
        _ => None,
    }
}

// ── Native diarization via pyannote-rs ──────────────────────

#[cfg(feature = "diarize")]
struct OrtInferenceDeadline {
    options: std::sync::Arc<ort::session::run_options::RunOptions>,
    finished: Option<std::sync::mpsc::SyncSender<()>>,
}

#[cfg(feature = "diarize")]
impl OrtInferenceDeadline {
    fn new(cancellation: DiarizationCancellation) -> Result<Self, Box<dyn std::error::Error>> {
        let options = std::sync::Arc::new(ort::session::run_options::RunOptions::new()?);
        let watchdog_options = std::sync::Arc::clone(&options);
        let (finished, receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || loop {
            let wait = cancellation.remaining().min(Duration::from_millis(100));
            match receiver.recv_timeout(wait) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if cancellation.is_cancelled() {
                        let _ = watchdog_options.terminate();
                        break;
                    }
                }
            }
        });
        Ok(Self {
            options,
            finished: Some(finished),
        })
    }

    fn options(&self) -> &ort::session::run_options::RunOptions {
        &self.options
    }
}

#[cfg(feature = "diarize")]
impl Drop for OrtInferenceDeadline {
    fn drop(&mut self) {
        if let Some(finished) = self.finished.take() {
            let _ = finished.send(());
        }
    }
}

#[cfg(feature = "diarize")]
struct BoundedEmbeddingExtractor {
    session: ort::session::Session,
    info: &'static EmbeddingModelInfo,
}

#[cfg(feature = "diarize")]
impl BoundedEmbeddingExtractor {
    fn new(
        model_path: &Path,
        info: &'static EmbeddingModelInfo,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let session = ort::session::Session::builder()?
            .with_optimization_level(embedding_graph_optimization_level(info.contract))?
            .with_intra_threads(1)?
            .with_inter_threads(1)?
            .commit_from_file(model_path)?;
        validate_embedding_contract(&session, info)?;
        Ok(Self { session, info })
    }

    fn compute(
        &mut self,
        samples: &[i16],
        options: &ort::session::run_options::RunOptions,
    ) -> Result<Vec<f32>, Box<dyn std::error::Error>> {
        use ort::value::Tensor;

        let features = embedding_fbank_features(samples, self.info.contract)?;
        let outputs = match self.info.contract {
            EmbeddingContract::LegacyCamPlusPlus => self.session.run_with_options(
                ort::inputs!["feats" => Tensor::from_array(features)?],
                options,
            )?,
            EmbeddingContract::Community1ResNet34 => self.session.run_with_options(
                ort::inputs!["fbank_features" => Tensor::from_array(features)?],
                options,
            )?,
        };
        let embedding = outputs
            .get(self.info.output_name)
            .ok_or("embedding model output is missing")?
            .try_extract_tensor::<f32>()?;
        Ok(embedding.1.to_vec())
    }
}

#[cfg(feature = "diarize")]
fn validate_embedding_contract(
    session: &ort::session::Session,
    info: &EmbeddingModelInfo,
) -> Result<(), Box<dyn std::error::Error>> {
    let actual_input = session
        .inputs
        .first()
        .map(|input| input.name.as_str())
        .ok_or("embedding model has no input")?;
    if actual_input != info.input_name {
        return Err(format!(
            "embedding model input mismatch: expected '{}', found '{}'",
            info.input_name, actual_input
        )
        .into());
    }
    if !session
        .outputs
        .iter()
        .any(|output| output.name == info.output_name)
    {
        return Err(format!(
            "embedding model output mismatch: expected '{}'",
            info.output_name
        )
        .into());
    }
    Ok(())
}

#[cfg(feature = "diarize")]
fn diarize_with_pyannote_rs(
    audio_path: &Path,
    config: &Config,
    cancellation: &DiarizationCancellation,
) -> Result<DiarizationResult, Box<dyn std::error::Error>> {
    if diarization_model_for_config(config).name != DIARIZATION_MODEL_COMMUNITY_1 {
        return legacy_regions::diarize_legacy_speech_regions(audio_path, config, cancellation);
    }
    cancellation.check()?;
    let model_dir = &config.diarization.model_path;
    let model_info = diarization_model_for_config(config);
    let seg_model = model_dir.join(model_info.segmentation_filename);
    let emb_info = embedding_model_for_config(config);
    let emb_model = model_dir.join(emb_info.filename);

    if !seg_model.exists() {
        return Err(format!(
            "Segmentation model not found at {}. Run `minutes setup --diarization` to download.",
            seg_model.display()
        )
        .into());
    }
    if !emb_model.exists() {
        return Err(format!(
            "Embedding model not found at {}. Run `minutes setup --diarization` to download.",
            emb_model.display()
        )
        .into());
    }

    let inference_deadline = OrtInferenceDeadline::new(cancellation.clone())?;
    let (f32_samples, sample_rate) = load_audio(audio_path, cancellation)?;
    let mut f32_samples = zeroize::Zeroizing::new(f32_samples);
    cancellation.check()?;

    tracing::info!(
        f32_samples = f32_samples.len(),
        sample_rate = sample_rate,
        "audio loaded for diarization"
    );

    // Step 1: Segment speech using the ONNX model directly with properly
    // normalized f32 input. We bypass pyannote_rs::get_segments because it
    // casts i16 to f32 without dividing by 32768, feeding the model values
    // in [-32768, 32767] when it expects [-1.0, 1.0].
    let mut speech_segments = segment_speech(
        &f32_samples,
        sample_rate,
        &seg_model,
        model_info,
        inference_deadline.options(),
    )?;

    // If the model found no speech, the audio may be too quiet (e.g. MacBook
    // built-in mic with peaks as low as 0.0004). Normalize to a usable level
    // and retry — this avoids hardcoding a sensitivity threshold.
    if speech_segments.is_empty() {
        let peak = f32_samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        const TARGET_PEAK: f32 = 0.5;

        if peak > 0.0 && peak < TARGET_PEAK {
            let gain = TARGET_PEAK / peak;
            tracing::info!(
                peak = format!("{:.6}", peak),
                gain = format!("{:.1}x", gain),
                "no speech detected — retrying with normalized audio"
            );
            for s in f32_samples.iter_mut() {
                *s = (*s * gain).clamp(-1.0, 1.0);
            }
            cancellation.check()?;
            speech_segments = segment_speech(
                &f32_samples,
                sample_rate,
                &seg_model,
                model_info,
                inference_deadline.options(),
            )?;
        }
    }

    tracing::info!(
        segments = speech_segments.len(),
        "speech segmentation complete"
    );

    // Each embedding represents one local speaker within one model window.
    // Local slots reset at every window; only acoustic evidence links them.
    let mut extractor = BoundedEmbeddingExtractor::new(&emb_model, emb_info)?;
    let threshold = config.diarization.threshold;
    let min_core_samples = (sample_rate as f64 * 1.5) as usize;
    let min_short_samples = (sample_rate as f64 * 0.6) as usize;
    let mut assignments = vec![None; speech_segments.len()];
    let mut evidence = Vec::with_capacity(speech_segments.len());
    let mut short_evidence = Vec::with_capacity(speech_segments.len());

    for track in &speech_segments {
        cancellation.check()?;
        let clean_samples: usize = track.clean_regions.iter().map(|r| r.len()).sum();
        if clean_samples < min_short_samples {
            // No cross-speaker temporal inheritance. A brief interjection or
            // overlap-only speaker cannot supply reliable identity evidence.
            evidence.push(None);
            short_evidence.push(None);
            continue;
        }
        let mut audio = zeroize::Zeroizing::new(Vec::with_capacity(clean_samples));
        for region in &track.clean_regions {
            audio.extend(
                f32_samples[region.clone()]
                    .iter()
                    .map(|&sample| (sample.clamp(-1.0, 1.0) * 32767.0) as i16),
            );
        }
        let raw = extractor.compute(&audio, inference_deadline.options())?;
        if raw.is_empty() || raw.iter().any(|v| !v.is_finite()) || raw.iter().all(|&v| v == 0.0) {
            return Err("invalid diarization embedding".into());
        }
        let embedding = l2_normalize(&raw);
        let clean_secs = clean_samples as f64 / sample_rate as f64;
        if clean_samples >= min_core_samples {
            evidence.push(Some((embedding, clean_secs)));
            short_evidence.push(None);
        } else {
            evidence.push(None);
            short_evidence.push(Some((embedding, clean_secs)));
        }
    }

    let mut indices = Vec::new();
    let mut observations = Vec::new();
    for (index, item) in evidence.iter().enumerate() {
        if let Some((embedding, seconds)) = item {
            indices.push(index);
            observations.push(speaker_tracks::Observation {
                embedding: embedding.clone(),
                window: speech_segments[index].window,
                seconds: *seconds,
            });
        }
    }
    let mut short_indices = Vec::new();
    let mut short_observations = Vec::new();
    for (index, item) in short_evidence.iter().enumerate() {
        if let Some((embedding, seconds)) = item {
            short_indices.push(index);
            short_observations.push(speaker_tracks::Observation {
                embedding: embedding.clone(),
                window: speech_segments[index].window,
                seconds: *seconds,
            });
        }
    }
    let clustered = speaker_tracks::cluster_embeddings(
        &observations,
        threshold,
        MAX_SPEAKER_TEMPLATES,
        || cancellation.is_cancelled(),
    )?;
    let refined = speaker_tracks::refine_and_assign_short_turns(
        &observations,
        &short_observations,
        clustered,
    );
    let mut keep_evidence = vec![false; speech_segments.len()];
    for ((index, root), keep) in indices
        .into_iter()
        .zip(&refined.core_roots)
        .zip(&refined.core_evidence)
    {
        assignments[index] = *root;
        keep_evidence[index] = *keep && root.is_some();
    }
    for (index, root) in short_indices.into_iter().zip(&refined.short_roots) {
        assignments[index] = *root;
    }

    let mut labels = std::collections::HashMap::new();
    let mut segments = Vec::new();
    let mut speaker_embeddings = std::collections::HashMap::new();
    let mut speaker_embedding_segments: std::collections::HashMap<
        String,
        Vec<SpeakerEmbeddingSegment>,
    > = std::collections::HashMap::new();
    for (index, track) in speech_segments.iter().enumerate() {
        let label = if let Some(id) = assignments[index] {
            let root = id;
            let next = labels.len() + 1;
            labels
                .entry(root)
                .or_insert_with(|| format!("SPEAKER_{next}"))
                .clone()
        } else {
            "UNKNOWN".to_string()
        };
        for region in &track.regions {
            segments.push(SpeakerSegment {
                speaker: label.clone(),
                start: region.start as f64 / sample_rate as f64,
                end: region.end as f64 / sample_rate as f64,
            });
        }
        if keep_evidence[index] {
            if let Some((embedding, seconds)) = evidence[index].take() {
                speaker_embedding_segments.entry(label).or_default().push(
                    SpeakerEmbeddingSegment {
                        embedding,
                        embedding_seconds: seconds,
                        speech_seconds: track.regions.iter().map(|r| r.len()).sum::<usize>() as f64
                            / sample_rate as f64,
                    },
                );
            }
        }
    }
    for (root, label) in &labels {
        speaker_embeddings.insert(label.clone(), l2_normalize(&refined.embeddings[*root]));
    }
    segments.sort_by(|a, b| {
        a.start
            .total_cmp(&b.start)
            .then(a.end.total_cmp(&b.end))
            .then(a.speaker.cmp(&b.speaker))
    });
    Ok(DiarizationResult {
        segments,
        num_speakers: labels.len(),
        speaker_embeddings,
        speaker_embedding_segments,
        ..DiarizationResult::default()
    })
}

/// L2-normalize a vector to unit length. Returns the zero vector if the input
/// has zero norm (avoids NaN propagation).
#[cfg(feature = "diarize")]
fn l2_normalize(v: &[f32]) -> Vec<f32> {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm == 0.0 {
        return v.to_vec();
    }
    v.iter().map(|x| x / norm).collect()
}

#[cfg(any(feature = "diarize", test))]
fn fill_partial_window(
    scratch: &mut zeroize::Zeroizing<Vec<f32>>,
    window_size: usize,
    tail: &[f32],
) {
    debug_assert!(tail.len() <= window_size);
    // `Zeroize for Vec` wipes the whole allocation and then clears the vector to
    // length 0. That wipe is what keeps a previous recording's audio out of the
    // padding, so it is kept, but the buffer has to be restored to a full window
    // afterwards. Indexing straight after the wipe indexed an empty vector and
    // panicked on every recording whose length was not an exact multiple of the
    // window, which is very nearly all of them.
    scratch.zeroize();
    scratch.resize(window_size, 0.0);
    let tail = &tail[..tail.len().min(window_size)];
    scratch[..tail.len()].copy_from_slice(tail);
}

#[cfg(feature = "diarize")]
fn segment_speech(
    samples: &[f32],
    sample_rate: u32,
    model_path: &Path,
    model_info: &DiarizationModelInfo,
    run_options: &ort::session::run_options::RunOptions,
) -> Result<Vec<speaker_tracks::LocalSpeakerTrack>, Box<dyn std::error::Error>> {
    use ndarray::{Array1, ArrayViewD, Axis, IxDyn};
    use ort::session::builder::GraphOptimizationLevel;
    use ort::session::Session;

    let mut session = Session::builder()?
        .with_optimization_level(GraphOptimizationLevel::Level3)?
        .with_intra_threads(1)?
        .with_inter_threads(1)?
        .commit_from_file(model_path)?;

    let actual_input = session
        .inputs
        .first()
        .map(|input| input.name.as_str())
        .ok_or("segmentation model has no input")?;
    if actual_input != model_info.segmentation_input_name {
        return Err(format!(
            "segmentation model input mismatch: expected '{}', found '{}'",
            model_info.segmentation_input_name, actual_input
        )
        .into());
    }
    if !session
        .outputs
        .iter()
        .any(|output| output.name == model_info.segmentation_output_name)
    {
        return Err(format!(
            "segmentation model output mismatch: expected '{}'",
            model_info.segmentation_output_name
        )
        .into());
    }

    // Both supported exports use a ten-second waveform and the frame geometry
    // encoded by speaker_tracks (16.875 ms hop, 45 ms initial offset).
    let window_size = (sample_rate as usize) * 10;
    let mut tracks = Vec::new();
    let mut region_count = 0;
    let mut final_window = zeroize::Zeroizing::new(vec![0.0f32; window_size]);

    for window_start in (0..samples.len()).step_by(window_size) {
        let window_end = (window_start + window_size).min(samples.len());
        let window = if window_end - window_start == window_size {
            &samples[window_start..window_end]
        } else {
            fill_partial_window(
                &mut final_window,
                window_size,
                &samples[window_start..window_end],
            );
            final_window.as_slice()
        };

        let array = Array1::from_iter(window.iter().copied());
        let array = array.view().insert_axis(Axis(0)).insert_axis(Axis(1));

        let inputs = ort::inputs![ort::value::TensorRef::from_array_view(array.into_dyn())
            .map_err(|e| format!("tensor prep: {e:?}"))?];

        let ort_outs = session.run_with_options(inputs, run_options)?;
        let ort_out = ort_outs
            .get(model_info.segmentation_output_name)
            .ok_or("segmentation model output tensor is missing")?;
        let ort_out = ort_out
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("tensor extract: {e:?}"))?;

        let (shape, data) = ort_out;
        let shape_slice: Vec<usize> = (0..shape.len()).map(|i| shape[i] as usize).collect();
        let view = ArrayViewD::<f32>::from_shape(IxDyn(&shape_slice), data)
            .map_err(|e| format!("ndarray shape: {e}"))?;

        if shape_slice != [1, 589, 7] || data.iter().any(|v| !v.is_finite()) {
            return Err("invalid diarization segmentation output".into());
        }
        let mut classes = Vec::with_capacity(589);
        for row in view.outer_iter() {
            for sub_row in row.axis_iter(Axis(0)) {
                let max_index = sub_row
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                    .map(|(i, _)| i)
                    .unwrap_or(0);

                classes.push(max_index);
            }
        }
        let decoded = speaker_tracks::decode_window(
            window_start,
            samples.len(),
            &classes,
            MAX_DIARIZATION_SEGMENTS.saturating_sub(region_count),
        )?;
        region_count += decoded
            .iter()
            .map(|t| t.regions.len() + t.clean_regions.len())
            .sum::<usize>();
        tracks.extend(decoded);
    }

    Ok(tracks)
}

#[cfg(feature = "diarize")]
fn load_wav_audio<R: std::io::Read>(
    reader: R,
    cancellation: &DiarizationCancellation,
) -> Result<(Vec<f32>, u32), Box<dyn std::error::Error>> {
    let reader = hound::WavReader::new(reader)?;
    let spec = reader.spec();
    let sample_rate = spec.sample_rate;
    let channels = usize::from(spec.channels);
    let budget = crate::audio_budget::AudioWorkBudget::new();
    budget.validate_stream(sample_rate, channels)?;
    if spec.bits_per_sample == 0 || spec.bits_per_sample > 32 {
        return Err("WAV bit depth exceeds the diarization resource budget".into());
    }
    let max_source_frames = max_diarization_source_frames(sample_rate)?;
    let mut resampler = crate::audio_budget::StreamingMonoResampler::new(
        sample_rate,
        crate::audio_budget::CANONICAL_SAMPLE_RATE,
        budget,
        MAX_DIARIZATION_SAMPLES,
    )?;
    let mut channel_index = 0_usize;
    let mut frame_sum = 0.0_f64;
    let mut frames_read = 0_u64;
    let mut accept_sample = |sample: f32| -> Result<(), Box<dyn std::error::Error>> {
        if !sample.is_finite() {
            return Err("non-finite WAV sample rejected at diarization decode boundary".into());
        }
        frame_sum += sample as f64;
        channel_index += 1;
        if channel_index == channels {
            frames_read = frames_read
                .checked_add(1)
                .ok_or("decoded audio frame count overflowed")?;
            if frames_read > max_source_frames {
                return Err("decoded audio exceeds the diarization duration budget".into());
            }
            let mono = (frame_sum / channels as f64) as f32;
            if !mono.is_finite() {
                return Err(
                    "non-finite mono sample rejected at diarization decode boundary".into(),
                );
            }
            resampler.push_mono_sample_with_cancel(mono, || cancellation.check())?;
            channel_index = 0;
            frame_sum = 0.0;
        }
        Ok(())
    };
    match spec.sample_format {
        hound::SampleFormat::Float => {
            for sample in reader.into_samples::<f32>() {
                accept_sample(sample?)?;
            }
        }
        hound::SampleFormat::Int => {
            let max_value = (1_i64 << (spec.bits_per_sample - 1)) as f32;
            for sample in reader.into_samples::<i32>() {
                accept_sample(sample? as f32 / max_value)?;
            }
        }
    }
    if channel_index != 0 {
        return Err("WAV ended inside an interleaved frame".into());
    }
    if frames_read == 0 {
        return Err("decoded audio is empty".into());
    }
    cancellation.check()?;
    let mut canonical = zeroize::Zeroizing::new(resampler.finish()?);
    cancellation.check()?;
    Ok((
        std::mem::take(&mut *canonical),
        crate::audio_budget::CANONICAL_SAMPLE_RATE,
    ))
}

/// Load bounded mono f32 audio for segmentation without an interleaved packet
/// copy. Per-segment i16 embedding input is derived only when needed so a
/// second full-length plaintext copy is never retained.
#[cfg(feature = "diarize")]
fn load_audio(
    audio_path: &Path,
    cancellation: &DiarizationCancellation,
) -> Result<(Vec<f32>, u32), Box<dyn std::error::Error>> {
    let extension = audio_path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    match crate::pipeline::authorized_audio_stdin(audio_path)? {
        Some(reader) => {
            if !extension.eq_ignore_ascii_case("wav") {
                return Err(
                    "authorized private diarization currently supports bounded WAV input only"
                        .into(),
                );
            }
            load_wav_audio(reader, cancellation)
        }
        None if extension.eq_ignore_ascii_case("wav") => {
            load_wav_audio(std::fs::File::open(audio_path)?, cancellation)
        }
        None => Err(
            "safe diarization preprocessing requires ffmpeg to produce bounded WAV input".into(),
        ),
    }
}

// ── Legacy Python subprocess diarization ────────────────────

/// Run pyannote diarization via Python subprocess.
fn diarize_with_pyannote(
    audio_path: &Path,
    cancellation: &DiarizationCancellation,
) -> Result<DiarizationResult, Box<dyn std::error::Error>> {
    cancellation.check()?;
    if crate::pipeline::authorized_audio_stdin(audio_path)?.is_some() {
        return Err(
            "legacy Python diarization is unavailable for authorized anonymous audio".into(),
        );
    }
    let python = find_python(cancellation)?;

    // Security: pass the already-named ordinary source as argv and never
    // interpolate it into source. Authorized anonymous inputs were rejected
    // above, so this child never creates a named raw-audio staging copy.
    let script = r#"
import json, sys
try:
    from pyannote.audio import Pipeline
    pipeline = Pipeline.from_pretrained("pyannote/speaker-diarization-3.1",
                                         use_auth_token=False)
    diarization = pipeline(sys.argv[1])
    segments = []
    for turn, _, speaker in diarization.itertracks(yield_label=True):
        segments.append({"speaker": speaker, "start": turn.start, "end": turn.end})
    print(json.dumps(segments))
except ImportError:
    print("ERROR: pyannote.audio not installed. Run: pip install pyannote.audio", file=sys.stderr)
    sys.exit(1)
except Exception as e:
    print(f"ERROR: {e}", file=sys.stderr)
    sys.exit(1)
"#;

    let python_input = audio_path.to_str().unwrap_or("");
    let mut command = crate::bounded_child::BoundedCommand::new(&python);
    command.args(["-c", script, python_input]);
    let remaining = cancellation.remaining();
    if remaining.is_zero() {
        return Err("diarization deadline exceeded".into());
    }
    let run = crate::bounded_child::run(
        &mut command,
        None,
        crate::bounded_child::StdoutTarget::Capture {
            max_bytes: 16 * 1024 * 1024,
        },
        crate::bounded_child::ChildBudget {
            wall_clock: remaining,
            stderr_tail: 256 * 1024,
        },
    )?;
    if run.timed_out {
        return Err("diarization deadline exceeded during Python inference".into());
    }
    cancellation.check()?;
    let output = run.output;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("pyannote failed: {}", stderr).into());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let segments: Vec<SpeakerSegment> = serde_json::from_str(&stdout)?;

    let num_speakers = segments
        .iter()
        .map(|s| s.speaker.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len();

    Ok(DiarizationResult {
        segments,
        num_speakers,
        system_dominant_ratio: 0.0,
        voice_dominant_ratio: 0.0,
        degraded_capture: None,
        from_stems: false,
        source_aware: false,
        speaker_embeddings: std::collections::HashMap::new(), // Python path can't extract embeddings
        speaker_embedding_segments: std::collections::HashMap::new(),
    })
}

/// Find the Python interpreter.
fn find_python(
    cancellation: &DiarizationCancellation,
) -> Result<String, Box<dyn std::error::Error>> {
    find_python_with_candidates(
        cancellation,
        &["python3".to_string(), "python".to_string()],
        Duration::from_secs(3),
    )
}

fn find_python_with_candidates(
    cancellation: &DiarizationCancellation,
    candidates: &[String],
    per_probe_timeout: Duration,
) -> Result<String, Box<dyn std::error::Error>> {
    for candidate in candidates {
        cancellation.check()?;
        let remaining = cancellation.remaining().min(per_probe_timeout);
        if remaining.is_zero() {
            break;
        }
        let mut command = crate::bounded_child::BoundedCommand::new(candidate);
        command.arg("--version");
        let run = crate::bounded_child::run(
            &mut command,
            None,
            crate::bounded_child::StdoutTarget::Capture { max_bytes: 4096 },
            crate::bounded_child::ChildBudget {
                wall_clock: remaining,
                stderr_tail: 4096,
            },
        );
        if let Ok(run) = run {
            if !run.timed_out && run.output.status.success() {
                return Ok(candidate.clone());
            }
        }
    }
    Err("Python not found. Install Python 3 for speaker diarization.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_speakers_abstain_only_in_the_ambiguous_interval() {
        let input = vec![
            SpeakerSegment {
                speaker: "A".into(),
                start: 0.0,
                end: 10.0,
            },
            SpeakerSegment {
                speaker: "B".into(),
                start: 3.0,
                end: 4.0,
            },
            // Same-voice duplicate evidence must not create false ambiguity.
            SpeakerSegment {
                speaker: "A".into(),
                start: 5.0,
                end: 7.0,
            },
        ];
        let exclusive = exclusive_transcript_segments(&input);
        assert_eq!(exclusive.len(), 3);
        assert_eq!(find_speaker(2.0, &exclusive, false), "A");
        assert_eq!(find_speaker(3.5, &exclusive, false), "UNKNOWN");
        assert_eq!(find_speaker(4.0, &exclusive, false), "A");
        assert_eq!(find_speaker(6.0, &exclusive, false), "A");
        assert_eq!(input[0].end, 10.0, "raw overlapping evidence is preserved");
    }

    #[test]
    fn exclusive_transcript_view_keeps_boundaries_gaps_and_empty_input() {
        assert!(exclusive_transcript_segments(&[]).is_empty());
        let input = vec![
            SpeakerSegment {
                speaker: "B".into(),
                start: 2.0,
                end: 3.0,
            },
            SpeakerSegment {
                speaker: "A".into(),
                start: 0.0,
                end: 1.0,
            },
            SpeakerSegment {
                speaker: "B".into(),
                start: 3.0,
                end: 4.0,
            },
        ];
        let exclusive = exclusive_transcript_segments(&input);
        assert_eq!(exclusive.len(), 2);
        assert_eq!(exclusive[1].start, 2.0);
        assert_eq!(exclusive[1].end, 4.0);
        assert_eq!(find_speaker(1.5, &exclusive, false), "B");
    }

    static DIARIZATION_WORKER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static DIARIZATION_WORKER_TEST_ACTIVE: AtomicBool = AtomicBool::new(false);

    #[cfg(unix)]
    #[test]
    fn python_probe_bounds_hostile_output_and_wall_clock() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let candidate = dir.path().join("hostile-python");
        std::fs::write(
            &candidate,
            "#!/bin/sh\nwhile :; do printf '0123456789abcdef0123456789abcdef\\n'; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cancellation = DiarizationCancellation::new(Duration::from_secs(2));
        let started = Instant::now();
        let result = find_python_with_candidates(
            &cancellation,
            &[candidate.to_string_lossy().into_owned()],
            Duration::from_millis(100),
        );
        assert!(result.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "hostile Python probe exceeded its bounded retirement window"
        );
    }

    #[test]
    fn timed_out_diarization_worker_retains_the_global_lease_until_exit() {
        let _serial = DIARIZATION_WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = run_bounded_diarization_worker_with_active(
            &DIARIZATION_WORKER_TEST_ACTIVE,
            Duration::from_millis(5),
            |_| {
                std::thread::sleep(Duration::from_millis(75));
                7_u8
            },
        );
        assert_eq!(result, Err(DiarizationWorkerError::TimedOut));
        assert_eq!(
            run_bounded_diarization_worker_with_active(
                &DIARIZATION_WORKER_TEST_ACTIVE,
                Duration::from_millis(5),
                |_| 9_u8,
            ),
            Err(DiarizationWorkerError::Busy)
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while DIARIZATION_WORKER_TEST_ACTIVE.load(Ordering::Acquire)
            && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        assert_eq!(
            run_bounded_diarization_worker_with_active(
                &DIARIZATION_WORKER_TEST_ACTIVE,
                Duration::from_secs(1),
                |_| 11_u8,
            ),
            Ok(11)
        );
    }

    #[test]
    fn timed_out_worker_receives_cooperative_cancellation() {
        let _serial = DIARIZATION_WORKER_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = run_bounded_diarization_worker_with_active(
            &DIARIZATION_WORKER_TEST_ACTIVE,
            Duration::from_millis(5),
            |cancellation| {
                while cancellation.check().is_ok() {
                    std::thread::yield_now();
                }
                13_u8
            },
        );
        assert_eq!(result, Err(DiarizationWorkerError::TimedOut));

        let deadline = Instant::now() + Duration::from_secs(1);
        while DIARIZATION_WORKER_TEST_ACTIVE.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(
            run_bounded_diarization_worker_with_active(
                &DIARIZATION_WORKER_TEST_ACTIVE,
                Duration::from_secs(1),
                |_| 17_u8,
            ),
            Ok(17)
        );
    }

    #[test]
    fn cancelled_deadline_preempts_both_diarization_child_paths() {
        let cancellation = DiarizationCancellation::new(Duration::ZERO);
        let synthetic = Path::new("/synthetic/ordinary.wav");
        let preprocess_error = preprocess_audio(synthetic, &Config::default(), &cancellation)
            .err()
            .expect("preprocessing must check the shared deadline before child setup");
        assert!(preprocess_error.contains("deadline exceeded"));
        let python_error = diarize_with_pyannote(synthetic, &cancellation)
            .expect_err("legacy Python must check the shared deadline before child setup");
        assert!(python_error.to_string().contains("deadline exceeded"));
    }

    /// The same committed AAC/m4a fixture the decode worker's own tests use: a
    /// one-second mono container of the kind an iPhone voice memo produces.
    const M4A_FIXTURE: &[u8] = include_bytes!("../resources/decode-fixture-tone.m4a");

    fn m4a_fixture_in(directory: &tempfile::TempDir) -> std::path::PathBuf {
        let path = directory.path().join("memo.m4a");
        std::fs::write(&path, M4A_FIXTURE).unwrap();
        path
    }

    /// Item 1 of the track-1 remediation list. The diarization fallback was the
    /// largest fix in `c6badc34` and carried no test at all, so a reviewer
    /// reverted the config source, the availability check, both cancellation
    /// checks, the wall clock and the sample cap and watched the suite stay
    /// green.
    ///
    /// Asserting the refusal string exactly is what gives this test its teeth.
    /// Deleting the availability check sends the same call on into
    /// `decode_to_private_pcm`, which names the worker or the input in its
    /// errors, so the mutation cannot produce this string in either
    /// environment: with a worker binary beside the harness or without one.
    #[test]
    fn the_diarization_fallback_refuses_when_the_pipeline_config_disables_it() {
        let mut config = Config::default();
        config.transcription.compressed_decode_fallback = false;
        let directory = tempfile::tempdir().unwrap();
        let source = m4a_fixture_in(&directory);
        let cancellation = DiarizationCancellation::new(Duration::from_secs(60));

        let error = preprocess_compressed_without_ffmpeg(&source, &config, &cancellation)
            .err()
            .expect("an operator who refused the bundled decoder must not get a decode");
        assert_eq!(error, "the bounded decode fallback is unavailable");
    }

    /// The fallback must read the config the pipeline is running under, not
    /// re-read one from disk, or diarization can decide differently from
    /// transcription about the same file in the same run.
    ///
    /// Proven by making the two disagree: the passed config permits the
    /// fallback and the config on disk refuses it. Re-reading from disk returns
    /// the refusal string; using the passed config gets as far as the decoder.
    #[test]
    fn the_diarization_fallback_reads_the_pipeline_config_not_the_one_on_disk() {
        // Deliberately not a silent skip. Without a worker-capable binary the
        // permitted branch would refuse for an unrelated reason and the
        // mutation would look green, which is the defect class item 3 of the
        // same list exists to fix.
        assert!(
            crate::test_worker_binary_is_available(),
            "this test needs a worker-capable binary beside the harness; build one with \
             `cargo build -p minutes-cli --no-default-features`"
        );

        let directory = tempfile::tempdir().unwrap();
        let source = m4a_fixture_in(&directory);
        let config_home = directory.path().join("xdg");
        std::fs::create_dir_all(config_home.join("minutes")).unwrap();
        std::fs::write(
            config_home.join("minutes").join("config.toml"),
            "[transcription]\ncompressed_decode_fallback = false\n",
        )
        .unwrap();

        // Both observations are captured first and asserted after the restore,
        // so an assertion failure cannot leak XDG_CONFIG_HOME into every later
        // test in this process. That is what the code enforces. It is NOT
        // panic-freedom: a panic inside the calls between the set and the
        // restore would still leak, and only an RAII guard would fix that.
        let _lock = crate::test_home_env_lock();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        let disk_refuses_the_fallback = !Config::load().transcription.compressed_decode_fallback;
        let cancellation = DiarizationCancellation::new(Duration::from_secs(60));
        let outcome =
            preprocess_compressed_without_ffmpeg(&source, &Config::default(), &cancellation);
        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }

        assert!(
            disk_refuses_the_fallback,
            "the config on disk must refuse the fallback for this test to mean anything"
        );
        let (effective, retained) =
            outcome.expect("the pipeline's own config permits the fallback, so it must decode");
        assert!(crate::pipeline::is_reserved_private_audio_path(&effective));
        drop(retained);
    }

    /// A cancelled diarization reports cancellation, in preference to both the
    /// availability refusal and any decode failure.
    ///
    /// The name is precedence, not ordering, and that is deliberate. An earlier
    /// name said "checks cancellation before touching the decoder", which the
    /// body cannot establish: an implementation that ran the availability probe,
    /// discarded the result, and then returned the cancellation error would keep
    /// both assertions green. Observing that would need a call counter on the
    /// resolver. What IS pinned is that the cancellation error wins, which is
    /// what kills the mutation that deletes the pre-decode check.
    ///
    /// Two assertions because the first one alone does not pin what it claims.
    /// Deleting the pre-decode check leaves the post-decode check reporting the
    /// SAME string, so a test that only cancels and reads the message passes
    /// with the check gone - measured, not assumed. Each half below fails on a
    /// distinct regression:
    ///
    /// - refused config plus cancelled pins that the cancellation error WINS over
    ///   the availability refusal;
    /// - an input that does not exist pins that it also wins over the decode
    ///   failure that a real attempt would report.
    ///
    /// Neither half pins EXECUTION ORDER. A reviewer proved it: hoisting the
    /// availability probe above the cancellation check, while leaving the error
    /// precedence intact, leaves the whole suite green. Seeing that would need a
    /// call counter on the resolver. The production comment at the check says why
    /// the order is what it is; nothing here enforces it.
    ///
    /// Neither half depends on a worker binary being present: without one the
    /// mutation reports the availability refusal, which is also not this string.
    #[test]
    fn cancellation_takes_precedence_over_availability_and_over_decode_failures() {
        let cancellation = DiarizationCancellation::new(Duration::from_secs(60));
        cancellation.cancel();

        let mut refused = Config::default();
        refused.transcription.compressed_decode_fallback = false;
        let directory = tempfile::tempdir().unwrap();
        let source = m4a_fixture_in(&directory);
        let precedence = preprocess_compressed_without_ffmpeg(&source, &refused, &cancellation)
            .err()
            .expect("a cancelled diarization must report cancellation, not unavailability");
        assert_eq!(precedence, "diarization deadline exceeded");

        let absent = directory.path().join("never-written.m4a");
        let attempted =
            preprocess_compressed_without_ffmpeg(&absent, &Config::default(), &cancellation)
                .err()
                .expect("a cancelled diarization must report cancellation, not a decode failure");
        assert_eq!(attempted, "diarization deadline exceeded");
    }

    /// The regression this fallback exists to close, asserted through the
    /// production entry point rather than the fallback function.
    ///
    /// `preprocess_audio` swallows a fallback failure and returns the original
    /// path, so the only observable difference between "routed to the worker"
    /// and "never called it" is a successful decode. That is why this uses the
    /// real fixture and asserts the private WAV, and why it proves ffmpeg is
    /// genuinely unlaunchable first: the ffmpeg branch returns a private WAV
    /// too, so without that assertion this would pass on a machine with ffmpeg
    /// even if the fallback call site were deleted.
    #[cfg(unix)]
    #[test]
    fn compressed_diarization_input_routes_through_the_worker_when_ffmpeg_is_missing() {
        assert!(
            crate::test_worker_binary_is_available(),
            "this test needs a worker-capable binary beside the harness; build one with \
             `cargo build -p minutes-cli --no-default-features`"
        );
        let directory = tempfile::tempdir().unwrap();
        let source = m4a_fixture_in(&directory);
        assert!(crate::watch::compressed_audio_requires_ffmpeg(&source));

        let _lock = crate::test_home_env_lock();
        let previous = std::env::var_os("MINUTES_FFMPEG");
        std::env::set_var("MINUTES_FFMPEG", directory.path().join("absent-ffmpeg"));
        let ffmpeg_is_unlaunchable = crate::ffmpeg::resolve_launchable_ffmpeg().is_err();
        let cancellation = DiarizationCancellation::new(Duration::from_secs(120));
        let outcome = preprocess_audio(&source, &Config::default(), &cancellation);
        match previous {
            Some(value) => std::env::set_var("MINUTES_FFMPEG", value),
            None => std::env::remove_var("MINUTES_FFMPEG"),
        }
        assert!(
            ffmpeg_is_unlaunchable,
            "the routing under test only exists when ffmpeg cannot be launched"
        );

        let (effective, retained) =
            outcome.expect("preprocessing must not fail when the bundled decoder can run");
        assert_ne!(
            effective, source,
            "returning the original path is exactly the regression: `load_audio` then \
             refuses the container and the meeting ships with no speaker labels"
        );
        assert!(crate::pipeline::is_reserved_private_audio_path(&effective));
        let retained = retained.expect("the decoded WAV must be retained for the worker");
        let reader = crate::pipeline::authorized_audio_stdin(&effective)
            .unwrap()
            .expect("the decoded WAV capability must resolve");
        let wav = hound::WavReader::new(reader).expect("the fallback must produce a real WAV");
        assert_eq!(wav.spec().channels, 1);
        assert_eq!(wav.spec().sample_rate, 16_000);
        assert!(
            (14_000..=18_000).contains(&wav.duration()),
            "expected roughly one second at 16 kHz, got {}",
            wav.duration()
        );
        drop(wav);
        drop(retained);
    }

    #[test]
    #[cfg(all(
        feature = "diarize",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    fn authorized_diarization_input_bypasses_child_preprocessing() {
        let mut audio =
            crate::pipeline::PrivateAudioTempFile::new("minutes-diarize-bypass-", ".wav").unwrap();
        crate::transcribe::write_wav_16k_mono_to_writer(
            audio.prepare_for_write().unwrap(),
            &[0.25; 320],
        )
        .unwrap();
        audio.finish_write().unwrap();

        let cancellation = DiarizationCancellation::new(Duration::from_secs(60));
        let (effective, temporary) =
            preprocess_audio(audio.as_path(), &Config::default(), &cancellation).unwrap();
        assert_eq!(effective, audio.as_path());
        assert!(temporary.is_none());
        let (samples, sample_rate) = load_audio(audio.as_path(), &cancellation).unwrap();
        assert_eq!(sample_rate, 16_000);
        assert_eq!(samples.len(), 320);
    }

    #[test]
    fn ffmpeg_preprocess_has_no_silent_duration_cutoff() {
        let command = ffmpeg_preprocess_command(Path::new("ffmpeg"), "meeting.flac");
        let args: Vec<String> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();

        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
        assert!(!args.iter().any(|argument| argument == "-t"));
        assert!(!args.iter().any(|argument| argument == "7200"));
    }

    #[test]
    fn ffmpeg_preprocess_stream_builds_parseable_bounded_wav() {
        let Ok(ffmpeg) = crate::ffmpeg::resolve_ffmpeg() else {
            eprintln!("skipping: ffmpeg not available");
            return;
        };
        let available = crate::engine_process::command(ffmpeg)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !available {
            eprintln!("skipping: ffmpeg is not launchable");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("stereo-48k.wav");
        write_i16_wav(&source, 48_000, 2, 48_000, |frame, channel| {
            let phase = ((frame + usize::from(channel) * 11) % 200) as i16;
            (phase - 100) * 120
        });

        let cancellation = DiarizationCancellation::new(Duration::from_secs(60));
        let (effective, retained) = preprocess_audio(&source, &Config::default(), &cancellation)
            .expect("real ffmpeg preprocessing must complete");
        let retained = retained.expect("ffmpeg output must remain capability-owned");
        assert!(crate::pipeline::is_reserved_private_audio_path(&effective));
        assert!(
            !effective.exists(),
            "preprocessed PCM must have no plaintext path"
        );

        let reader = crate::pipeline::authorized_audio_stdin(&effective)
            .unwrap()
            .expect("preprocessed WAV capability must resolve");
        let mut wav = hound::WavReader::new(reader)
            .expect("preprocessed FFmpeg stream must have an exact WAV length");
        assert_eq!(wav.spec().channels, 1);
        assert_eq!(wav.spec().sample_rate, 16_000);
        assert_eq!(wav.spec().bits_per_sample, 16);
        assert_eq!(wav.duration(), 16_000);
        let mut samples = 0_u32;
        for sample in wav.samples::<i16>() {
            sample.expect("every preprocessed sample must decode");
            samples += 1;
        }
        assert_eq!(samples, 16_000);
        drop(wav);
        drop(retained);
    }

    #[cfg(feature = "diarize")]
    #[test]
    fn high_rate_diarization_duration_budget_is_rate_aware_without_allocation() {
        for sample_rate in [44_100_u32, 48_000_u32] {
            let source_limit = max_diarization_source_frames(sample_rate).unwrap();
            assert_eq!(source_limit, sample_rate as u64 * MAX_DIARIZATION_SECONDS);
            assert!(check_diarization_source_frame(source_limit, sample_rate).is_ok());
            assert!(check_diarization_source_frame(source_limit + 1, sample_rate).is_err());

            let canonical_limit = (source_limit as u128 * 16_000_u128) / sample_rate as u128;
            assert_eq!(canonical_limit, MAX_DIARIZATION_SAMPLES as u128);
        }
    }

    #[cfg(feature = "diarize")]
    #[test]
    fn high_rate_diarization_wav_streams_directly_to_canonical_output() {
        for sample_rate in [44_100_u32, 48_000_u32] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("{sample_rate}.wav"));
            write_i16_wav(
                &path,
                sample_rate,
                2,
                sample_rate as usize,
                |frame, channel| {
                    let phase = (frame % 100) as i16;
                    if channel == 0 {
                        phase * 100
                    } else {
                        phase * 50
                    }
                },
            );

            let cancellation = DiarizationCancellation::new(Duration::from_secs(30));
            let (samples, output_rate) =
                load_wav_audio(std::fs::File::open(path).unwrap(), &cancellation).unwrap();
            assert_eq!(output_rate, 16_000);
            assert_eq!(samples.len(), 16_000);
            assert!(samples.iter().all(|sample| sample.is_finite()));
        }
    }

    #[cfg(feature = "diarize")]
    #[test]
    fn diarization_decode_rejects_non_finite_float_wav_at_same_and_resampled_rates() {
        for sample_rate in [16_000_u32, 48_000_u32] {
            for hostile in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut wav = std::io::Cursor::new(Vec::new());
                let spec = hound::WavSpec {
                    channels: 1,
                    sample_rate,
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Float,
                };
                {
                    let mut writer = hound::WavWriter::new(&mut wav, spec).unwrap();
                    writer.write_sample(0.25_f32).unwrap();
                    writer.write_sample(hostile).unwrap();
                    writer.write_sample(0.5_f32).unwrap();
                    writer.finalize().unwrap();
                }

                let cancellation = DiarizationCancellation::new(Duration::from_secs(30));
                let error = load_wav_audio(wav.into_inner().as_slice(), &cancellation)
                    .expect_err("non-finite PCM must fail before inference")
                    .to_string();
                assert!(error.contains("non-finite"), "unexpected error: {error}");
            }
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn legacy_pyannote_fails_closed_for_authorized_anonymous_audio() {
        use std::io::Write;

        let mut audio =
            crate::pipeline::PrivateAudioTempFile::new("minutes-pyannote-authorized-", ".wav")
                .unwrap();
        audio
            .prepare_for_write()
            .unwrap()
            .write_all(b"authorized anonymous audio")
            .unwrap();
        audio.finish_write().unwrap();

        let cancellation = DiarizationCancellation::new(Duration::from_secs(60));
        let error = diarize_with_pyannote(audio.as_path(), &cancellation)
            .expect_err("legacy Python must not create a named staging copy")
            .to_string();
        assert!(error.contains("unavailable for authorized anonymous audio"));
        assert!(!error.contains(audio.as_path().to_string_lossy().as_ref()));
    }

    fn write_i16_wav(
        path: &Path,
        sample_rate: u32,
        channels: u16,
        frames: usize,
        mut sample_for_frame: impl FnMut(usize, u16) -> i16,
    ) {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for frame in 0..frames {
            for channel in 0..channels {
                writer
                    .write_sample(sample_for_frame(frame, channel))
                    .unwrap();
            }
        }
        writer.finalize().unwrap();
    }

    fn write_active_wav(path: &Path) {
        write_i16_wav(path, 1_000, 1, 1_000, |_, _| 3_000);
    }

    #[test]
    fn parse_timestamp_minutes_seconds() {
        assert_eq!(parse_timestamp("0:00"), Some(0.0));
        assert_eq!(parse_timestamp("1:30"), Some(90.0));
        assert_eq!(parse_timestamp("10:05"), Some(605.0));
    }

    #[test]
    fn parse_timestamp_hours() {
        assert_eq!(parse_timestamp("1:00:00"), Some(3600.0));
    }

    #[test]
    fn parse_timestamp_invalid() {
        assert_eq!(parse_timestamp("abc"), None);
        assert_eq!(parse_timestamp(""), None);
    }

    #[test]
    fn stem_has_audio_rejects_large_zero_wav() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zero.wav");
        write_i16_wav(&path, 1_000, 2, 12_000, |_, _| 0);

        assert!(!stem_has_audio(&path));
    }

    #[test]
    fn stem_has_audio_accepts_sparse_nonzero_within_probe_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.wav");
        write_i16_wav(&path, 1_000, 1, 12_000, |frame, _| {
            if (500..1_500).contains(&frame) {
                3_000
            } else {
                0
            }
        });

        assert!(stem_has_audio(&path));
    }

    #[test]
    fn capture_stem_discovery_does_not_treat_busy_ml_worker_as_silence() {
        let _test_guard = DIARIZATION_GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!DIARIZATION_WORKER_ACTIVE.swap(true, Ordering::AcqRel));
        struct ResetWorkerFlag;
        impl Drop for ResetWorkerFlag {
            fn drop(&mut self) {
                DIARIZATION_WORKER_ACTIVE.store(false, Ordering::Release);
            }
        }
        let _reset = ResetWorkerFlag;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audible-while-ml-busy.wav");
        write_active_wav(&path);

        assert!(
            stem_has_audio(&path),
            "ML lease contention is not evidence that a capture stem is silent"
        );

        let primary = dir.path().join("call.mov");
        std::fs::write(&primary, b"synthetic primary").unwrap();
        write_active_wav(&dir.path().join("call.voice.wav"));
        write_active_wav(&dir.path().join("call.system.wav"));
        assert!(matches!(
            discover_stem_plan(&primary),
            Some(SourceAwareDiarizationPlan::FullStems(_))
        ));
    }

    #[test]
    fn stem_has_audio_rejects_signal_prefix_followed_by_decoder_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("truncated-after-signal.wav");
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&40_u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u32.to_le_bytes());
        wav.extend_from_slice(&2_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&4_u32.to_le_bytes());
        wav.extend_from_slice(&30_000_i16.to_le_bytes());
        std::fs::write(&path, wav).unwrap();

        assert!(!stem_has_audio(&path));
    }

    #[test]
    fn stem_has_audio_detects_speech_after_a_quiet_opening() {
        // #280: a far-field / AEC-equipped mic (USB conference speakerphone)
        // can open quiet while the far end speaks first, then carry real
        // speech. The presence check must scan past the opening rather than
        // giving up after a fixed probe window, otherwise a fully recoverable
        // recording is discarded as "empty".
        for (sample_rate, channels) in [(1_000, 1), (1_000, 2), (4_410, 1), (4_410, 2)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir
                .path()
                .join(format!("quiet-open-{sample_rate}-{channels}.wav"));
            // Silent well past the old 5-second opening probe, then speech.
            let quiet_frames = sample_rate as usize * (STEM_PROBE_SECS + 3);
            let total_frames = quiet_frames + sample_rate as usize * 2;
            write_i16_wav(&path, sample_rate, channels, total_frames, |frame, _| {
                if frame >= quiet_frames {
                    12_000
                } else {
                    0
                }
            });

            assert!(
                stem_has_audio(&path),
                "speech after a quiet opening must be detected for {sample_rate} Hz/{channels} ch (#280)"
            );
        }
    }

    #[test]
    fn stem_has_audio_detects_a_single_loud_sample() {
        // Presence, not sustained level: a lone loud sample clears the
        // 1-second-window RMS floor and counts as audio.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single-sample.wav");
        let sample_rate = 1_000;
        let frames = sample_rate as usize * 2;
        write_i16_wav(&path, sample_rate, 1, frames, |frame, _| {
            if frame + 1 == frames {
                32_000
            } else {
                0
            }
        });

        assert!(stem_has_audio(&path));
    }

    #[test]
    fn capture_signal_classifier_accepts_audible_stem_past_two_hours() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("three-hour-call.voice.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 1,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        for _ in 0..(2 * 60 * 60 + 1) {
            writer.write_sample(2_000_i16).unwrap();
        }
        writer.finalize().unwrap();

        assert_eq!(classify_stem_signal(&path), StemSignal::Signal);
    }

    #[test]
    fn capture_signal_classifier_keeps_invalid_distinct_from_silence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.voice.wav");
        std::fs::write(&path, vec![b'x'; 64 * 1024]).unwrap();

        assert!(matches!(
            classify_stem_signal(&path),
            StemSignal::Invalid(_)
        ));
    }

    #[test]
    fn audio_duration_secs_reads_wav_duration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("duration.wav");
        write_i16_wav(&path, 8_000, 1, 12_000, |_, _| 0);

        let duration = audio_duration_secs(&path).unwrap();
        assert!((duration - 1.5).abs() < 0.01, "duration={duration}");
    }

    #[test]
    fn audio_duration_secs_errors_on_malformed_audio() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("malformed.wav");
        std::fs::write(&path, b"not a wav").unwrap();

        assert!(audio_duration_secs(&path).is_err());
    }

    #[test]
    fn find_speaker_returns_correct_label() {
        let segments = vec![
            SpeakerSegment {
                speaker: "SPEAKER_0".into(),
                start: 0.0,
                end: 5.0,
            },
            SpeakerSegment {
                speaker: "SPEAKER_1".into(),
                start: 5.0,
                end: 10.0,
            },
        ];

        assert_eq!(find_speaker(2.5, &segments, false), "SPEAKER_0");
        assert_eq!(find_speaker(7.0, &segments, false), "SPEAKER_1");
        assert_eq!(find_speaker(15.0, &segments, false), "UNKNOWN");
    }

    #[test]
    fn find_speaker_gap_fallback_prefers_next_speaker() {
        // Segments with gaps — sorted by start time (as apply_speakers provides)
        let segments = vec![
            SpeakerSegment {
                speaker: "SPEAKER_0".into(),
                start: 0.045,
                end: 3.98,
            },
            SpeakerSegment {
                speaker: "SPEAKER_1".into(),
                start: 4.12,
                end: 8.5,
            },
        ];

        // Timestamp 0.0 falls 0.045s before first segment — within 0.5s tolerance
        assert_eq!(find_speaker(0.0, &segments, false), "SPEAKER_0");
        // Timestamp 4.0 falls in gap: 0.02s from A end, 0.12s from B start
        // Prefer next speaker (B) — they're about to talk
        assert_eq!(find_speaker(4.0, &segments, false), "SPEAKER_1");
        // Timestamp 8.6 is 0.1s past segment B — within 0.5s tolerance
        assert_eq!(find_speaker(8.6, &segments, false), "SPEAKER_1");
        // Timestamp 10.0 is 1.5s past segment B — beyond 0.5s tolerance
        assert_eq!(find_speaker(10.0, &segments, false), "UNKNOWN");
        // Timestamp 15.0 is far from any segment
        assert_eq!(find_speaker(15.0, &segments, false), "UNKNOWN");
    }

    #[test]
    fn find_speaker_silence_stays_unknown() {
        // Long silence gap between speakers — should NOT fabricate attribution
        let segments = vec![
            SpeakerSegment {
                speaker: "SPEAKER_0".into(),
                start: 0.0,
                end: 5.0,
            },
            SpeakerSegment {
                speaker: "SPEAKER_1".into(),
                start: 10.0,
                end: 15.0,
            },
        ];

        // Timestamp 7.0 is 2s from both segments — beyond tolerance
        assert_eq!(find_speaker(7.0, &segments, false), "UNKNOWN");
    }

    #[test]
    fn find_speaker_from_stems_allows_larger_forward_tolerance() {
        let segments = vec![
            SpeakerSegment {
                speaker: "SPEAKER_0".into(),
                start: 0.0,
                end: 5.0,
            },
            SpeakerSegment {
                speaker: "SPEAKER_1".into(),
                start: 8.8,
                end: 10.0,
            },
        ];

        assert_eq!(find_speaker(7.0, &segments, false), "UNKNOWN");
        assert_eq!(find_speaker(7.0, &segments, true), "SPEAKER_1");
    }

    #[test]
    fn apply_speakers_labels_transcript() {
        let transcript = "[0:00] Hello everyone\n[0:05] Thanks for joining\n";
        let result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 3.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 3.0,
                    end: 10.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.0,
            voice_dominant_ratio: 0.0,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };

        let labeled = apply_speakers(transcript, &result);
        assert!(labeled.contains("[SPEAKER_0 0:00]"));
        assert!(labeled.contains("[SPEAKER_1 0:05]"));
    }

    #[test]
    fn apply_speakers_preserves_explicit_abstention_through_onset_and_dominance() {
        let cases = [
            vec![
                SpeakerSegment {
                    speaker: "UNKNOWN".into(),
                    start: 0.045,
                    end: 1.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 1.0,
                    end: 10.0,
                },
            ],
            vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 10.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 0.0,
                    end: 1.0,
                },
            ],
        ];
        for segments in cases {
            for from_stems in [false, true] {
                let result = DiarizationResult {
                    segments: segments.clone(),
                    num_speakers: 2,
                    from_stems,
                    ..Default::default()
                };
                for transcript in [
                    "[0:00] Uncertain words.\n[0:03] Certain words.\n",
                    "[0:00] Uncertain words.\n",
                ] {
                    let output = apply_speakers(transcript, &result);
                    assert!(
                        output.contains("[UNKNOWN 0:00] Uncertain words."),
                        "{output}"
                    );
                    if transcript.contains("Certain words.") {
                        assert!(
                            output.contains("[SPEAKER_0 0:03] Certain words."),
                            "{output}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn dominant_unknown_is_not_an_attributed_speaker() {
        let segments = [
            SpeakerSegment {
                speaker: "SPEAKER_0".into(),
                start: 0.0,
                end: 2.0,
            },
            SpeakerSegment {
                speaker: "UNKNOWN".into(),
                start: 2.0,
                end: 10.0,
            },
        ];
        assert_eq!(dominant_speaker_label(&segments), None);
    }

    #[test]
    fn apply_speakers_first_unknown_inherits_next_speaker() {
        // Simulate Whisper starting at t=0 but diarization detecting speech
        // only from t=1.5 — the first line would be UNKNOWN without the fix
        let transcript = "[0:00] Hello\n[0:03] How are you\n[0:07] Good thanks\n";
        let result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 1.5,
                    end: 5.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 5.0,
                    end: 10.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.0,
            voice_dominant_ratio: 0.0,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };

        let labeled = apply_speakers(transcript, &result);
        // First segment inherits from the next attributed segment (SPEAKER_0)
        assert!(
            labeled.contains("[SPEAKER_0 0:00]"),
            "first UNKNOWN should inherit next speaker, got: {labeled}"
        );
        assert!(labeled.contains("[SPEAKER_0 0:03]"));
        assert!(labeled.contains("[SPEAKER_1 0:07]"));
    }

    #[test]
    fn apply_speakers_all_unknown_prefers_dominant_speaker() {
        let transcript = "[0:00] Short intro line\n";
        let result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 1.0,
                    end: 9.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 9.0,
                    end: 10.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.75,
            voice_dominant_ratio: 0.25,
            degraded_capture: None,
            from_stems: true,
            source_aware: true,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };

        let labeled = apply_speakers(transcript, &result);
        assert!(labeled.contains("[SPEAKER_1 0:00]"));
    }

    #[test]
    fn word_level_attribution_splits_mid_segment_speaker_changes_in_both_paths() {
        use crate::transcribe::TranscriptSegment;
        use crate::word_timing::WordTiming;

        let seg = TranscriptSegment {
            start: 0.0,
            end: 4.0,
            text: "Hold Pro at twenty-nine. Sounds good to me.".into(),
            words: vec![
                WordTiming {
                    start: 0.1,
                    end: 0.5,
                    text: "Hold".into(),
                },
                WordTiming {
                    start: 0.5,
                    end: 0.8,
                    text: "Pro".into(),
                },
                WordTiming {
                    start: 0.8,
                    end: 1.0,
                    text: "at".into(),
                },
                WordTiming {
                    start: 1.0,
                    end: 1.8,
                    text: "twenty-nine.".into(),
                },
                WordTiming {
                    start: 2.2,
                    end: 2.6,
                    text: "Sounds".into(),
                },
                WordTiming {
                    start: 2.6,
                    end: 3.0,
                    text: "good".into(),
                },
                WordTiming {
                    start: 3.0,
                    end: 3.2,
                    text: "to".into(),
                },
                WordTiming {
                    start: 3.2,
                    end: 3.8,
                    text: "me.".into(),
                },
            ],
        };
        let result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 2.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 2.0,
                    end: 4.5,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.5,
            voice_dominant_ratio: 0.5,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };

        // Path 1: process pipeline (`apply_speakers_with_segments`)
        let transcript = "[0:00] Hold Pro at twenty-nine. Sounds good to me.\n";
        let labeled = apply_speakers_with_segments(transcript, std::slice::from_ref(&seg), &result);
        assert_eq!(
            labeled,
            "[SPEAKER_0 0:00] Hold Pro at twenty-nine.\n[SPEAKER_1 0:02] Sounds good to me.\n"
        );

        // Path 2: `minutes transcribe --diarize` (`attribute_transcript_segments`)
        let attributed = attribute_transcript_segments(&[seg], &result);
        assert_eq!(attributed.len(), 2);
        assert_eq!(attributed[0].speaker.as_deref(), Some("SPEAKER_0"));
        assert_eq!(attributed[0].text, "Hold Pro at twenty-nine.");
        assert_eq!(attributed[1].speaker.as_deref(), Some("SPEAKER_1"));
        assert_eq!(attributed[1].text, "Sounds good to me.");
    }

    #[test]
    fn word_level_attribution_abstains_on_overlap_and_falls_back_on_text_mismatch() {
        use crate::transcribe::TranscriptSegment;
        use crate::word_timing::WordTiming;

        let seg = TranscriptSegment {
            start: 0.0,
            end: 3.0,
            text: "First overlap second".into(),
            words: vec![
                WordTiming {
                    start: 0.1,
                    end: 0.8,
                    text: "First".into(),
                },
                WordTiming {
                    start: 1.1,
                    end: 1.9,
                    text: "overlap".into(),
                },
                WordTiming {
                    start: 2.2,
                    end: 2.8,
                    text: "second".into(),
                },
            ],
        };
        let result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 2.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 1.0,
                    end: 3.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.5,
            voice_dominant_ratio: 0.5,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };

        // Words in simultaneous overlap stay UNKNOWN; clean words before/after attribute cleanly.
        let labeled = apply_speakers_with_segments(
            "[0:00] First overlap second\n",
            std::slice::from_ref(&seg),
            &result,
        );
        assert_eq!(
            labeled,
            "[SPEAKER_0 0:00] First\n[UNKNOWN 0:01] overlap\n[SPEAKER_1 0:02] second\n"
        );

        // If spelling correction edited the line so words no longer rejoin identically,
        // fall back cleanly without ever rewriting the edited transcript text.
        let edited = apply_speakers_with_segments(
            "[0:00] First OVERLAPPED second\n",
            std::slice::from_ref(&seg),
            &result,
        );
        assert_eq!(edited, "[SPEAKER_0 0:00] First OVERLAPPED second\n");
    }

    #[test]
    fn word_level_attribution_absorbs_unpunctuated_edge_bleed_but_keeps_punctuated_turns_and_overlap(
    ) {
        use crate::transcribe::TranscriptSegment;
        use crate::word_timing::WordTiming;

        let diarization = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 1.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 1.0,
                    end: 4.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.5,
            voice_dominant_ratio: 0.5,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };

        // 1. Leading 1-word unpunctuated bleed ("I") merges into the following speaker run.
        let leading_bleed = TranscriptSegment {
            start: 0.8,
            end: 3.0,
            text: "I will monitor the logs.".into(),
            words: vec![
                WordTiming {
                    start: 0.8,
                    end: 0.95,
                    text: "I".into(),
                },
                WordTiming {
                    start: 1.05,
                    end: 1.4,
                    text: "will".into(),
                },
                WordTiming {
                    start: 1.4,
                    end: 1.9,
                    text: "monitor".into(),
                },
                WordTiming {
                    start: 1.9,
                    end: 2.2,
                    text: "the".into(),
                },
                WordTiming {
                    start: 2.2,
                    end: 2.8,
                    text: "logs.".into(),
                },
            ],
        };
        let labeled_leading = apply_speakers_with_segments(
            "[0:00] I will monitor the logs.\n",
            std::slice::from_ref(&leading_bleed),
            &diarization,
        );
        assert_eq!(
            labeled_leading,
            "[SPEAKER_1 0:00] I will monitor the logs.\n"
        );

        // 2. Trailing 1-word unpunctuated bleed ("ship") merges when prev didn't end a sentence.
        let trailing_bleed = TranscriptSegment {
            start: 0.1,
            end: 1.3,
            text: "We should probably ship".into(),
            words: vec![
                WordTiming {
                    start: 0.1,
                    end: 0.3,
                    text: "We".into(),
                },
                WordTiming {
                    start: 0.3,
                    end: 0.6,
                    text: "should".into(),
                },
                WordTiming {
                    start: 0.6,
                    end: 0.95,
                    text: "probably".into(),
                },
                WordTiming {
                    start: 1.05,
                    end: 1.25,
                    text: "ship".into(),
                },
            ],
        };
        let labeled_trailing = apply_speakers_with_segments(
            "[0:00] We should probably ship\n",
            std::slice::from_ref(&trailing_bleed),
            &diarization,
        );
        assert_eq!(
            labeled_trailing,
            "[SPEAKER_0 0:00] We should probably ship\n"
        );

        // 3. Punctuated 1-word speaker turn ("Yes.") stays split cleanly.
        let punctuated_turn = TranscriptSegment {
            start: 0.4,
            end: 2.6,
            text: "Yes. Let us ship it.".into(),
            words: vec![
                WordTiming {
                    start: 0.4,
                    end: 0.9,
                    text: "Yes.".into(),
                },
                WordTiming {
                    start: 1.1,
                    end: 1.4,
                    text: "Let".into(),
                },
                WordTiming {
                    start: 1.4,
                    end: 1.7,
                    text: "us".into(),
                },
                WordTiming {
                    start: 1.7,
                    end: 2.1,
                    text: "ship".into(),
                },
                WordTiming {
                    start: 2.1,
                    end: 2.5,
                    text: "it.".into(),
                },
            ],
        };
        let labeled_punct = apply_speakers_with_segments(
            "[0:00] Yes. Let us ship it.\n",
            std::slice::from_ref(&punctuated_turn),
            &diarization,
        );
        assert_eq!(
            labeled_punct,
            "[SPEAKER_0 0:00] Yes.\n[SPEAKER_1 0:01] Let us ship it.\n"
        );

        // 4. Trailing unpunctuated word AFTER a finished sentence stays split (new turn start).
        let after_sentence = TranscriptSegment {
            start: 0.1,
            end: 1.4,
            text: "Let us ship it. Wait".into(),
            words: vec![
                WordTiming {
                    start: 0.1,
                    end: 0.3,
                    text: "Let".into(),
                },
                WordTiming {
                    start: 0.3,
                    end: 0.5,
                    text: "us".into(),
                },
                WordTiming {
                    start: 0.5,
                    end: 0.7,
                    text: "ship".into(),
                },
                WordTiming {
                    start: 0.7,
                    end: 0.95,
                    text: "it.".into(),
                },
                WordTiming {
                    start: 1.05,
                    end: 1.35,
                    text: "Wait".into(),
                },
            ],
        };
        let labeled_after_sentence = apply_speakers_with_segments(
            "[0:00] Let us ship it. Wait\n",
            std::slice::from_ref(&after_sentence),
            &diarization,
        );
        assert_eq!(
            labeled_after_sentence,
            "[SPEAKER_0 0:00] Let us ship it.\n[SPEAKER_1 0:01] Wait\n"
        );

        // 5. Explicit UNKNOWN overlap abstention is never absorbed even if 1 word & unpunctuated.
        let overlap_diarization = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 1.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 0.5,
                    end: 3.0,
                },
            ],
            ..diarization
        };
        let overlap_lead = TranscriptSegment {
            start: 0.6,
            end: 2.5,
            text: "Hold let us check.".into(),
            words: vec![
                WordTiming {
                    start: 0.6,
                    end: 0.9,
                    text: "Hold".into(),
                },
                WordTiming {
                    start: 1.1,
                    end: 1.5,
                    text: "let".into(),
                },
                WordTiming {
                    start: 1.5,
                    end: 1.9,
                    text: "us".into(),
                },
                WordTiming {
                    start: 1.9,
                    end: 2.4,
                    text: "check.".into(),
                },
            ],
        };
        let labeled_overlap = apply_speakers_with_segments(
            "[0:00] Hold let us check.\n",
            std::slice::from_ref(&overlap_lead),
            &overlap_diarization,
        );
        assert_eq!(
            labeled_overlap,
            "[UNKNOWN 0:00] Hold\n[SPEAKER_1 0:01] let us check.\n"
        );
    }

    #[test]
    fn word_level_attribution_shifts_interior_sentence_boundary_lag_forward() {
        use crate::transcribe::TranscriptSegment;
        use crate::word_timing::WordTiming;

        let diarization = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 2.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 2.0,
                    end: 5.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.5,
            voice_dominant_ratio: 0.5,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };

        // Long Parakeet-style window where pyannote's turn boundary lags slightly past
        // the end of SPEAKER_0's sentence, leaving "Will" attached to SPEAKER_0 while
        // SPEAKER_1 continues mid-sentence with lowercase "do.".
        let seg = TranscriptSegment {
            start: 0.0,
            end: 4.0,
            text: "Copy legal before 5. Will do. Talk morning.".into(),
            words: vec![
                WordTiming {
                    start: 0.1,
                    end: 0.5,
                    text: "Copy".into(),
                },
                WordTiming {
                    start: 0.5,
                    end: 0.9,
                    text: "legal".into(),
                },
                WordTiming {
                    start: 0.9,
                    end: 1.3,
                    text: "before".into(),
                },
                WordTiming {
                    start: 1.3,
                    end: 1.6,
                    text: "5.".into(),
                },
                WordTiming {
                    start: 1.7,
                    end: 1.95,
                    text: "Will".into(),
                },
                WordTiming {
                    start: 2.05,
                    end: 2.4,
                    text: "do.".into(),
                },
                WordTiming {
                    start: 2.5,
                    end: 3.0,
                    text: "Talk".into(),
                },
                WordTiming {
                    start: 3.0,
                    end: 3.6,
                    text: "morning.".into(),
                },
            ],
        };
        let labeled = apply_speakers_with_segments(
            "[0:00] Copy legal before 5. Will do. Talk morning.\n",
            std::slice::from_ref(&seg),
            &diarization,
        );
        assert_eq!(
            labeled,
            "[SPEAKER_0 0:00] Copy legal before 5.\n[SPEAKER_1 0:01] Will do. Talk morning.\n"
        );

        // When SPEAKER_1 starts a new capitalized sentence ("No,"), do NOT steal the trailing word.
        let seg_cap = TranscriptSegment {
            start: 0.0,
            end: 4.0,
            text: "Done. Wait No, stop now.".into(),
            words: vec![
                WordTiming {
                    start: 0.2,
                    end: 0.8,
                    text: "Done.".into(),
                },
                WordTiming {
                    start: 1.2,
                    end: 1.8,
                    text: "Wait".into(),
                },
                WordTiming {
                    start: 2.1,
                    end: 2.5,
                    text: "No,".into(),
                },
                WordTiming {
                    start: 2.5,
                    end: 3.0,
                    text: "stop".into(),
                },
                WordTiming {
                    start: 3.0,
                    end: 3.5,
                    text: "now.".into(),
                },
            ],
        };
        let labeled_cap = apply_speakers_with_segments(
            "[0:00] Done. Wait No, stop now.\n",
            std::slice::from_ref(&seg_cap),
            &diarization,
        );
        assert_eq!(
            labeled_cap,
            "[SPEAKER_0 0:00] Done. Wait\n[SPEAKER_1 0:02] No, stop now.\n"
        );
    }

    #[test]
    fn dominant_speaker_requires_clear_majority() {
        let segments = vec![
            SpeakerSegment {
                speaker: "SPEAKER_0".into(),
                start: 0.0,
                end: 5.0,
            },
            SpeakerSegment {
                speaker: "SPEAKER_1".into(),
                start: 5.0,
                end: 9.0,
            },
        ];
        assert_eq!(dominant_speaker_label(&segments), None);
    }

    #[test]
    fn stem_energy_correlation_collapses_to_single_speaker() {
        let voice_energy = vec![(0.0, 0.12), (1.0, 0.20), (2.0, 0.18), (3.0, 0.11)];
        let system_energy = vec![(0.0, 0.08), (1.0, 0.14), (2.0, 0.13), (3.0, 0.07)];

        let result = diarization_from_energy_windows(&voice_energy, &system_energy, 1.0, 0.85)
            .expect("correlated stems should still produce diarization");

        assert_eq!(result.num_speakers, 1);
        assert_eq!(result.segments.len(), 1);
        assert_eq!(result.segments[0].speaker, "SPEAKER_0");
        assert_eq!(result.segments[0].start, 0.0);
        assert_eq!(result.segments[0].end, 4.0);
    }

    #[test]
    fn stem_correlation_threshold_of_one_preserves_remote_label_on_open_speaker_bleed() {
        // Reproduces issue #157: open-speaker mic (Studio Display, laptop,
        // etc.) acoustically picks up multi-speaker system audio. The system
        // stem is louder than the mic (remote voices on speakers), and the
        // mic follows that waveform at lower amplitude — high correlation,
        // but system is the real source.
        //
        // At the default threshold (0.85) both correlation gates fire and
        // everything collapses to SPEAKER_0. Raising the threshold to 1.0
        // must suppress both the primary collapse (line ~418) and the
        // single-speaker relabel (line ~371), leaving the system-dominant
        // per-window attribution intact as SPEAKER_1.
        let voice_energy = vec![(0.0, 0.08), (1.0, 0.14), (2.0, 0.12), (3.0, 0.06)];
        let system_energy = vec![(0.0, 0.20), (1.0, 0.28), (2.0, 0.24), (3.0, 0.12)];

        // Default threshold → collapses to single SPEAKER_0 (the bug).
        let collapsed = diarization_from_energy_windows(&voice_energy, &system_energy, 1.0, 0.85)
            .expect("default threshold should produce a diarization result");
        assert_eq!(collapsed.segments.len(), 1);
        assert_eq!(collapsed.segments[0].speaker, "SPEAKER_0");

        // Raised threshold → correlation gates skipped, per-window attribution
        // wins, system-dominant windows stay labeled as the remote speaker.
        let preserved = diarization_from_energy_windows(&voice_energy, &system_energy, 1.0, 1.0)
            .expect("threshold=1.0 must not suppress diarization, only the collapse");
        assert_eq!(preserved.segments[0].speaker, "SPEAKER_1");
    }

    #[test]
    fn stem_energy_distinguishes_two_sources_when_patterns_diverge() {
        let voice_energy = vec![(0.0, 0.16), (1.0, 0.14), (2.0, 0.0), (3.0, 0.0)];
        let system_energy = vec![(0.0, 0.0), (1.0, 0.0), (2.0, 0.18), (3.0, 0.15)];

        let result = diarization_from_energy_windows(&voice_energy, &system_energy, 1.0, 0.85)
            .expect("distinct stem patterns should produce diarization");

        assert_eq!(result.num_speakers, 2);
        assert_eq!(result.segments.len(), 2);
        assert_eq!(result.segments[0].speaker, "SPEAKER_0");
        assert_eq!(result.segments[1].speaker, "SPEAKER_1");
    }

    #[test]
    fn has_sustained_remote_speech_requires_transcript_aligned_runs() {
        let result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 2.0,
                    end: 4.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 12.0,
                    end: 14.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 22.0,
                    end: 24.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.75,
            voice_dominant_ratio: 0.25,
            degraded_capture: None,
            from_stems: true,
            source_aware: true,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };
        let windows = vec![
            TranscriptWindow {
                start_secs: 1.0,
                end_secs: 5.0,
            },
            TranscriptWindow {
                start_secs: 11.0,
                end_secs: 15.0,
            },
            TranscriptWindow {
                start_secs: 21.0,
                end_secs: 25.0,
            },
        ];

        assert!(has_sustained_remote_speech(&result, Some(&windows)));
        assert!(!has_sustained_remote_speech(&result, None));
        assert!(!has_sustained_remote_speech(&result, Some(&[])));
    }

    #[test]
    fn has_sustained_remote_speech_filters_chimes_before_thresholds() {
        let result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 5.0,
                    end: 7.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 20.0,
                    end: 22.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 40.0,
                    end: 42.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 60.0,
                    end: 62.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.8,
            voice_dominant_ratio: 0.2,
            degraded_capture: None,
            from_stems: true,
            source_aware: true,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };
        let one_overlapping_window = vec![TranscriptWindow {
            start_secs: 5.5,
            end_secs: 6.5,
        }];

        assert!(!has_sustained_remote_speech(
            &result,
            Some(&one_overlapping_window)
        ));
    }

    #[test]
    fn has_sustained_remote_speech_accepts_long_transcript_aligned_remote_audio() {
        let result = DiarizationResult {
            segments: vec![SpeakerSegment {
                speaker: "SPEAKER_1".into(),
                start: 10.0,
                end: 42.0,
            }],
            num_speakers: 2,
            system_dominant_ratio: 0.9,
            voice_dominant_ratio: 0.1,
            degraded_capture: None,
            from_stems: true,
            source_aware: true,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };
        let windows = vec![TranscriptWindow {
            start_secs: 12.0,
            end_secs: 20.0,
        }];

        assert!(has_sustained_remote_speech(&result, Some(&windows)));
    }

    #[test]
    fn single_system_dominant_speaker_relabels_to_voice_when_mic_is_consistently_active() {
        let voice_energy = vec![(0.0, 0.020), (1.0, 0.024), (2.0, 0.018), (3.0, 0.022)];
        let system_energy = vec![(0.0, 0.050), (1.0, 0.060), (2.0, 0.045), (3.0, 0.055)];

        let result = diarization_from_energy_windows(&voice_energy, &system_energy, 1.0, 0.85)
            .expect("single dominant system speaker should still produce diarization");

        assert_eq!(result.num_speakers, 1);
        assert_eq!(result.segments.len(), 1);
        assert_eq!(result.segments[0].speaker, "SPEAKER_0");
    }

    #[test]
    fn single_system_dominant_speaker_stays_remote_when_mic_noise_is_uncorrelated() {
        let voice_energy = vec![(0.0, 0.020), (1.0, 0.006), (2.0, 0.019), (3.0, 0.007)];
        let system_energy = vec![(0.0, 0.050), (1.0, 0.048), (2.0, 0.047), (3.0, 0.051)];

        let result = diarization_from_energy_windows(&voice_energy, &system_energy, 1.0, 0.85)
            .expect("single dominant system speaker should still produce diarization");

        assert_eq!(result.num_speakers, 1);
        assert_eq!(result.segments.len(), 1);
        assert_eq!(result.segments[0].speaker, "SPEAKER_1");
    }

    #[test]
    fn remap_diarization_labels_rebases_remote_namespace() {
        let result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "remote-alex".into(),
                    start: 0.0,
                    end: 1.0,
                },
                SpeakerSegment {
                    speaker: "remote-sam".into(),
                    start: 1.0,
                    end: 2.0,
                },
                SpeakerSegment {
                    speaker: "remote-alex".into(),
                    start: 2.0,
                    end: 3.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.0,
            voice_dominant_ratio: 0.0,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::from([
                ("remote-alex".to_string(), vec![0.1, 0.2]),
                ("remote-sam".to_string(), vec![0.3, 0.4]),
            ]),
            speaker_embedding_segments: std::collections::HashMap::from([
                (
                    "remote-alex".to_string(),
                    vec![SpeakerEmbeddingSegment {
                        embedding: vec![0.1, 0.2],
                        embedding_seconds: 3.0,
                        speech_seconds: 3.0,
                    }],
                ),
                (
                    "remote-sam".to_string(),
                    vec![SpeakerEmbeddingSegment {
                        embedding: vec![0.3, 0.4],
                        embedding_seconds: 3.0,
                        speech_seconds: 3.0,
                    }],
                ),
            ]),
        };

        let remapped = remap_diarization_labels(&result, 1);
        assert_eq!(remapped.num_speakers, 2);
        assert_eq!(remapped.segments[0].speaker, "SPEAKER_1");
        assert_eq!(remapped.segments[1].speaker, "SPEAKER_2");
        assert_eq!(remapped.segments[2].speaker, "SPEAKER_1");
        assert!(remapped.speaker_embeddings.contains_key("SPEAKER_1"));
        assert!(remapped.speaker_embeddings.contains_key("SPEAKER_2"));
        assert!(remapped
            .speaker_embedding_segments
            .contains_key("SPEAKER_1"));
        assert!(remapped
            .speaker_embedding_segments
            .contains_key("SPEAKER_2"));
    }

    #[test]
    fn merge_remote_diarization_into_stem_result_keeps_local_and_splits_remote_windows() {
        let stem_result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 2.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 2.0,
                    end: 6.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 6.0,
                    end: 7.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 7.0,
                    end: 10.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.3,
            voice_dominant_ratio: 0.7,
            degraded_capture: None,
            from_stems: true,
            source_aware: true,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };
        let remote_result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_2".into(),
                    start: 2.1,
                    end: 3.6,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_3".into(),
                    start: 3.6,
                    end: 5.8,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_3".into(),
                    start: 7.2,
                    end: 8.4,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_2".into(),
                    start: 8.4,
                    end: 9.9,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.0,
            voice_dominant_ratio: 0.0,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::from([
                ("SPEAKER_2".to_string(), vec![0.1]),
                ("SPEAKER_3".to_string(), vec![0.2]),
            ]),
            speaker_embedding_segments: std::collections::HashMap::from([
                (
                    "SPEAKER_2".to_string(),
                    vec![SpeakerEmbeddingSegment {
                        embedding: vec![0.1],
                        embedding_seconds: 3.0,
                        speech_seconds: 3.0,
                    }],
                ),
                (
                    "SPEAKER_3".to_string(),
                    vec![SpeakerEmbeddingSegment {
                        embedding: vec![0.2],
                        embedding_seconds: 3.0,
                        speech_seconds: 3.0,
                    }],
                ),
            ]),
        };

        let merged = merge_remote_diarization_into_stem_result(&stem_result, &remote_result);
        assert_eq!(merged.num_speakers, 4);
        assert!(!merged.from_stems);
        assert!(merged.source_aware);
        assert_eq!(
            merged
                .segments
                .iter()
                .map(|segment| (segment.speaker.as_str(), segment.start, segment.end))
                .collect::<Vec<_>>(),
            vec![
                ("SPEAKER_0", 0.0, 2.0),
                ("SPEAKER_1", 2.0, 2.1),
                ("SPEAKER_2", 2.1, 3.6),
                ("SPEAKER_3", 3.6, 5.8),
                ("SPEAKER_1", 5.8, 6.0),
                ("SPEAKER_0", 6.0, 7.0),
                ("SPEAKER_1", 7.0, 7.2),
                ("SPEAKER_3", 7.2, 8.4),
                ("SPEAKER_2", 8.4, 9.9),
                ("SPEAKER_1", 9.9, 10.0),
            ]
        );
        assert!(merged.speaker_embeddings.contains_key("SPEAKER_2"));
        assert!(merged.speaker_embeddings.contains_key("SPEAKER_3"));
        assert!(merged.speaker_embedding_segments.contains_key("SPEAKER_2"));
        assert!(merged.speaker_embedding_segments.contains_key("SPEAKER_3"));
    }

    #[test]
    fn has_meaningful_remote_structure_rejects_noise_but_accepts_one_remote_speaker() {
        let weak_remote = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 2.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 2.0,
                    end: 2.4,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_2".into(),
                    start: 2.4,
                    end: 2.8,
                },
            ],
            num_speakers: 3,
            system_dominant_ratio: 0.7,
            voice_dominant_ratio: 0.3,
            degraded_capture: None,
            from_stems: true,
            source_aware: true,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };
        let single_remote = DiarizationResult {
            segments: vec![SpeakerSegment {
                speaker: "SPEAKER_2".into(),
                start: 1.0,
                end: 2.2,
            }],
            num_speakers: 1,
            system_dominant_ratio: 0.0,
            voice_dominant_ratio: 0.0,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };
        let strong_remote = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 1.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 1.0,
                    end: 1.7,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_2".into(),
                    start: 1.7,
                    end: 2.4,
                },
            ],
            num_speakers: 3,
            system_dominant_ratio: 0.7,
            voice_dominant_ratio: 0.3,
            degraded_capture: None,
            from_stems: true,
            source_aware: true,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };

        assert!(!has_meaningful_remote_structure(&weak_remote));
        assert!(has_meaningful_remote_structure(&single_remote));
        assert!(has_meaningful_remote_structure(&strong_remote));
    }

    #[test]
    fn merged_system_stem_label_is_useful_even_without_more_speakers() {
        let stem_result = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_0".into(),
                    start: 0.0,
                    end: 2.0,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_1".into(),
                    start: 2.0,
                    end: 5.0,
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.6,
            voice_dominant_ratio: 0.4,
            degraded_capture: None,
            from_stems: true,
            source_aware: true,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };
        let remote_result = DiarizationResult {
            segments: vec![SpeakerSegment {
                speaker: "SPEAKER_2".into(),
                start: 2.0,
                end: 5.0,
            }],
            num_speakers: 1,
            system_dominant_ratio: 0.0,
            voice_dominant_ratio: 0.0,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::from([(
                "SPEAKER_2".to_string(),
                vec![0.2],
            )]),
            speaker_embedding_segments: std::collections::HashMap::from([(
                "SPEAKER_2".to_string(),
                vec![SpeakerEmbeddingSegment {
                    embedding: vec![0.2],
                    embedding_seconds: 3.0,
                    speech_seconds: 3.0,
                }],
            )]),
        };

        let merged = merge_remote_diarization_into_stem_result(&stem_result, &remote_result);

        assert_eq!(merged.num_speakers, 2);
        assert!(has_meaningful_system_stem_labels(&merged));
        assert_eq!(
            merged
                .segments
                .iter()
                .map(|segment| (segment.speaker.as_str(), segment.start, segment.end))
                .collect::<Vec<_>>(),
            vec![("SPEAKER_0", 0.0, 2.0), ("SPEAKER_2", 2.0, 5.0)]
        );
    }

    #[test]
    fn diarize_returns_none_when_disabled() {
        let config = Config::default(); // engine = "none"
        let result = diarize(Path::new("/fake.wav"), &config);
        assert!(result.is_none());
    }

    #[test]
    fn apply_confirmed_names_rewrites_high_confidence() {
        let transcript = "[SPEAKER_1 0:00] Hello\n[SPEAKER_2 0:05] Hi there\n";
        let attributions = vec![
            SpeakerAttribution {
                speaker_label: "SPEAKER_1".into(),
                name: "Mat".into(),
                confidence: Confidence::High,
                source: AttributionSource::Manual,
            },
            SpeakerAttribution {
                speaker_label: "SPEAKER_2".into(),
                name: "Alex".into(),
                confidence: Confidence::Medium,
                source: AttributionSource::Deterministic,
            },
        ];
        let result = apply_confirmed_names(transcript, &attributions);
        assert!(result.contains("[Mat 0:00]"));
        assert!(result.contains("[SPEAKER_2 0:05]"));
    }

    #[test]
    fn apply_confirmed_names_no_high_is_noop() {
        let transcript = "[SPEAKER_1 0:00] Hello\n";
        let result = apply_confirmed_names(
            transcript,
            &[SpeakerAttribution {
                speaker_label: "SPEAKER_1".into(),
                name: "Mat".into(),
                confidence: Confidence::Medium,
                source: AttributionSource::Deterministic,
            }],
        );
        assert_eq!(result, transcript);
    }

    #[test]
    fn apply_confirmed_names_keeps_non_speech_events_anonymous() {
        let transcript =
            "[SPEAKER_1 0:00] [beep]\n[SPEAKER_1 0:01] Hello there\n[SPEAKER_1 0:02] [typing]\n";
        let result = apply_confirmed_names(
            transcript,
            &[SpeakerAttribution {
                speaker_label: "SPEAKER_1".into(),
                name: "Mat".into(),
                confidence: Confidence::High,
                source: AttributionSource::Manual,
            }],
        );

        assert!(result.contains("[SPEAKER_1 0:00] [beep]"));
        assert!(result.contains("[Mat 0:01] Hello there"));
        assert!(result.contains("[SPEAKER_1 0:02] [typing]"));
    }

    #[test]
    fn unknown_attribution_source_parses_and_roundtrips_verbatim() {
        // #595: `user-confirmed` is not a value Minutes emits, but the schema
        // doc's L3 label invited it and hand-edited files are a supported input.
        // An unrecognized provenance label must not make the document
        // unparseable, and must not be silently normalized on write-back.
        let yaml =
            "speaker_label: SPEAKER_1\nname: Alice\nconfidence: high\nsource: user-confirmed\n";
        let parsed: SpeakerAttribution =
            serde_yaml::from_str(yaml).expect("an unknown source must not abort the parse");

        assert_eq!(
            parsed.source,
            AttributionSource::Unknown("user-confirmed".into())
        );

        let rewritten = serde_yaml::to_string(&parsed).unwrap();
        assert!(
            rewritten.contains("user-confirmed"),
            "the original label must survive a rewrite, got: {rewritten}"
        );
        assert!(
            !rewritten.contains("unknown"),
            "the label must not be normalized away, got: {rewritten}"
        );
    }

    #[test]
    fn known_attribution_sources_still_parse_strictly() {
        // The lenient variant must not swallow the real vocabulary.
        for (raw, expected) in [
            ("deterministic", AttributionSource::Deterministic),
            ("llm", AttributionSource::Llm),
            ("enrollment", AttributionSource::Enrollment),
            ("manual", AttributionSource::Manual),
            ("ml-bleed-degraded", AttributionSource::MlBleedDegraded),
            ("stem-recovery", AttributionSource::StemRecovery),
        ] {
            let yaml = format!("speaker_label: S1\nname: A\nconfidence: high\nsource: {raw}\n");
            let parsed: SpeakerAttribution = serde_yaml::from_str(&yaml).unwrap();
            assert_eq!(
                parsed.source, expected,
                "{raw} must not fall through to Unknown"
            );
        }
    }

    #[test]
    fn speaker_attribution_roundtrips_yaml() {
        let attr = SpeakerAttribution {
            speaker_label: "SPEAKER_2".into(),
            name: "Sarah".into(),
            confidence: Confidence::High,
            source: AttributionSource::MlBleedDegraded,
        };
        let yaml = serde_yaml::to_string(&attr).unwrap();
        assert!(yaml.contains("ml-bleed-degraded"));
        let parsed: SpeakerAttribution = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed.confidence, Confidence::High);
        assert_eq!(parsed.source, AttributionSource::MlBleedDegraded);

        let recovered: AttributionSource = serde_yaml::from_str("stem-recovery").unwrap();
        assert_eq!(recovered, AttributionSource::StemRecovery);
    }

    #[test]
    fn diarize_returns_none_for_unknown_engine() {
        let mut config = Config::default();
        config.diarization.engine = "nonexistent".into();
        let result = diarize(Path::new("/fake.wav"), &config);
        assert!(result.is_none());
    }

    #[test]
    fn models_installed_returns_false_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.diarization.model_path = dir.path().join("missing-models");
        assert!(!models_installed(&config));
    }

    #[test]
    fn legacy_remains_the_default_model_set() {
        let config = Config::default();
        let model = diarization_model_for_config(&config);
        let embedding = embedding_model_for_config(&config);

        assert_eq!(config.diarization.model, DIARIZATION_MODEL_LEGACY);
        assert_eq!(model.name, DIARIZATION_MODEL_LEGACY);
        assert_eq!(model.segmentation_filename, SEGMENTATION_MODEL);
        assert_eq!(embedding.filename, "wespeaker_en_voxceleb_CAM++.onnx");
        assert_eq!(
            crate::voice::model_version(&config),
            "wespeaker_en_voxceleb_CAM++_v0.4"
        );
    }

    #[test]
    fn community_model_set_selects_compatible_pair_and_voice_model_id() {
        let mut config = Config::default();
        config.diarization.model = DIARIZATION_MODEL_COMMUNITY_1.into();
        config.diarization.embedding_model = "cam++-lm".into();

        let model = diarization_model_for_config(&config);
        let embedding = embedding_model_for_config(&config);
        assert_eq!(model.segmentation_filename, COMMUNITY_1_SEGMENTATION_MODEL);
        assert_eq!(embedding.filename, "embedding-community-1.onnx");
        assert_eq!(
            crate::voice::model_version(&config),
            "pyannote_community-1_wespeaker_resnet34_v1"
        );
    }

    #[test]
    fn models_installed_checks_only_the_selected_pair() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SEGMENTATION_MODEL), b"legacy-seg").unwrap();
        std::fs::write(
            dir.path().join("wespeaker_en_voxceleb_CAM++.onnx"),
            b"legacy-embedding",
        )
        .unwrap();

        let mut config = Config::default();
        config.diarization.model_path = dir.path().to_path_buf();
        assert!(models_installed(&config));

        config.diarization.model = DIARIZATION_MODEL_COMMUNITY_1.into();
        assert!(!models_installed(&config));
        std::fs::write(
            dir.path().join(COMMUNITY_1_SEGMENTATION_MODEL),
            b"community-seg",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("embedding-community-1.onnx"),
            b"community-embedding",
        )
        .unwrap();
        assert!(models_installed(&config));
    }

    #[test]
    fn discover_stem_plan_prefers_full_stems_when_both_are_present() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("call.mov");
        let voice = dir.path().join("call.voice.wav");
        let system = dir.path().join("call.system.wav");
        std::fs::write(&audio, b"mov").unwrap();
        write_active_wav(&voice);
        write_active_wav(&system);

        let plan = discover_stem_plan(&audio);
        assert_eq!(
            plan,
            Some(SourceAwareDiarizationPlan::FullStems(StemPaths {
                voice,
                system,
            }))
        );
    }

    #[test]
    fn discover_stem_plan_uses_system_only_when_voice_stem_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("call.mov");
        let system = dir.path().join("call.system.wav");
        std::fs::write(&audio, b"mov").unwrap();
        write_active_wav(&system);

        let plan = discover_stem_plan(&audio);
        assert_eq!(
            plan,
            Some(SourceAwareDiarizationPlan::SystemStemOnly(system))
        );
    }

    #[test]
    fn discover_stem_plan_keeps_system_only_path_for_direct_survivor() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("job-463.system.wav");
        write_i16_wav(&system, 16_000, 1, 16_000, |frame, _| {
            if frame % 16 < 8 {
                8_000
            } else {
                -8_000
            }
        });

        assert!(matches!(
            discover_stem_plan(&system),
            Some(SourceAwareDiarizationPlan::SystemStemOnly(path)) if path == system
        ));
    }

    #[test]
    fn system_stem_only_falls_back_to_full_audio_when_engine_fails() {
        let config = Config::default();
        let system_stem = Path::new("/tmp/call.system.wav");
        let audio = Path::new("/tmp/call.mov");
        let full_audio_result = DiarizationResult {
            segments: vec![SpeakerSegment {
                speaker: "SPEAKER_0".into(),
                start: 0.0,
                end: 1.0,
            }],
            num_speakers: 1,
            system_dominant_ratio: 0.0,
            voice_dominant_ratio: 0.0,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: std::collections::HashMap::new(),
            speaker_embedding_segments: std::collections::HashMap::new(),
        };
        let mut attempted_paths = Vec::new();

        let result = diarize_system_stem_with_full_audio_fallback(
            system_stem,
            audio,
            &config,
            "test-engine",
            |path, _config, _engine| {
                attempted_paths.push(path.to_path_buf());
                if path == audio {
                    Some(full_audio_result.clone())
                } else {
                    None
                }
            },
        );

        assert_eq!(
            attempted_paths,
            vec![system_stem.to_path_buf(), audio.to_path_buf()]
        );
        assert_eq!(result.unwrap().segments[0].speaker, "SPEAKER_0");
    }

    #[test]
    fn recovered_system_stem_engine_failure_never_reopens_original_mov() {
        let config = Config::default();
        let system_stem = Path::new("/minutes-private-audio/secret-capability.system.wav");
        let mut attempted_paths = Vec::new();

        let result = diarize_system_stem_with_full_audio_fallback(
            system_stem,
            system_stem,
            &config,
            "test-engine",
            |path, _config, _engine| {
                attempted_paths.push(path.to_path_buf());
                None
            },
        );

        assert!(result.is_none());
        assert_eq!(attempted_paths, vec![system_stem.to_path_buf()]);
        assert_eq!(
            crate::pipeline::private_audio_diagnostic_label(system_stem),
            "private-audio",
            "proof-bound diarization diagnostics must not expose the capability token"
        );
    }

    #[test]
    fn discover_stem_plan_rejects_voice_only_partial_stems() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("call.mov");
        let voice = dir.path().join("call.voice.wav");
        std::fs::write(&audio, b"mov").unwrap();
        write_active_wav(&voice);

        let plan = discover_stem_plan(&audio);
        assert_eq!(plan, None);
    }

    #[test]
    fn discover_stem_plan_detects_existing_silent_system_stem() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("call.wav");
        let voice = dir.path().join("call.voice.wav");
        let system = dir.path().join("call.system.wav");
        std::fs::write(&audio, b"wav").unwrap();
        write_active_wav(&voice);
        write_i16_wav(&system, 1_000, 1, 1_000, |_, _| 0);

        let plan = discover_stem_plan(&audio);

        assert_eq!(
            plan,
            Some(SourceAwareDiarizationPlan::SilentSystemStem(StemPaths {
                voice,
                system,
            }))
        );
    }

    #[test]
    fn primary_sparse_stem_result_skips_without_unknown_spam_and_sets_health() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("call.wav");
        let voice = dir.path().join("call.voice.wav");
        let system = dir.path().join("call.system.wav");
        let sample_rate = 1_000;
        let frames = 61_000;
        write_i16_wav(&audio, sample_rate, 1, frames, |_, _| 0);
        write_i16_wav(&voice, sample_rate, 1, frames, |_, _| 3_000);
        write_i16_wav(&system, sample_rate, 1, frames, |frame, _| {
            if frame < sample_rate as usize {
                3_000
            } else {
                0
            }
        });

        let config = Config::default();
        let transcript = "[0:00] First line\n[0:10] Second line\n";
        let windows = vec![
            TranscriptWindow {
                start_secs: 0.0,
                end_secs: 8.0,
            },
            TranscriptWindow {
                start_secs: 10.0,
                end_secs: 18.0,
            },
        ];
        let outcome = diarize_with_context(
            &audio,
            &config,
            DiarizationContext {
                purpose: DiarizationPurpose::PrimaryMeeting,
                transcript_windows: Some(&windows),
            },
        );

        let DiarizationOutcome::Skipped { reason } = outcome else {
            panic!("expected degraded primary capture to skip");
        };
        assert_eq!(reason.failure_kind, FailureKind::Sparse);
        assert_eq!(reason.capture_source, CaptureSource::System);
        let health: crate::markdown::RecordingHealth = reason.into();
        assert_eq!(health.capture_warnings.len(), 1);
        assert_eq!(health.capture_warnings[0].kind, FailureKind::Sparse);
        assert_eq!(health.capture_warnings[0].source, CaptureSource::System);
        assert_eq!(
            health.diarization_path,
            Some(crate::markdown::DiarizationPath::None)
        );
        assert!(!transcript.contains("[UNKNOWN"));
        assert!(!transcript.contains("[SPEAKER_0"));
    }

    #[test]
    fn primary_zero_system_stem_skips_without_unknown_spam_and_sets_health() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("call.wav");
        let voice = dir.path().join("call.voice.wav");
        let system = dir.path().join("call.system.wav");
        let sample_rate = 1_000;
        let frames = 61_000;
        write_i16_wav(&audio, sample_rate, 1, frames, |_, _| 0);
        write_i16_wav(&voice, sample_rate, 1, frames, |_, _| 3_000);
        write_i16_wav(&system, sample_rate, 1, frames, |_, _| 0);

        let config = Config::default();
        let transcript = "[0:00] First line\n[0:10] Second line\n";
        let windows = vec![
            TranscriptWindow {
                start_secs: 0.0,
                end_secs: 8.0,
            },
            TranscriptWindow {
                start_secs: 10.0,
                end_secs: 18.0,
            },
        ];
        let outcome = diarize_with_context(
            &audio,
            &config,
            DiarizationContext {
                purpose: DiarizationPurpose::PrimaryMeeting,
                transcript_windows: Some(&windows),
            },
        );

        let DiarizationOutcome::Skipped { reason } = outcome else {
            panic!("expected zero-system primary capture to skip");
        };
        assert_eq!(reason.failure_kind, FailureKind::Silent);
        assert_eq!(reason.capture_source, CaptureSource::System);
        assert_eq!(reason.system_active_ratio, Some(0.0));
        assert_eq!(reason.observed_signal.max_rms, 0.0);
        let health: crate::markdown::RecordingHealth = reason.into();
        assert_eq!(health.capture_warnings.len(), 1);
        assert_eq!(health.capture_warnings[0].kind, FailureKind::Silent);
        assert_eq!(health.capture_warnings[0].source, CaptureSource::System);
        assert_eq!(
            health.diarization_path,
            Some(crate::markdown::DiarizationPath::None)
        );
        assert!(!transcript.contains("[UNKNOWN"));
        assert!(!transcript.contains("[SPEAKER_0"));
    }

    #[test]
    fn degraded_voice_stem_ml_fallback_marks_multi_speaker_result_backend_agnostic_and_degraded() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("call.wav");
        let voice = dir.path().join("call.voice.wav");
        let system = dir.path().join("call.system.wav");
        let sample_rate = 1_000;
        let frames = 121_000;
        write_i16_wav(&audio, sample_rate, 1, frames, |_, _| 0);
        write_i16_wav(&voice, sample_rate, 1, frames, |_, _| 3_000);
        write_i16_wav(&system, sample_rate, 1, frames, |_, _| 0);

        let reason = silent_system_stem_degraded_capture(&system);
        let config = Config::default();
        let windows = vec![TranscriptWindow {
            start_secs: 0.0,
            end_secs: 8.0,
        }];
        let mut attempted_paths = Vec::new();
        let recovered = degraded_voice_stem_ml_fallback_with_runner(
            &audio,
            &voice,
            &config,
            Some("test-engine"),
            &reason,
            DiarizationContext {
                purpose: DiarizationPurpose::PrimaryMeeting,
                transcript_windows: Some(&windows),
            },
            |path, _config, _engine| {
                attempted_paths.push(path.to_path_buf());
                Some(DiarizationResult {
                    segments: vec![
                        SpeakerSegment {
                            speaker: "SPEAKER_0".into(),
                            start: 0.0,
                            end: 10.0,
                        },
                        SpeakerSegment {
                            speaker: "SPEAKER_1".into(),
                            start: 10.0,
                            end: 20.0,
                        },
                    ],
                    num_speakers: 2,
                    system_dominant_ratio: 0.0,
                    voice_dominant_ratio: 0.0,
                    degraded_capture: None,
                    from_stems: true,
                    source_aware: true,
                    speaker_embeddings: std::collections::HashMap::new(),
                    speaker_embedding_segments: std::collections::HashMap::new(),
                })
            },
        )
        .expect("expected degraded capture to recover through voice-stem ML");

        assert_eq!(attempted_paths, vec![voice]);
        assert!(!recovered.from_stems);
        assert!(!recovered.source_aware);
        assert_eq!(recovered.num_speakers, 2);
        assert_eq!(recovered.degraded_capture, Some(reason));
    }

    #[test]
    fn degraded_voice_stem_ml_fallback_rejects_single_speaker_result() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("call.wav");
        let voice = dir.path().join("call.voice.wav");
        let system = dir.path().join("call.system.wav");
        let sample_rate = 1_000;
        let frames = 121_000;
        write_i16_wav(&audio, sample_rate, 1, frames, |_, _| 0);
        write_i16_wav(&voice, sample_rate, 1, frames, |_, _| 3_000);
        write_i16_wav(&system, sample_rate, 1, frames, |_, _| 0);

        let reason = silent_system_stem_degraded_capture(&system);
        let config = Config::default();
        let mut attempted = false;
        let recovered = degraded_voice_stem_ml_fallback_with_runner(
            &audio,
            &voice,
            &config,
            Some("test-engine"),
            &reason,
            DiarizationContext {
                purpose: DiarizationPurpose::PrimaryMeeting,
                transcript_windows: None,
            },
            |_path, _config, _engine| {
                attempted = true;
                Some(DiarizationResult {
                    segments: vec![SpeakerSegment {
                        speaker: "SPEAKER_0".into(),
                        start: 0.0,
                        end: 20.0,
                    }],
                    num_speakers: 1,
                    system_dominant_ratio: 0.0,
                    voice_dominant_ratio: 0.0,
                    degraded_capture: None,
                    from_stems: true,
                    source_aware: true,
                    speaker_embeddings: std::collections::HashMap::new(),
                    speaker_embedding_segments: std::collections::HashMap::new(),
                })
            },
        );

        assert!(attempted);
        assert!(recovered.is_none());
    }

    #[test]
    fn degraded_voice_stem_ml_fallback_respects_two_minute_floor() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("call.wav");
        let voice = dir.path().join("call.voice.wav");
        let system = dir.path().join("call.system.wav");
        let sample_rate = 1_000;
        let frames = 90_000;
        write_i16_wav(&audio, sample_rate, 1, frames, |_, _| 0);
        write_i16_wav(&voice, sample_rate, 1, frames, |_, _| 3_000);
        write_i16_wav(&system, sample_rate, 1, frames, |_, _| 0);

        let reason = silent_system_stem_degraded_capture(&system);
        let config = Config::default();
        let mut attempted = false;
        let recovered = degraded_voice_stem_ml_fallback_with_runner(
            &audio,
            &voice,
            &config,
            Some("test-engine"),
            &reason,
            DiarizationContext {
                purpose: DiarizationPurpose::PrimaryMeeting,
                transcript_windows: None,
            },
            |_path, _config, _engine| {
                attempted = true;
                Some(DiarizationResult::default())
            },
        );

        assert!(recovered.is_none());
        assert!(!attempted);
    }

    #[test]
    fn config_recognizes_pyannote_rs_engine() {
        let mut config = Config::default();
        config.diarization.engine = "pyannote-rs".into();
        assert_eq!(config.diarization.engine, "pyannote-rs");
        assert_eq!(config.diarization.threshold, 0.4);
    }

    // ── l2_normalize tests ──────────────────────────────────────

    #[cfg(feature = "diarize")]
    #[test]
    fn l2_normalize_unit_vector() {
        let v = vec![3.0f32, 4.0];
        let n = l2_normalize(&v);
        let norm: f32 = n.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!(
            (norm - 1.0).abs() < 1e-6,
            "expected unit length, got {}",
            norm
        );
        assert!((n[0] - 0.6).abs() < 1e-6);
        assert!((n[1] - 0.8).abs() < 1e-6);
    }

    #[cfg(feature = "diarize")]
    #[test]
    fn l2_normalize_zero_vector() {
        let v = vec![0.0f32; 5];
        let n = l2_normalize(&v);
        assert_eq!(n, v, "zero vector should be returned as-is");
    }

    #[cfg(feature = "diarize")]
    #[test]
    fn l2_normalize_single_element() {
        let v = vec![7.0f32];
        let n = l2_normalize(&v);
        assert!((n[0] - 1.0).abs() < 1e-6);
    }

    #[cfg(feature = "diarize")]
    #[test]
    fn l2_normalize_negative_values() {
        let v = vec![-3.0f32, 4.0];
        let n = l2_normalize(&v);
        let norm: f32 = n.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-6);
        assert!(n[0] < 0.0, "sign should be preserved");
    }

    /// The segmentation model takes fixed 10 s windows, so a recording whose
    /// length is not an exact multiple of 10 s ends on a short window that must
    /// be zero-padded. Any real recording hits this.
    ///
    /// `zeroize` on a `Vec` wipes the buffer *and clears it to length 0*, so
    /// reusing the scratch buffer that way left nothing to copy into and
    /// panicked. The panic was swallowed by `catch_unwind`, the meeting shipped
    /// with no speaker labels, and nothing in the markdown said why.
    #[test]
    fn a_short_final_window_is_zero_padded_rather_than_panicking() {
        let window_size = 16_000 * 10;
        let mut scratch = zeroize::Zeroizing::new(vec![0.0f32; window_size]);

        // A 10.63 s recording: the tail is 630 ms of real audio.
        let tail: Vec<f32> = (0..10_080).map(|i| (i % 7) as f32 * 0.01).collect();
        fill_partial_window(&mut scratch, window_size, &tail);

        assert_eq!(
            scratch.len(),
            window_size,
            "the model requires a full-length window; a truncated buffer panics the caller"
        );
        assert_eq!(
            &scratch[..tail.len()],
            tail.as_slice(),
            "real audio must survive"
        );
        assert!(
            scratch[tail.len()..].iter().all(|sample| *sample == 0.0),
            "the tail beyond the real audio must be zero padding"
        );
    }

    /// The buffer is reused across recordings, so a longer tail must never see
    /// a previous recording's samples in the padding region.
    #[test]
    fn a_reused_window_never_leaks_the_previous_recordings_audio() {
        let window_size = 512;
        let mut scratch = zeroize::Zeroizing::new(vec![0.0f32; window_size]);

        let loud: Vec<f32> = vec![0.9; 400];
        fill_partial_window(&mut scratch, window_size, &loud);
        let quiet: Vec<f32> = vec![0.1; 100];
        fill_partial_window(&mut scratch, window_size, &quiet);

        assert_eq!(scratch.len(), window_size);
        assert_eq!(&scratch[..100], quiet.as_slice());
        assert!(
            scratch[100..].iter().all(|sample| *sample == 0.0),
            "the previous window's audio must not survive into the padding"
        );
    }

    /// End-to-end guard for the short-final-window panic, against the real
    /// segmentation model.
    ///
    /// The unit tests above pin the buffer contract; this one proves the whole
    /// path survives a recording whose length is not an exact multiple of the
    /// 10 s window, which is what actually reached users. Ignored by default
    /// because it needs the ONNX models from `minutes setup --diarization`.
    #[cfg(feature = "diarize")]
    #[ignore = "requires the local pyannote segmentation ONNX model; run with --features diarize --ignored"]
    #[test]
    fn real_segmentation_survives_a_non_multiple_of_ten_seconds() {
        let model =
            crate::config::Config::minutes_dir().join("models/diarization/segmentation-3.0.onnx");
        assert!(
            model.is_file(),
            "run `minutes setup --diarization` first: {}",
            model.display()
        );

        // 10.63 s: one full window plus a 630 ms tail. Exactly the shape that
        // panicked and silently produced zero speakers.
        let sample_rate = 16_000u32;
        let samples: Vec<f32> = (0..170_080)
            .map(|i| {
                let t = i as f32 / sample_rate as f32;
                (t * 220.0 * std::f32::consts::TAU).sin() * 0.3
            })
            .collect();
        assert_ne!(samples.len() % (sample_rate as usize * 10), 0);

        let options = ort::session::RunOptions::new().expect("run options");
        let segments = segment_speech(&samples, sample_rate, &model, &LEGACY_MODEL_SET, &options)
            .expect("segmentation must not panic or fail on a partial final window");
        // The assertion that matters is that we got here at all; the panic
        // previously escaped into catch_unwind and yielded zero speakers.
        let _ = segments;
    }
}
