//! Streaming and warm-offline dictation helpers for `engine = "transcribe"` (RFC 0011).
//!
//! Enforces the core Astra 6.3 architecture invariants:
//! - **P0-1 (Capture isolation):** `StreamingUtterancePump` accepts chunks via a
//!   bounded `try_send` queue so microphone capture and recovery WAV writes
//!   never block on slow inference or GPU stalls.
//! - **P0-3 (Session completeness):** `UtteranceOutcome` and
//!   `SessionCompleteness` block automatic combined paste and recovery WAV
//!   retirement whenever any speech-bearing utterance fails without fallback.
//! - **P0-4 (Privacy boundary):** Every worker lease and preload call runs
//!   `authorize_trust_boundary` before cache lookup or PCM dispatch.
//! - **P1-9 (Bounded offline & recovery decoding):** `split_pcm_bounded` and
//!   `read_recovery_wav_bounded` enforce the 60 s (`960_000` sample) offline
//!   ceiling independently of `engine-sherpa`.
//! - **P1-10 (Authoritative utterance PCM):** `UtteranceAudio` owns exact
//!   16 kHz mono PCM from 400 ms pre-roll through finalization and fallback.
//! - **P1-11 (Eligibility & language normalization):** Unified EN stays
//!   dictation-only and regional English tags normalize to bare `"en"`.
//! - **P2-2 (Vocabulary vs replacement separation):**
//!   `build_recognition_vocabulary` passes canonical dictionary values only
//!   and disables hints on `cleanup_engine = "none"` or `TerminalCode`.

use std::collections::HashSet;
use std::path::Path;

use crate::config::Config;
use crate::dictation_cleanup::CleanupEngine;
use crate::dictation_context::DictationTextMode;
use crate::error::MinutesError;
use crate::transcribe_engine::{self, CatalogModel, StreamPreset, DEFAULT_TRANSCRIBE_MODEL_ID};

/// Maximum samples per offline `minutes_transcribe_run_pcm` call (60 s @ 16 kHz mono).
pub const OFFLINE_CHUNK_MAX_SAMPLES: usize = 16_000 * 60;

/// Search window near the end of an offline chunk for a low-energy pause split (5 s).
const PAUSE_SPLIT_SEARCH_SAMPLES: usize = 16_000 * 5;

/// Bounded nonblocking queue depth between the capture thread and worker pump
/// (~3.2 s of 100 ms frames). Saturation abandons streaming for the current
/// utterance and recovers from complete retained `UtteranceAudio` (Astra P0-1).
pub const MAX_INFERENCE_QUEUE_CHUNKS: usize = 32;

/// Maximum vocabulary terms forwarded to `transcribe.cpp`.
const MAX_VOCAB_TERMS: usize = 512;

/// Maximum UTF-8 byte length of any single vocabulary term.
const MAX_VOCAB_TERM_BYTES: usize = 128;

/// Operating mode selected for `dictation.backend = "transcribe"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictationTranscribeMode {
    /// Native incremental committed/tentative streaming via `StreamBegin`/`Feed`/`Finalize`.
    Streaming,
    /// Persistent warm worker reusing `RunPcm` at utterance end (e.g. Parakeet v3 25-lang).
    WarmOffline,
}

/// Resolved execution plan shared across preflight, preload, live decode,
/// fallback, and recovery (RFC 0011 Section 2.4, Astra P1-11).
#[derive(Debug, Clone)]
pub struct DictationTranscribePlan {
    pub catalog: &'static CatalogModel,
    pub mode: DictationTranscribeMode,
    pub native_language_hint: Option<String>,
    pub stream_preset: Option<&'static StreamPreset>,
    pub backend: &'static str,
}

/// Resolve the active `transcribe` dictation plan from `config`.
///
/// - Rejects unsupported platform backends (e.g. `"metal"` on non-Apple-Silicon).
/// - Refuses Unified EN for explicit non-English languages and falls back to
///   installed `parakeet-tdt-0.6b-v3-q8_0` (`WarmOffline`) when it fits.
/// - Normalizes accepted regional English tags (`en-US` -> `Some("en")`) and
///   maps `None`/`""`/`"auto"` to `None`.
pub fn resolve_dictation_transcribe_plan(
    config: &Config,
) -> Result<DictationTranscribePlan, String> {
    let backend = transcribe_engine::backend_supported_on_this_platform(
        &config.transcription.transcribe_backend,
    )?;

    let requested =
        transcribe_engine::catalog_model_for_dictation(&config.dictation.transcribe_model)
            .ok_or_else(|| {
                format!(
                    "unknown or ineligible dictation transcribe_model '{}'",
                    config.dictation.transcribe_model
                )
            })?;

    let lang = config.transcription.language.as_deref();
    let catalog = if transcribe_engine::model_fits_language(requested, lang) {
        requested
    } else if requested.id != DEFAULT_TRANSCRIBE_MODEL_ID {
        let fallback = transcribe_engine::catalog_model_for_dictation(DEFAULT_TRANSCRIBE_MODEL_ID)
            .ok_or_else(|| "default Parakeet v3 catalog entry missing".to_string())?;
        if transcribe_engine::model_fits_language(fallback, lang)
            && transcribe_engine::model_installed_fast(config, fallback)
        {
            fallback
        } else {
            return Err(format!(
                "language '{}' is not supported by '{}' (supported: {})",
                lang.unwrap_or(""),
                requested.id,
                requested.languages.join(", ")
            ));
        }
    } else {
        return Err(format!(
            "language '{}' is not supported by '{}' (supported: {})",
            lang.unwrap_or(""),
            requested.id,
            requested.languages.join(", ")
        ));
    };

    let native_language_hint = transcribe_engine::normalize_native_language_hint(catalog, lang)?;

    let (mode, stream_preset) = if catalog.allow_streaming_dictation && catalog.supports_streaming {
        let preset = transcribe_engine::resolve_stream_preset(
            catalog,
            Some(&config.dictation.transcribe_stream_preset),
        )?;
        (DictationTranscribeMode::Streaming, Some(preset))
    } else {
        (DictationTranscribeMode::WarmOffline, None)
    };

    Ok(DictationTranscribePlan {
        catalog,
        mode,
        native_language_hint,
        stream_preset,
        backend,
    })
}

/// Authoritative owner of 16 kHz mono PCM for a single utterance from 400 ms
/// pre-roll through finalization and deferred fallback (Astra P1-10).
#[derive(Debug, Default)]
pub struct UtteranceAudio {
    samples: Vec<f32>,
}

impl UtteranceAudio {
    pub fn new() -> Self {
        Self {
            samples: Vec::new(),
        }
    }

    pub fn push(&mut self, chunk: &[f32]) {
        self.samples.extend_from_slice(chunk);
    }

    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn duration_secs(&self) -> f64 {
        (self.samples.len() as f64) / 16_000.0
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

/// Explicit outcome for one utterance so a failed middle utterance can never
/// silently disappear as `None` (RFC 0011 Section 5.2, Astra P0-3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UtteranceOutcome<T> {
    Complete(T),
    NoSpeech,
    Cancelled,
    RecoverableFailure(String),
}

/// Tracks whether an accumulated dictation session is complete enough to
/// deliver automatically and retire its recovery WAV (Astra P0-3).
#[derive(Debug, Default)]
pub struct SessionCompleteness {
    unresolved_failures: Vec<String>,
}

impl SessionCompleteness {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_outcome<T>(&mut self, outcome: &UtteranceOutcome<T>) {
        if let UtteranceOutcome::RecoverableFailure(reason) = outcome {
            self.unresolved_failures.push(reason.clone());
        }
    }

    pub fn has_unresolved_failure(&self) -> bool {
        !self.unresolved_failures.is_empty()
    }

    pub fn unresolved_failures(&self) -> &[String] {
        &self.unresolved_failures
    }

    /// Automatic combined delivery (and recovery WAV retirement) is allowed
    /// ONLY when zero speech-bearing utterances remain unresolved.
    pub fn allows_automatic_delivery(&self) -> bool {
        self.unresolved_failures.is_empty()
    }
}

/// Centralized recognition-biasing vocabulary builder shared across live and
/// recovery paths (RFC 0011 Section 6, Astra P2-2).
///
/// - Returns empty when `cleanup_engine == "none"` or `text_mode == TerminalCode`.
/// - Emits deduplicated canonical dictionary **values** only (never keys).
/// - Never attaches spelling-replacement extensions.
pub fn build_recognition_vocabulary(config: &Config, text_mode: DictationTextMode) -> Vec<String> {
    if CleanupEngine::parse(&config.dictation.cleanup_engine) == CleanupEngine::None
        || text_mode == DictationTextMode::TerminalCode
    {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for value in config.dictation.experience.dictionary.values() {
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_VOCAB_TERM_BYTES {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
            if out.len() >= MAX_VOCAB_TERMS {
                break;
            }
        }
    }
    out
}

/// Split a PCM slice into contiguous chunks no larger than `max_chunk_samples`,
/// preferring low-energy pause points near each boundary while guaranteeing
/// zero dropped or duplicated samples (`chunks.concat() == samples`).
pub fn split_pcm_bounded(samples: &[f32], max_chunk_samples: usize) -> Vec<&[f32]> {
    if samples.is_empty() || max_chunk_samples == 0 {
        return Vec::new();
    }
    if samples.len() <= max_chunk_samples {
        return vec![samples];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < samples.len() {
        let remaining = samples.len() - start;
        if remaining <= max_chunk_samples {
            chunks.push(&samples[start..]);
            break;
        }
        let hard_end = start + max_chunk_samples;
        let search_back = PAUSE_SPLIT_SEARCH_SAMPLES.min(max_chunk_samples / 2);
        let search_start = hard_end.saturating_sub(search_back).max(start + 1);
        let split_at = find_quiet_split_point(&samples[search_start..hard_end])
            .map(|rel| search_start + rel)
            .unwrap_or(hard_end);
        let end = split_at.max(start + 1).min(hard_end);
        chunks.push(&samples[start..end]);
        start = end;
    }
    chunks
}

fn find_quiet_split_point(window: &[f32]) -> Option<usize> {
    const FRAME: usize = 320; // 20 ms at 16 kHz
    if window.len() < FRAME * 2 {
        return None;
    }
    let mut best_energy = f32::INFINITY;
    let mut best_mid = None;
    let mut offset = 0;
    while offset + FRAME <= window.len() {
        let frame = &window[offset..offset + FRAME];
        let energy: f32 = frame.iter().map(|s| s * s).sum();
        if energy < best_energy {
            best_energy = energy;
            best_mid = Some(offset + FRAME / 2);
        }
        offset += FRAME;
    }
    best_mid
}

/// Stream a 16 kHz mono WAV file through a bounded chunk buffer (never loading
/// multi-minute recovery WAVs into memory all at once). Works independently of
/// `engine-sherpa` (RFC 0011 Section 5.4, Astra P1-9).
pub fn read_recovery_wav_bounded(
    path: &Path,
    max_chunk_samples: usize,
    mut on_chunk: impl FnMut(&[f32]) -> Result<(), MinutesError>,
) -> Result<f64, MinutesError> {
    if max_chunk_samples == 0 {
        return Err(MinutesError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "max_chunk_samples must be greater than zero",
        )));
    }
    let invalid = |detail: String| {
        MinutesError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, detail))
    };
    let mut reader = hound::WavReader::open(path).map_err(|e| invalid(e.to_string()))?;
    let spec = reader.spec();
    if spec.sample_rate != 16_000 || spec.channels != 1 {
        return Err(invalid(format!(
            "recovery audio is {} Hz, {} channel(s); expected 16 kHz mono",
            spec.sample_rate, spec.channels
        )));
    }

    let min_tail = if max_chunk_samples >= 32_000 {
        8_000
    } else {
        0
    };
    let flush_threshold = max_chunk_samples.saturating_add(min_tail);
    let mut buf = Vec::with_capacity(max_chunk_samples.min(64 * 1024));
    let mut total_samples: u64 = 0;

    let mut push_sample = |v: f32| -> Result<(), MinutesError> {
        buf.push(v);
        total_samples = total_samples.saturating_add(1);
        if buf.len() >= flush_threshold {
            // Keep `min_tail` samples buffered so EOF never strands a tiny tail
            // shorter than the minimum decode window (Astra P1-10).
            let emit_len = max_chunk_samples;
            on_chunk(&buf[..emit_len])?;
            buf.drain(..emit_len);
        }
        Ok(())
    };

    match spec.sample_format {
        hound::SampleFormat::Float => {
            for sample in reader.samples::<f32>() {
                let v = sample.map_err(|e| invalid(e.to_string()))?;
                push_sample(v)?;
            }
        }
        hound::SampleFormat::Int => {
            let scale = (1_i64 << (spec.bits_per_sample.clamp(1, 32) - 1)) as f32;
            for sample in reader.samples::<i32>() {
                let v = sample.map_err(|e| invalid(e.to_string()))?;
                push_sample(v as f32 / scale)?;
            }
        }
    }

    if buf.len() > max_chunk_samples {
        let mid = buf.len() / 2;
        on_chunk(&buf[..mid])?;
        on_chunk(&buf[mid..])?;
    } else if !buf.is_empty() {
        on_chunk(&buf)?;
    }
    Ok((total_samples as f64) / 16_000.0)
}

/// Whether the dynamic `minutes_transcribe` plugin library is available beside
/// this binary (always `false` when compiled without `engine-transcribe`).
pub fn transcribe_plugin_present() -> bool {
    #[cfg(feature = "engine-transcribe")]
    {
        crate::transcribe_plugin::plugin_available()
    }
    #[cfg(not(feature = "engine-transcribe"))]
    {
        false
    }
}

/// Filesystem-only check for whether the configured dictation GGUF model (or
/// eligible language fallback) is installed with its required license/notice
/// files and completion marker.
pub fn configured_dictation_model_installed(config: &Config) -> bool {
    let model = transcribe_engine::catalog_model_for_dictation(&config.dictation.transcribe_model)
        .unwrap_or_else(|| {
            transcribe_engine::catalog_model_for_dictation(
                transcribe_engine::DEFAULT_DICTATION_STREAM_MODEL_ID,
            )
            .expect("default dictation stream model must exist in catalog")
        });
    if transcribe_engine::model_fits_language(model, config.transcription.language.as_deref()) {
        return transcribe_engine::model_installed_fast(config, model);
    }
    transcribe_engine::catalog_model_for_dictation(DEFAULT_TRANSCRIBE_MODEL_ID)
        .filter(|fb| {
            transcribe_engine::model_fits_language(fb, config.transcription.language.as_deref())
        })
        .map(|fb| transcribe_engine::model_installed_fast(config, fb))
        .unwrap_or(false)
}

/// Whether `dictation.backend = "transcribe"` is compiled in, has a valid
/// plan/plugin, and has its verified model present on disk.
pub fn transcribe_dictation_ready(config: &Config) -> bool {
    if !cfg!(feature = "engine-transcribe") || !transcribe_plugin_present() {
        return false;
    }
    let Ok(plan) = resolve_dictation_transcribe_plan(config) else {
        return false;
    };
    transcribe_engine::model_installed_fast(config, plan.catalog)
}

/// Immediately retire the global persistent dictation transcribe worker (if
/// running) and invalidate any in-flight preload. Safe to call unconditionally
/// on builds without `engine-transcribe`.
pub fn shutdown_persistent_transcribe_worker() {
    #[cfg(feature = "engine-transcribe")]
    global_dictation_supervisor().retire_all();
}

/// Preload the configured `transcribe` dictation model into the persistent
/// supervised worker on the caller's background thread.
pub fn preload_dictation_transcribe_worker(config: &Config) {
    #[cfg(feature = "engine-transcribe")]
    {
        let trust_boundary = crate::transcribe_worker::AudioTrustBoundary::Standard;
        if let Err(err) = ensure_warm_worker_loaded(config, trust_boundary) {
            tracing::warn!(error = %err, "transcribe dictation preload failed");
        }
    }
    #[cfg(not(feature = "engine-transcribe"))]
    {
        let _ = config;
    }
}

#[cfg(feature = "engine-transcribe")]
fn global_dictation_supervisor() -> &'static crate::transcribe_worker::PersistentTranscribeSupervisor
{
    use std::sync::OnceLock;
    static SUPERVISOR: OnceLock<crate::transcribe_worker::PersistentTranscribeSupervisor> =
        OnceLock::new();
    SUPERVISOR.get_or_init(|| {
        crate::transcribe_worker::PersistentTranscribeSupervisor::new(
            crate::transcribe_worker::DEFAULT_IDLE_TTL,
        )
    })
}

#[cfg(feature = "engine-transcribe")]
fn worker_key_for_plan(
    plan: &DictationTranscribePlan,
    config: &Config,
    trust_boundary: crate::transcribe_worker::AudioTrustBoundary,
) -> Result<
    (
        crate::transcribe_worker::PersistentWorkerKey,
        crate::transcribe_worker::WorkerSpawnConfig,
        std::path::PathBuf,
    ),
    crate::transcribe_worker::TranscribeWorkerError,
> {
    crate::transcribe_worker::authorize_trust_boundary(trust_boundary)?;
    let mut spawn_cfg =
        crate::transcribe_worker::spawn_config_for_boundary(plan.backend, trust_boundary)?;
    let canonical_plugin_path = std::fs::canonicalize(&spawn_cfg.plugin_path)
        .unwrap_or_else(|_| spawn_cfg.plugin_path.clone());
    // Bind the warm cache key AND worker spawn verification to the plugin's
    // actual SHA-256 digest so in-place replacement invalidates the warm
    // worker immediately (Astra P2-15).
    if spawn_cfg.plugin_sha256.is_none() {
        let digest = transcribe_engine::sha256_file(&canonical_plugin_path)
            .map_err(crate::transcribe_worker::TranscribeWorkerError::PluginUnavailable)?;
        spawn_cfg.plugin_sha256 = Some(digest);
    }
    let weights_path = transcribe_engine::model_weights_path(config, plan.catalog);
    let key = crate::transcribe_worker::PersistentWorkerKey {
        canonical_plugin_path,
        expected_plugin_sha256: spawn_cfg.plugin_sha256.clone(),
        model_id: plan.catalog.id.to_string(),
        model_sha256: plan.catalog.weights.sha256.to_string(),
        allowed_backends: plan.backend.to_string(),
        trust_boundary,
    };
    Ok((key, spawn_cfg, weights_path))
}

#[cfg(feature = "engine-transcribe")]
fn ensure_warm_worker_loaded(
    config: &Config,
    trust_boundary: crate::transcribe_worker::AudioTrustBoundary,
) -> Result<(), crate::transcribe_worker::TranscribeWorkerError> {
    use crate::transcribe_worker::TranscribeWorkerError;
    use std::time::Duration;

    let plan =
        resolve_dictation_transcribe_plan(config).map_err(TranscribeWorkerError::EngineError)?;
    let (key, spawn_cfg, weights_path) = worker_key_for_plan(&plan, config, trust_boundary)?;
    let sup = global_dictation_supervisor();

    if let Some((gen, model_id, worker)) = sup.acquire_ready_lease(&key)? {
        sup.return_lease(gen, key, model_id, worker);
        return Ok(());
    }

    let (gen, to_retire) = sup.begin_load(key.clone())?;
    if let Some(old) = to_retire {
        old.shutdown_with_grace(crate::transcribe_worker::DEFAULT_SHUTDOWN_GRACE);
    }

    let mut worker = match crate::transcribe_worker::SupervisedTranscribeWorker::spawn(&spawn_cfg) {
        Ok(w) => w,
        Err(e) => {
            sup.abort_load(gen);
            return Err(e);
        }
    };
    let req = crate::transcribe_plugin::PluginModelLoadRequest {
        model_path: weights_path.to_string_lossy().into_owned(),
        model_id: plan.catalog.id.to_string(),
        model_sha256: plan.catalog.weights.sha256.to_string(),
        backend: plan.backend.to_string(),
        no_mmap: false,
    };
    let model_id = match worker.load_model(req, Duration::from_secs(30)) {
        Ok(id) => id,
        Err(e) => {
            sup.abort_load(gen);
            worker.shutdown_with_grace(crate::transcribe_worker::DEFAULT_SHUTDOWN_GRACE);
            return Err(e);
        }
    };
    if let Err(stale) = sup.finish_load(gen, key, model_id, worker) {
        stale.shutdown_with_grace(crate::transcribe_worker::DEFAULT_SHUTDOWN_GRACE);
    }
    Ok(())
}

#[cfg(feature = "engine-transcribe")]
fn acquire_or_spawn_lease(
    plan: &DictationTranscribePlan,
    config: &Config,
    trust_boundary: crate::transcribe_worker::AudioTrustBoundary,
) -> Result<
    crate::transcribe_worker::SupervisedWorkerLease,
    crate::transcribe_worker::TranscribeWorkerError,
> {
    use crate::transcribe_worker::TranscribeWorkerError;
    use std::time::Duration;

    let (key, spawn_cfg, weights_path) = worker_key_for_plan(plan, config, trust_boundary)?;
    let sup = global_dictation_supervisor();

    if let Some((gen, model_id, worker)) = sup.acquire_ready_lease(&key)? {
        return Ok(sup.wrap_lease(gen, key, model_id, worker));
    }

    // Wait briefly if another utterance is finishing its load/lease on the warm worker.
    if let Some((gen, model_id, worker)) =
        sup.wait_and_acquire_ready_lease(&key, Duration::from_secs(5))?
    {
        return Ok(sup.wrap_lease(gen, key, model_id, worker));
    }

    let (gen, to_retire) = sup.begin_load(key.clone())?;
    if let Some(old) = to_retire {
        old.shutdown_with_grace(crate::transcribe_worker::DEFAULT_SHUTDOWN_GRACE);
    }

    let mut worker = match crate::transcribe_worker::SupervisedTranscribeWorker::spawn(&spawn_cfg) {
        Ok(w) => w,
        Err(e) => {
            sup.abort_load(gen);
            return Err(e);
        }
    };
    let req = crate::transcribe_plugin::PluginModelLoadRequest {
        model_path: weights_path.to_string_lossy().into_owned(),
        model_id: plan.catalog.id.to_string(),
        model_sha256: plan.catalog.weights.sha256.to_string(),
        backend: plan.backend.to_string(),
        no_mmap: false,
    };
    let model_id = match worker.load_model(req, Duration::from_secs(30)) {
        Ok(id) => id,
        Err(e) => {
            sup.abort_load(gen);
            worker.shutdown_with_grace(crate::transcribe_worker::DEFAULT_SHUTDOWN_GRACE);
            return Err(e);
        }
    };
    // Transition Loading -> Ready -> Leased cleanly via supervisor.
    if let Err(stale) = sup.finish_load(gen, key.clone(), model_id, worker) {
        stale.shutdown_with_grace(crate::transcribe_worker::DEFAULT_SHUTDOWN_GRACE);
        return Err(TranscribeWorkerError::Cancelled(
            "worker retired during model load".into(),
        ));
    }
    match sup.acquire_ready_lease(&key)? {
        Some((g, m, w)) => Ok(sup.wrap_lease(g, key, m, w)),
        None => Err(TranscribeWorkerError::Cancelled(
            "worker evicted before lease acquisition".into(),
        )),
    }
}

/// Preview update pushed from the streaming pump to the capture loop without
/// ever blocking inference or capture (Astra P2-1).
#[cfg(feature = "engine-transcribe")]
#[derive(Debug, Clone)]
pub struct StreamingPreview {
    pub committed: String,
    pub tentative: String,
    pub revision: i32,
}

#[cfg(feature = "engine-transcribe")]
enum PumpMsg {
    Feed(Vec<f32>),
    Finalize,
    Cancel,
}

/// Decoupled per-utterance streaming inference pump.
///
/// The capture thread calls [`Self::try_push_chunk`] using `try_send`, so slow
/// inference or a wedged GPU can **never** overflow the microphone channel or
/// drop recovery WAV audio (RFC 0011 Section 5.1, Astra P0-1).
#[cfg(feature = "engine-transcribe")]
pub struct StreamingUtterancePump {
    cmd_tx: Option<std::sync::mpsc::SyncSender<PumpMsg>>,
    preview_rx: std::sync::mpsc::Receiver<StreamingPreview>,
    join: Option<std::thread::JoinHandle<()>>,
    result_rx: std::sync::mpsc::Receiver<
        Result<
            crate::transcribe_plugin::PluginStreamUpdate,
            crate::transcribe_worker::TranscribeWorkerError,
        >,
    >,
    cancel_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    cancel_slot:
        std::sync::Arc<std::sync::Mutex<Option<crate::transcribe_worker::OperationCancelHandle>>>,
    queue_saturated: bool,
    pump_disconnected: bool,
    resolved_model_id: String,
}

#[cfg(feature = "engine-transcribe")]
impl StreamingUtterancePump {
    /// Start a streaming utterance asynchronously on a dedicated pump thread.
    ///
    /// Returns immediately without spawning the worker or loading the model on
    /// the capture thread (Astra P0-1). All worker loading, `StreamBegin`,
    /// `StreamFeed`, and `StreamFinalize` work happens inside the pump thread
    /// under an RAII [`crate::transcribe_worker::SupervisedWorkerLease`] (Astra P2-13).
    pub fn start(
        plan: DictationTranscribePlan,
        config: Config,
        text_mode: DictationTextMode,
        trust_boundary: crate::transcribe_worker::AudioTrustBoundary,
    ) -> Result<Self, crate::transcribe_worker::TranscribeWorkerError> {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc, Mutex};
        use std::time::Duration;

        let resolved_model_id = plan.catalog.id.to_string();
        let vocab = build_recognition_vocabulary(&config, text_mode);
        let max_audio_samples = config
            .dictation
            .max_utterance_secs
            .clamp(1, 180)
            .saturating_mul(16_000);
        let preset_name = plan
            .stream_preset
            .map(|p| p.name.to_string())
            .unwrap_or_else(|| crate::transcribe_engine::DEFAULT_DICTATION_STREAM_PRESET.into());

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<PumpMsg>(MAX_INFERENCE_QUEUE_CHUNKS);
        let (preview_tx, preview_rx) = mpsc::sync_channel::<StreamingPreview>(1);
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag_worker = Arc::clone(&cancel_flag);
        let cancel_slot: Arc<Mutex<Option<crate::transcribe_worker::OperationCancelHandle>>> =
            Arc::new(Mutex::new(None));
        let cancel_slot_worker = Arc::clone(&cancel_slot);

        let stream_opts = crate::transcribe_plugin::PluginStreamOptions {
            preset: Some(preset_name),
            language: plan.native_language_hint.clone(),
            threads: None,
            commit_policy: Some("auto".into()),
            max_audio_samples: Some(max_audio_samples),
            vocabulary: vocab,
        };

        let join = std::thread::Builder::new()
            .name("minutes-dictation-stream-pump".into())
            .spawn(move || {
                if cancel_flag_worker.load(Ordering::SeqCst) {
                    let _ = result_tx.send(Err(
                        crate::transcribe_worker::TranscribeWorkerError::Cancelled(
                            "stream cancelled before worker lease acquisition".into(),
                        ),
                    ));
                    return;
                }

                // Lease acquisition (including cold load/hash) runs off the capture thread (P0-1).
                let mut lease = match acquire_or_spawn_lease(&plan, &config, trust_boundary) {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = result_tx.send(Err(err));
                        return;
                    }
                };
                if cancel_flag_worker.load(Ordering::SeqCst) {
                    let _ = result_tx.send(Err(
                        crate::transcribe_worker::TranscribeWorkerError::Cancelled(
                            "stream cancelled during worker load".into(),
                        ),
                    ));
                    return;
                }

                let (model_id, worker) = lease.parts_mut();
                let Some((op_id, cancel_handle)) = worker.next_op_cancel_handle() else {
                    let _ = result_tx.send(Err(
                        crate::transcribe_worker::TranscribeWorkerError::WorkerCrashed(
                            "worker stdin closed before stream_begin".into(),
                        ),
                    ));
                    return;
                };
                *cancel_slot_worker.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(cancel_handle.clone());
                if cancel_flag_worker.load(Ordering::SeqCst) {
                    cancel_handle.cancel();
                    let _ = result_tx.send(Err(
                        crate::transcribe_worker::TranscribeWorkerError::Cancelled(
                            "stream cancelled before stream_begin".into(),
                        ),
                    ));
                    return;
                }

                let stream_id =
                    match worker.stream_begin(model_id, op_id, stream_opts, Duration::from_secs(5))
                    {
                        Ok(id) => id,
                        Err(err) => {
                            let _ = result_tx.send(Err(err));
                            return;
                        }
                    };

                let mut fatal_err = None;
                let mut finalized = false;

                while let Ok(msg) = cmd_rx.recv() {
                    match msg {
                        PumpMsg::Feed(pcm) => {
                            if cancel_flag_worker.load(Ordering::SeqCst)
                                || cancel_handle.is_cancelled()
                            {
                                break;
                            }
                            match worker.stream_feed(stream_id, &pcm, Duration::from_secs(2)) {
                                Ok(update) => {
                                    if update.committed_changed || update.tentative_changed {
                                        // Coalescing preview push: never block inference.
                                        let _ = preview_tx.try_send(StreamingPreview {
                                            committed: update.committed_text.clone(),
                                            tentative: update.tentative_text.clone(),
                                            revision: update.revision,
                                        });
                                    }
                                    if update.state == "failed" || update.was_aborted {
                                        let _ = result_tx.send(Ok(update));
                                        finalized = true;
                                        break;
                                    }
                                }
                                Err(err) => {
                                    fatal_err = Some(err);
                                    break;
                                }
                            }
                        }
                        PumpMsg::Finalize => {
                            if cancel_flag_worker.load(Ordering::SeqCst)
                                || cancel_handle.is_cancelled()
                            {
                                break;
                            }
                            let res = worker.stream_finalize(stream_id, Duration::from_secs(10));
                            let _ = result_tx.send(res);
                            finalized = true;
                            break;
                        }
                        PumpMsg::Cancel => {
                            cancel_flag_worker.store(true, Ordering::SeqCst);
                            cancel_handle.cancel();
                            break;
                        }
                    }
                }

                if !finalized {
                    let _ = worker.stream_reset(stream_id, Duration::from_secs(2));
                    let err = fatal_err.unwrap_or_else(|| {
                        crate::transcribe_worker::TranscribeWorkerError::Cancelled(
                            "stream cancelled".into(),
                        )
                    });
                    let _ = result_tx.send(Err(err));
                }
                // `lease` drops here, returning or retiring the worker unconditionally.
            })
            .map_err(|e| {
                crate::transcribe_worker::TranscribeWorkerError::SpawnFailed(format!(
                    "stream pump thread: {e}"
                ))
            })?;

        Ok(Self {
            cmd_tx: Some(cmd_tx),
            preview_rx,
            join: Some(join),
            result_rx,
            cancel_flag,
            cancel_slot,
            queue_saturated: false,
            pump_disconnected: false,
            resolved_model_id,
        })
    }

    pub fn resolved_model_id(&self) -> &str {
        &self.resolved_model_id
    }

    pub fn is_saturated(&self) -> bool {
        self.queue_saturated
    }

    /// Nonblocking chunk submission. Distinguishes bounded queue saturation
    /// (`TrySendError::Full`) from pump exit/crash (`TrySendError::Disconnected`)
    /// so worker crashes never bypass `SessionCrashLatch` (Astra P0-1, P1-6).
    pub fn try_push_chunk(&mut self, pcm: Vec<f32>) -> bool {
        if self.queue_saturated || self.pump_disconnected {
            return false;
        }
        let Some(tx) = self.cmd_tx.as_ref() else {
            return false;
        };
        match tx.try_send(PumpMsg::Feed(pcm)) {
            Ok(()) => true,
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                self.queue_saturated = true;
                false
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                self.pump_disconnected = true;
                false
            }
        }
    }

    /// Drain the latest coalesced preview without blocking.
    pub fn drain_latest_preview(&self) -> Option<StreamingPreview> {
        let mut latest = None;
        while let Ok(p) = self.preview_rx.try_recv() {
            latest = Some(p);
        }
        latest
    }

    /// Signal immediate cooperative cancellation and drop the pump handle.
    pub fn cancel(mut self) {
        self.signal_cancel();
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.try_send(PumpMsg::Cancel);
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    fn signal_cancel(&self) {
        self.cancel_flag
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(handle) = self
            .cancel_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            handle.cancel();
        }
    }

    /// Finalize the streaming utterance, always collecting the terminal pump
    /// error when the pump disconnected so crashes are recorded on `latch`
    /// exactly once (Astra P0-1, P1-6).
    pub fn finalize(
        mut self,
        session_cancelled: bool,
        latch: &mut crate::transcribe_worker::SessionCrashLatch,
    ) -> Result<
        crate::transcribe_plugin::PluginStreamUpdate,
        crate::transcribe_worker::TranscribeWorkerError,
    > {
        use crate::transcribe_worker::TranscribeWorkerError;

        if session_cancelled {
            self.cancel();
            return Err(TranscribeWorkerError::Cancelled(
                "session cancelled before finalize".into(),
            ));
        }

        if self.queue_saturated {
            self.signal_cancel();
            if let Some(tx) = self.cmd_tx.take() {
                let _ = tx.try_send(PumpMsg::Cancel);
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
            if let Ok(Err(real_err)) = self.result_rx.try_recv() {
                latch.record_error(&real_err);
                if !matches!(real_err, TranscribeWorkerError::Cancelled(_)) {
                    return Err(real_err);
                }
            }
            return Err(TranscribeWorkerError::TimedOut(
                "streaming inference queue saturated; recovering from complete audio".into(),
            ));
        }

        if !self.pump_disconnected {
            if let Some(tx) = self.cmd_tx.take() {
                let _ = tx.send(PumpMsg::Finalize);
            }
        } else {
            self.cmd_tx.take();
        }

        let outcome = self.result_rx.recv().unwrap_or_else(|_| {
            Err(TranscribeWorkerError::WorkerCrashed(
                "stream pump exited before reporting final result".into(),
            ))
        });
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }

        match outcome {
            Ok(update) => {
                if !update.is_acceptable_final(session_cancelled) {
                    return Err(TranscribeWorkerError::IncompleteOutput(format!(
                        "streaming finalize rejected: state={} is_final={} aborted={} truncated={} err={:?}",
                        update.state,
                        update.is_final,
                        update.was_aborted,
                        update.truncated,
                        update.error_kind
                    )));
                }
                Ok(update)
            }
            Err(err) => {
                latch.record_error(&err);
                Err(err)
            }
        }
    }
}

#[cfg(feature = "engine-transcribe")]
impl Drop for StreamingUtterancePump {
    fn drop(&mut self) {
        self.signal_cancel();
        self.cmd_tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Decode complete utterance PCM using the warm persistent worker in bounded
/// `OFFLINE_CHUNK_MAX_SAMPLES` chunks (60 s ceiling, Astra P1-9).
#[cfg(feature = "engine-transcribe")]
pub fn decode_utterance_with_transcribe_offline(
    samples: &[f32],
    config: &Config,
    text_mode: DictationTextMode,
    trust_boundary: crate::transcribe_worker::AudioTrustBoundary,
    latch: &mut crate::transcribe_worker::SessionCrashLatch,
) -> Result<Option<(String, String)>, crate::transcribe_worker::TranscribeWorkerError> {
    use std::time::Duration;

    if samples.len() < 8_000 {
        return Ok(None);
    }
    let plan = resolve_dictation_transcribe_plan(config)
        .map_err(crate::transcribe_worker::TranscribeWorkerError::EngineError)?;
    let mut lease = acquire_or_spawn_lease(&plan, config, trust_boundary)?;
    let (model_id, worker) = lease.parts_mut();
    let vocab = build_recognition_vocabulary(config, text_mode);
    let mut parts = Vec::new();
    let mut last_err = None;

    for chunk in split_pcm_bounded(samples, OFFLINE_CHUNK_MAX_SAMPLES) {
        let opts = crate::transcribe_plugin::PluginRunOptions {
            language: plan.native_language_hint.clone(),
            threads: None,
            timestamps: Some("none".into()),
            vocabulary: vocab.clone(),
        };
        match worker.run_pcm(model_id, chunk, opts, Duration::from_secs(30)) {
            Ok(env) => {
                let text = env.text.trim();
                if !text.is_empty() {
                    parts.push(text.to_string());
                }
            }
            Err(err) => {
                latch.record_error(&err);
                last_err = Some(err);
                break;
            }
        }
    }

    lease.release();
    if let Some(err) = last_err {
        return Err(err);
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some((parts.join(" "), plan.catalog.id.to_string())))
    }
}

/// Reprocess a private recovery WAV through the supervised `transcribe` worker
/// using bounded streaming WAV reads (independent of `engine-sherpa`, Astra
/// P0-4 & P1-9).
#[cfg(feature = "engine-transcribe")]
pub fn decode_recovery_wav_with_transcribe(
    audio_path: &Path,
    config: &Config,
    text_mode: DictationTextMode,
) -> Result<Option<(String, f64, String)>, MinutesError> {
    use crate::error::TranscribeError;
    use crate::transcribe_worker::AudioTrustBoundary;
    use std::time::Duration;

    // Dictation recovery WAVs inherit the strictest restricted boundary on Linux.
    let trust_boundary = AudioTrustBoundary::PrivateRestricted;
    crate::transcribe_worker::authorize_trust_boundary(trust_boundary)
        .map_err(|e| MinutesError::from(TranscribeError::TranscriptionFailed(e.to_string())))?;

    let plan = resolve_dictation_transcribe_plan(config)
        .map_err(|e| MinutesError::from(TranscribeError::TranscriptionFailed(e)))?;
    let mut lease = acquire_or_spawn_lease(&plan, config, trust_boundary)
        .map_err(|e| MinutesError::from(TranscribeError::TranscriptionFailed(e.to_string())))?;
    let (model_id, worker) = lease.parts_mut();
    let vocab = build_recognition_vocabulary(config, text_mode);
    let mut parts = Vec::new();
    let res = read_recovery_wav_bounded(audio_path, OFFLINE_CHUNK_MAX_SAMPLES, |chunk| {
        if chunk.len() < 1_600 {
            return Ok(());
        }
        let opts = crate::transcribe_plugin::PluginRunOptions {
            language: plan.native_language_hint.clone(),
            threads: None,
            timestamps: Some("none".into()),
            vocabulary: vocab.clone(),
        };
        let env = worker
            .run_pcm(model_id, chunk, opts, Duration::from_secs(30))
            .map_err(|e| MinutesError::from(TranscribeError::TranscriptionFailed(e.to_string())))?;
        let text = env.text.trim();
        if !text.is_empty() {
            parts.push(text.to_string());
        }
        Ok(())
    });
    lease.release();
    let duration_secs = res?;
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some((
            parts.join(" "),
            duration_secs,
            plan.catalog.id.to_string(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_plan_normalizes_english_and_rejects_excluded_preset() {
        let mut cfg = Config::default();
        cfg.dictation.backend = "transcribe".into();
        cfg.dictation.transcribe_model =
            transcribe_engine::DEFAULT_DICTATION_STREAM_MODEL_ID.into();
        cfg.dictation.transcribe_stream_preset = "70-2-2".into();
        cfg.transcription.transcribe_backend = "cpu".into();
        cfg.transcription.language = Some("en-US".into());

        let plan = resolve_dictation_transcribe_plan(&cfg).unwrap();
        assert_eq!(plan.mode, DictationTranscribeMode::Streaming);
        assert_eq!(plan.native_language_hint.as_deref(), Some("en"));
        assert_eq!(plan.stream_preset.unwrap().name, "70-2-2");

        cfg.transcription.language = Some("auto".into());
        let auto_plan = resolve_dictation_transcribe_plan(&cfg).unwrap();
        assert_eq!(auto_plan.native_language_hint, None);

        cfg.dictation.transcribe_stream_preset = "70-1-0".into();
        assert!(resolve_dictation_transcribe_plan(&cfg).is_err());

        // Unsupported explicit non-English with no fallback v3 installed fails cleanly.
        let tmp = tempfile::tempdir().unwrap();
        cfg.transcription.model_path = tmp.path().to_path_buf();
        cfg.dictation.transcribe_stream_preset = "70-2-2".into();
        cfg.transcription.language = Some("ja".into());
        assert!(resolve_dictation_transcribe_plan(&cfg).is_err());
    }

    #[test]
    fn split_pcm_bounded_preserves_every_sample_across_duration_boundaries() {
        for secs in [59.9_f64, 60.0, 60.1, 120.0, 180.0] {
            let n = (secs * 16_000.0).round() as usize;
            let samples: Vec<f32> = (0..n).map(|i| ((i % 97) as f32) * 0.001).collect();
            let chunks = split_pcm_bounded(&samples, OFFLINE_CHUNK_MAX_SAMPLES);
            assert!(
                chunks.iter().all(|c| c.len() <= OFFLINE_CHUNK_MAX_SAMPLES),
                "chunk exceeded cap for {secs}s"
            );
            let total: usize = chunks.iter().map(|c| c.len()).sum();
            assert_eq!(total, n, "sample count mismatch for {secs}s");
        }
    }

    #[test]
    fn session_completeness_blocks_delivery_on_failed_middle_utterance() {
        let mut sc = SessionCompleteness::new();
        sc.record_outcome(&UtteranceOutcome::Complete("first"));
        assert!(sc.allows_automatic_delivery());
        sc.record_outcome(&UtteranceOutcome::<&str>::RecoverableFailure(
            "worker crashed".into(),
        ));
        sc.record_outcome(&UtteranceOutcome::Complete("third"));
        assert!(sc.has_unresolved_failure());
        assert!(!sc.allows_automatic_delivery());
        assert_eq!(sc.unresolved_failures().len(), 1);
    }

    #[test]
    fn recognition_vocabulary_uses_canonical_values_only_and_respects_modes() {
        let mut cfg = Config::default();
        cfg.dictation
            .experience
            .dictionary
            .insert("misspelled_key".into(), "Taura Health".into());
        cfg.dictation
            .experience
            .dictionary
            .insert("another_key".into(), "Taura Health".into());
        cfg.dictation
            .experience
            .dictionary
            .insert("k".into(), "Minutes".into());

        let vocab = build_recognition_vocabulary(&cfg, DictationTextMode::Unknown);
        assert!(vocab.contains(&"Taura Health".to_string()));
        assert!(vocab.contains(&"Minutes".to_string()));
        assert!(!vocab.contains(&"misspelled_key".to_string()));
        assert_eq!(vocab.len(), 2);

        assert!(build_recognition_vocabulary(&cfg, DictationTextMode::TerminalCode).is_empty());

        cfg.dictation.cleanup_engine = "none".into();
        assert!(build_recognition_vocabulary(&cfg, DictationTextMode::Unknown).is_empty());
    }

    #[test]
    fn read_recovery_wav_bounded_streams_chunks_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let wav_path = tmp.path().join("recovery.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav_path, spec).unwrap();
        for i in 0..5000_i16 {
            writer.write_sample(i % 1000).unwrap();
        }
        writer.finalize().unwrap();

        let mut seen_chunks = 0usize;
        let mut seen_samples = 0usize;
        let dur = read_recovery_wav_bounded(&wav_path, 1600, |chunk| {
            assert!(chunk.len() <= 1600);
            seen_chunks += 1;
            seen_samples += chunk.len();
            Ok(())
        })
        .unwrap();
        assert_eq!(seen_samples, 5000);
        assert_eq!(seen_chunks, 4);
        assert!((dur - (5000.0 / 16_000.0)).abs() < 1e-6);
    }

    #[test]
    fn bounded_inference_queue_never_blocks_capture_on_stall() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<f32>>(MAX_INFERENCE_QUEUE_CHUNKS);
        let mut utterance = UtteranceAudio::new();
        let mut dropped = 0usize;
        let chunk = vec![0.1f32; 1600];
        let start = std::time::Instant::now();
        for _ in 0..(MAX_INFERENCE_QUEUE_CHUNKS + 20) {
            utterance.push(&chunk);
            if tx.try_send(chunk.clone()).is_err() {
                dropped += 1;
            }
        }
        assert!(start.elapsed() < std::time::Duration::from_millis(200));
        assert_eq!(dropped, 20);
        // Authoritative UtteranceAudio preserved 100% of samples despite saturation.
        assert_eq!(
            utterance.len(),
            (MAX_INFERENCE_QUEUE_CHUNKS + 20) * chunk.len()
        );
        drop(rx);
    }

    #[test]
    fn failure_diagnostics_never_leak_dictation_sentinel_text() {
        const SENTINEL: &str = "TOP_SECRET_DICTATION_SENTINEL_94821";
        let outcome: UtteranceOutcome<String> =
            UtteranceOutcome::RecoverableFailure("streaming finalize rejected: truncated".into());
        let mut sc = SessionCompleteness::new();
        sc.record_outcome(&outcome);
        let diag = format!("{outcome:?} {:?}", sc.unresolved_failures());
        assert!(!diag.contains(SENTINEL));

        // Even when an error occurs while a caller holds sentinel transcript
        // text, the session completeness record carries only the failure reason.
        let complete = UtteranceOutcome::Complete(SENTINEL.to_string());
        let mut sc2 = SessionCompleteness::new();
        sc2.record_outcome(&complete);
        let failures_diag = format!("{:?}", sc2.unresolved_failures());
        assert!(!failures_diag.contains(SENTINEL));

        #[cfg(feature = "engine-transcribe")]
        {
            let update = crate::transcribe_plugin::PluginStreamUpdate {
                schema_version: 1,
                revision: 1,
                state: "failed".into(),
                committed_text: SENTINEL.into(),
                tentative_text: SENTINEL.into(),
                full_text: SENTINEL.into(),
                committed_changed: false,
                tentative_changed: false,
                is_final: true,
                was_aborted: true,
                truncated: true,
                input_received_ms: 1000,
                audio_committed_ms: 0,
                buffered_ms: 1000,
                error_kind: Some("internal".into()),
            };
            assert!(!update.is_acceptable_final(false));
            let formatted = format!(
                "streaming finalize rejected: state={} is_final={} aborted={} truncated={} err={:?}",
                update.state,
                update.is_final,
                update.was_aborted,
                update.truncated,
                update.error_kind
            );
            assert!(!formatted.contains(SENTINEL));
        }
    }

    #[test]
    fn read_recovery_wav_rebalances_short_tails_at_60s_boundaries() {
        for secs in [60.1_f64, 60.4, 120.1] {
            let tmp = tempfile::tempdir().unwrap();
            let wav_path = tmp.path().join("long.wav");
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let total = (secs * 16_000.0).round() as usize;
            let mut writer = hound::WavWriter::create(&wav_path, spec).unwrap();
            for i in 0..total {
                writer.write_sample((i % 500) as i16).unwrap();
            }
            writer.finalize().unwrap();

            let mut chunk_lens = Vec::new();
            let dur = read_recovery_wav_bounded(&wav_path, OFFLINE_CHUNK_MAX_SAMPLES, |chunk| {
                chunk_lens.push(chunk.len());
                Ok(())
            })
            .unwrap();
            assert_eq!(
                chunk_lens.iter().sum::<usize>(),
                total,
                "dropped samples for {secs}s"
            );
            assert!(
                chunk_lens
                    .iter()
                    .all(|&n| (8_000..=OFFLINE_CHUNK_MAX_SAMPLES).contains(&n)),
                "unexpected chunk lengths {chunk_lens:?} for {secs}s"
            );
            assert!((dur - secs).abs() < 1e-3);
        }
    }

    #[cfg(feature = "engine-transcribe")]
    #[test]
    fn disconnected_pump_preserves_worker_crash_and_trips_crash_latch() {
        use std::sync::atomic::AtomicBool;
        use std::sync::{mpsc, Arc, Mutex};

        let make_crashed_pump = || {
            let (cmd_tx, cmd_rx) = mpsc::sync_channel::<PumpMsg>(4);
            let (_preview_tx, preview_rx) = mpsc::sync_channel::<StreamingPreview>(1);
            let (result_tx, result_rx) = mpsc::sync_channel(1);
            drop(cmd_rx);
            result_tx
                .send(Err(
                    crate::transcribe_worker::TranscribeWorkerError::WorkerCrashed(
                        "segfault".into(),
                    ),
                ))
                .unwrap();
            StreamingUtterancePump {
                cmd_tx: Some(cmd_tx),
                preview_rx,
                join: None,
                result_rx,
                cancel_flag: Arc::new(AtomicBool::new(false)),
                cancel_slot: Arc::new(Mutex::new(None)),
                queue_saturated: false,
                pump_disconnected: false,
                resolved_model_id: "test".into(),
            }
        };

        let mut latch = crate::transcribe_worker::SessionCrashLatch::default();
        assert!(latch.allows_worker());

        let mut pump1 = make_crashed_pump();
        assert!(!pump1.try_push_chunk(vec![0.0; 1600]));
        assert!(!pump1.is_saturated());
        assert!(pump1.pump_disconnected);
        let err1 = pump1.finalize(false, &mut latch).unwrap_err();
        assert!(matches!(
            err1,
            crate::transcribe_worker::TranscribeWorkerError::WorkerCrashed(_)
        ));
        // Default latch allows one restart before tripping.
        assert!(latch.allows_worker());

        let mut pump2 = make_crashed_pump();
        assert!(!pump2.try_push_chunk(vec![0.0; 1600]));
        let err2 = pump2.finalize(false, &mut latch).unwrap_err();
        assert!(matches!(
            err2,
            crate::transcribe_worker::TranscribeWorkerError::WorkerCrashed(_)
        ));
        assert!(!latch.allows_worker());
    }
}
