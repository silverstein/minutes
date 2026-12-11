//! Desktop Voice Enrollment & Speaker Identity Studio commands.
//!
//! All speaker embedding extraction, quality gating, and voiceprint matching
//! delegate directly to `minutes_core::voice` so desktop and CLI share the
//! exact same local SQLite database (`~/.minutes/voices.db`), model scoping,
//! and conservative safety thresholds. Raw microphone clips are captured
//! strictly in RAM (never written to disk) and dropped immediately once the
//! embedding vector is extracted.

use crate::commands::AppState;
use futures_util::StreamExt;
use minutes_core::config::Config;
use minutes_core::diarize;
use minutes_core::voice::{
    self, TrustClass, VoiceConnection, VoiceEnrollmentSummary, VoiceError, VoiceQuality,
    VoiceSampleInput,
};
use serde::Serialize;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{Emitter, State};

const DEFAULT_ENROLL_SECONDS: u64 = 15;
const MIN_ENROLL_SECONDS: u64 = 8;
const MAX_ENROLL_SECONDS: u64 = 30;
const DEFAULT_TEST_SECONDS: u64 = 7;
const MIN_TEST_SECONDS: u64 = 5;
const MAX_TEST_SECONDS: u64 = 15;
const LEVEL_POLL_MS: u64 = 45;

struct ActiveVoiceCapture {
    stop_flag: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

static ACTIVE_CAPTURE: Mutex<Option<ActiveVoiceCapture>> = Mutex::new(None);
static DOWNLOADING_MODELS: AtomicBool = AtomicBool::new(false);

/// Best-effort cleanup of abandoned legacy `minutes-voice-studio-<pid>-<nonce>`
/// temp directories left behind by dead processes from earlier versions.
/// Never touches directories belonging to a live PID or containing unexpected files.
fn sweep_legacy_voice_studio_temp_dirs() {
    let temp_dir = std::env::temp_dir();
    let Ok(entries) = std::fs::read_dir(&temp_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Some(rest) = name_str.strip_prefix("minutes-voice-studio-") else {
            continue;
        };
        let Some((pid_str, nonce_str)) = rest.split_once('-') else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if nonce_str.is_empty() || !nonce_str.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if minutes_core::pid::is_process_alive(pid) {
            continue;
        }
        // Only remove confirmed legacy directories containing at most a regular `voice-sample.wav`.
        let dir_path = entry.path();
        let Ok(children) = std::fs::read_dir(&dir_path) else {
            continue;
        };
        let mut safe_to_remove = true;
        let mut wav_path = None;
        for child in children {
            let Ok(child) = child else {
                safe_to_remove = false;
                break;
            };
            let is_regular_sample = child.file_name() == "voice-sample.wav"
                && child.file_type().map(|ft| ft.is_file()).unwrap_or(false);
            if !is_regular_sample {
                safe_to_remove = false;
                break;
            }
            wav_path = Some(child.path());
        }
        if safe_to_remove {
            if let Some(wav) = wav_path {
                let _ = std::fs::remove_file(&wav);
            }
            let _ = std::fs::remove_dir(&dir_path);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceEnrollmentStatus {
    pub identity_name: Option<String>,
    pub self_slug: Option<String>,
    pub active_model_id: String,
    pub active_model_label: String,
    pub diarization_model: String,
    pub diarization_enabled: bool,
    pub voice_matching_enabled: bool,
    pub models_installed: bool,
    pub downloading_models: bool,
    pub match_threshold: f32,
    pub self_enrollment: Option<VoiceEnrollmentSummary>,
    pub mismatched_self_enrollment: Option<VoiceEnrollmentSummary>,
    pub mismatched_model_label: Option<String>,
    pub enrollments: Vec<VoiceEnrollmentSummary>,
    pub recording_busy: bool,
    pub capture_active: bool,
    pub input_device: Option<String>,
    pub mic_permission_blocked: bool,
    pub mic_permission_reason: Option<String>,
    pub mic_settings_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct MicStatusSnapshot {
    input_device: Option<String>,
    permission_blocked: bool,
    permission_reason: Option<String>,
    settings_url: Option<String>,
}

fn mic_privacy_settings_url() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        Some(
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
                .to_string(),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

fn probe_mic_status(config: &Config) -> MicStatusSnapshot {
    let preflight = minutes_core::capture::preflight_microphone_only();
    let input_device = minutes_core::capture::selected_input_device_name(config)
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    MicStatusSnapshot {
        input_device,
        permission_blocked: preflight.blocking_reason.is_some(),
        permission_reason: preflight.blocking_reason,
        settings_url: mic_privacy_settings_url(),
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceCaptureStarted {
    pub mode: String,
    pub duration_secs: u64,
    pub min_stop_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VoiceLevelEvent {
    mode: String,
    level: u32,
    elapsed_ms: u64,
    duration_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VoicePhaseEvent {
    mode: String,
    phase: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VoiceDownloadProgressEvent {
    file: String,
    file_index: usize,
    file_count: usize,
    downloaded_bytes: u64,
    total_bytes: u64,
    percent: u8,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VoiceTestMatchOutcome {
    accepted: bool,
    winner_name: Option<String>,
    winner_slug: Option<String>,
    similarity: Option<f32>,
    runner_up_similarity: Option<f32>,
    margin: Option<f32>,
    threshold: f32,
    reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VoiceCaptureCompleteEvent {
    ok: bool,
    mode: String,
    error: Option<String>,
    error_kind: Option<&'static str>,
    speech_seconds: Option<f64>,
    sample_count: Option<u32>,
    quality: Option<VoiceQuality>,
    test_match: Option<VoiceTestMatchOutcome>,
    status: VoiceEnrollmentStatus,
}

pub fn human_model_label(model_id: &str) -> String {
    match model_id {
        "pyannote_community-1_wespeaker_resnet34_v1" => "Community-1 (ResNet34)".to_string(),
        "wespeaker_en_voxceleb_CAM++_v0.3" => "Legacy (CAM++)".to_string(),
        "wespeaker_en_voxceleb_CAM++_LM_v0.3" => "Legacy (CAM++ LM)".to_string(),
        other if other.trim().is_empty() => "Unknown model".to_string(),
        other => other.to_string(),
    }
}

fn clamp_capture_duration(mode: &str, requested: Option<u64>) -> Result<(u64, u64), String> {
    match mode {
        "enroll" => {
            let secs = requested
                .unwrap_or(DEFAULT_ENROLL_SECONDS)
                .clamp(MIN_ENROLL_SECONDS, MAX_ENROLL_SECONDS);
            Ok((secs, MIN_ENROLL_SECONDS))
        }
        "test" => {
            let secs = requested
                .unwrap_or(DEFAULT_TEST_SECONDS)
                .clamp(MIN_TEST_SECONDS, MAX_TEST_SECONDS);
            Ok((secs, MIN_TEST_SECONDS))
        }
        other => Err(format!(
            "unsupported voice capture mode '{other}' (expected 'enroll' or 'test')"
        )),
    }
}

fn app_capture_busy(state: &AppState) -> bool {
    state.recording.load(Ordering::Relaxed)
        || state.starting.load(Ordering::Relaxed)
        || state.dictation_active.load(Ordering::Relaxed)
        || state.live_transcript_active.load(Ordering::Relaxed)
        || state.voice_active.load(Ordering::Relaxed)
}

pub fn is_capture_active() -> bool {
    studio_capture_active()
}

fn studio_capture_active() -> bool {
    ACTIVE_CAPTURE
        .lock()
        .map(|guard| guard.is_some())
        .unwrap_or(false)
}

fn build_status_from_conn(
    conn: &VoiceConnection,
    config: &Config,
    recording_busy: bool,
    capture_active: bool,
    mic: MicStatusSnapshot,
) -> Result<VoiceEnrollmentStatus, String> {
    voice::migrate_legacy_profiles(conn).map_err(|e| e.to_string())?;
    let enrollments = voice::list_voice_enrollments(conn).map_err(|e| e.to_string())?;
    let active_model_id = voice::model_version(config).to_string();
    let identity_name = config
        .identity
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);
    let self_slug = identity_name.as_deref().map(voice::person_slug);

    let self_enrollment = self_slug.as_deref().and_then(|slug| {
        enrollments
            .iter()
            .find(|item| item.person_slug == slug && item.model_id == active_model_id)
            .cloned()
    });
    let mismatched_self_enrollment = if self_enrollment.is_none() {
        self_slug.as_deref().and_then(|slug| {
            enrollments
                .iter()
                .find(|item| item.person_slug == slug && item.model_id != active_model_id)
                .cloned()
        })
    } else {
        None
    };
    let mismatched_model_label = mismatched_self_enrollment
        .as_ref()
        .map(|item| human_model_label(&item.model_id));

    Ok(VoiceEnrollmentStatus {
        identity_name,
        self_slug,
        active_model_label: human_model_label(&active_model_id),
        active_model_id,
        diarization_model: config.diarization.model.clone(),
        diarization_enabled: !config.diarization.engine.eq_ignore_ascii_case("none"),
        voice_matching_enabled: config.voice.enabled,
        models_installed: diarize::models_installed(config),
        downloading_models: DOWNLOADING_MODELS.load(Ordering::SeqCst),
        match_threshold: config.voice.match_threshold,
        self_enrollment,
        mismatched_self_enrollment,
        mismatched_model_label,
        enrollments,
        recording_busy,
        capture_active,
        input_device: mic.input_device,
        mic_permission_blocked: mic.permission_blocked,
        mic_permission_reason: mic.permission_reason,
        mic_settings_url: mic.settings_url,
    })
}

fn load_current_status(recording_busy: bool) -> Result<VoiceEnrollmentStatus, String> {
    let config = Config::load();
    let conn = voice::open_db().map_err(|e| e.to_string())?;
    let mic = probe_mic_status(&config);
    build_status_from_conn(&conn, &config, recording_busy, studio_capture_active(), mic)
}

#[tauri::command]
pub async fn cmd_get_voice_enrollment_status(
    state: State<'_, AppState>,
) -> Result<VoiceEnrollmentStatus, String> {
    let recording_busy = app_capture_busy(&state);
    tauri::async_runtime::spawn_blocking(move || load_current_status(recording_busy))
        .await
        .map_err(|e| format!("voice status task failed: {e}"))?
}

#[tauri::command]
pub async fn cmd_download_diarization_models(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<VoiceEnrollmentStatus, String> {
    if DOWNLOADING_MODELS
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Speaker identification models are already downloading.".to_string());
    }

    struct ResetDownload;
    impl Drop for ResetDownload {
        fn drop(&mut self) {
            DOWNLOADING_MODELS.store(false, Ordering::SeqCst);
        }
    }
    let _reset = ResetDownload;

    let config = Config::load();
    let model_info = diarize::diarization_model_for_config(&config);
    let emb_info = diarize::embedding_model_for_config(&config);
    let model_dir = config.diarization.model_path.clone();
    std::fs::create_dir_all(&model_dir)
        .map_err(|e| format!("could not create diarization model folder: {e}"))?;

    let downloads: [(&str, &str); 2] = [
        (
            model_info.segmentation_filename,
            model_info.segmentation_url,
        ),
        (emb_info.filename, emb_info.url),
    ];

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| format!("failed to initialize HTTP client: {e}"))?;

    for (idx, (filename, url)) in downloads.iter().enumerate() {
        let dest = model_dir.join(filename);
        if dest.is_file()
            && std::fs::metadata(&dest)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        {
            let size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            let _ = app.emit(
                "voice-enroll-download-progress",
                VoiceDownloadProgressEvent {
                    file: (*filename).to_string(),
                    file_index: idx + 1,
                    file_count: downloads.len(),
                    downloaded_bytes: size,
                    total_bytes: size,
                    percent: 100,
                },
            );
            continue;
        }

        let response = client
            .get(*url)
            .send()
            .await
            .map_err(|e| format!("could not download {filename}: {e}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "download of {filename} failed with HTTP {}",
                response.status()
            ));
        }
        let total = response.content_length().unwrap_or(0);
        let part_path = model_dir.join(format!("{filename}.part"));
        let mut file = std::fs::File::create(&part_path)
            .map_err(|e| format!("could not write {filename}: {e}"))?;

        let mut downloaded: u64 = 0;
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                let _ = std::fs::remove_file(&part_path);
                format!("network error while downloading {filename}: {e}")
            })?;
            file.write_all(&chunk).map_err(|e| {
                let _ = std::fs::remove_file(&part_path);
                format!("disk write error for {filename}: {e}")
            })?;
            downloaded += chunk.len() as u64;
            if last_emit.elapsed() >= Duration::from_millis(120) {
                last_emit = Instant::now();
                let percent = if total > 0 {
                    ((downloaded as f64 / total as f64) * 100.0).clamp(0.0, 99.0) as u8
                } else {
                    0
                };
                let _ = app.emit(
                    "voice-enroll-download-progress",
                    VoiceDownloadProgressEvent {
                        file: (*filename).to_string(),
                        file_index: idx + 1,
                        file_count: downloads.len(),
                        downloaded_bytes: downloaded,
                        total_bytes: total,
                        percent,
                    },
                );
            }
        }
        file.flush()
            .map_err(|e| format!("failed to flush {filename}: {e}"))?;
        drop(file);

        std::fs::rename(&part_path, &dest)
            .map_err(|e| format!("failed to finalize {filename}: {e}"))?;
        let _ = app.emit(
            "voice-enroll-download-progress",
            VoiceDownloadProgressEvent {
                file: (*filename).to_string(),
                file_index: idx + 1,
                file_count: downloads.len(),
                downloaded_bytes: downloaded,
                total_bytes: total.max(downloaded),
                percent: 100,
            },
        );
    }

    let recording_busy = app_capture_busy(&state);
    load_current_status(recording_busy)
}

#[tauri::command]
pub async fn cmd_start_voice_capture(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    mode: String,
    duration_secs: Option<u64>,
) -> Result<VoiceCaptureStarted, String> {
    let mode_norm = mode.trim().to_ascii_lowercase();
    let (duration_secs, min_stop_secs) = clamp_capture_duration(&mode_norm, duration_secs)?;

    if app_capture_busy(&state) {
        return Err(
            "Finish your active meeting recording or dictation before training your voice."
                .to_string(),
        );
    }

    let config = Config::load();
    let mic_preflight = minutes_core::capture::preflight_microphone_only();
    if let Some(reason) = mic_preflight.blocking_reason {
        return Err(reason);
    }
    if !diarize::models_installed(&config) {
        return Err(
            "Download the speaker identification models first before recording a voice sample."
                .to_string(),
        );
    }

    let identity_name = config
        .identity
        .name
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string);
    if mode_norm == "enroll" && identity_name.is_none() {
        return Err(
            "Enter your name first so Minutes knows who this voice belongs to.".to_string(),
        );
    }
    if mode_norm == "test" {
        let model_id = voice::model_version(&config);
        let conn = voice::open_db().map_err(|e| e.to_string())?;
        voice::migrate_legacy_profiles(&conn).map_err(|e| e.to_string())?;
        let profiles = voice::list_active_profiles(&conn, model_id).map_err(|e| e.to_string())?;
        if profiles.is_empty() {
            return Err(format!(
                "No voiceprint is enrolled for {} yet. Train your voice first.",
                human_model_label(model_id)
            ));
        }
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    {
        let mut slot = ACTIVE_CAPTURE
            .lock()
            .map_err(|_| "voice studio state lock poisoned".to_string())?;
        if slot.is_some() {
            return Err("A voice capture is already in progress.".to_string());
        }
        *slot = Some(ActiveVoiceCapture {
            stop_flag: Arc::clone(&stop_flag),
            cancelled: Arc::clone(&cancelled),
        });
    }

    let app_for_worker = app.clone();
    let mode_for_worker = mode_norm.clone();
    let stop_for_worker = Arc::clone(&stop_flag);
    let cancel_for_worker = Arc::clone(&cancelled);
    let recording_flag_ref = Arc::clone(&state.recording);

    std::thread::spawn(move || {
        struct ReleaseCaptureSlot;
        impl Drop for ReleaseCaptureSlot {
            fn drop(&mut self) {
                if let Ok(mut slot) = ACTIVE_CAPTURE.lock() {
                    *slot = None;
                }
            }
        }
        let _release = ReleaseCaptureSlot;
        sweep_legacy_voice_studio_temp_dirs();

        // Background ticker: enforces max duration and streams live mic level (0..100).
        let ticker_stop = Arc::clone(&stop_for_worker);
        let ticker_app = app_for_worker.clone();
        let ticker_mode = mode_for_worker.clone();
        let duration_ms = duration_secs * 1000;
        let ticker_done = Arc::new(AtomicBool::new(false));
        let ticker_done_flag = Arc::clone(&ticker_done);
        let ticker = std::thread::spawn(move || {
            let started = Instant::now();
            while !ticker_done_flag.load(Ordering::Relaxed) {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let level = minutes_core::capture::audio_level();
                let _ = ticker_app.emit(
                    "voice-enroll-level",
                    VoiceLevelEvent {
                        mode: ticker_mode.clone(),
                        level,
                        elapsed_ms: elapsed_ms.min(duration_ms),
                        duration_ms,
                    },
                );
                if elapsed_ms >= duration_ms {
                    ticker_stop.store(true, Ordering::Relaxed);
                    break;
                }
                std::thread::sleep(Duration::from_millis(LEVEL_POLL_MS));
            }
        });

        // Capture directly in memory so a crash/force-quit leaves zero raw audio
        // on disk and ~/.minutes/live-transcript.jsonl is never touched or truncated.
        let record_result = minutes_core::capture::record_ephemeral_mic_16khz(
            Arc::clone(&stop_for_worker),
            &config,
            duration_secs,
        );
        ticker_done.store(true, Ordering::Relaxed);
        let _ = ticker.join();

        if cancel_for_worker.load(Ordering::Relaxed) {
            let _ = app_for_worker.emit("voice-enroll-cancelled", &mode_for_worker);
            return;
        }

        let samples = match record_result {
            Ok(samples) => samples,
            Err(err) => {
                let status = load_current_status(recording_flag_ref.load(Ordering::Relaxed))
                    .unwrap_or_else(|_| empty_fallback_status(&config));
                let _ = app_for_worker.emit(
                    "voice-enroll-complete",
                    VoiceCaptureCompleteEvent {
                        ok: false,
                        mode: mode_for_worker,
                        error: Some(format!("Microphone capture failed: {err}")),
                        error_kind: Some("system"),
                        speech_seconds: None,
                        sample_count: None,
                        quality: None,
                        test_match: None,
                        status,
                    },
                );
                return;
            }
        };

        let _ = app_for_worker.emit(
            "voice-enroll-phase",
            VoicePhaseEvent {
                mode: mode_for_worker.clone(),
                phase: "analyzing",
            },
        );

        let solo = match voice::embed_solo_samples(&samples, &config) {
            Ok(solo) => solo,
            Err(VoiceError::LowQuality { reason }) => {
                let _ = minutes_core::logging::append_log(&serde_json::json!({
                    "ts": chrono::Local::now().to_rfc3339(),
                    "level": "warn",
                    "step": "voice_enroll_rejected",
                    "file": "",
                    "message": reason,
                    "extra": {
                        "mode": mode_for_worker,
                        "model_id": voice::model_version(&config),
                        "diarization_model": config.diarization.model,
                    },
                }));
                let status = load_current_status(recording_flag_ref.load(Ordering::Relaxed))
                    .unwrap_or_else(|_| empty_fallback_status(&config));
                let _ = app_for_worker.emit(
                    "voice-enroll-complete",
                    VoiceCaptureCompleteEvent {
                        ok: false,
                        mode: mode_for_worker,
                        error: Some(reason),
                        error_kind: Some("low_quality"),
                        speech_seconds: None,
                        sample_count: None,
                        quality: None,
                        test_match: None,
                        status,
                    },
                );
                return;
            }
            Err(err) => {
                let err_msg = err.to_string();
                let _ = minutes_core::logging::append_log(&serde_json::json!({
                    "ts": chrono::Local::now().to_rfc3339(),
                    "level": "error",
                    "step": "voice_enroll_failed",
                    "file": "",
                    "message": err_msg,
                    "extra": {
                        "mode": mode_for_worker,
                        "model_id": voice::model_version(&config),
                        "diarization_model": config.diarization.model,
                    },
                }));
                let status = load_current_status(recording_flag_ref.load(Ordering::Relaxed))
                    .unwrap_or_else(|_| empty_fallback_status(&config));
                let _ = app_for_worker.emit(
                    "voice-enroll-complete",
                    VoiceCaptureCompleteEvent {
                        ok: false,
                        mode: mode_for_worker,
                        error: Some(err_msg),
                        error_kind: Some("system"),
                        speech_seconds: None,
                        sample_count: None,
                        quality: None,
                        test_match: None,
                        status,
                    },
                );
                return;
            }
        };

        // Drop raw in-memory samples immediately once the embedding is extracted.
        drop(samples);

        let outcome = if mode_for_worker == "enroll" {
            finalize_enrollment(&config, identity_name.as_deref().unwrap_or_default(), solo)
        } else {
            finalize_voice_test(&config, solo)
        };

        // Release capture slot BEFORE reading refreshed status so capture_active is false.
        if let Ok(mut slot) = ACTIVE_CAPTURE.lock() {
            *slot = None;
        }

        let status = load_current_status(recording_flag_ref.load(Ordering::Relaxed))
            .unwrap_or_else(|_| empty_fallback_status(&config));

        match outcome {
            Ok((speech_seconds, sample_count, quality, test_match)) => {
                let _ = app_for_worker.emit(
                    "voice-enroll-complete",
                    VoiceCaptureCompleteEvent {
                        ok: true,
                        mode: mode_for_worker,
                        error: None,
                        error_kind: None,
                        speech_seconds: Some(speech_seconds),
                        sample_count,
                        quality: Some(quality),
                        test_match,
                        status,
                    },
                );
            }
            Err(err) => {
                let _ = app_for_worker.emit(
                    "voice-enroll-complete",
                    VoiceCaptureCompleteEvent {
                        ok: false,
                        mode: mode_for_worker,
                        error: Some(err),
                        error_kind: Some("system"),
                        speech_seconds: None,
                        sample_count: None,
                        quality: None,
                        test_match: None,
                        status,
                    },
                );
            }
        }
    });

    Ok(VoiceCaptureStarted {
        mode: mode_norm,
        duration_secs,
        min_stop_secs,
    })
}

fn finalize_enrollment(
    config: &Config,
    identity_name: &str,
    solo: voice::SoloEmbedding,
) -> Result<
    (
        f64,
        Option<u32>,
        VoiceQuality,
        Option<VoiceTestMatchOutcome>,
    ),
    String,
> {
    let slug = voice::person_slug(identity_name);
    let quality = solo.quality.clone();
    let speech_seconds = solo.speech_seconds;
    let model_id = solo.model_id.clone();
    let quality_json = serde_json::to_string(&quality).map_err(|e| e.to_string())?;
    let conn = voice::open_db().map_err(|e| e.to_string())?;
    voice::migrate_legacy_profiles(&conn).map_err(|e| e.to_string())?;
    voice::insert_voice_sample(
        &conn,
        &VoiceSampleInput {
            person_slug: slug.clone(),
            name: identity_name.to_string(),
            embedding: solo.embedding,
            model_id: model_id.clone(),
            trust_class: TrustClass::Manual,
            meeting_path: None,
            sidecar_speaker: None,
            capture_source: Some("desktop-voice-studio".to_string()),
            speech_seconds,
            segment_count: solo.segment_count,
            quality_json: Some(quality_json),
            similarity: None,
            top2_margin: None,
            threshold_version: None,
            sensitivity: "normal".to_string(),
            created_at: None,
        },
    )
    .map_err(|e| e.to_string())?;

    let sample_count = voice::list_voice_enrollments(&conn)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|summary| summary.person_slug == slug && summary.model_id == model_id)
        .map(|summary| summary.sample_count);

    let _ = config;
    Ok((speech_seconds, sample_count, quality, None))
}

fn finalize_voice_test(
    config: &Config,
    probe: voice::SoloEmbedding,
) -> Result<
    (
        f64,
        Option<u32>,
        VoiceQuality,
        Option<VoiceTestMatchOutcome>,
    ),
    String,
> {
    let conn = voice::open_db().map_err(|e| e.to_string())?;
    voice::migrate_legacy_profiles(&conn).map_err(|e| e.to_string())?;
    let profiles =
        voice::list_active_profiles(&conn, &probe.model_id).map_err(|e| e.to_string())?;
    let evidence = voice::match_active_profiles(
        &probe.embedding,
        &probe.model_id,
        &profiles,
        config.voice.match_threshold,
    );
    Ok((
        probe.speech_seconds,
        None,
        probe.quality,
        Some(VoiceTestMatchOutcome {
            accepted: evidence.accepted,
            winner_name: evidence.winner_name,
            winner_slug: evidence.winner_slug,
            similarity: evidence.similarity,
            runner_up_similarity: evidence.runner_up_similarity,
            margin: evidence.margin,
            threshold: evidence.threshold,
            reason: evidence.reason,
        }),
    ))
}

fn empty_fallback_status(config: &Config) -> VoiceEnrollmentStatus {
    let active_model_id = voice::model_version(config).to_string();
    VoiceEnrollmentStatus {
        identity_name: config.identity.name.clone(),
        self_slug: config.identity.name.as_deref().map(voice::person_slug),
        active_model_label: human_model_label(&active_model_id),
        active_model_id,
        diarization_model: config.diarization.model.clone(),
        diarization_enabled: !config.diarization.engine.eq_ignore_ascii_case("none"),
        voice_matching_enabled: config.voice.enabled,
        models_installed: diarize::models_installed(config),
        downloading_models: DOWNLOADING_MODELS.load(Ordering::SeqCst),
        match_threshold: config.voice.match_threshold,
        self_enrollment: None,
        mismatched_self_enrollment: None,
        mismatched_model_label: None,
        enrollments: Vec::new(),
        recording_busy: false,
        capture_active: false,
        input_device: None,
        mic_permission_blocked: false,
        mic_permission_reason: None,
        mic_settings_url: mic_privacy_settings_url(),
    }
}

#[tauri::command]
pub fn cmd_stop_voice_capture() -> Result<(), String> {
    let slot = ACTIVE_CAPTURE
        .lock()
        .map_err(|_| "voice studio state lock poisoned".to_string())?;
    if let Some(active) = slot.as_ref() {
        active.stop_flag.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[tauri::command]
pub fn cmd_cancel_voice_capture() -> Result<(), String> {
    let slot = ACTIVE_CAPTURE
        .lock()
        .map_err(|_| "voice studio state lock poisoned".to_string())?;
    if let Some(active) = slot.as_ref() {
        active.cancelled.store(true, Ordering::Relaxed);
        active.stop_flag.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[tauri::command]
pub async fn cmd_remove_voice_profile(
    state: State<'_, AppState>,
    slug: String,
) -> Result<VoiceEnrollmentStatus, String> {
    let normalized = slug.trim().to_string();
    if normalized.is_empty() {
        return Err("Voice profile slug is required.".to_string());
    }
    let recording_busy = app_capture_busy(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let conn = voice::open_db().map_err(|e| e.to_string())?;
        voice::migrate_legacy_profiles(&conn).map_err(|e| e.to_string())?;
        voice::revoke_voice_person(&conn, &normalized).map_err(|e| e.to_string())?;
        let config = Config::load();
        let mic = probe_mic_status(&config);
        build_status_from_conn(&conn, &config, recording_busy, studio_capture_active(), mic)
    })
    .await
    .map_err(|e| format!("voice removal task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input(slug: &str, name: &str, model_id: &str) -> VoiceSampleInput {
        VoiceSampleInput {
            person_slug: slug.to_string(),
            name: name.to_string(),
            embedding: vec![1.0, 0.0, 0.0, 0.0],
            model_id: model_id.to_string(),
            trust_class: TrustClass::Manual,
            meeting_path: None,
            sidecar_speaker: None,
            capture_source: Some("desktop-voice-studio".to_string()),
            speech_seconds: 11.4,
            segment_count: 5,
            quality_json: None,
            similarity: None,
            top2_margin: None,
            threshold_version: None,
            sensitivity: "normal".to_string(),
            created_at: None,
        }
    }

    #[test]
    fn model_label_maps_known_and_unknown_ids() {
        assert_eq!(
            human_model_label("pyannote_community-1_wespeaker_resnet34_v1"),
            "Community-1 (ResNet34)"
        );
        assert_eq!(
            human_model_label("wespeaker_en_voxceleb_CAM++_v0.3"),
            "Legacy (CAM++)"
        );
        assert_eq!(human_model_label("custom-embed-v2"), "custom-embed-v2");
    }

    #[test]
    fn clamp_capture_duration_enforces_mode_bounds() {
        assert_eq!(clamp_capture_duration("enroll", None).unwrap(), (15, 8));
        assert_eq!(clamp_capture_duration("enroll", Some(2)).unwrap(), (8, 8));
        assert_eq!(clamp_capture_duration("enroll", Some(99)).unwrap(), (30, 8));
        assert_eq!(clamp_capture_duration("test", None).unwrap(), (7, 5));
        assert_eq!(clamp_capture_duration("test", Some(1)).unwrap(), (5, 5));
        assert!(clamp_capture_duration("bogus", None).is_err());
    }

    #[test]
    fn status_detects_active_and_mismatched_self_enrollment() {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = voice::open_db_at(&dir.path().join("voices.db")).expect("db");
        voice::insert_voice_sample(
            &conn,
            &sample_input(
                "mat-silverstein",
                "Mat Silverstein",
                "wespeaker_en_voxceleb_CAM++_v0.3",
            ),
        )
        .expect("insert legacy sample");

        // When config is on legacy, self_enrollment matches and mismatch is None.
        let mut cfg = Config::default();
        cfg.identity.name = Some("Mat Silverstein".into());
        cfg.diarization.model = diarize::DIARIZATION_MODEL_LEGACY.into();
        let legacy_status =
            build_status_from_conn(&conn, &cfg, false, false, MicStatusSnapshot::default())
                .expect("status");
        assert!(legacy_status.self_enrollment.is_some());
        assert!(legacy_status.mismatched_self_enrollment.is_none());

        // When config switches to community-1, mismatch is surfaced cleanly!
        cfg.diarization.model = diarize::DIARIZATION_MODEL_COMMUNITY_1.into();
        let community_status =
            build_status_from_conn(&conn, &cfg, false, false, MicStatusSnapshot::default())
                .expect("status");
        assert!(community_status.self_enrollment.is_none());
        assert!(community_status.mismatched_self_enrollment.is_some());
        assert_eq!(
            community_status.mismatched_model_label.as_deref(),
            Some("Legacy (CAM++)")
        );
    }

    #[test]
    fn revoke_clears_self_enrollment_from_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = voice::open_db_at(&dir.path().join("voices.db")).expect("db");
        voice::insert_voice_sample(
            &conn,
            &sample_input(
                "mat-silverstein",
                "Mat Silverstein",
                "wespeaker_en_voxceleb_CAM++_v0.3",
            ),
        )
        .expect("insert");
        voice::revoke_voice_person(&conn, "mat-silverstein").expect("revoke");

        let mut cfg = Config::default();
        cfg.identity.name = Some("Mat Silverstein".into());
        let status =
            build_status_from_conn(&conn, &cfg, false, false, MicStatusSnapshot::default())
                .expect("status");
        assert!(status.self_enrollment.is_none());
        assert!(status.enrollments.is_empty());
    }

    #[test]
    fn status_propagates_mic_device_and_permission_preflight() {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = voice::open_db_at(&dir.path().join("voices.db")).expect("db");
        let cfg = Config::default();
        let mic = MicStatusSnapshot {
            input_device: Some("MacBook Pro Microphone".to_string()),
            permission_blocked: true,
            permission_reason: Some("Microphone access is turned off.".to_string()),
            settings_url: Some("x-apple.systempreferences:privacy".to_string()),
        };
        let status = build_status_from_conn(&conn, &cfg, false, false, mic).expect("status");
        assert_eq!(
            status.input_device.as_deref(),
            Some("MacBook Pro Microphone")
        );
        assert!(status.mic_permission_blocked);
        assert_eq!(
            status.mic_permission_reason.as_deref(),
            Some("Microphone access is turned off.")
        );
        assert_eq!(
            status.mic_settings_url.as_deref(),
            Some("x-apple.systempreferences:privacy")
        );
    }
}
