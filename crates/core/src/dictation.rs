#[path = "dictation_cancellation.rs"]
mod cancellation;

use crate::apple_speech_session::AppleSpeechSession;
use crate::config::Config;
use crate::dictation_cleanup::{clean_dictation_text, CleanupEngine, CleanupOptions};
use crate::dictation_commands::{
    apply_explicit_voice_commands, DictationCommandProvenance, DictationCommandUtterance,
};
use crate::dictation_context::DictationTextMode;
pub use crate::dictation_transcribe::shutdown_persistent_transcribe_worker;
use crate::dictation_transcribe::{SessionCompleteness, UtteranceAudio, UtteranceOutcome};
use crate::error::{DictationError, MinutesError, TranscribeError};
use crate::markdown::{ContentType, Frontmatter, OutputStatus};
use crate::pid;
use crate::streaming::AudioStream;
use crate::streaming_whisper::{StreamingResult, StreamingWhisper};
use crate::vad::Vad;
use chrono::Local;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

// Stop/cancel must not wait for the next 100 ms capture frame. This is a
// control check interval, not an audio chunk size or a transcription cadence.
const CONTROL_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);

// ── Model preload cache ──────────────────────────────────────
//
// The whisper model takes 1-15s to load depending on size and system load.
// Preloading on app startup moves this cost to a background thread so the
// first dictation press goes straight to "Listening..." with zero delay.
//
// The cache holds one model at a time. If the user changes the dictation
// model in settings, the next preload_model() call replaces it.
// The model is taken out during a session and returned when done.

#[cfg(feature = "whisper")]
struct CachedModel {
    ctx: whisper_rs::WhisperContext,
    model_name: String,
}

#[cfg(feature = "whisper")]
static MODEL_CACHE: std::sync::LazyLock<std::sync::Mutex<Option<CachedModel>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

fn startup_debug(event: &str, model: Option<&str>, elapsed_ms: Option<u128>, note: Option<&str>) {
    let payload = serde_json::json!({
        "ts": chrono::Utc::now().to_rfc3339(),
        "event": event,
        "model": model,
        "elapsedMs": elapsed_ms,
        "note": note,
    });
    let path = Config::minutes_dir().join("dictation-startup-debug.jsonl");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{payload}");
    }
}

/// Preload the whisper model for dictation in the background.
/// Call this on app startup. Safe to call multiple times — skips if
/// the same model is already cached.
#[cfg(feature = "whisper")]
pub fn preload_model(config: &Config) -> Result<(), MinutesError> {
    let model_name = config.dictation.model.clone();
    let preload_start = Instant::now();
    startup_debug("preload_start", Some(&model_name), None, None);

    // Whisper below still streams partials; Parakeet v3 writes the final text.
    #[cfg(feature = "engine-sherpa")]
    if dictation_final_backend(config) == DictationFinalBackend::Sherpa {
        preload_sherpa_recognizer(config);
    } else {
        release_sherpa_dictation_recognizer();
    }

    // Opt-in persistent transcribe.cpp dictation worker (RFC 0011).
    if dictation_final_backend(config) == DictationFinalBackend::Transcribe {
        crate::dictation_transcribe::preload_dictation_transcribe_worker(config);
        return Ok(());
    } else {
        shutdown_persistent_transcribe_worker();
    }

    // Check if already cached with the same model
    if let Ok(cache) = MODEL_CACHE.lock() {
        if let Some(ref cached) = *cache {
            if cached.model_name == model_name {
                tracing::info!(model = %model_name, "dictation model already preloaded");
                startup_debug(
                    "preload_cache_hit",
                    Some(&model_name),
                    Some(preload_start.elapsed().as_millis()),
                    None,
                );
                return Ok(());
            }
        }
    }

    let model_path = crate::transcribe::resolve_model_path_for_dictation(config)?;
    tracing::info!(model = %model_path.display(), "preloading whisper model for dictation");

    let ctx = whisper_rs::WhisperContext::new_with_params(
        model_path
            .to_str()
            .ok_or_else(|| TranscribeError::ModelLoadError("invalid path".into()))?,
        crate::transcribe::whisper_context_params(),
    )
    .map_err(|e| TranscribeError::ModelLoadError(format!("{}", e)))?;

    if let Ok(mut cache) = MODEL_CACHE.lock() {
        *cache = Some(CachedModel {
            ctx,
            model_name: model_name.clone(),
        });
    }

    tracing::info!(model = %model_name, "dictation model preloaded successfully");
    startup_debug(
        "preload_done",
        Some(&model_name),
        Some(preload_start.elapsed().as_millis()),
        None,
    );
    Ok(())
}

/// Preload stub when whisper feature is disabled.
#[cfg(not(feature = "whisper"))]
pub fn preload_model(_config: &Config) -> Result<(), MinutesError> {
    Ok(())
}

/// Take the cached model out for use during a dictation session.
/// Returns None if no model is cached or the model name doesn't match.
#[cfg(feature = "whisper")]
fn take_cached_model(model_name: &str) -> Option<whisper_rs::WhisperContext> {
    let mut cache = MODEL_CACHE.lock().ok()?;
    let cached = cache.as_ref()?;
    if cached.model_name == model_name {
        cache.take().map(|c| c.ctx)
    } else {
        None
    }
}

/// Return a model to the cache after a dictation session.
#[cfg(feature = "whisper")]
fn return_model_to_cache(ctx: whisper_rs::WhisperContext, model_name: String) {
    if let Ok(mut cache) = MODEL_CACHE.lock() {
        *cache = Some(CachedModel { ctx, model_name });
    }
}

// ──────────────────────────────────────────────────────────────
// Dictation pipeline:
//
//   ┌─────────────┐
//   │ AudioStream  │──▶ 100ms chunks at 16kHz
//   └──────┬───────┘
//          │
//          ▼
//   ┌─────────────┐
//   │ VAD loop     │──▶ speaking? → accumulate Vec<f32>
//   │              │    silence?  → process_utterance()
//   │              │    yield?    → check recording.pid
//   └──────┬───────┘
//          │
//          ▼
//   ┌─────────────────────────────────┐
//   │ process_utterance()              │
//   │  ├─ batch whisper (preloaded)    │
//   │  ├─ write to destination         │
//   │  ├─ append daily note            │
//   │  ├─ save dictation file          │
//   │  └─ spawn async: LLM cleanup    │
//   └──────────────────────────────────┘
//
// State machine:
//   [Idle] ──start()──▶ [Listening] ──speech──▶ [Accumulating]
//     ▲                      │                       │
//     │                      │silence (no speech)     │silence
//     │                      │                       ▼
//     │                      │              [Processing]
//     │                      │                  │
//     │◀─────stop()/Esc──────┤◀─────────────────┘
//     │◀──recording.pid──────┘   (back to Listening)
// ──────────────────────────────────────────────────────────────

/// Result from processing a single dictation utterance.
#[derive(Debug, Clone)]
pub struct DictationResult {
    pub raw_text: String,
    pub text: String,
    /// Cleaned text before any explicit voice editing commands were applied.
    /// Present only when at least one command changed the output.
    pub pre_command_text: Option<String>,
    /// Local provenance for reversible, deterministic voice edits.
    pub commands_applied: Vec<DictationCommandProvenance>,
    pub text_mode: DictationTextMode,
    pub duration_secs: f64,
    pub destination: String,
    pub file_path: Option<PathBuf>,
    pub daily_note_appended: bool,
    /// Clipboard delivery result, when requested by the destination.
    pub clipboard_write: Option<Result<(), String>>,
    /// Backend that actually produced this text, after runtime fallback.
    pub engine_id: String,
    pub engine_descriptor_version: Option<String>,
}

/// Callback for dictation events (used by Tauri UI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictationEvent {
    /// The local transcription engine is available. `warm` means the model
    /// came from the in-process preload cache rather than being loaded on the
    /// dictation critical path.
    EngineReady {
        warm: bool,
    },
    Listening,
    Accumulating,
    Processing,
    /// Partial transcription (streaming mode) — text updates progressively.
    PartialText(String),
    /// Structured incremental streaming preview (RFC 0011 Section 5.5, P2-1).
    StreamingPartial {
        session_gen: u64,
        utterance_id: u64,
        committed: String,
        tentative: String,
        revision: i32,
    },
    /// Input level 0-100 for lightweight UI feedback.
    AudioLevel(u32),
    /// Silence countdown: total timeout ms, remaining ms.
    SilenceCountdown {
        total_ms: u64,
        remaining_ms: u64,
    },
    Success,
    Error,
    /// The configured dictation model is missing or incomplete.
    ModelMissing {
        /// Model identifier accepted by the corresponding setup command.
        model: String,
        /// Path where Minutes expected to find the model.
        expected_path: String,
        /// Exact command that installs or repairs the model.
        setup_command: String,
    },
    Cancelled,
    Yielded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DictationFinalBackend {
    Whisper,
    AppleSpeech,
    Parakeet,
    /// In-process Parakeet v3 (sherpa-onnx). Whisper still streams partials.
    Sherpa,
    /// Isolated persistent supervised `transcribe.cpp` worker (RFC 0011).
    Transcribe,
}

impl DictationFinalBackend {
    fn needs_utterance_samples(self) -> bool {
        matches!(
            self,
            Self::AppleSpeech | Self::Parakeet | Self::Sherpa | Self::Transcribe
        )
    }

    #[cfg(test)]
    fn provenance(self, config: &Config) -> (String, Option<String>) {
        self.provenance_with_resolved(config, None)
    }

    fn provenance_with_resolved(
        self,
        config: &Config,
        resolved_model_id: Option<&str>,
    ) -> (String, Option<String>) {
        match self {
            Self::Whisper => (
                format!("whisper:{}", config.dictation.model),
                Some(config.dictation.model.clone()),
            ),
            Self::AppleSpeech => ("apple-speech".into(), Some("apple-speech".into())),
            Self::Parakeet => ("parakeet".into(), Some("parakeet".into())),
            Self::Sherpa => ("sherpa:parakeet-v3".into(), Some("parakeet-v3".into())),
            Self::Transcribe => {
                let model_id = resolved_model_id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&config.dictation.transcribe_model);
                (format!("transcribe:{model_id}"), Some(model_id.to_string()))
            }
        }
    }
}

struct FinalizedDictation {
    transcript: StreamingResult,
    backend: DictationFinalBackend,
    resolved_model_id: Option<String>,
}

impl FinalizedDictation {
    fn new(transcript: StreamingResult, backend: DictationFinalBackend) -> Self {
        Self {
            transcript,
            backend,
            resolved_model_id: None,
        }
    }
}

/// Check that the configured dictation model is installed and usable.
///
/// This preflight performs filesystem-only checks and never opens an audio
/// device. A missing or truncated model is returned as the same event used by
/// interactive dictation surfaces.
pub fn preflight_model(config: &Config) -> Result<(), DictationEvent> {
    if config.dictation.backend == "transcribe" {
        if !cfg!(feature = "engine-transcribe") {
            return Err(DictationEvent::ModelMissing {
                model: config.dictation.transcribe_model.clone(),
                expected_path: "engine-transcribe feature".into(),
                setup_command: "Install a Minutes build compiled with engine-transcribe support"
                    .into(),
            });
        }
        if !crate::dictation_transcribe::transcribe_plugin_present() {
            #[cfg(feature = "engine-transcribe")]
            let expected_path = crate::transcribe_plugin::plugin_file_name().to_string();
            #[cfg(not(feature = "engine-transcribe"))]
            let expected_path = "minutes_transcribe plugin library".to_string();
            return Err(DictationEvent::ModelMissing {
                model: config.dictation.transcribe_model.clone(),
                expected_path,
                setup_command:
                    "Install the matching minutes-transcribe-plugin archive beside Minutes".into(),
            });
        }
        // Use the exact same language-resolved execution plan as runtime and
        // Settings (Astra P1-7).
        let plan = crate::dictation_transcribe::resolve_dictation_transcribe_plan(config).map_err(
            |reason| DictationEvent::ModelMissing {
                model: config.dictation.transcribe_model.clone(),
                expected_path: reason,
                setup_command: "minutes setup --transcribe-dictation".into(),
            },
        )?;
        if !crate::transcribe_engine::model_installed_fast(config, plan.catalog) {
            let setup_command = if plan.catalog.allow_streaming_dictation {
                "minutes setup --transcribe-dictation"
            } else {
                "minutes setup --transcribe"
            };
            return Err(DictationEvent::ModelMissing {
                model: plan.catalog.id.to_string(),
                expected_path: crate::transcribe_engine::model_weights_path(config, plan.catalog)
                    .display()
                    .to_string(),
                setup_command: setup_command.into(),
            });
        }
        return Ok(());
    }

    if config.dictation.backend == "parakeet" {
        let model = config.transcription.parakeet_model.clone();
        if crate::parakeet::resolve_model_file(config, &model).is_some() {
            return Ok(());
        }
        let expected_path = crate::parakeet::install_dir(config, &model)
            .join(crate::parakeet::default_model_filename(&model));
        return Err(DictationEvent::ModelMissing {
            setup_command: crate::transcription_coordinator::parakeet_setup_command(&model),
            model,
            expected_path: expected_path.display().to_string(),
        });
    }

    #[cfg(feature = "whisper")]
    {
        match crate::transcribe::resolve_model_path_for_dictation(config) {
            Ok(_) => Ok(()),
            Err(TranscribeError::ModelTruncated {
                path, model_name, ..
            }) => Err(DictationEvent::ModelMissing {
                setup_command: format!("rm \"{}\" && minutes setup --model {}", path, model_name),
                model: model_name,
                expected_path: path,
            }),
            Err(TranscribeError::ModelNotFound(_)) => {
                let model = config.dictation.model.clone();
                let expected_path = config
                    .transcription
                    .model_path
                    .join(format!("ggml-{model}.bin"));
                Err(DictationEvent::ModelMissing {
                    setup_command: format!("minutes setup --model {model}"),
                    model,
                    expected_path: expected_path.display().to_string(),
                })
            }
            Err(_) => Ok(()),
        }
    }

    #[cfg(not(feature = "whisper"))]
    Ok(())
}

/// Run the dictation pipeline. Blocks until stopped or silence timeout.
///
/// `stop_flag`: set to true to stop the session (Esc key, Ctrl-C, MCP stop).
/// `on_event`: callback for UI state updates.
/// `on_result`: callback when an utterance is processed (text + metadata).
pub fn run<F, G>(
    stop_flag: Arc<AtomicBool>,
    config: &Config,
    on_event: F,
    on_result: G,
) -> Result<(), MinutesError>
where
    F: FnMut(DictationEvent),
    G: FnMut(DictationResult),
{
    run_with_options(
        stop_flag,
        config,
        DictationRunOptions::default(),
        on_event,
        on_result,
    )
}

/// Session behavior that differs between autonomous CLI capture and an
/// explicitly controlled desktop shortcut gesture.
#[derive(Debug, Clone)]
pub struct DictationRunOptions {
    /// Generate partial-text previews while capturing. CLI callers display
    /// them; the compact desktop HUD has no visible partial-text consumer.
    pub emit_partials: bool,
    /// End the session after the configured post-speech silence interval.
    /// Desktop hold/locked gestures disable this because the gesture owns the
    /// end of the session; command-line capture retains the legacy timeout.
    pub auto_stop_on_silence: bool,
    /// When set at the same time as `stop_flag`, discard the entire session:
    /// do not finalize audio, write history/files, or deliver text.
    pub cancel_flag: Option<Arc<AtomicBool>>,
    /// Shared slot populated with the private incremental recovery WAV used by
    /// the desktop. Callers retire it only after text delivery succeeds.
    pub recovery_audio_path: Option<Arc<std::sync::Mutex<Option<PathBuf>>>>,
    /// Sparse local target hint for deterministic formatting. It contains no
    /// surrounding text and defaults to conservative prose when unknown.
    pub text_mode: DictationTextMode,
}

impl Default for DictationRunOptions {
    fn default() -> Self {
        Self {
            emit_partials: true,
            auto_stop_on_silence: true,
            cancel_flag: None,
            recovery_audio_path: None,
            text_mode: DictationTextMode::Unknown,
        }
    }
}

/// Acquire the cross-process dictation PID guard (exclusive flock held until
/// dropped). Desktop callers can acquire this BEFORE showing the dictation
/// overlay or capturing target focus so two Minutes processes (e.g.
/// `Minutes.app` and `Minutes Dev.app`) catching the same global hotkey cannot
/// both enter overlay setup or race on insertion.
pub fn acquire_pid_guard() -> Result<pid::PidGuard, MinutesError> {
    let dict_pid = pid::dictation_pid_path();
    pid::create_pid_guard(&dict_pid).map_err(|err| match err {
        crate::error::PidError::AlreadyRecording(existing) => {
            DictationError::AlreadyActive(existing).into()
        }
        other => other.into(),
    })
}

pub fn run_with_options<F, G>(
    stop_flag: Arc<AtomicBool>,
    config: &Config,
    options: DictationRunOptions,
    on_event: F,
    on_result: G,
) -> Result<(), MinutesError>
where
    F: FnMut(DictationEvent),
    G: FnMut(DictationResult),
{
    run_with_options_and_guard(stop_flag, config, options, None, on_event, on_result)
}

/// Same as [`run_with_options`], accepting an optional pre-acquired
/// [`pid::PidGuard`] from [`acquire_pid_guard`]. The guard (whether caller-
/// supplied or acquired here) holds the exclusive flock for the entire session
/// and releases/unlinks `dictation.pid` automatically on every exit path.
pub fn run_with_options_and_guard<F, G>(
    stop_flag: Arc<AtomicBool>,
    config: &Config,
    options: DictationRunOptions,
    preacquired_guard: Option<pid::PidGuard>,
    mut on_event: F,
    mut on_result: G,
) -> Result<(), MinutesError>
where
    F: FnMut(DictationEvent),
    G: FnMut(DictationResult),
{
    // Keep any caller-supplied PID guard alive for the whole function so even
    // early returns (sensitive meeting, model missing, conflict) release it.
    let mut _pid_guard = preacquired_guard;

    warn_ignored_destination_settings_once(config);

    crate::sensitive::ensure_inactive_for_recording()
        .map_err(|error| DictationError::SensitiveMeeting(error.to_string()))?;

    if let Err(event) = preflight_model(config) {
        on_event(event);
        return Ok(());
    }

    // Check for conflicts: recording must not be active
    if let Ok(Some(_)) = pid::check_recording() {
        return Err(DictationError::RecordingActive.into());
    }

    // Check for conflicts: live transcript must not be active. `inspect_pid_file`
    // so a session holding the PID under a mandatory Windows lock is detected. #258.
    let lt_pid = pid::live_transcript_pid_path();
    if pid::inspect_pid_file(&lt_pid).is_active() {
        return Err(DictationError::LiveTranscriptActive.into());
    }

    // Check for conflicts: a voice session must not be holding the microphone.
    let voice_pid = pid::voice_pid_path();
    if pid::inspect_pid_file(&voice_pid).is_active() {
        return Err(DictationError::VoiceActive.into());
    }

    // Acquire exclusive dictation PID guard if the caller did not already hold it.
    if _pid_guard.is_none() {
        _pid_guard = Some(acquire_pid_guard()?);
    }
    if let Err(error) = crate::sensitive::ensure_inactive_for_recording() {
        return Err(DictationError::SensitiveMeeting(error.to_string()).into());
    }

    // Ensure cleanup on all exit paths (dropping `_pid_guard` releases the flock
    // and unlinks `dictation.pid` even on panic).
    run_inner(stop_flag, config, &options, &mut on_event, &mut on_result)
}

fn run_inner<F, G>(
    stop_flag: Arc<AtomicBool>,
    config: &Config,
    options: &DictationRunOptions,
    on_event: &mut F,
    on_result: &mut G,
) -> Result<(), MinutesError>
where
    F: FnMut(DictationEvent),
    G: FnMut(DictationResult),
{
    let run_start = Instant::now();
    startup_debug("run_inner_start", Some(&config.dictation.model), None, None);
    let final_backend = dictation_final_backend(config);
    // A session keeps the backend it started with. If Parakeet v3 was switched
    // off meanwhile, free its recognizer when this session ends, however it ends.
    #[cfg(feature = "engine-sherpa")]
    let _sherpa_release = SherpaReleaseOnEnd(final_backend == DictationFinalBackend::Sherpa);
    // Session-scoped Apple Speech capability latch: the worker runs in a separate
    // XPC process, so a crash on an incapable device is failure-isolated and we
    // fall back to Whisper. Without this latch each utterance would re-spawn the
    // worker only to crash again; the first failure switches the rest of the
    // session to Whisper. Dormant while the transport gate stays closed (the
    // backend never resolves to apple-speech today), armed for when it opens.
    let apple_session = AppleSpeechSession::new();

    // Try to use preloaded model, fall back to loading on demand
    #[cfg(feature = "whisper")]
    let model_name = config.dictation.model.clone();
    #[cfg(feature = "whisper")]
    let (whisper_ctx, engine_warm) = if let Some(ctx) = take_cached_model(&model_name) {
        tracing::info!(model = %model_name, "using preloaded whisper model");
        startup_debug(
            "model_cache_hit",
            Some(&model_name),
            Some(run_start.elapsed().as_millis()),
            None,
        );
        (Some(ctx), true)
    } else {
        let load_start = Instant::now();
        startup_debug(
            "model_cache_miss_load_start",
            Some(&model_name),
            Some(run_start.elapsed().as_millis()),
            None,
        );
        match crate::transcribe::resolve_model_path_for_dictation(config) {
            Ok(model_path) => {
                tracing::info!(model = %model_path.display(), "loading whisper model on demand");
                let context = whisper_rs::WhisperContext::new_with_params(
                    model_path
                        .to_str()
                        .ok_or_else(|| TranscribeError::ModelLoadError("invalid path".into()))?,
                    crate::transcribe::whisper_context_params(),
                );
                match context {
                    Ok(context) => {
                        tracing::info!("whisper model loaded for dictation session");
                        startup_debug(
                            "model_load_done",
                            Some(&model_name),
                            Some(load_start.elapsed().as_millis()),
                            None,
                        );
                        (Some(context), false)
                    }
                    Err(error)
                        if matches!(
                            final_backend,
                            DictationFinalBackend::Parakeet | DictationFinalBackend::Transcribe
                        ) =>
                    {
                        tracing::warn!(
                            error = %error,
                            "whisper partial model could not load; continuing with configured non-Whisper dictation"
                        );
                        (None, false)
                    }
                    Err(error) => {
                        return Err(TranscribeError::ModelLoadError(error.to_string()).into())
                    }
                }
            }
            Err(error)
                if matches!(
                    final_backend,
                    DictationFinalBackend::Parakeet | DictationFinalBackend::Transcribe
                ) =>
            {
                tracing::info!(
                    error = %error,
                    "whisper partials unavailable; continuing with configured non-Whisper dictation"
                );
                (None, false)
            }
            Err(error) => return Err(error.into()),
        }
    };

    #[cfg(not(feature = "whisper"))]
    return Err(
        TranscribeError::ModelLoadError("dictation requires the whisper feature".into()).into(),
    );

    on_event(DictationEvent::EngineReady { warm: engine_warm });

    // Start audio stream
    #[cfg(feature = "whisper")]
    {
        let device_override = config.recording.device.as_deref();
        let permission_preflight = crate::capture::preflight_microphone_only();
        if let Some(reason) = permission_preflight.blocking_reason {
            return Err(DictationError::PermissionBlocked(reason).into());
        }
        for warning in permission_preflight.warnings {
            tracing::warn!(warning = %warning, "dictation microphone permission preflight warning");
        }
        // Undecided permission: ask explicitly before opening the device, so a
        // hidden or missing prompt ends in a clear error instead of a capture
        // that waits forever and ignores Escape.
        if crate::macos_permissions::microphone_status()
            == crate::macos_permissions::MacPermissionStatus::NotDetermined
        {
            use crate::macos_permissions::MicrophoneRequestOutcome;
            startup_debug(
                "microphone_permission_request",
                Some(&model_name),
                None,
                None,
            );
            let outcome = crate::macos_permissions::request_microphone_access(
                &|| {
                    stop_flag.load(Ordering::Relaxed)
                        || cancellation::requested(options.cancel_flag.as_deref())
                },
                MICROPHONE_PERMISSION_WAIT,
            );
            startup_debug(
                "microphone_permission_answer",
                Some(&model_name),
                None,
                Some(&format!("{outcome:?}")),
            );
            match outcome {
                MicrophoneRequestOutcome::Granted => {}
                MicrophoneRequestOutcome::Cancelled => {
                    on_event(DictationEvent::Cancelled);
                    return Ok(());
                }
                MicrophoneRequestOutcome::Denied => {
                    return Err(DictationError::PermissionBlocked(
                        "Microphone access is off for Minutes. Turn it on in System Settings > Privacy & Security > Microphone.".into(),
                    )
                    .into());
                }
                MicrophoneRequestOutcome::TimedOut => {
                    return Err(DictationError::PermissionBlocked(
                        "macOS did not answer the microphone permission request. Check System Settings > Privacy & Security > Microphone, then try again.".into(),
                    )
                    .into());
                }
            }
        }

        let audio_start = Instant::now();
        startup_debug(
            "audio_stream_start",
            Some(&model_name),
            Some(run_start.elapsed().as_millis()),
            device_override,
        );
        let mut stream = start_audio_stream(config)?;
        startup_debug(
            "audio_stream_done",
            Some(&model_name),
            Some(audio_start.elapsed().as_millis()),
            Some(&stream.device_name),
        );
        tracing::info!(device = %stream.device_name, "dictation audio stream started");
        let mut recovery_capture = if let Some(path_slot) = &options.recovery_audio_path {
            let capture = crate::dictation_memory::DictationRecoveryCapture::create()?;
            match path_slot.lock() {
                Ok(mut slot) => *slot = Some(capture.path().to_path_buf()),
                Err(poisoned) => *poisoned.into_inner() = Some(capture.path().to_path_buf()),
            }
            Some(capture)
        } else {
            None
        };
        crate::events::append_event(crate::events::recording_started_event(
            None,
            "dictation",
            ["audio.capture", "dictation"],
        ));

        // Device change monitor for auto-reconnection. Pinned when the user
        // supplied an explicit device override.
        let mut device_monitor = if device_override.is_some()
            || config.dictation.experience.microphone_mode != "shared"
        {
            crate::device_monitor::DeviceMonitor::pinned(&stream.device_name)
        } else {
            crate::device_monitor::DeviceMonitor::new(&stream.device_name)
        };

        let mut vad = Vad::new();
        let mut streaming = StreamingWhisper::with_partial_max_secs(
            config.transcription.language.clone(),
            config.transcription.partial_max_secs,
        )
        .with_recognition_hint(
            if config.dictation.cleanup_engine == "none"
                || options.text_mode == DictationTextMode::TerminalCode
            {
                String::new()
            } else {
                config.dictation.experience.recognition_hint()
            },
        );
        let delivery_gate = cancellation::SessionDeliveryGate::new(options.cancel_flag.clone());
        let mut completeness = SessionCompleteness::new();
        #[cfg(feature = "engine-transcribe")]
        let mut transcribe_latch = crate::transcribe_worker::SessionCrashLatch::default();
        #[cfg(feature = "engine-transcribe")]
        let mut active_stream_pump: Option<
            crate::dictation_transcribe::StreamingUtterancePump,
        > = None;
        #[cfg(feature = "engine-transcribe")]
        let mut transcribe_finalizer = (final_backend == DictationFinalBackend::Transcribe)
            .then(|| TranscribeFinalizer::spawn(config.clone(), options.text_mode));
        let mut utterance_id: u64 = 0;

        let mut final_utterance_audio = UtteranceAudio::new();
        let mut pre_roll =
            crate::vad::AudioPreRollBuffer::new(crate::vad::DEFAULT_PRE_ROLL_SAMPLES);
        let mut accumulated_results: Vec<DictationResult> = Vec::new();
        let mut was_speaking = false;
        let mut has_spoken = false;
        let mut total_silence_ms: u64 = 0;
        let mut utterance_samples: usize = 0;
        let max_utterance_samples = config.dictation.max_utterance_secs as usize * 16000;

        on_event(DictationEvent::Listening);
        startup_debug(
            "listening_emitted",
            Some(&model_name),
            Some(run_start.elapsed().as_millis()),
            Some(&stream.device_name),
        );

        loop {
            // Drain any coalesced streaming preview updates without blocking capture.
            #[cfg(feature = "engine-transcribe")]
            if options.emit_partials {
                if let Some(pump) = active_stream_pump.as_ref() {
                    if let Some(preview) = pump.drain_latest_preview() {
                        on_event(DictationEvent::StreamingPartial {
                            session_gen: delivery_gate.session_gen(),
                            utterance_id,
                            committed: preview.committed,
                            tentative: preview.tentative,
                            revision: preview.revision,
                        });
                    }
                }
            }

            // Check stop flag (Esc / Ctrl-C / MCP stop)
            if stop_flag.load(Ordering::Relaxed) || delivery_gate.is_cancelled() {
                // Release microphone ownership immediately before draining or tearing down workers.
                drop(stream);
                if delivery_gate.is_cancelled() {
                    // Cancellation is a true discard boundary. In particular,
                    // do not flush accumulated results: that path writes the
                    // dictation file and daily note before delivering text.
                    delivery_gate.cancel();
                    #[cfg(feature = "engine-transcribe")]
                    if let Some(pump) = active_stream_pump.take() {
                        pump.cancel();
                    }
                    #[cfg(feature = "engine-transcribe")]
                    if let Some(finalizer) = transcribe_finalizer.take() {
                        finalizer.cancel();
                    }
                    final_utterance_audio.clear();
                    pre_roll.clear();
                    discard_accumulated_results(&mut accumulated_results);
                    settle_recovery_capture(
                        &mut recovery_capture,
                        options.recovery_audio_path.as_ref(),
                        false,
                    )?;
                    on_event(DictationEvent::Cancelled);
                    break;
                }
                // Finalize any in-progress transcription before exiting.
                if utterance_samples > 0 {
                    delivery_gate.begin_finalizing();
                    on_event(DictationEvent::Processing);
                    #[cfg(feature = "engine-transcribe")]
                    if let Some(finalizer) = transcribe_finalizer.as_mut() {
                        finalizer.enqueue(
                            final_utterance_audio.samples().to_vec(),
                            final_utterance_audio.duration_secs(),
                            active_stream_pump.take(),
                            &delivery_gate,
                        );
                        final_utterance_audio.clear();
                    } else {
                        let finalized = finalize_active_utterance(
                            config,
                            options,
                            final_backend,
                            &apple_session,
                            &final_utterance_audio,
                            &mut streaming,
                            whisper_ctx.as_ref(),
                            &delivery_gate,
                            active_stream_pump.take(),
                            &mut transcribe_latch,
                        );
                        if record_and_handle_outcome(
                            finalized,
                            config,
                            options,
                            &mut completeness,
                            &mut accumulated_results,
                            on_event,
                            on_result,
                        ) {
                            on_event(DictationEvent::Success);
                        }
                        final_utterance_audio.clear();
                    }
                    #[cfg(not(feature = "engine-transcribe"))]
                    {
                        let finalized = finalize_active_utterance(
                            config,
                            options,
                            final_backend,
                            &apple_session,
                            &final_utterance_audio,
                            &mut streaming,
                            whisper_ctx.as_ref(),
                            &delivery_gate,
                        );
                        if record_and_handle_outcome(
                            finalized,
                            config,
                            options,
                            &mut completeness,
                            &mut accumulated_results,
                            on_event,
                            on_result,
                        ) {
                            on_event(DictationEvent::Success);
                        }
                        final_utterance_audio.clear();
                    }
                }
                #[cfg(feature = "engine-transcribe")]
                if let Some(finalizer) = transcribe_finalizer.take() {
                    drain_transcribe_finalizer(
                        finalizer,
                        config,
                        options,
                        whisper_ctx.as_ref(),
                        &delivery_gate,
                        &mut completeness,
                        &mut accumulated_results,
                        on_event,
                        on_result,
                    );
                }
                // Check cancellation atomically before committing recovery WAV or output (Astra P0-3).
                if delivery_gate.is_cancelled() {
                    discard_accumulated_results(&mut accumulated_results);
                    settle_recovery_capture(
                        &mut recovery_capture,
                        options.recovery_audio_path.as_ref(),
                        false,
                    )?;
                    on_event(DictationEvent::Cancelled);
                    break;
                }
                let keep_wav = has_spoken || completeness.has_unresolved_failure();
                settle_recovery_capture(
                    &mut recovery_capture,
                    options.recovery_audio_path.as_ref(),
                    keep_wav,
                )?;
                flush_accumulated_results_gated(
                    config,
                    options,
                    &delivery_gate,
                    &completeness,
                    &mut accumulated_results,
                    on_event,
                    on_result,
                );
                if delivery_gate.is_cancelled() {
                    if let Some(path_slot) = options.recovery_audio_path.as_ref() {
                        if let Some(path) =
                            path_slot.lock().unwrap_or_else(|p| p.into_inner()).take()
                        {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                    on_event(DictationEvent::Cancelled);
                }
                break;
            }

            // Check if recording started (yield to recording unconditionally, Astra P0-2, P1-8).
            if let Ok(Some(_)) = pid::check_recording() {
                tracing::info!("recording started - yielding dictation immediately");
                // Release microphone ownership immediately BEFORE waiting on teardown.
                drop(stream);
                #[cfg(feature = "engine-transcribe")]
                let in_flight_finalizations = transcribe_finalizer
                    .as_ref()
                    .map(|f| f.in_flight())
                    .unwrap_or(0);
                #[cfg(not(feature = "engine-transcribe"))]
                let in_flight_finalizations = 0usize;
                let interrupted_speech = (was_speaking && utterance_samples > 0)
                    || !final_utterance_audio.is_empty()
                    || in_flight_finalizations > 0;
                #[cfg(feature = "engine-transcribe")]
                if let Some(pump) = active_stream_pump.take() {
                    pump.cancel();
                }
                #[cfg(feature = "engine-transcribe")]
                if let Some(finalizer) = transcribe_finalizer.take() {
                    finalizer.cancel();
                }
                shutdown_persistent_transcribe_worker();
                final_utterance_audio.clear();
                if interrupted_speech {
                    // Never auto-paste utterance A and delete the recovery WAV containing B (P0-2).
                    completeness.record_outcome(&UtteranceOutcome::<()>::RecoverableFailure(
                        "recording started mid-utterance".into(),
                    ));
                }
                if delivery_gate.is_cancelled() {
                    discard_accumulated_results(&mut accumulated_results);
                    settle_recovery_capture(
                        &mut recovery_capture,
                        options.recovery_audio_path.as_ref(),
                        false,
                    )?;
                    on_event(DictationEvent::Cancelled);
                    on_event(DictationEvent::Yielded);
                    break;
                }
                let keep_wav = has_spoken || completeness.has_unresolved_failure();
                settle_recovery_capture(
                    &mut recovery_capture,
                    options.recovery_audio_path.as_ref(),
                    keep_wav,
                )?;
                flush_accumulated_results_gated(
                    config,
                    options,
                    &delivery_gate,
                    &completeness,
                    &mut accumulated_results,
                    on_event,
                    on_result,
                );
                on_event(DictationEvent::Yielded);
                break;
            }

            // Check for stream error or device change — attempt reconnection
            if stream.has_error() || device_monitor.has_device_changed() {
                let old_name = stream.device_name.clone();
                tracing::info!(device = %old_name, "dictation stream error or device change — reconnecting");
                #[cfg(feature = "engine-transcribe")]
                if let Some(pump) = active_stream_pump.take() {
                    pump.cancel();
                }
                drop(stream);
                match start_audio_stream(config) {
                    Ok(new_stream) => {
                        tracing::info!(
                            old = %old_name, new = %new_stream.device_name,
                            "dictation audio stream reconnected"
                        );
                        device_monitor.update_device(&new_stream.device_name);
                        stream = new_stream;
                        pre_roll.clear();
                        continue;
                    }
                    Err(e) => {
                        tracing::error!("dictation reconnect failed: {}", e);
                        break;
                    }
                }
            }

            // Keep control checks responsive between 100 ms capture frames.
            let chunk = match stream.receiver.recv_timeout(CONTROL_POLL_INTERVAL) {
                Ok(chunk) => chunk,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    // Stream died — try to reconnect
                    let old_name = stream.device_name.clone();
                    tracing::warn!("dictation audio stream disconnected — attempting reconnect");
                    #[cfg(feature = "engine-transcribe")]
                    if let Some(pump) = active_stream_pump.take() {
                        pump.cancel();
                    }
                    match start_audio_stream(config) {
                        Ok(new_stream) => {
                            tracing::info!(
                                old = %old_name, new = %new_stream.device_name,
                                "dictation audio stream reconnected after disconnect"
                            );
                            device_monitor.update_device(&new_stream.device_name);
                            stream = new_stream;
                            pre_roll.clear();
                            continue;
                        }
                        Err(_) => break,
                    }
                }
            };

            if let Some(capture) = recovery_capture.as_mut() {
                capture.append_samples(&chunk.samples)?;
            }

            let vad_result = vad.process(chunk.rms);
            on_event(DictationEvent::AudioLevel(
                crate::streaming::stream_audio_level(),
            ));

            if vad_result.speaking {
                if !was_speaking {
                    utterance_id = utterance_id.saturating_add(1);
                    on_event(DictationEvent::Accumulating);
                    total_silence_ms = 0;
                    let pre_roll_samples = pre_roll.take();

                    #[cfg(feature = "engine-transcribe")]
                    if final_backend == DictationFinalBackend::Transcribe
                        && transcribe_latch.allows_worker()
                    {
                        if let Ok(plan) =
                            crate::dictation_transcribe::resolve_dictation_transcribe_plan(config)
                        {
                            if plan.mode
                                == crate::dictation_transcribe::DictationTranscribeMode::Streaming
                            {
                                match crate::dictation_transcribe::StreamingUtterancePump::start(
                                    plan,
                                    config.clone(),
                                    options.text_mode,
                                    crate::transcribe_worker::AudioTrustBoundary::Standard,
                                ) {
                                    Ok(pump) => active_stream_pump = Some(pump),
                                    Err(err) => {
                                        tracing::warn!(error = %err, "could not start streaming transcribe pump; will recover from full utterance PCM");
                                    }
                                }
                            }
                        }
                    }

                    if !pre_roll_samples.is_empty() {
                        utterance_samples += pre_roll_samples.len();
                        if final_backend.needs_utterance_samples() {
                            final_utterance_audio.push(&pre_roll_samples);
                        }
                        #[cfg(feature = "engine-transcribe")]
                        if let Some(pump) = active_stream_pump.as_mut() {
                            pump.try_push_chunk(pre_roll_samples.clone());
                        }
                        if whisper_ctx.is_some() {
                            // Prepend pre-roll without triggering a duplicate partial
                            // decode before the current speech chunk is fed below.
                            streaming.accumulate(&pre_roll_samples);
                        }
                    }
                }
                was_speaking = true;
                has_spoken = true;
                utterance_samples += chunk.samples.len();
                if final_backend.needs_utterance_samples() {
                    final_utterance_audio.push(&chunk.samples);
                }

                // Nonblocking push to decoupled streaming inference pump (Astra P0-1).
                #[cfg(feature = "engine-transcribe")]
                if let Some(pump) = active_stream_pump.as_mut() {
                    pump.try_push_chunk(chunk.samples.clone());
                }

                // Do not block capture on previews the caller never displays.
                // Both paths preserve the complete audio for final recognition.
                let use_transcribe_stream = {
                    #[cfg(feature = "engine-transcribe")]
                    {
                        active_stream_pump.is_some()
                    }
                    #[cfg(not(feature = "engine-transcribe"))]
                    {
                        false
                    }
                };
                if options.emit_partials && !use_transcribe_stream {
                    if let Some(context) = whisper_ctx.as_ref() {
                        if let Some(sr) = streaming.feed(&chunk.samples, context) {
                            on_event(DictationEvent::PartialText(sr.text));
                        }
                    }
                } else if whisper_ctx.is_some() && !use_transcribe_stream {
                    // Parakeet can run without a Whisper model; that path
                    // already owns its audio in final_utterance_audio.
                    streaming.accumulate(&chunk.samples);
                }

                // Force-finalize if max utterance reached
                if utterance_samples >= max_utterance_samples {
                    tracing::info!("max utterance duration reached, force-processing");
                    on_event(DictationEvent::Processing);
                    #[cfg(feature = "engine-transcribe")]
                    if let Some(finalizer) = transcribe_finalizer.as_mut() {
                        finalizer.enqueue(
                            final_utterance_audio.samples().to_vec(),
                            final_utterance_audio.duration_secs(),
                            active_stream_pump.take(),
                            &delivery_gate,
                        );
                    } else {
                        let finalized = finalize_active_utterance(
                            config,
                            options,
                            final_backend,
                            &apple_session,
                            &final_utterance_audio,
                            &mut streaming,
                            whisper_ctx.as_ref(),
                            &delivery_gate,
                            active_stream_pump.take(),
                            &mut transcribe_latch,
                        );
                        if record_and_handle_outcome(
                            finalized,
                            config,
                            options,
                            &mut completeness,
                            &mut accumulated_results,
                            on_event,
                            on_result,
                        ) {
                            on_event(DictationEvent::Success);
                        }
                    }
                    #[cfg(not(feature = "engine-transcribe"))]
                    {
                        let finalized = finalize_active_utterance(
                            config,
                            options,
                            final_backend,
                            &apple_session,
                            &final_utterance_audio,
                            &mut streaming,
                            whisper_ctx.as_ref(),
                            &delivery_gate,
                        );
                        if record_and_handle_outcome(
                            finalized,
                            config,
                            options,
                            &mut completeness,
                            &mut accumulated_results,
                            on_event,
                            on_result,
                        ) {
                            on_event(DictationEvent::Success);
                        }
                    }
                    if delivery_gate.is_cancelled() {
                        continue;
                    }
                    final_utterance_audio.clear();
                    pre_roll.clear();
                    streaming.reset();
                    utterance_samples = 0;
                    was_speaking = false;
                    on_event(DictationEvent::Listening);
                }
            } else {
                // Silence
                if was_speaking && utterance_samples > 0 {
                    // Speech just ended — hand off to async finalizer for transcribe
                    // or finalize inline for legacy backends.
                    on_event(DictationEvent::Processing);
                    #[cfg(feature = "engine-transcribe")]
                    if let Some(finalizer) = transcribe_finalizer.as_mut() {
                        finalizer.enqueue(
                            final_utterance_audio.samples().to_vec(),
                            final_utterance_audio.duration_secs(),
                            active_stream_pump.take(),
                            &delivery_gate,
                        );
                    } else {
                        let finalized = finalize_active_utterance(
                            config,
                            options,
                            final_backend,
                            &apple_session,
                            &final_utterance_audio,
                            &mut streaming,
                            whisper_ctx.as_ref(),
                            &delivery_gate,
                            active_stream_pump.take(),
                            &mut transcribe_latch,
                        );
                        if record_and_handle_outcome(
                            finalized,
                            config,
                            options,
                            &mut completeness,
                            &mut accumulated_results,
                            on_event,
                            on_result,
                        ) {
                            on_event(DictationEvent::Success);
                        }
                    }
                    #[cfg(not(feature = "engine-transcribe"))]
                    {
                        let finalized = finalize_active_utterance(
                            config,
                            options,
                            final_backend,
                            &apple_session,
                            &final_utterance_audio,
                            &mut streaming,
                            whisper_ctx.as_ref(),
                            &delivery_gate,
                        );
                        if record_and_handle_outcome(
                            finalized,
                            config,
                            options,
                            &mut completeness,
                            &mut accumulated_results,
                            on_event,
                            on_result,
                        ) {
                            on_event(DictationEvent::Success);
                        }
                    }
                    if delivery_gate.is_cancelled() {
                        continue;
                    }
                    final_utterance_audio.clear();
                    pre_roll.clear();
                    streaming.reset();
                    utterance_samples = 0;
                    was_speaking = false;
                    total_silence_ms = 0;
                    on_event(DictationEvent::Listening);
                } else {
                    // Keep a bounded ring of recent silence/soft-onset audio so the
                    // next speech onset preserves leading consonants.
                    pre_roll.push(&chunk.samples);
                }

                if options.auto_stop_on_silence {
                    total_silence_ms += 100;
                }
                if options.auto_stop_on_silence
                    && has_spoken
                    && !was_speaking
                    && total_silence_ms < config.dictation.silence_timeout_ms
                {
                    let remaining = config.dictation.silence_timeout_ms - total_silence_ms;
                    on_event(DictationEvent::SilenceCountdown {
                        total_ms: config.dictation.silence_timeout_ms,
                        remaining_ms: remaining,
                    });
                }
                if should_end_after_silence(
                    options,
                    has_spoken,
                    was_speaking,
                    total_silence_ms,
                    config.dictation.silence_timeout_ms,
                ) {
                    tracing::info!(
                        silence_ms = total_silence_ms,
                        "silence timeout - ending dictation"
                    );
                    drop(stream);
                    #[cfg(feature = "engine-transcribe")]
                    if let Some(finalizer) = transcribe_finalizer.take() {
                        drain_transcribe_finalizer(
                            finalizer,
                            config,
                            options,
                            whisper_ctx.as_ref(),
                            &delivery_gate,
                            &mut completeness,
                            &mut accumulated_results,
                            on_event,
                            on_result,
                        );
                    }
                    if delivery_gate.is_cancelled() {
                        discard_accumulated_results(&mut accumulated_results);
                        settle_recovery_capture(
                            &mut recovery_capture,
                            options.recovery_audio_path.as_ref(),
                            false,
                        )?;
                        on_event(DictationEvent::Cancelled);
                        break;
                    }
                    let keep_wav = has_spoken || completeness.has_unresolved_failure();
                    settle_recovery_capture(
                        &mut recovery_capture,
                        options.recovery_audio_path.as_ref(),
                        keep_wav,
                    )?;
                    flush_accumulated_results_gated(
                        config,
                        options,
                        &delivery_gate,
                        &completeness,
                        &mut accumulated_results,
                        on_event,
                        on_result,
                    );
                    if delivery_gate.is_cancelled() {
                        if let Some(path_slot) = options.recovery_audio_path.as_ref() {
                            if let Some(path) =
                                path_slot.lock().unwrap_or_else(|p| p.into_inner()).take()
                            {
                                let _ = std::fs::remove_file(path);
                            }
                        }
                        on_event(DictationEvent::Cancelled);
                    }
                    break;
                }
            }
        }

        // Ensure any dangling pump or finalizer is torn down promptly on exit.
        #[cfg(feature = "engine-transcribe")]
        if let Some(pump) = active_stream_pump.take() {
            pump.cancel();
        }
        #[cfg(feature = "engine-transcribe")]
        if let Some(finalizer) = transcribe_finalizer.take() {
            finalizer.cancel();
        }

        // Stream/device failure paths break the loop without normal delivery.
        // Keep speech-bearing audio recoverable; retire pure silence or cancelled sessions.
        let keep_exit_wav =
            !delivery_gate.is_cancelled() && (has_spoken || completeness.has_unresolved_failure());
        settle_recovery_capture(
            &mut recovery_capture,
            options.recovery_audio_path.as_ref(),
            keep_exit_wav,
        )?;

        // Return model to cache for next session
        if let Some(context) = whisper_ctx {
            return_model_to_cache(context, model_name);
        }

        // CLI mode has no recovery WAV; return an error so unresolved failures
        // never silently exit 0 (Astra P1-11).
        if options.recovery_audio_path.is_none()
            && !delivery_gate.is_cancelled()
            && completeness.has_unresolved_failure()
        {
            return Err(MinutesError::Transcribe(
                crate::error::TranscribeError::TranscriptionFailed(
                    completeness.unresolved_failures().join("; "),
                ),
            ));
        }

        Ok(())
    }
}

/// Dictation-only device preferences never change recording.device.
#[cfg(feature = "whisper")]
pub fn start_audio_stream(config: &Config) -> Result<AudioStream, crate::error::CaptureError> {
    let prefs = &config.dictation.experience;
    if prefs.microphone_mode == "shared" {
        return AudioStream::start(config.recording.device.as_deref());
    }
    let available: Vec<String> = crate::capture::list_input_devices_detailed()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    let candidates = crate::dictation_experience::microphone_candidates(
        prefs,
        &available,
        config.recording.device.as_deref(),
        crate::dictation_experience::laptop_lid_closed(),
    );
    let mut error = None;
    for candidate in candidates {
        match AudioStream::start(candidate.as_deref()) {
            Ok(stream) => return Ok(stream),
            Err(failure) => error = Some(failure),
        }
    }
    Err(error.unwrap_or_else(|| crate::error::CaptureError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "No usable dictation microphone. Open Dictation settings and choose a connected microphone."))))
}

#[cfg(feature = "whisper")]
fn settle_recovery_capture(
    capture: &mut Option<crate::dictation_memory::DictationRecoveryCapture>,
    path_slot: Option<&Arc<std::sync::Mutex<Option<PathBuf>>>>,
    keep: bool,
) -> Result<(), MinutesError> {
    let Some(capture) = capture.take() else {
        return Ok(());
    };
    if keep {
        capture.finish()?;
    } else {
        capture.discard()?;
        if let Some(path_slot) = path_slot {
            match path_slot.lock() {
                Ok(mut slot) => *slot = None,
                Err(poisoned) => *poisoned.into_inner() = None,
            }
        }
    }
    Ok(())
}

fn should_end_after_silence(
    options: &DictationRunOptions,
    has_spoken: bool,
    is_speaking: bool,
    silence_ms: u64,
    timeout_ms: u64,
) -> bool {
    options.auto_stop_on_silence && has_spoken && !is_speaking && silence_ms >= timeout_ms
}

fn discard_accumulated_results(accumulated_results: &mut Vec<DictationResult>) {
    accumulated_results.clear();
}

fn dictation_final_backend(config: &Config) -> DictationFinalBackend {
    match config.dictation.backend.as_str() {
        "apple-speech" => {
            if apple_speech_dictation_ready(config) {
                DictationFinalBackend::AppleSpeech
            } else {
                DictationFinalBackend::Whisper
            }
        }
        "parakeet" => {
            if parakeet_dictation_ready(config) {
                DictationFinalBackend::Parakeet
            } else {
                DictationFinalBackend::Whisper
            }
        }
        "sherpa" => {
            if sherpa_dictation_ready(config) {
                DictationFinalBackend::Sherpa
            } else {
                DictationFinalBackend::Whisper
            }
        }
        "transcribe" => {
            if transcribe_dictation_ready(config) {
                DictationFinalBackend::Transcribe
            } else {
                DictationFinalBackend::Whisper
            }
        }
        "auto" => {
            if auto_dictation_uses_parakeet(config) && sherpa_dictation_ready(config) {
                DictationFinalBackend::Sherpa
            } else {
                DictationFinalBackend::Whisper
            }
        }
        "whisper" => DictationFinalBackend::Whisper,
        other => {
            tracing::warn!(
                backend = other,
                "unknown dictation backend; using whisper fallback"
            );
            DictationFinalBackend::Whisper
        }
    }
}

fn apple_speech_dictation_ready(_config: &Config) -> bool {
    if !crate::pipeline::apple_speech_dictation_selectable() {
        tracing::warn!(
            "apple-speech dictation preference retained; dictation is not yet opened to Apple Speech, using sealed Whisper fallback"
        );
        return false;
    }
    let ready = crate::pipeline::apple_speech_private_audio_transport_supported();
    if !ready {
        tracing::warn!(
            reason = crate::pipeline::apple_speech_unavailable_reason(),
            "apple-speech dictation preference retained; using sealed Whisper fallback"
        );
    }
    ready
}

use crate::sherpa_engine::parakeet_v3_fits_language;

/// What `dictation.backend = "auto"` resolves to here: Parakeet v3 when the
/// batch auto rule would pick it (Apple Silicon, plugin and model installed)
/// and the language fits, Whisper otherwise.
pub fn auto_dictation_uses_parakeet(config: &Config) -> bool {
    crate::transcribe::auto_transcription_engine_resolution(config).engine == "sherpa"
        && parakeet_v3_fits_language(
            config.transcription.language.as_deref(),
            &config.ui.language,
        )
        && sherpa_dictation_available(config)
}

/// Whether Parakeet v3 can write dictation's final text: the build carries the
/// sherpa plugin loader and the model files are installed. Quiet, for settings.
pub fn sherpa_dictation_available(config: &Config) -> bool {
    #[cfg(feature = "engine-sherpa")]
    {
        crate::sherpa_plugin::plugin_available_with_config(config)
            && crate::sherpa_engine::model_files_present(&crate::sherpa_engine::model_dir(config))
    }
    #[cfg(not(feature = "engine-sherpa"))]
    {
        let _ = config;
        false
    }
}

/// [`sherpa_dictation_available`] for a session that asked for it, with the
/// reason logged when it falls back to Whisper.
fn sherpa_dictation_ready(config: &Config) -> bool {
    #[cfg(feature = "engine-sherpa")]
    {
        let ready = sherpa_dictation_available(config);
        if !ready {
            crate::logging::append_log(&serde_json::json!({
                "ts": chrono::Local::now().to_rfc3339(),
                "level": "warn",
                "step": "dictation_final_engine",
                "file": "dictation",
                "extra": {
                    "requested": "sherpa",
                    "result": "unavailable-using-whisper",
                    "detail": "the Parakeet v3 model or plugin is not installed",
                }
            }))
            .ok();
            tracing::warn!(
                "sherpa dictation requested but the Parakeet v3 model or plugin is not installed (run `minutes setup --sherpa`); using whisper"
            );
        }
        ready
    }
    #[cfg(not(feature = "engine-sherpa"))]
    {
        let _ = config;
        tracing::warn!(
            "sherpa dictation requested but this build has no sherpa engine; using whisper"
        );
        false
    }
}

/// Whether `engine = "transcribe"` dictation is installed and eligible for
/// the configured language/backend (filesystem-only, quiet for settings).
pub fn transcribe_dictation_available(config: &Config) -> bool {
    #[cfg(feature = "engine-transcribe")]
    {
        if !crate::transcribe_plugin::plugin_available() {
            return false;
        }
        let Ok(plan) = crate::dictation_transcribe::resolve_dictation_transcribe_plan(config)
        else {
            return false;
        };
        crate::transcribe_engine::model_installed_fast(config, plan.catalog)
    }
    #[cfg(not(feature = "engine-transcribe"))]
    {
        let _ = config;
        false
    }
}

fn transcribe_dictation_ready(config: &Config) -> bool {
    #[cfg(feature = "engine-transcribe")]
    {
        let ready = transcribe_dictation_available(config);
        if !ready {
            crate::logging::append_log(&serde_json::json!({
                "ts": chrono::Local::now().to_rfc3339(),
                "level": "warn",
                "step": "dictation_final_engine",
                "file": "dictation",
                "extra": {
                    "requested": "transcribe",
                    "result": "unavailable-using-whisper",
                    "detail": "transcribe plugin, model, backend, or language eligibility check failed",
                }
            }))
            .ok();
            tracing::warn!(
                "transcribe dictation requested but plugin/model/backend is not ready; using whisper fallback"
            );
        }
        ready
    }
    #[cfg(not(feature = "engine-transcribe"))]
    {
        let _ = config;
        tracing::warn!(
            "transcribe dictation requested but this build has no engine-transcribe feature; using whisper"
        );
        false
    }
}

fn parakeet_dictation_ready(config: &Config) -> bool {
    let status = crate::transcription_coordinator::parakeet_backend_status(config);
    if !status.ready {
        tracing::warn!(
            issues = %status.issues.join(", "),
            "parakeet dictation requested but Parakeet is not ready; using whisper fallback"
        );
    }
    status.ready
}

/// Whether this utterance should attempt Apple Speech: the resolved backend is
/// apple-speech *and* the session has not already latched onto Whisper after a
/// prior failure. Extracted so the latch decision is unit-testable without the
/// macOS-only worker (the attempt itself is `target_os = "macos"`).
#[cfg(any(test, target_os = "macos"))]
fn dictation_should_attempt_apple(
    backend: DictationFinalBackend,
    session: &AppleSpeechSession,
) -> bool {
    backend == DictationFinalBackend::AppleSpeech && session.should_attempt()
}

#[cfg(all(feature = "whisper", feature = "engine-transcribe"))]
struct FinalizeJob {
    samples: Vec<f32>,
    duration_secs: f64,
    stream_pump: Option<crate::dictation_transcribe::StreamingUtterancePump>,
    cancelled: bool,
}

#[cfg(all(feature = "whisper", feature = "engine-transcribe"))]
enum FinalizeReply {
    Outcome(UtteranceOutcome<FinalizedDictation>),
    NeedsWhisperFallback {
        samples: Vec<f32>,
        transcribe_err: Option<String>,
    },
}

/// Ordered off-capture finalizer worker for `DictationFinalBackend::Transcribe`.
/// Keeps microphone draining and recovery WAV writes completely non-blocking
/// even across cold worker loads, streaming finalization, or retries (Astra P0-1).
#[cfg(all(feature = "whisper", feature = "engine-transcribe"))]
struct TranscribeFinalizer {
    job_tx: Option<std::sync::mpsc::Sender<FinalizeJob>>,
    reply_rx: std::sync::mpsc::Receiver<FinalizeReply>,
    join: Option<std::thread::JoinHandle<()>>,
    in_flight: usize,
    cancel_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(all(feature = "whisper", feature = "engine-transcribe"))]
impl TranscribeFinalizer {
    fn spawn(config: Config, text_mode: DictationTextMode) -> Self {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<FinalizeJob>();
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<FinalizeReply>();
        let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_worker = std::sync::Arc::clone(&cancel_flag);
        let join = std::thread::Builder::new()
            .name("minutes-dictation-transcribe-finalizer".into())
            .spawn(move || {
                let mut latch = crate::transcribe_worker::SessionCrashLatch::default();
                while let Ok(job) = job_rx.recv() {
                    if job.cancelled || cancel_worker.load(Ordering::SeqCst) {
                        if let Some(pump) = job.stream_pump {
                            pump.cancel();
                        }
                        let _ = reply_tx.send(FinalizeReply::Outcome(UtteranceOutcome::Cancelled));
                        continue;
                    }
                    let mut transcribe_err: Option<String> = None;
                    if let Some(pump) = job.stream_pump {
                        let resolved_id = pump.resolved_model_id().to_string();
                        match pump.finalize(cancel_worker.load(Ordering::SeqCst), &mut latch) {
                            Ok(update) => {
                                if cancel_worker.load(Ordering::SeqCst) {
                                    let _ = reply_tx
                                        .send(FinalizeReply::Outcome(UtteranceOutcome::Cancelled));
                                    continue;
                                }
                                let text = update.full_text.trim().to_string();
                                let outcome = if !text.is_empty() {
                                    UtteranceOutcome::Complete(FinalizedDictation {
                                        transcript: StreamingResult {
                                            text,
                                            is_final: true,
                                            duration_secs: job.duration_secs,
                                        },
                                        backend: DictationFinalBackend::Transcribe,
                                        resolved_model_id: Some(resolved_id),
                                    })
                                } else {
                                    UtteranceOutcome::NoSpeech
                                };
                                let _ = reply_tx.send(FinalizeReply::Outcome(outcome));
                                continue;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "transcribe streaming finalize failed; attempting complete-audio fallback"
                                );
                                transcribe_err = Some(err.to_string());
                            }
                        }
                    }

                    if transcribe_err.is_none() && latch.allows_worker() {
                        match crate::dictation_transcribe::decode_utterance_with_transcribe_offline(
                            &job.samples,
                            &config,
                            text_mode,
                            crate::transcribe_worker::AudioTrustBoundary::Standard,
                            &mut latch,
                        ) {
                            Ok(Some((text, resolved_id))) => {
                                let _ = reply_tx.send(FinalizeReply::Outcome(
                                    UtteranceOutcome::Complete(FinalizedDictation {
                                        transcript: StreamingResult {
                                            text,
                                            is_final: true,
                                            duration_secs: job.duration_secs,
                                        },
                                        backend: DictationFinalBackend::Transcribe,
                                        resolved_model_id: Some(resolved_id),
                                    }),
                                ));
                                continue;
                            }
                            Ok(None) => {
                                let _ = reply_tx
                                    .send(FinalizeReply::Outcome(UtteranceOutcome::NoSpeech));
                                continue;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "transcribe warm-offline decode failed; deferring Whisper fallback"
                                );
                                transcribe_err = Some(err.to_string());
                            }
                        }
                    }

                    let _ = reply_tx.send(FinalizeReply::NeedsWhisperFallback {
                        samples: job.samples,
                        transcribe_err,
                    });
                }
            })
            .ok();
        Self {
            job_tx: Some(job_tx),
            reply_rx,
            join,
            in_flight: 0,
            cancel_flag,
        }
    }

    fn enqueue(
        &mut self,
        samples: Vec<f32>,
        duration_secs: f64,
        stream_pump: Option<crate::dictation_transcribe::StreamingUtterancePump>,
        delivery_gate: &cancellation::SessionDeliveryGate,
    ) {
        if let Some(tx) = self.job_tx.as_ref() {
            if tx
                .send(FinalizeJob {
                    samples,
                    duration_secs,
                    stream_pump,
                    cancelled: delivery_gate.is_cancelled(),
                })
                .is_ok()
            {
                self.in_flight = self.in_flight.saturating_add(1);
            }
        }
    }

    fn in_flight(&self) -> usize {
        self.in_flight
    }

    fn cancel(mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.job_tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(all(feature = "whisper", feature = "engine-transcribe"))]
#[allow(clippy::too_many_arguments)]
fn drain_transcribe_finalizer<F, G>(
    mut finalizer: TranscribeFinalizer,
    config: &Config,
    options: &DictationRunOptions,
    whisper_ctx: Option<&whisper_rs::WhisperContext>,
    delivery_gate: &cancellation::SessionDeliveryGate,
    completeness: &mut SessionCompleteness,
    accumulated_results: &mut Vec<DictationResult>,
    on_event: &mut F,
    on_result: &mut G,
) where
    F: FnMut(DictationEvent),
    G: FnMut(DictationResult),
{
    finalizer.job_tx.take();
    while let Ok(reply) = finalizer.reply_rx.recv() {
        if delivery_gate.is_cancelled() {
            finalizer.cancel_flag.store(true, Ordering::SeqCst);
            continue;
        }
        let outcome = match reply {
            FinalizeReply::Outcome(outcome) => outcome,
            FinalizeReply::NeedsWhisperFallback {
                samples,
                transcribe_err,
            } => {
                if let Some(ctx) = whisper_ctx {
                    let mut fallback = StreamingWhisper::from_complete_audio(
                        config.transcription.language.clone(),
                        &samples,
                    );
                    if let Some(transcript) = fallback.finalize(ctx) {
                        UtteranceOutcome::Complete(FinalizedDictation::new(
                            transcript,
                            DictationFinalBackend::Whisper,
                        ))
                    } else {
                        UtteranceOutcome::RecoverableFailure(transcribe_err.unwrap_or_else(|| {
                            "transcribe worker unavailable and Whisper fallback returned empty"
                                .into()
                        }))
                    }
                } else {
                    UtteranceOutcome::RecoverableFailure(transcribe_err.unwrap_or_else(|| {
                        "transcribe worker unavailable and no Whisper fallback".into()
                    }))
                }
            }
        };
        if record_and_handle_outcome(
            outcome,
            config,
            options,
            completeness,
            accumulated_results,
            on_event,
            on_result,
        ) {
            on_event(DictationEvent::Success);
        }
    }
    if let Some(join) = finalizer.join.take() {
        let _ = join.join();
    }
}

#[cfg(feature = "whisper")]
#[allow(clippy::too_many_arguments)]
fn finalize_active_utterance(
    config: &Config,
    options: &DictationRunOptions,
    final_backend: DictationFinalBackend,
    apple_session: &AppleSpeechSession,
    utterance_audio: &UtteranceAudio,
    streaming: &mut StreamingWhisper,
    whisper_ctx: Option<&whisper_rs::WhisperContext>,
    delivery_gate: &cancellation::SessionDeliveryGate,
    #[cfg(feature = "engine-transcribe")] stream_pump: Option<
        crate::dictation_transcribe::StreamingUtterancePump,
    >,
    #[cfg(feature = "engine-transcribe")]
    transcribe_latch: &mut crate::transcribe_worker::SessionCrashLatch,
) -> UtteranceOutcome<FinalizedDictation> {
    if delivery_gate.is_cancelled() {
        #[cfg(feature = "engine-transcribe")]
        if let Some(pump) = stream_pump {
            pump.cancel();
        }
        return UtteranceOutcome::Cancelled;
    }

    #[cfg(feature = "engine-transcribe")]
    if final_backend == DictationFinalBackend::Transcribe {
        let mut transcribe_err: Option<String> = None;
        if let Some(pump) = stream_pump {
            let resolved_id = pump.resolved_model_id().to_string();
            match pump.finalize(delivery_gate.is_cancelled(), transcribe_latch) {
                Ok(update) => {
                    if delivery_gate.is_cancelled() {
                        return UtteranceOutcome::Cancelled;
                    }
                    let text = update.full_text.trim().to_string();
                    if !text.is_empty() {
                        return UtteranceOutcome::Complete(FinalizedDictation {
                            transcript: StreamingResult {
                                text,
                                is_final: true,
                                duration_secs: utterance_audio.duration_secs(),
                            },
                            backend: DictationFinalBackend::Transcribe,
                            resolved_model_id: Some(resolved_id),
                        });
                    }
                    return UtteranceOutcome::NoSpeech;
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "transcribe streaming finalize failed; attempting complete-audio fallback"
                    );
                    transcribe_err = Some(err.to_string());
                }
            }
        }

        // Warm-offline mode OR fallback after streaming pump saturation/failure.
        if transcribe_err.is_none() && transcribe_latch.allows_worker() {
            match crate::dictation_transcribe::decode_utterance_with_transcribe_offline(
                utterance_audio.samples(),
                config,
                options.text_mode,
                crate::transcribe_worker::AudioTrustBoundary::Standard,
                transcribe_latch,
            ) {
                Ok(Some((text, resolved_id))) => {
                    if delivery_gate.is_cancelled() {
                        return UtteranceOutcome::Cancelled;
                    }
                    return UtteranceOutcome::Complete(FinalizedDictation {
                        transcript: StreamingResult {
                            text,
                            is_final: true,
                            duration_secs: utterance_audio.duration_secs(),
                        },
                        backend: DictationFinalBackend::Transcribe,
                        resolved_model_id: Some(resolved_id),
                    });
                }
                Ok(None) => return UtteranceOutcome::NoSpeech,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "transcribe warm-offline decode failed; attempting Whisper fallback"
                    );
                    transcribe_err = Some(err.to_string());
                }
            }
        }

        // Deferred Whisper fallback uses complete retained UtteranceAudio
        // (never an empty streaming.audio_buffer, Astra P1-10).
        if let Some(ctx) = whisper_ctx {
            let mut fallback = StreamingWhisper::from_complete_audio(
                config.transcription.language.clone(),
                utterance_audio.samples(),
            );
            if let Some(transcript) = fallback.finalize(ctx) {
                if delivery_gate.is_cancelled() {
                    return UtteranceOutcome::Cancelled;
                }
                return UtteranceOutcome::Complete(FinalizedDictation::new(
                    transcript,
                    DictationFinalBackend::Whisper,
                ));
            }
        }
        if delivery_gate.is_cancelled() {
            return UtteranceOutcome::Cancelled;
        }
        return UtteranceOutcome::RecoverableFailure(
            transcribe_err
                .unwrap_or_else(|| "transcribe worker unavailable and no Whisper fallback".into()),
        );
    }

    let _ = options;
    let outcome = cancellation::decode_unless_cancelled(options.cancel_flag.as_deref(), || {
        finalize_dictation_transcription(
            config,
            final_backend,
            apple_session,
            utterance_audio.samples(),
            streaming,
            whisper_ctx,
        )
    });
    match outcome {
        None => UtteranceOutcome::Cancelled,
        Some(Some(finalized)) => UtteranceOutcome::Complete(finalized),
        Some(None) => UtteranceOutcome::NoSpeech,
    }
}

#[cfg(feature = "whisper")]
fn record_and_handle_outcome<F, G>(
    outcome: UtteranceOutcome<FinalizedDictation>,
    config: &Config,
    options: &DictationRunOptions,
    completeness: &mut SessionCompleteness,
    accumulated_results: &mut Vec<DictationResult>,
    on_event: &mut F,
    on_result: &mut G,
) -> bool
where
    F: FnMut(DictationEvent),
    G: FnMut(DictationResult),
{
    completeness.record_outcome(&outcome);
    match outcome {
        UtteranceOutcome::Complete(finalized) => {
            handle_utterance_with_resolved(
                &finalized.transcript.text,
                finalized.transcript.duration_secs,
                finalized.backend,
                finalized.resolved_model_id.as_deref(),
                config,
                options.text_mode,
                accumulated_results,
                on_result,
            );
            true
        }
        UtteranceOutcome::RecoverableFailure(reason) => {
            tracing::warn!(reason = %reason, "utterance failed without fallback; blocking incomplete auto-delivery");
            on_event(DictationEvent::Error);
            false
        }
        UtteranceOutcome::NoSpeech | UtteranceOutcome::Cancelled => false,
    }
}

#[cfg(feature = "whisper")]
fn finalize_dictation_transcription(
    _config: &Config,
    _final_backend: DictationFinalBackend,
    apple_session: &AppleSpeechSession,
    _final_utterance_samples: &[f32],
    streaming: &mut StreamingWhisper,
    whisper_ctx: Option<&whisper_rs::WhisperContext>,
) -> Option<FinalizedDictation> {
    #[cfg(not(target_os = "macos"))]
    let _ = apple_session;

    #[cfg(target_os = "macos")]
    if dictation_should_attempt_apple(_final_backend, apple_session) {
        match transcribe_utterance_with_apple_speech(_final_utterance_samples, _config) {
            Ok(Some(transcript)) => {
                apple_session.record_success();
                return Some(FinalizedDictation::new(
                    transcript,
                    DictationFinalBackend::AppleSpeech,
                ));
            }
            // Empty result (e.g. sub-1s blip): not a failure, so don't latch the
            // session off Apple Speech; just yield nothing for this utterance.
            Ok(None) => {}
            Err(error) => {
                // Worker crash or Speech error: latch this session to Whisper so
                // the next utterance doesn't re-spawn a worker that will crash
                // again, and fall through to the Whisper path below.
                apple_session.record_failure();
                tracing::warn!(
                    error = %error,
                    "apple-speech dictation failed; latching this session to whisper fallback"
                );
            }
        }
    }

    #[cfg(feature = "engine-sherpa")]
    if _final_backend == DictationFinalBackend::Sherpa {
        let started = Instant::now();
        let outcome = transcribe_utterance_with_sherpa(_final_utterance_samples, _config);
        log_sherpa_dictation_outcome(&outcome, _final_utterance_samples.len(), started);
        match outcome {
            Ok(Some(transcript)) => {
                return Some(FinalizedDictation::new(
                    transcript,
                    DictationFinalBackend::Sherpa,
                ));
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "parakeet v3 dictation failed; using whisper for this utterance"
                );
            }
        }
    }

    #[cfg(feature = "parakeet")]
    if _final_backend == DictationFinalBackend::Parakeet {
        match transcribe_utterance_with_parakeet(_final_utterance_samples, _config) {
            Ok(Some(transcript)) => {
                return Some(FinalizedDictation::new(
                    transcript,
                    DictationFinalBackend::Parakeet,
                ));
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "parakeet dictation failed; using whisper fallback for this utterance"
                );
            }
        }
    }

    whisper_ctx
        .and_then(|context| streaming.finalize(context))
        .map(|transcript| FinalizedDictation::new(transcript, DictationFinalBackend::Whisper))
}

#[cfg(target_os = "macos")]
fn transcribe_utterance_with_apple_speech(
    samples: &[f32],
    config: &Config,
) -> Result<Option<StreamingResult>, MinutesError> {
    if samples.len() < 16000 {
        return Ok(None);
    }

    let locale = crate::apple_speech::live_locale_hint(config.transcription.language.as_deref());
    let result = crate::apple_speech_worker::transcribe_samples(
        samples,
        locale.as_deref(),
        crate::apple_speech::AppleSpeechMode::Dictation,
        true,
    )?;
    if let Some(error) = result.error {
        return Err(MinutesError::Io(std::io::Error::other(error)));
    }
    let Some(text) = normalize_final_dictation_text(&result.transcript) else {
        return Ok(None);
    };
    Ok(Some(StreamingResult {
        text,
        is_final: true,
        duration_secs: samples.len() as f64 / 16000.0,
    }))
}

#[cfg(feature = "parakeet")]
fn transcribe_utterance_with_parakeet(
    samples: &[f32],
    config: &Config,
) -> Result<Option<StreamingResult>, MinutesError> {
    if samples.len() < 16000 {
        return Ok(None);
    }

    let tmp_wav =
        crate::transcribe::stage_private_wav_16k_mono("minutes-dictation-parakeet-", samples)?;
    let processing_path = tmp_wav.processing_path();

    let mut parakeet_config = config.clone();
    parakeet_config.transcription.engine = "parakeet".into();
    match crate::transcribe::transcribe_with_hints(
        &processing_path,
        &parakeet_config,
        &dictation_decode_hints(config),
    ) {
        Ok(result) => {
            let Some(text) = normalize_final_dictation_text(&result.text) else {
                return Ok(None);
            };
            Ok(Some(StreamingResult {
                text,
                is_final: true,
                duration_secs: samples.len() as f64 / 16000.0,
            }))
        }
        Err(TranscribeError::EmptyAudio) | Err(TranscribeError::EmptyTranscript(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Parakeet v3 recognizer kept loaded between utterances and sessions. Building
/// one takes over a second, which dictation would otherwise pay on every
/// utterance. Keyed by [`sherpa_model_identity`], so a moved or reinstalled
/// model is reloaded rather than served from the old weights.
#[cfg(feature = "engine-sherpa")]
static SHERPA_DICTATION_RECOGNIZER: std::sync::LazyLock<
    std::sync::Mutex<Option<(SherpaModelIdentity, crate::sherpa_plugin::PluginRecognizer)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// Resolved model directory plus each model file's size and modification time.
#[cfg(feature = "engine-sherpa")]
type SherpaModelIdentity = (PathBuf, Vec<(u64, Option<std::time::SystemTime>)>);

#[cfg(feature = "engine-sherpa")]
fn sherpa_model_identity(config: &Config) -> SherpaModelIdentity {
    let dir = crate::sherpa_engine::model_dir(config);
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    let files = crate::sherpa_engine::MODEL_FILES
        .iter()
        .map(|(name, _)| {
            std::fs::metadata(dir.join(name))
                .map(|meta| (meta.len(), meta.modified().ok()))
                .unwrap_or((0, None))
        })
        .collect();
    (dir, files)
}

#[cfg(feature = "engine-sherpa")]
struct SherpaReleaseOnEnd(bool);

#[cfg(feature = "engine-sherpa")]
impl Drop for SherpaReleaseOnEnd {
    fn drop(&mut self) {
        if self.0 && !dictation_setting_wants_sherpa(&Config::load()) {
            release_sherpa_dictation_recognizer();
        }
    }
}

/// Whether the saved dictation setting still asks for Parakeet v3: "sherpa",
/// or "auto" where the language fits. Decides whether the cached recognizer is
/// kept between sessions, so it must match how "auto" resolves; installation
/// is not rechecked, since a missing model leaves nothing cached anyway.
#[cfg(feature = "engine-sherpa")]
fn dictation_setting_wants_sherpa(config: &Config) -> bool {
    match config.dictation.backend.as_str() {
        "sherpa" => true,
        "auto" => auto_dictation_uses_parakeet(config),
        _ => false,
    }
}

/// Drop the cached Parakeet v3 recognizer, for when dictation stops using it.
/// Blocks while a decode holds the recognizer, so call it off the UI thread.
pub fn release_sherpa_dictation_recognizer() {
    #[cfg(feature = "engine-sherpa")]
    {
        let mut cache = SHERPA_DICTATION_RECOGNIZER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *cache = None;
    }
}

/// Shortest utterance worth decoding: half a second still holds a one-word
/// command ("Done.", "Continue.").
#[cfg(feature = "engine-sherpa")]
const SHERPA_DICTATION_MIN_SAMPLES: usize = 8_000;

#[cfg(feature = "engine-sherpa")]
fn with_sherpa_dictation_recognizer<T>(
    config: &Config,
    use_recognizer: impl FnOnce(&mut crate::sherpa_plugin::PluginRecognizer) -> Result<T, String>,
) -> Result<T, String> {
    let identity = sherpa_model_identity(config);
    let mut cache = SHERPA_DICTATION_RECOGNIZER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache
        .as_ref()
        .map(|(cached, _)| cached != &identity)
        .unwrap_or(true)
    {
        // Free the old recognizer before loading its replacement.
        *cache = None;
        *cache = Some((identity, crate::sherpa_engine::build_recognizer(config)?));
    }
    let (_, recognizer) = cache.as_mut().expect("recognizer cached above");
    use_recognizer(recognizer)
}

/// Longest dictation waits for macOS to answer a microphone permission request.
#[cfg(feature = "whisper")]
const MICROPHONE_PERMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Durable record of what Parakeet v3 did with one utterance. The desktop app
/// installs no tracing subscriber, so without this a silent fall back to
/// Whisper leaves no trace of why.
#[cfg(feature = "engine-sherpa")]
fn log_sherpa_dictation_outcome(
    outcome: &Result<Option<StreamingResult>, MinutesError>,
    samples: usize,
    started: Instant,
) {
    let (level, result, detail) = match outcome {
        Ok(Some(_)) => ("info", "parakeet-v3", String::new()),
        Ok(None) => ("info", "empty-using-whisper", String::new()),
        Err(error) => ("warn", "failed-using-whisper", error.to_string()),
    };
    crate::logging::append_log(&serde_json::json!({
        "ts": chrono::Local::now().to_rfc3339(),
        "level": level,
        "step": "dictation_final_engine",
        "file": "dictation",
        "duration_ms": started.elapsed().as_millis() as u64,
        "extra": {
            "requested": "sherpa",
            "result": result,
            "audio_ms": samples as u64 * 1000 / 16_000,
            "detail": detail,
        }
    }))
    .ok();
}

/// Read a recovery WAV (Minutes writes them as 16 kHz mono PCM) as f32 samples.
#[cfg(feature = "engine-sherpa")]
fn read_recovery_samples(path: &std::path::Path) -> Result<Vec<f32>, MinutesError> {
    let invalid = |detail: String| {
        MinutesError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, detail))
    };
    let mut reader = hound::WavReader::open(path).map_err(|error| invalid(error.to_string()))?;
    let spec = reader.spec();
    if spec.sample_rate != 16_000 || spec.channels != 1 {
        return Err(invalid(format!(
            "recovery audio is {} Hz, {} channel(s); expected 16 kHz mono",
            spec.sample_rate, spec.channels
        )));
    }
    match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| invalid(error.to_string())),
        hound::SampleFormat::Int => {
            let scale = (1_i64 << (spec.bits_per_sample.clamp(1, 32) - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|sample| sample.map(|value| value as f32 / scale))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| invalid(error.to_string()))
        }
    }
}

/// Load the Parakeet v3 recognizer ahead of the first dictation.
#[cfg(feature = "engine-sherpa")]
fn preload_sherpa_recognizer(config: &Config) {
    if let Err(error) = with_sherpa_dictation_recognizer(config, |_| Ok(())) {
        tracing::warn!(error = %error, "parakeet v3 dictation preload failed");
    }
    // Switched back to Whisper while this was loading: do not keep it.
    if !dictation_setting_wants_sherpa(&Config::load()) {
        release_sherpa_dictation_recognizer();
    }
}

#[cfg(feature = "engine-sherpa")]
fn transcribe_utterance_with_sherpa(
    samples: &[f32],
    config: &Config,
) -> Result<Option<StreamingResult>, MinutesError> {
    if samples.len() < SHERPA_DICTATION_MIN_SAMPLES {
        return Ok(None);
    }
    let segments = with_sherpa_dictation_recognizer(config, |recognizer| {
        crate::sherpa_engine::transcribe_segments_with_recognizer(samples, config, recognizer)
    })
    .map_err(|error| MinutesError::from(TranscribeError::TranscriptionFailed(error)))?;
    let joined = segments
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join(" ");
    let Some(text) = normalize_final_dictation_text(&space_before_currency(&joined)) else {
        return Ok(None);
    };
    Ok(Some(StreamingResult {
        text,
        is_final: true,
        duration_secs: samples.len() as f64 / 16000.0,
    }))
}

/// Parakeet joins a dollar amount to the word before it ("write off$300,000").
/// Put the space back when a `$` directly follows a letter or digit and
/// precedes a digit.
#[cfg_attr(not(feature = "engine-sherpa"), allow(dead_code))]
fn space_before_currency(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 4);
    for (index, &ch) in chars.iter().enumerate() {
        if ch == '$'
            && index > 0
            && chars[index - 1].is_alphanumeric()
            && chars
                .get(index + 1)
                .is_some_and(|next| next.is_ascii_digit())
        {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

fn dictation_decode_hints(config: &Config) -> crate::transcribe::DecodeHints {
    use crate::audio_enhance::AudioPurpose;
    use crate::transcribe::DecodeHints;

    if config.dictation.cleanup_engine == "none" {
        return DecodeHints::default().with_purpose(AudioPurpose::Dictation);
    }
    let terms: Vec<String> = config
        .dictation
        .experience
        .dictionary
        .values()
        .cloned()
        .collect();
    DecodeHints::from_candidates(&terms, &[]).with_purpose(AudioPurpose::Dictation)
}

fn normalize_final_dictation_text(text: &str) -> Option<String> {
    let text = text
        .lines()
        .filter_map(|line| {
            let body = dictation_text_part(line).trim();
            (!body.is_empty()).then(|| body.to_string())
        })
        .collect::<Vec<_>>()
        .join(" ");
    (!text.trim().is_empty()).then(|| text.trim().to_string())
}

fn dictation_text_part(line: &str) -> &str {
    line.find("] ")
        .map(|index| &line[index + 2..])
        .unwrap_or(line)
}

/// Re-run the configured local dictation engine against a private recovery
/// WAV. The path must belong to Minutes' owner-only recovery namespace.
pub fn reprocess_recovery_audio(
    audio_path: &std::path::Path,
    config: &Config,
) -> Result<DictationResult, MinutesError> {
    reprocess_recovery_audio_with_mode(audio_path, config, DictationTextMode::Unknown)
}

/// Re-run retained recovery audio using the formatting contract captured for
/// its original destination. Callers without a trustworthy destination hint
/// should use [`reprocess_recovery_audio`], which fails closed to `Unknown`.
pub fn reprocess_recovery_audio_with_mode(
    audio_path: &std::path::Path,
    config: &Config,
    text_mode: DictationTextMode,
) -> Result<DictationResult, MinutesError> {
    let audio_path = crate::dictation_memory::validate_recovery_audio_path(audio_path)?;
    let probe = crate::stem_probe::probe_and_repair(&audio_path).map_err(|error| {
        MinutesError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    })?;
    if !probe.is_usable() {
        return Err(MinutesError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Recovery audio is {}.", probe.description()),
        )));
    }

    #[cfg_attr(not(feature = "engine-sherpa"), allow(unused_mut))]
    let mut backend = dictation_final_backend(config);
    let duration_secs = crate::dictation_memory::recovery_audio_duration_secs(&audio_path)?;

    // Parakeet v3 decodes the recovery audio the same way it decodes live
    // utterances. If it cannot, Whisper below writes the text and the result
    // says Whisper, not Parakeet.
    #[cfg(feature = "engine-sherpa")]
    if backend == DictationFinalBackend::Sherpa {
        match read_recovery_samples(&audio_path)
            .and_then(|samples| transcribe_utterance_with_sherpa(&samples, config))
        {
            Ok(Some(transcript)) => {
                if let Some(result) =
                    prepare_result(&transcript.text, duration_secs, backend, config, text_mode)
                {
                    return Ok(result);
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(
                error = %error,
                "parakeet v3 could not reprocess recovery audio; using whisper"
            ),
        }
        backend = DictationFinalBackend::Whisper;
    }

    // Reprocess via isolated persistent transcribe worker (bounded WAV reads,
    // independent of engine-sherpa; Astra P0-4, P1-9).
    #[cfg(feature = "engine-transcribe")]
    if backend == DictationFinalBackend::Transcribe {
        match crate::dictation_transcribe::decode_recovery_wav_with_transcribe(
            &audio_path,
            config,
            text_mode,
        ) {
            Ok(Some((text, dur, resolved_id))) => {
                if let Some(result) = prepare_result_with_resolved(
                    &text,
                    dur,
                    backend,
                    Some(&resolved_id),
                    config,
                    text_mode,
                ) {
                    return Ok(result);
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(
                error = %error,
                "transcribe worker could not reprocess recovery audio; using whisper"
            ),
        }
        backend = DictationFinalBackend::Whisper;
    }

    let mut transcription_config = config.clone();
    match backend {
        DictationFinalBackend::Parakeet => {
            transcription_config.transcription.engine = "parakeet".into();
        }
        DictationFinalBackend::Whisper
        | DictationFinalBackend::AppleSpeech
        | DictationFinalBackend::Sherpa
        | DictationFinalBackend::Transcribe => {
            // Apple Speech's private-audio transport remains gated; its
            // retained preference already resolves through sealed Whisper.
            transcription_config.transcription.engine = "whisper".into();
            transcription_config.transcription.model = config.dictation.model.clone();
        }
    }
    let transcript = crate::transcribe::transcribe_with_hints(
        &audio_path,
        &transcription_config,
        &dictation_decode_hints(config),
    )?;
    let text = normalize_final_dictation_text(&transcript.text).ok_or_else(|| {
        MinutesError::from(TranscribeError::EmptyTranscript(
            transcription_config.transcription.min_words,
        ))
    })?;
    prepare_result(&text, duration_secs, backend, config, text_mode).ok_or_else(|| {
        MinutesError::from(TranscribeError::EmptyTranscript(
            transcription_config.transcription.min_words,
        ))
    })
}

/// Decode is blocking. Escape during that work must win before any per-phrase
/// output or combined-session output can be written. All live decode paths use
/// this helper; no microphone or model is needed to test the output boundary.
#[cfg(test)]
fn decode_and_handle_utterance<D, G>(
    config: &Config,
    options: &DictationRunOptions,
    accumulated_results: &mut Vec<DictationResult>,
    on_result: &mut G,
    decode: D,
) -> bool
where
    D: FnOnce() -> Option<FinalizedDictation>,
    G: FnMut(DictationResult),
{
    let Some(finalized) =
        cancellation::decode_unless_cancelled(options.cancel_flag.as_deref(), decode).flatten()
    else {
        return false;
    };
    handle_utterance(
        &finalized.transcript.text,
        finalized.transcript.duration_secs,
        finalized.backend,
        config,
        options.text_mode,
        accumulated_results,
        on_result,
    );
    true
}

#[cfg(test)]
fn handle_utterance<G>(
    text: &str,
    duration_secs: f64,
    backend: DictationFinalBackend,
    config: &Config,
    text_mode: DictationTextMode,
    accumulated_results: &mut Vec<DictationResult>,
    on_result: &mut G,
) where
    G: FnMut(DictationResult),
{
    handle_utterance_with_resolved(
        text,
        duration_secs,
        backend,
        None,
        config,
        text_mode,
        accumulated_results,
        on_result,
    );
}

#[allow(clippy::too_many_arguments)]
fn handle_utterance_with_resolved<G>(
    text: &str,
    duration_secs: f64,
    backend: DictationFinalBackend,
    resolved_model_id: Option<&str>,
    config: &Config,
    text_mode: DictationTextMode,
    accumulated_results: &mut Vec<DictationResult>,
    on_result: &mut G,
) where
    G: FnMut(DictationResult),
{
    let Some(result) = prepare_result_with_resolved(
        text,
        duration_secs,
        backend,
        resolved_model_id,
        config,
        text_mode,
    ) else {
        return;
    };

    if config.dictation.accumulate {
        accumulated_results.push(result.clone());
        // Stream the per-utterance result only for stdout. Single-shot
        // destinations (insert/clipboard/file) receive exactly one
        // combined result from `flush_accumulated_results` at session end;
        // emitting the per-utterance result here as well delivered twice, which
        // for `destination = "insert"` pasted the dictation into the focused
        // field twice. This mirrors the stdout special-case in
        // `flush_accumulated_results`.
        if config.dictation.destination == "stdout" {
            on_result(result);
        }
        return;
    }

    if let Some(result) = write_result_outputs(result, config) {
        let hook = post_dictation_hook_request(&result, config);
        on_result(result);
        enqueue_hook(hook);
    }
}

#[cfg(test)]
fn flush_accumulated_results<F, G>(
    config: &Config,
    options: &DictationRunOptions,
    accumulated_results: &mut Vec<DictationResult>,
    on_event: &mut F,
    on_result: &mut G,
) where
    F: FnMut(DictationEvent),
    G: FnMut(DictationResult),
{
    let gate = cancellation::SessionDeliveryGate::new(options.cancel_flag.clone());
    let completeness = SessionCompleteness::new();
    flush_accumulated_results_gated(
        config,
        options,
        &gate,
        &completeness,
        accumulated_results,
        on_event,
        on_result,
    );
}

fn flush_accumulated_results_gated<F, G>(
    config: &Config,
    _options: &DictationRunOptions,
    delivery_gate: &cancellation::SessionDeliveryGate,
    completeness: &SessionCompleteness,
    accumulated_results: &mut Vec<DictationResult>,
    on_event: &mut F,
    on_result: &mut G,
) where
    F: FnMut(DictationEvent),
    G: FnMut(DictationResult),
{
    if delivery_gate.is_cancelled() {
        discard_accumulated_results(accumulated_results);
        return;
    }
    if !config.dictation.accumulate || accumulated_results.is_empty() {
        return;
    }
    // Block automatic combined paste whenever any speech-bearing utterance in
    // this session failed without fallback (RFC 0011 Section 5.2, Astra P0-3).
    if !completeness.allows_automatic_delivery() {
        tracing::warn!(
            failures = completeness.unresolved_failures().len(),
            "suppressing automatic combined delivery due to unresolved utterance failure"
        );
        on_event(DictationEvent::Error);
        discard_accumulated_results(accumulated_results);
        return;
    }
    // Atomic cancellation-vs-commit boundary (RFC 0011 Section 5.2, Astra P0-2).
    if !delivery_gate.mark_ready_to_commit() || !delivery_gate.try_begin_commit() {
        discard_accumulated_results(accumulated_results);
        return;
    }

    if let Some(result) = finish_session(accumulated_results.as_slice(), config) {
        on_event(DictationEvent::Success);
        let hook = post_dictation_hook_request(&result, config);
        if config.dictation.destination != "stdout" {
            on_result(result);
        }
        enqueue_hook(hook);
    }
    delivery_gate.mark_delivered();
    accumulated_results.clear();
}

/// Finish a transcribed utterance: write to clipboard, file, daily note.
/// Called after StreamingWhisper produces a final result.
fn finish_utterance(text: &str, duration_secs: f64, config: &Config) -> Option<DictationResult> {
    let result = prepare_result(
        text,
        duration_secs,
        DictationFinalBackend::Whisper,
        config,
        DictationTextMode::Unknown,
    )?;
    write_result_outputs(result, config)
}

fn prepare_result(
    text: &str,
    duration_secs: f64,
    backend: DictationFinalBackend,
    config: &Config,
    text_mode: DictationTextMode,
) -> Option<DictationResult> {
    prepare_result_with_resolved(text, duration_secs, backend, None, config, text_mode)
}

fn prepare_result_with_resolved(
    text: &str,
    duration_secs: f64,
    backend: DictationFinalBackend,
    resolved_model_id: Option<&str>,
    config: &Config,
    text_mode: DictationTextMode,
) -> Option<DictationResult> {
    let raw_text = text.trim().to_string();
    if raw_text.is_empty() {
        return None;
    }

    // Apply Parakeet currency spacing AFTER capturing verbatim `raw_text` so
    // `DictationResult.raw_text` always reflects un-modified model output
    // (RFC 0011 Section 6, Astra P2-2).
    let normalized_for_cleanup = if matches!(
        backend,
        DictationFinalBackend::Parakeet
            | DictationFinalBackend::Sherpa
            | DictationFinalBackend::Transcribe
    ) {
        space_before_currency(&raw_text)
    } else {
        raw_text.clone()
    };

    // Polish the ASR output (capitalization, fillers, optional vocab/punctuation)
    // before it reaches the clipboard/file/daily-note. `raw_text` keeps the original.
    // If cleanup empties the text (e.g. an all-filler utterance), fall back to the raw
    // text rather than silently dropping content the user actually spoke.
    let cleanup_options = build_cleanup_options(config, text_mode);
    let cleaned = if config.dictation.accumulate {
        crate::dictation_cleanup::clean_without_repairs(&normalized_for_cleanup, &cleanup_options)
    } else {
        clean_dictation_text(&normalized_for_cleanup, &cleanup_options)
    };
    let text = if cleaned.is_empty() {
        normalized_for_cleanup
    } else {
        cleaned
    };

    tracing::info!(
        words = text.split_whitespace().count(),
        duration = format!("{:.1}s", duration_secs),
        "dictation utterance finalized"
    );

    let (engine_id, engine_descriptor_version) =
        backend.provenance_with_resolved(config, resolved_model_id);
    Some(DictationResult {
        raw_text,
        text,
        pre_command_text: None,
        commands_applied: Vec::new(),
        text_mode,
        duration_secs,
        destination: config.dictation.destination.clone(),
        file_path: None,
        daily_note_appended: false,
        clipboard_write: None,
        engine_id,
        engine_descriptor_version,
    })
}

/// Build cleanup options from config, loading vocabulary replacements when enabled.
fn build_cleanup_options(config: &Config, text_mode: DictationTextMode) -> CleanupOptions {
    let d = &config.dictation;
    let engine = CleanupEngine::parse(&d.cleanup_engine);
    let mut replacements = if d.cleanup_apply_vocabulary && engine != CleanupEngine::None {
        load_vocab_replacements()
    } else {
        Vec::new()
    };
    replacements.extend(
        d.experience
            .dictionary
            .iter()
            .map(|(a, b)| (a.clone(), b.clone())),
    );
    CleanupOptions {
        engine,
        remove_fillers: d.cleanup_remove_fillers,
        spoken_punctuation: d.cleanup_spoken_punctuation,
        text_mode,
        replacements,
    }
    .with_sorted_replacements()
}

/// Load vocabulary-derived `(surface, canonical)` replacements fresh from the store.
///
/// Read on each utterance finalize (only when vocabulary cleanup is enabled, which is
/// off by default) so edits to the vocabulary store are picked up without restarting.
/// Restricted to `Term`/`Acronym` entries so dictation casing fixes (e.g. "gpt" ->
/// "GPT") apply, while person/org/project names (meant for transcription biasing) are
/// not substituted into prose. Empty if the store is missing or unreadable.
fn load_vocab_replacements() -> Vec<(String, String)> {
    let Ok(store) = crate::vocabulary::load() else {
        return Vec::new();
    };
    let mut pairs: Vec<(String, String)> = Vec::new();
    for entry in &store.entries {
        if !matches!(
            entry.kind,
            crate::vocabulary::VocabularyKind::Term | crate::vocabulary::VocabularyKind::Acronym
        ) {
            continue;
        }
        let canonical = entry.canonical.trim().to_string();
        if canonical.is_empty() {
            continue;
        }
        for surface in entry.surface_forms() {
            let surface = surface.trim();
            if !surface.is_empty() {
                pairs.push((surface.to_string(), canonical.clone()));
            }
        }
    }
    pairs
}

fn write_result_outputs(mut result: DictationResult, config: &Config) -> Option<DictationResult> {
    apply_voice_commands_to_result(&mut result, config);
    Some(deliver_result(result, config, write_to_clipboard))
}

fn finish_session(results: &[DictationResult], config: &Config) -> Option<DictationResult> {
    Some(deliver_result(
        combine_results(results, config)?,
        config,
        write_to_clipboard,
    ))
}

fn deliver_result(
    mut result: DictationResult,
    config: &Config,
    write_clipboard: impl FnOnce(&str) -> Result<(), String>,
) -> DictationResult {
    let destination = result.destination.as_str();
    if destination == "clipboard" || destination.is_empty() {
        let clipboard = write_clipboard(&result.text);
        if let Err(error) = &clipboard {
            tracing::error!("clipboard write failed: {error}");
        }
        result.clipboard_write = Some(clipboard);
    }

    if destination != "daily_note" {
        result.file_path = write_dictation_file(&result.text, result.duration_secs, config);
    }

    if destination == "daily_note" || config.dictation.daily_note_log {
        result.daily_note_appended = append_dictation_to_daily_note(&result.text, config);
    }

    result
}

fn combine_results(results: &[DictationResult], config: &Config) -> Option<DictationResult> {
    let parts: Vec<&str> = results
        .iter()
        .map(|result| result.text.trim())
        .filter(|text| !text.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let raw_parts: Vec<&str> = results
        .iter()
        .map(|result| result.raw_text.trim())
        .filter(|text| !text.is_empty())
        .collect();
    let first_engine = results.first()?.engine_id.clone();
    let same_engine = results
        .iter()
        .all(|result| result.engine_id == first_engine);
    let first_descriptor = results.first()?.engine_descriptor_version.clone();
    let same_descriptor = results
        .iter()
        .all(|result| result.engine_descriptor_version == first_descriptor);

    let mode = results
        .first()
        .map_or(DictationTextMode::Unknown, |result| result.text_mode);
    let command_output = apply_explicit_voice_commands(
        &results
            .iter()
            .map(|result| DictationCommandUtterance {
                raw: result.raw_text.as_str(),
                cleaned: result.text.as_str(),
            })
            .collect::<Vec<_>>(),
        mode,
        voice_commands_enabled(config),
        &config.dictation.voice_snippets,
    );

    let contains_snippet = command_output
        .commands_applied
        .iter()
        .any(|command| command.kind == "snippet");
    let text = if contains_snippet {
        // Saved snippet text is deliberate user content, not a spoken repair.
        command_output.text.clone()
    } else {
        crate::dictation_cleanup::clean_contextual_repairs(
            &command_output.text,
            &build_cleanup_options(config, mode),
        )
    };
    Some(DictationResult {
        raw_text: raw_parts.join(" "),
        text,
        pre_command_text: command_output.pre_command_text,
        commands_applied: command_output.commands_applied,
        text_mode: mode,
        duration_secs: results.iter().map(|result| result.duration_secs).sum(),
        destination: config.dictation.destination.clone(),
        file_path: None,
        daily_note_appended: false,
        clipboard_write: None,
        engine_id: if same_engine {
            first_engine
        } else {
            "mixed".into()
        },
        engine_descriptor_version: if same_engine && same_descriptor {
            first_descriptor
        } else {
            None
        },
    })
}

fn apply_voice_commands_to_result(result: &mut DictationResult, config: &Config) {
    let output = apply_explicit_voice_commands(
        &[DictationCommandUtterance {
            raw: result.raw_text.as_str(),
            cleaned: result.text.as_str(),
        }],
        result.text_mode,
        voice_commands_enabled(config),
        &config.dictation.voice_snippets,
    );
    result.text = output.text;
    result.pre_command_text = output.pre_command_text;
    result.commands_applied = output.commands_applied;
}

fn voice_commands_enabled(config: &Config) -> bool {
    config.dictation.voice_commands_enabled && config.dictation.destination != "stdout"
}

/// Legacy batch process: transcribe → output. Kept for fallback/testing.
#[cfg(feature = "whisper")]
#[allow(dead_code)]
fn process_utterance(
    samples: &[f32],
    ctx: &whisper_rs::WhisperContext,
    config: &Config,
    duration_secs: f64,
) -> Option<DictationResult> {
    let mut state = ctx.create_state().ok()?;

    let mut params = crate::transcribe::default_whisper_params(None);
    params.set_n_threads(whisper_guard::params::resolve_num_cpus(
        config.transcription.whisper_threads,
    ));
    params.set_language(config.transcription.language.as_deref());

    if let Err(e) = state.full(params, samples) {
        tracing::error!("whisper transcription failed: {}", e);
        save_failed_audio(samples);
        return None;
    }

    let num_segments = state.full_n_segments();
    let mut text = String::new();
    for i in 0..num_segments {
        if let Some(seg) = state.get_segment(i) {
            if let Ok(t) = seg.to_str_lossy() {
                let t = t.trim();
                if !t.is_empty() {
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(t);
                }
            }
        }
    }

    let text = text.trim().to_string();
    if text.is_empty() {
        tracing::debug!("whisper returned empty text — discarding");
        return None;
    }

    // Delegate to finish_utterance for output
    finish_utterance(&text, duration_secs, config)
}

/// Write text to the system clipboard.
#[cfg(target_os = "macos")]
fn write_to_clipboard(text: &str) -> Result<(), String> {
    crate::engine_process::write_macos_clipboard(text)?;
    tracing::debug!(len = text.len(), "text written to clipboard");
    Ok(())
}

#[cfg(target_os = "windows")]
fn write_to_clipboard(text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = crate::engine_process::command("clip")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn clip.exe: {}", e))?;

    let write_result = if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())
    } else {
        Ok(())
    };

    let _ = child.wait();

    write_result.map_err(|e| format!("failed to write to clip.exe: {}", e))?;
    tracing::debug!(len = text.len(), "text written to clipboard");
    Ok(())
}

#[cfg(target_os = "linux")]
fn write_to_clipboard(text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::Stdio;

    let candidates = linux_clipboard_write_candidates();
    let mut errors = Vec::new();

    for (program, args) in candidates {
        if which::which(program).is_err() {
            continue;
        }

        let mut child = crate::engine_process::command(program)
            .args(args)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|error| format!("failed to spawn {program}: {error}"))?;

        if let Some(mut stdin) = child.stdin.take() {
            if let Err(error) = stdin.write_all(text.as_bytes()) {
                let _ = child.wait();
                errors.push(format!("failed to write to {program}: {error}"));
                continue;
            }
        }

        match child.wait() {
            Ok(status) if status.success() => {
                tracing::debug!(len = text.len(), program, "text written to clipboard");
                return Ok(());
            }
            Ok(_) => errors.push(format!("{program} failed to update the clipboard")),
            Err(error) => errors.push(format!("failed to finish {program}: {error}")),
        }
    }

    if errors.is_empty() {
        Err("clipboard write requires wl-clipboard on Wayland or xclip/xsel on X11".into())
    } else {
        Err(format!("clipboard write failed: {}", errors.join("; ")))
    }
}

#[cfg(target_os = "linux")]
fn linux_clipboard_write_candidates() -> Vec<(&'static str, Vec<&'static str>)> {
    let mut candidates = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        candidates.push(("wl-copy", Vec::new()));
    }
    if std::env::var_os("DISPLAY").is_some() {
        candidates.push(("xclip", vec!["-selection", "clipboard"]));
        candidates.push(("xsel", vec!["--clipboard", "--input"]));
    }
    candidates
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn write_to_clipboard(_text: &str) -> Result<(), String> {
    Err("clipboard write not implemented on this platform".into())
}

/// Write a dictation file to ~/meetings/dictations/.
fn write_dictation_file(text: &str, duration_secs: f64, config: &Config) -> Option<PathBuf> {
    let now = Local::now();
    let duration_str = if duration_secs < 60.0 {
        format!("{}s", duration_secs as u32)
    } else {
        format!(
            "{}m {}s",
            (duration_secs / 60.0) as u32,
            (duration_secs % 60.0) as u32
        )
    };

    let frontmatter = Frontmatter {
        title: first_words(text, 8),
        r#type: ContentType::Dictation,
        date: now,
        duration: duration_str,
        source: Some("dictation".into()),
        status: Some(OutputStatus::Complete),
        processing_warnings: Vec::new(),
        tags: vec![],
        attendees: vec![],
        attendees_raw: None,
        calendar_event: None,
        people: vec![],
        entities: crate::markdown::EntityLinks::default(),
        device: None,
        captured_at: None,
        context: None,
        action_items: vec![],
        decisions: vec![],
        intents: vec![],
        recorded_by: config.identity.name.clone(),
        capture: None,
        sensitivity: None,
        debrief: None,
        consent: None,
        consent_notice: None,
        visibility: None,
        speaker_map: vec![],
        name_corrections: Vec::new(),
        spelling_corrections: Vec::new(),
        recording_health: None,
        speaker_mapping: None,
        summarization: None,
        template: None,
        filter_diagnosis: None,
    };

    match crate::markdown::write(&frontmatter, text, None, None, config) {
        Ok(result) => {
            tracing::info!(path = %result.path.display(), "dictation file written");
            crate::events::append_event(dictation_completed_event(&result.path));
            Some(result.path)
        }
        Err(e) => {
            tracing::error!("failed to write dictation file: {}", e);
            None
        }
    }
}

/// Build the post_dictation hook run for a result, when one is configured.
///
/// The text goes on stdin only, never in argv or the environment, where other
/// local processes could read it.
fn post_dictation_hook_request(
    result: &DictationResult,
    config: &Config,
) -> Option<crate::hooks::HookRequest> {
    let command = config
        .hooks
        .post_dictation
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())?;
    let path = result.file_path.as_deref();
    let payload = serde_json::json!({
        "id": path.and_then(|path| path.file_stem()).map(|stem| stem.to_string_lossy()),
        "path": path.map(|path| path.display().to_string()),
        "text": result.text,
        "raw_text": result.raw_text,
        "text_mode": result.text_mode.as_str(),
        "engine_id": result.engine_id,
        "duration_secs": result.duration_secs,
    });
    Some(crate::hooks::HookRequest {
        name: "post_dictation",
        command: command.to_string(),
        argument: path
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        stdin: Some(payload.to_string().into_bytes()),
    })
}

/// Hand a hook to the background queue once delivery has returned.
fn enqueue_hook(request: Option<crate::hooks::HookRequest>) {
    if let Some(request) = request {
        crate::hooks::enqueue(request);
    }
}

fn dictation_completed_event(path: &std::path::Path) -> crate::events::MinutesEvent {
    crate::events::MinutesEvent::DictationCompleted {
        id: path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.display().to_string(),
    }
}

/// Settings that older configs may still set but dictation no longer reads.
fn ignored_destination_settings(config: &Config) -> Vec<&'static str> {
    let dictation = &config.dictation;
    let mut ignored = Vec::new();
    if dictation.destination == "command" {
        ignored.push("destination = \"command\"");
    }
    if !dictation.destination_file.is_empty() {
        ignored.push("destination_file");
    }
    if !dictation.destination_command.is_empty() {
        ignored.push("destination_command");
    }
    ignored
}

fn warn_ignored_destination_settings_once(config: &Config) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    let ignored = ignored_destination_settings(config);
    if !ignored.is_empty() {
        WARNED.call_once(|| {
            tracing::warn!(
                ignored = %ignored.join(", "),
                "ignoring [dictation] settings that are no longer read; \
                 see docs/architecture/config.md"
            );
        });
    }
}

/// Append a dictation entry to the daily note.
fn append_dictation_to_daily_note(text: &str, config: &Config) -> bool {
    use std::io::Write;

    if !config.daily_notes.enabled {
        return false;
    }

    let note_dir = &config.daily_notes.path;
    if std::fs::create_dir_all(note_dir).is_err() {
        return false;
    }

    let now = Local::now();
    let note_path = note_dir.join(format!("{}.md", now.format("%Y-%m-%d")));

    // Create file with header if it doesn't exist
    if !note_path.exists() {
        if let Err(e) = std::fs::write(&note_path, format!("# {}\n", now.format("%Y-%m-%d"))) {
            tracing::error!("failed to create daily note: {}", e);
            return false;
        }
    }

    // Append-only open to avoid read-modify-write race
    let entry = format!("\n### ~{} - Dictation\n- {}\n", now.format("%H:%M"), text);
    match std::fs::OpenOptions::new().append(true).open(&note_path) {
        Ok(mut f) => {
            if let Err(e) = f.write_all(entry.as_bytes()) {
                tracing::error!("failed to append to daily note: {}", e);
                false
            } else {
                true
            }
        }
        Err(e) => {
            tracing::error!("failed to open daily note for append: {}", e);
            false
        }
    }
}

/// Save failed audio to disk for recovery.
fn save_failed_audio(samples: &[f32]) {
    let failed_dir = crate::config::Config::minutes_dir().join("dictation-failed");
    if std::fs::create_dir_all(&failed_dir).is_err() {
        return;
    }
    let path = failed_dir.join(format!("{}.wav", Local::now().format("%Y%m%d-%H%M%S")));
    if let Ok(mut writer) = hound::WavWriter::create(
        &path,
        hound::WavSpec {
            channels: 1,
            sample_rate: 16000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    ) {
        for &s in samples {
            let _ = writer.write_sample((s * 32767.0) as i16);
        }
        let _ = writer.finalize();
        tracing::warn!(path = %path.display(), "failed audio saved for recovery");
    }
}

/// Extract first N words for title.
fn first_words(text: &str, n: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().take(n).collect();
    let title = words.join(" ");
    if text.split_whitespace().count() > n {
        format!("{}...", title)
    } else {
        title
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Point HOME at a temp dir so emitted events stay out of the real log.
    fn with_temp_home<T>(f: impl FnOnce() -> T) -> T {
        let _guard = crate::test_support::home_env_lock();
        let dir = TempDir::new().unwrap();
        let original_home = std::env::var_os("HOME");
        let original_userprofile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", dir.path());
        std::env::set_var("USERPROFILE", dir.path());
        let result = f();
        match original_home {
            Some(home) => std::env::set_var("HOME", home),
            None => std::env::remove_var("HOME"),
        }
        match original_userprofile {
            Some(profile) => std::env::set_var("USERPROFILE", profile),
            None => std::env::remove_var("USERPROFILE"),
        }
        result
    }

    fn test_config(root: &std::path::Path) -> Config {
        Config {
            output_dir: root.join("meetings"),
            daily_notes: crate::config::DailyNotesConfig {
                enabled: true,
                path: root.join("daily"),
            },
            dictation: crate::config::DictationConfig {
                destination: "daily_note".into(),
                accumulate: true,
                ..crate::config::DictationConfig::default()
            },
            ..Config::default()
        }
    }

    #[test]
    fn shortcut_owned_sessions_ignore_silence_timeout() {
        let shortcut_options = DictationRunOptions {
            emit_partials: false,
            auto_stop_on_silence: false,
            cancel_flag: None,
            recovery_audio_path: None,
            text_mode: DictationTextMode::Unknown,
        };
        assert!(!should_end_after_silence(
            &shortcut_options,
            true,
            false,
            10_000,
            2_000,
        ));

        assert!(should_end_after_silence(
            &DictationRunOptions::default(),
            true,
            false,
            2_000,
            2_000,
        ));
    }

    #[test]
    fn cancellation_discards_accumulated_text_without_writing_history() {
        let dir = TempDir::new().unwrap();
        let config = test_config(dir.path());
        let mut accumulated = vec![DictationResult {
            raw_text: "this must disappear".into(),
            text: "This must disappear.".into(),
            pre_command_text: None,
            commands_applied: Vec::new(),
            text_mode: DictationTextMode::Unknown,
            duration_secs: 1.0,
            destination: "daily_note".into(),
            file_path: None,
            daily_note_appended: false,
            clipboard_write: None,
            engine_id: "whisper:small".into(),
            engine_descriptor_version: Some("small".into()),
        }];

        discard_accumulated_results(&mut accumulated);

        assert!(accumulated.is_empty());
        assert!(!config.daily_notes.path.exists());
        assert!(!config.output_dir.exists());
    }

    fn finalized_for_cancellation_test() -> FinalizedDictation {
        FinalizedDictation {
            transcript: StreamingResult {
                text: "this must not arrive after cancellation".into(),
                is_final: true,
                duration_secs: 1.0,
            },
            backend: DictationFinalBackend::Whisper,
            resolved_model_id: None,
        }
    }

    #[test]
    fn late_cancellation_blocks_per_phrase_and_combined_outputs() {
        // Exercise the actual output helper in both CLI per-phrase mode and
        // desktop accumulated mode. The separate threaded gate test holds the
        // decoder open until another thread has cancelled it.
        for accumulate in [false, true] {
            for destination in ["file", "daily_note", "stdout"] {
                let dir = TempDir::new().unwrap();
                let mut config = test_config(dir.path());
                config.dictation.accumulate = accumulate;
                config.dictation.destination = destination.into();
                config.dictation.daily_note_log = true;
                let cancel = Arc::new(AtomicBool::new(false));
                let options = DictationRunOptions {
                    cancel_flag: Some(Arc::clone(&cancel)),
                    ..DictationRunOptions::default()
                };
                let mut accumulated = Vec::new();
                if accumulate {
                    // Earlier pauses may already have accumulated text. That
                    // text must also be discarded at the final output gate.
                    accumulated.push(
                        prepare_result(
                            "an earlier phrase",
                            1.0,
                            DictationFinalBackend::Whisper,
                            &config,
                            DictationTextMode::Unknown,
                        )
                        .unwrap(),
                    );
                }
                let mut deliveries = 0;
                let mut events = 0;
                assert!(!decode_and_handle_utterance(
                    &config,
                    &options,
                    &mut accumulated,
                    &mut |_| deliveries += 1,
                    || {
                        cancel.store(true, Ordering::Release);
                        Some(finalized_for_cancellation_test())
                    },
                ));
                flush_accumulated_results(
                    &config,
                    &options,
                    &mut accumulated,
                    &mut |_| events += 1,
                    &mut |_| deliveries += 1,
                );
                assert_eq!(deliveries, 0, "{destination}, accumulate={accumulate}");
                assert_eq!(events, 0);
                assert!(accumulated.is_empty());
                assert!(!config.output_dir.exists());
                assert!(!config.daily_notes.path.exists());
            }
        }
    }

    #[test]
    fn written_dictation_emits_one_completed_event_without_text() {
        with_temp_home(|| {
            let dir = TempDir::new().unwrap();
            let mut config = test_config(dir.path());
            config.dictation.destination = "file".into();
            let path = write_dictation_file("secret words here", 2.0, &config).unwrap();

            let events = crate::events::read_events(None, None);
            assert_eq!(events.len(), 1);
            let value = serde_json::to_value(&events[0]).unwrap();
            assert_eq!(value["event_type"], "dictation.completed");
            assert_eq!(value["path"], path.display().to_string());
            assert_eq!(value["id"], path.file_stem().unwrap().to_str().unwrap());
            for field in ["text", "raw_text", "title"] {
                assert!(value.get(field).is_none(), "event must not carry {field}");
            }
        });
    }

    #[test]
    fn clipboard_failure_is_reported_and_transcript_is_preserved() {
        with_temp_home(|| {
            for accumulate in [false, true] {
                let dir = TempDir::new().unwrap();
                let mut config = test_config(dir.path());
                config.dictation.destination = "clipboard".into();
                config.dictation.accumulate = accumulate;
                let result = prepare_result(
                    "Preserve this dictation",
                    1.0,
                    DictationFinalBackend::Whisper,
                    &config,
                    DictationTextMode::Unknown,
                )
                .unwrap();
                let result = if accumulate {
                    combine_results(&[result], &config).unwrap()
                } else {
                    result
                };
                let output = deliver_result(result, &config, |_| Err("no clipboard".into()));
                assert_eq!(output.clipboard_write, Some(Err("no clipboard".into())));
                let saved = std::fs::read_to_string(output.file_path.unwrap()).unwrap();
                assert!(saved.contains("Preserve this dictation"), "{saved}");
            }
        });
    }

    #[test]
    fn daily_note_destination_writes_no_file_and_emits_no_completed_event() {
        with_temp_home(|| {
            let dir = TempDir::new().unwrap();
            let config = test_config(dir.path());
            let result = prepare_result(
                "just a note",
                1.0,
                DictationFinalBackend::Whisper,
                &config,
                DictationTextMode::Unknown,
            )
            .unwrap();
            let output = write_result_outputs(result, &config).unwrap();
            assert!(output.file_path.is_none());
            assert!(crate::events::read_events(None, None).is_empty());
        });
    }

    #[test]
    #[cfg(unix)]
    fn post_dictation_hook_runs_after_delivery_with_json_on_stdin() {
        with_temp_home(|| {
            for accumulate in [false, true] {
                let dir = TempDir::new().unwrap();
                let captured = dir.path().join("stdin.json");
                let argument = dir.path().join("argument");
                let mut config = test_config(dir.path());
                config.dictation.destination = "file".into();
                config.dictation.accumulate = accumulate;
                let script = dir.path().join("hook.sh");
                std::fs::write(
                    &script,
                    format!(
                        "#!/bin/sh\nprintf '%s' \"$1\" > '{}'\ncat > '{}'\n",
                        argument.display(),
                        captured.display()
                    ),
                )
                .unwrap();
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                config.hooks.post_dictation = Some(script.display().to_string());

                let options = DictationRunOptions::default();
                let mut accumulated = Vec::new();
                let mut delivered = 0;
                let mut on_result = |result: DictationResult| {
                    assert!(result.file_path.is_some());
                    assert!(
                        !captured.exists(),
                        "the hook must not start before delivery returns"
                    );
                    delivered += 1;
                };
                assert!(decode_and_handle_utterance(
                    &config,
                    &options,
                    &mut accumulated,
                    &mut on_result,
                    || Some(finalized_for_cancellation_test()),
                ));
                flush_accumulated_results(
                    &config,
                    &options,
                    &mut accumulated,
                    &mut |_| {},
                    &mut on_result,
                );
                assert_eq!(delivered, 1);
                assert!(crate::hooks::drain(std::time::Duration::from_secs(30)));

                let path = std::fs::read_to_string(&argument).unwrap();
                assert!(path.contains("dictations"), "unexpected path {path}");
                let payload: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&captured).unwrap()).unwrap();
                assert_eq!(payload["path"], path.as_str());
                assert_eq!(
                    payload["id"],
                    std::path::Path::new(&path)
                        .file_stem()
                        .unwrap()
                        .to_str()
                        .unwrap()
                );
                assert!(payload["text"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()));
                assert!(payload["raw_text"].is_string());
                assert_eq!(payload["text_mode"], "unknown");
                assert!(payload["engine_id"].is_string());
                assert!(payload["duration_secs"].is_number());
            }
        });
    }

    #[test]
    fn post_dictation_hook_is_off_unless_set_and_handles_a_missing_file() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        let result = prepare_result(
            "just a note",
            1.0,
            DictationFinalBackend::Whisper,
            &config,
            DictationTextMode::TerminalCode,
        )
        .unwrap();
        assert!(post_dictation_hook_request(&result, &config).is_none());

        config.hooks.post_dictation = Some("   ".into());
        assert!(post_dictation_hook_request(&result, &config).is_none());

        config.hooks.post_dictation = Some("/bin/true".into());
        let request = post_dictation_hook_request(&result, &config).unwrap();
        assert_eq!(request.argument, "");
        let payload: serde_json::Value = serde_json::from_slice(&request.stdin.unwrap()).unwrap();
        assert!(payload["path"].is_null());
        assert!(payload["id"].is_null());
        assert_eq!(payload["text_mode"], "terminal_code");
    }

    #[test]
    fn retired_destination_settings_are_reported_as_ignored() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        assert!(ignored_destination_settings(&config).is_empty());

        config.dictation.destination = "file".into();
        assert!(ignored_destination_settings(&config).is_empty());

        config.dictation.destination = "command".into();
        config.dictation.destination_file = "/tmp/out.md".into();
        config.dictation.destination_command = "cat".into();
        assert_eq!(
            ignored_destination_settings(&config),
            vec![
                "destination = \"command\"",
                "destination_file",
                "destination_command"
            ]
        );
    }

    #[test]
    fn uncancelled_decode_still_writes_and_delivers_once() {
        with_temp_home(|| {
            for accumulate in [false, true] {
                let dir = TempDir::new().unwrap();
                let mut config = test_config(dir.path());
                config.dictation.destination = "file".into();
                config.dictation.accumulate = accumulate;
                config.dictation.daily_note_log = true;
                let options = DictationRunOptions::default();
                let mut accumulated = Vec::new();
                let mut delivered = Vec::new();
                assert!(decode_and_handle_utterance(
                    &config,
                    &options,
                    &mut accumulated,
                    &mut |result| delivered.push(result),
                    || Some(finalized_for_cancellation_test()),
                ));
                flush_accumulated_results(
                    &config,
                    &options,
                    &mut accumulated,
                    &mut |_| {},
                    &mut |result| delivered.push(result),
                );
                assert_eq!(delivered.len(), 1);
                let path = delivered[0].file_path.as_ref().unwrap();
                let written = std::fs::read_to_string(path).unwrap();
                assert!(written.contains(&delivered[0].text));
                assert!(delivered[0].daily_note_appended);
                assert!(config.daily_notes.path.exists());
                assert!(accumulated.is_empty());
            }
        });
    }

    #[test]
    fn dictation_latches_off_apple_speech_after_a_failure() {
        let session = AppleSpeechSession::new();
        // Fresh session with the apple-speech backend selected: attempt it.
        assert!(dictation_should_attempt_apple(
            DictationFinalBackend::AppleSpeech,
            &session
        ));

        // A worker failure latches the session: the next utterance must not
        // re-attempt apple-speech (which would re-spawn a crashing worker).
        session.record_failure();
        assert!(!dictation_should_attempt_apple(
            DictationFinalBackend::AppleSpeech,
            &session
        ));

        // A whisper session never routes through apple-speech, latch or not.
        let whisper_session = AppleSpeechSession::new();
        assert!(!dictation_should_attempt_apple(
            DictationFinalBackend::Whisper,
            &whisper_session
        ));
    }

    #[test]
    fn model_preflight_returns_model_missing_when_whisper_file_is_absent() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        config.transcription.model_path = dir.path().join("models");
        config.dictation.model = "test-model".into();

        assert_eq!(
            preflight_model(&config),
            Err(DictationEvent::ModelMissing {
                model: "test-model".into(),
                expected_path: config
                    .transcription
                    .model_path
                    .join("ggml-test-model.bin")
                    .display()
                    .to_string(),
                setup_command: "minutes setup --model test-model".into(),
            })
        );
    }

    #[test]
    fn model_preflight_proceeds_when_whisper_file_is_present() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        config.transcription.model_path = dir.path().join("models");
        config.dictation.model = "test-model".into();
        std::fs::create_dir_all(&config.transcription.model_path).unwrap();
        std::fs::write(
            config.transcription.model_path.join("ggml-test-model.bin"),
            b"test model",
        )
        .unwrap();

        assert_eq!(preflight_model(&config), Ok(()));
    }

    #[test]
    fn model_preflight_surfaces_interrupted_whisper_download_command() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        config.transcription.model_path = dir.path().join("models");
        config.dictation.model = "tiny".into();
        std::fs::create_dir_all(&config.transcription.model_path).unwrap();
        let model_path = config.transcription.model_path.join("ggml-tiny.bin");
        std::fs::write(&model_path, b"partial").unwrap();

        assert_eq!(
            preflight_model(&config),
            Err(DictationEvent::ModelMissing {
                model: "tiny".into(),
                expected_path: model_path.display().to_string(),
                setup_command: format!(
                    "rm \"{}\" && minutes setup --model tiny",
                    model_path.display()
                ),
            })
        );
    }

    #[test]
    #[cfg(feature = "engine-sherpa")]
    fn reinstalling_the_model_in_place_changes_its_identity() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        config.transcription.sherpa_model_dir = dir.path().display().to_string();
        let (first_name, _) = crate::sherpa_engine::MODEL_FILES[0];
        std::fs::write(dir.path().join(first_name), b"old weights").unwrap();
        let before = sherpa_model_identity(&config);
        std::fs::write(dir.path().join(first_name), b"new, longer weights").unwrap();
        assert_ne!(sherpa_model_identity(&config), before);
    }

    #[test]
    fn sherpa_dictation_falls_back_to_whisper_without_its_model() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        config.transcription.model_path = dir.path().join("models");
        config.transcription.sherpa_model_dir = dir.path().join("no-sherpa").display().to_string();
        config.dictation.backend = "sherpa".into();

        assert!(!sherpa_dictation_available(&config));
        assert_eq!(
            dictation_final_backend(&config),
            DictationFinalBackend::Whisper
        );
        // Without Parakeet v3 the Whisper model is required, as before.
        assert!(matches!(
            preflight_model(&config),
            Err(DictationEvent::ModelMissing { .. })
        ));
    }

    #[test]
    fn currency_amounts_get_their_space_back() {
        assert_eq!(
            space_before_currency("write off$300,000 in losses"),
            "write off $300,000 in losses"
        );
        assert_eq!(space_before_currency("costs $5 today"), "costs $5 today");
        assert_eq!(space_before_currency("price$ alone"), "price$ alone");
        assert_eq!(space_before_currency("$40 first"), "$40 first");
    }

    #[test]
    fn parakeet_v3_language_fit() {
        // Explicit language decides, regional suffixes included.
        assert!(parakeet_v3_fits_language(Some("en"), "zh-CN"));
        assert!(parakeet_v3_fits_language(Some("pt-BR"), "auto"));
        assert!(parakeet_v3_fits_language(Some("UK"), "en"));
        assert!(!parakeet_v3_fits_language(Some("zh"), "en"));
        assert!(!parakeet_v3_fits_language(Some("ja"), "en"));
        assert!(!parakeet_v3_fits_language(Some("ur"), "en"));
        // Auto-detect: a Chinese interface keeps Whisper.
        assert!(!parakeet_v3_fits_language(None, "zh-CN"));
        assert!(!parakeet_v3_fits_language(Some("auto"), "zh-CN"));
        assert!(!parakeet_v3_fits_language(None, "zh-TW"));
        assert!(parakeet_v3_fits_language(None, "pt-BR"));
        assert!(parakeet_v3_fits_language(None, "en"));
    }

    #[test]
    fn auto_dictation_uses_whisper_without_parakeet_installed() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        config.transcription.model_path = dir.path().join("models");
        config.transcription.sherpa_model_dir = dir.path().join("no-sherpa").display().to_string();
        config.dictation.backend = "auto".into();
        assert!(!auto_dictation_uses_parakeet(&config));
        assert_eq!(
            dictation_final_backend(&config),
            DictationFinalBackend::Whisper
        );
    }

    #[cfg(feature = "engine-sherpa")]
    #[test]
    fn auto_keeps_the_recognizer_exactly_when_it_resolves_to_parakeet() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        for (backend, wants) in [
            ("sherpa", true),
            ("whisper", false),
            ("apple-speech", false),
        ] {
            config.dictation.backend = backend.into();
            assert_eq!(dictation_setting_wants_sherpa(&config), wants, "{backend}");
        }
        // An installed Parakeet: the plugin under the install root, and model
        // files sized past the floor (sparse, so nothing is really written).
        config.transcription.model_path = dir.path().join("models");
        let plugin = crate::sherpa_plugin::candidate_paths(&config)
            .pop()
            .unwrap();
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(&plugin, b"").unwrap();
        let model = dir.path().join("parakeet-v3");
        std::fs::create_dir_all(&model).unwrap();
        for (name, min) in crate::sherpa_engine::MODEL_FILES {
            std::fs::File::create(model.join(name))
                .unwrap()
                .set_len(min)
                .unwrap();
        }
        config.transcription.sherpa_model_dir = model.display().to_string();
        config.transcription.language = Some("en".into());

        // "auto" must follow its own resolution, or a session that decoded
        // with Parakeet drops the recognizer and the next one reloads it.
        config.dictation.backend = "auto".into();
        let resolves_to_parakeet = auto_dictation_uses_parakeet(&config);
        assert_eq!(
            resolves_to_parakeet,
            cfg!(all(target_os = "macos", target_arch = "aarch64"))
        );
        assert_eq!(
            dictation_setting_wants_sherpa(&config),
            resolves_to_parakeet
        );

        // A language Parakeet v3 does not cover keeps Whisper, and lets go.
        config.transcription.language = Some("ja".into());
        assert!(!dictation_setting_wants_sherpa(&config));
    }

    #[test]
    fn sherpa_dictation_records_parakeet_v3_provenance() {
        let config = Config::default();
        assert_eq!(
            DictationFinalBackend::Sherpa.provenance(&config),
            (
                "sherpa:parakeet-v3".to_string(),
                Some("parakeet-v3".to_string())
            )
        );
        assert!(DictationFinalBackend::Sherpa.needs_utterance_samples());
    }

    #[test]
    fn model_preflight_checks_configured_parakeet_model() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        config.transcription.model_path = dir.path().join("models");
        config.transcription.parakeet_model = "tdt-600m".into();
        config.dictation.backend = "parakeet".into();

        assert_eq!(
            preflight_model(&config),
            Err(DictationEvent::ModelMissing {
                model: "tdt-600m".into(),
                expected_path: crate::parakeet::install_dir(&config, "tdt-600m")
                    .join(crate::parakeet::default_model_filename("tdt-600m"))
                    .display()
                    .to_string(),
                setup_command: "minutes setup --parakeet --parakeet-model tdt-600m".into(),
            })
        );
    }

    #[test]
    fn run_emits_model_missing_and_returns_before_capture() {
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        config.transcription.model_path = dir.path().join("models");
        config.dictation.model = "test-model".into();
        let mut events = Vec::new();

        let result = run(
            Arc::new(AtomicBool::new(false)),
            &config,
            |event| events.push(event),
            |_| panic!("missing-model preflight must not produce dictation results"),
        );

        assert!(result.is_ok());
        assert_eq!(
            events,
            vec![DictationEvent::ModelMissing {
                model: "test-model".into(),
                expected_path: config
                    .transcription
                    .model_path
                    .join("ggml-test-model.bin")
                    .display()
                    .to_string(),
                setup_command: "minutes setup --model test-model".into(),
            }]
        );
    }

    #[test]
    fn retained_apple_speech_dictation_resolves_to_sealed_whisper() {
        let mut config = Config::default();
        config.dictation.backend = "apple-speech".into();

        let backend = dictation_final_backend(&config);
        assert_eq!(backend, DictationFinalBackend::Whisper);
        let result =
            prepare_result("hello", 1.0, backend, &config, DictationTextMode::Unknown).unwrap();
        assert!(result.engine_id.starts_with("whisper:"));
        assert_eq!(
            result.engine_descriptor_version.as_deref(),
            Some(config.dictation.model.as_str())
        );
        #[cfg(not(target_os = "macos"))]
        assert!(!crate::pipeline::apple_speech_private_audio_transport_supported());
        // Dictation stays closed on its own switch, independent of whether the
        // signed transport is available to standalone live transcript.
        assert!(!crate::pipeline::apple_speech_dictation_selectable());
    }

    #[test]
    fn combine_results_joins_text_and_duration() {
        let mut config = Config::default();
        config.dictation.destination = "clipboard".into();
        let results = vec![
            DictationResult {
                raw_text: "first sentence.".into(),
                text: "first sentence.".into(),
                pre_command_text: None,
                commands_applied: Vec::new(),
                text_mode: DictationTextMode::Unknown,
                duration_secs: 1.25,
                destination: "clipboard".into(),
                file_path: None,
                daily_note_appended: false,
                clipboard_write: None,
                engine_id: "whisper:small".into(),
                engine_descriptor_version: Some("small".into()),
            },
            DictationResult {
                raw_text: "second sentence.".into(),
                text: "second sentence.".into(),
                pre_command_text: None,
                commands_applied: Vec::new(),
                text_mode: DictationTextMode::Unknown,
                duration_secs: 2.75,
                destination: "clipboard".into(),
                file_path: None,
                daily_note_appended: false,
                clipboard_write: None,
                engine_id: "whisper:small".into(),
                engine_descriptor_version: Some("small".into()),
            },
        ];

        let combined = combine_results(&results, &config).unwrap();
        assert_eq!(combined.text, "first sentence. second sentence.");
        assert!((combined.duration_secs - 4.0).abs() < f64::EPSILON);
        assert_eq!(combined.destination, "clipboard");
        assert!(combined.file_path.is_none());
    }

    #[test]
    fn accumulated_repairs_span_thinking_pauses_and_keep_original() {
        let mut config = Config::default();
        config.dictation.accumulate = true;
        config.dictation.destination = "clipboard".into();
        let raw = [
            "All right, let's try that again.",
            "I mean, um, well, let's try that again",
        ];
        let results: Vec<_> = raw
            .iter()
            .map(|text| {
                prepare_result(
                    text,
                    2.0,
                    DictationFinalBackend::Whisper,
                    &config,
                    DictationTextMode::EmailDocument,
                )
                .unwrap()
            })
            .collect();
        assert!(
            results[1].text.starts_with("I mean"),
            "repair markers survive thinking pauses"
        );
        let combined = combine_results(&results, &config).unwrap();
        assert_eq!(combined.text, "All right, let's try that again");
        assert_eq!(combined.raw_text, raw.join(" "));
        config.dictation.cleanup_engine = "none".into();
        let results: Vec<_> = raw
            .iter()
            .map(|text| {
                prepare_result(
                    text,
                    2.0,
                    DictationFinalBackend::Whisper,
                    &config,
                    DictationTextMode::EmailDocument,
                )
                .unwrap()
            })
            .collect();
        assert_eq!(
            combine_results(&results, &config).unwrap().text,
            raw.join(" ")
        );
    }

    #[test]
    fn contextual_repairs_preserve_saved_snippet_text() {
        let mut config = Config::default();
        config.dictation.accumulate = true;
        config.dictation.destination = "clipboard".into();
        config.dictation.voice_commands_enabled = true;
        let snippet = "Well, I mean, yeah, this wording is intentional.";
        config
            .dictation
            .voice_snippets
            .insert("greeting".into(), snippet.into());
        let result = prepare_result(
            "insert snippet greeting",
            2.0,
            DictationFinalBackend::Whisper,
            &config,
            DictationTextMode::EmailDocument,
        )
        .unwrap();
        let combined = combine_results(&[result], &config).unwrap();
        assert_eq!(combined.text, snippet);
        assert_eq!(combined.commands_applied[0].kind, "snippet");
    }

    #[test]
    fn combine_results_applies_and_records_explicit_voice_edits() {
        let mut config = Config::default();
        config.dictation.destination = "clipboard".into();
        let result = |raw: &str, text: &str| DictationResult {
            raw_text: raw.into(),
            text: text.into(),
            pre_command_text: None,
            commands_applied: Vec::new(),
            text_mode: DictationTextMode::Chat,
            duration_secs: 1.0,
            destination: "clipboard".into(),
            file_path: None,
            daily_note_appended: false,
            clipboard_write: None,
            engine_id: "whisper:small".into(),
            engine_descriptor_version: Some("small".into()),
        };
        let combined = combine_results(
            &[
                result("keep", "Keep"),
                result("remove", "Remove"),
                result("scratch that", "Scratch that"),
                result("new line", "New line"),
                result("continue", "Continue"),
            ],
            &config,
        )
        .unwrap();

        assert_eq!(combined.text, "Keep\nContinue");
        assert_eq!(combined.commands_applied.len(), 2);
        assert_eq!(
            combined.pre_command_text.as_deref(),
            Some("Keep Remove Scratch that New line Continue")
        );
    }

    #[test]
    fn irreversible_stdout_stream_keeps_voice_commands_literal() {
        let mut config = Config::default();
        config.dictation.destination = "stdout".into();
        let results = vec![
            DictationResult {
                raw_text: "keep".into(),
                text: "Keep".into(),
                pre_command_text: None,
                commands_applied: Vec::new(),
                text_mode: DictationTextMode::Chat,
                duration_secs: 1.0,
                destination: "stdout".into(),
                file_path: None,
                daily_note_appended: false,
                clipboard_write: None,
                engine_id: "whisper:small".into(),
                engine_descriptor_version: Some("small".into()),
            },
            DictationResult {
                raw_text: "scratch that".into(),
                text: "Scratch that".into(),
                pre_command_text: None,
                commands_applied: Vec::new(),
                text_mode: DictationTextMode::Chat,
                duration_secs: 1.0,
                destination: "stdout".into(),
                file_path: None,
                daily_note_appended: false,
                clipboard_write: None,
                engine_id: "whisper:small".into(),
                engine_descriptor_version: Some("small".into()),
            },
        ];

        let combined = combine_results(&results, &config).unwrap();
        assert_eq!(combined.text, "Keep Scratch that");
        assert!(combined.commands_applied.is_empty());
    }

    #[test]
    fn normalize_final_dictation_text_flattens_timestamped_backend_output() {
        let text = normalize_final_dictation_text("[0:00] hello\n[0:01] world").unwrap();
        assert_eq!(text, "hello world");
    }

    #[test]
    fn normalize_final_dictation_text_rejects_empty_timestamped_lines() {
        assert_eq!(normalize_final_dictation_text("[0:00] \n\n"), None);
    }

    #[test]
    fn finish_session_writes_one_daily_note_entry_for_combined_text() {
        let dir = TempDir::new().unwrap();
        let config = test_config(dir.path());
        let results = vec![
            DictationResult {
                raw_text: "first sentence.".into(),
                text: "first sentence.".into(),
                pre_command_text: None,
                commands_applied: Vec::new(),
                text_mode: DictationTextMode::Unknown,
                duration_secs: 1.0,
                destination: "daily_note".into(),
                file_path: None,
                daily_note_appended: false,
                clipboard_write: None,
                engine_id: "whisper:small".into(),
                engine_descriptor_version: Some("small".into()),
            },
            DictationResult {
                raw_text: "second sentence.".into(),
                text: "second sentence.".into(),
                pre_command_text: None,
                commands_applied: Vec::new(),
                text_mode: DictationTextMode::Unknown,
                duration_secs: 2.0,
                destination: "daily_note".into(),
                file_path: None,
                daily_note_appended: false,
                clipboard_write: None,
                engine_id: "whisper:small".into(),
                engine_descriptor_version: Some("small".into()),
            },
        ];

        let final_result = finish_session(&results, &config).unwrap();
        assert_eq!(final_result.text, "first sentence. second sentence.");
        assert!(final_result.file_path.is_none());

        let note_name = format!("{}.md", Local::now().format("%Y-%m-%d"));
        let note_path = config.daily_notes.path.join(note_name);
        let note = std::fs::read_to_string(note_path).unwrap();

        assert!(note.contains("- first sentence. second sentence."));
        assert!(!note.contains("- first sentence.\n"));
        assert!(!note.contains("- second sentence.\n"));
    }

    #[test]
    fn accumulate_insert_defers_delivery_to_flush_not_per_utterance() {
        // Regression: with accumulate on, a single-shot destination must receive
        // exactly one combined result from the flush, never a per-utterance emit
        // that (for destination = "insert") pasted into the focused field twice.
        let dir = TempDir::new().unwrap();
        let mut config = test_config(dir.path());
        config.dictation.accumulate = true;

        config.dictation.destination = "insert".into();
        let mut accumulated = Vec::new();
        let mut delivered = 0usize;
        {
            let mut on_result = |_result: DictationResult| delivered += 1;
            handle_utterance(
                "hello world",
                1.0,
                DictationFinalBackend::Whisper,
                &config,
                DictationTextMode::Unknown,
                &mut accumulated,
                &mut on_result,
            );
        }
        assert_eq!(
            delivered, 0,
            "accumulate + insert must not deliver per-utterance"
        );
        assert_eq!(
            accumulated.len(),
            1,
            "the utterance is still accumulated for the flush"
        );

        // stdout keeps its live per-utterance stream.
        config.dictation.destination = "stdout".into();
        let mut accumulated_stdout = Vec::new();
        let mut streamed = 0usize;
        {
            let mut on_result = |_result: DictationResult| streamed += 1;
            handle_utterance(
                "hello world",
                1.0,
                DictationFinalBackend::Whisper,
                &config,
                DictationTextMode::Unknown,
                &mut accumulated_stdout,
                &mut on_result,
            );
        }
        assert_eq!(streamed, 1, "stdout still streams per-utterance");
    }

    #[test]
    fn acquire_pid_guard_blocks_second_acquirer_until_dropped() {
        let _lock = crate::test_support::home_env_lock();
        let dir = TempDir::new().unwrap();
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", dir.path());
        std::env::set_var("USERPROFILE", dir.path());

        let guard = acquire_pid_guard().expect("first dictation guard should succeed");
        assert!(
            pid::pid_file_is_active(&pid::dictation_pid_path()),
            "dictation PID file must report active while guard is held"
        );

        let second = acquire_pid_guard();
        assert!(
            matches!(
                second,
                Err(MinutesError::Dictation(DictationError::AlreadyActive(_)))
            ),
            "second dictation acquirer must be rejected with AlreadyActive while guard is held"
        );

        drop(guard);
        assert!(
            !pid::pid_file_is_active(&pid::dictation_pid_path()),
            "dropping dictation PidGuard must release the PID file"
        );

        let third = acquire_pid_guard();
        assert!(
            third.is_ok(),
            "a new dictation session must succeed after the prior guard drops"
        );
        drop(third);

        if let Some(v) = prev_home {
            std::env::set_var("HOME", v);
        } else {
            std::env::remove_var("HOME");
        }
        if let Some(v) = prev_userprofile {
            std::env::set_var("USERPROFILE", v);
        } else {
            std::env::remove_var("USERPROFILE");
        }
    }

    #[test]
    fn transcribe_preflight_reports_missing_model_without_spawning() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.dictation.backend = "transcribe".into();
        config.transcription.model_path = tmp.path().to_path_buf();
        let err = preflight_model(&config).unwrap_err();
        if !cfg!(feature = "engine-transcribe") {
            assert!(matches!(
                err,
                DictationEvent::ModelMissing { setup_command, .. }
                    if setup_command.contains("engine-transcribe")
            ));
        } else if !crate::dictation_transcribe::transcribe_plugin_present() {
            assert!(matches!(
                err,
                DictationEvent::ModelMissing { setup_command, .. }
                    if setup_command.contains("minutes-transcribe-plugin")
            ));
        } else {
            assert!(matches!(
                err,
                DictationEvent::ModelMissing { setup_command, .. }
                    if setup_command == "minutes setup --transcribe-dictation"
            ));
        }
    }

    #[test]
    fn mid_utterance_recording_yield_suppresses_partial_paste() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = test_config(tmp.path());
        config.dictation.accumulate = true;
        let gate = cancellation::SessionDeliveryGate::new(None);
        let mut completeness = SessionCompleteness::new();
        let mut accumulated = vec![DictationResult {
            text: "utterance A".into(),
            raw_text: "utterance A".into(),
            pre_command_text: None,
            commands_applied: Vec::new(),
            text_mode: DictationTextMode::Unknown,
            duration_secs: 2.0,
            engine_id: "test".into(),
            engine_descriptor_version: None,
            destination: "clipboard".into(),
            file_path: None,
            daily_note_appended: false,
            clipboard_write: None,
        }];
        // Recording started while utterance B was active.
        completeness.record_outcome(&UtteranceOutcome::<()>::RecoverableFailure(
            "recording started mid-utterance".into(),
        ));
        let mut events = Vec::new();
        let mut results = Vec::new();
        flush_accumulated_results_gated(
            &config,
            &DictationRunOptions::default(),
            &gate,
            &completeness,
            &mut accumulated,
            &mut |e| events.push(e),
            &mut |r| results.push(r),
        );
        assert!(
            results.is_empty(),
            "must never paste incomplete utterance A"
        );
        assert!(events.iter().any(|e| matches!(e, DictationEvent::Error)));
    }

    #[test]
    fn auto_dictation_never_selects_transcribe_in_phase_1_5() {
        let mut config = Config::default();
        config.dictation.backend = "auto".into();
        assert_ne!(
            dictation_final_backend(&config),
            DictationFinalBackend::Transcribe
        );
    }

    #[test]
    fn failed_middle_utterance_blocks_combined_paste() {
        let mut config = Config::default();
        config.dictation.accumulate = true;
        config.dictation.destination = "clipboard".into();
        let options = DictationRunOptions::default();
        let gate = cancellation::SessionDeliveryGate::new(None);
        let mut completeness = SessionCompleteness::new();
        let mut acc = Vec::new();
        let mut events = Vec::new();
        let mut delivered = Vec::new();

        handle_utterance(
            "first sentence",
            1.0,
            DictationFinalBackend::Transcribe,
            &config,
            DictationTextMode::Unknown,
            &mut acc,
            &mut |r| delivered.push(r),
        );
        completeness.record_outcome(&UtteranceOutcome::<FinalizedDictation>::RecoverableFailure(
            "worker crashed mid-utterance".into(),
        ));
        handle_utterance(
            "third sentence",
            1.0,
            DictationFinalBackend::Transcribe,
            &config,
            DictationTextMode::Unknown,
            &mut acc,
            &mut |r| delivered.push(r),
        );

        flush_accumulated_results_gated(
            &config,
            &options,
            &gate,
            &completeness,
            &mut acc,
            &mut |e| events.push(e),
            &mut |r| delivered.push(r),
        );

        assert!(delivered.is_empty(), "must not paste incomplete A+C output");
        assert!(events.contains(&DictationEvent::Error));
        assert!(acc.is_empty());
    }

    #[test]
    fn prepare_result_preserves_verbatim_raw_text_before_currency_spacing() {
        let mut config = Config::default();
        config.dictation.cleanup_engine = "none".into();
        let result = prepare_result_with_resolved(
            "write off$300,000",
            1.5,
            DictationFinalBackend::Transcribe,
            Some("parakeet-unified-en-0.6b-q8_0"),
            &config,
            DictationTextMode::Unknown,
        )
        .unwrap();
        assert_eq!(result.raw_text, "write off$300,000");
        assert_eq!(result.text, "write off $300,000");
        assert_eq!(result.engine_id, "transcribe:parakeet-unified-en-0.6b-q8_0");
        assert_eq!(
            result.engine_descriptor_version.as_deref(),
            Some("parakeet-unified-en-0.6b-q8_0")
        );
    }
}
