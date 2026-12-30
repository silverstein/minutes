//! Decoupled one-click installer for streaming dictation GGUF models (RFC 0011).
//!
//! Installing a dictation model MUST NEVER mutate `transcription.engine` or
//! `transcription.transcribe_model` so meeting transcription stays completely
//! isolated (Astra P1-12).

use std::sync::atomic::{AtomicBool, Ordering};

use minutes_core::config::Config;
use tauri::Emitter;

const INSTALL_EVENT: &str = "dictation:transcribe-install-state";
const NVIDIA_ATTRIBUTION: &str =
    "Licensed by NVIDIA Corporation under the NVIDIA Open Model License";

static DICTATION_TRANSCRIBE_INSTALL_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

struct InstallFlightGuard;

impl Drop for InstallFlightGuard {
    fn drop(&mut self) {
        DICTATION_TRANSCRIBE_INSTALL_IN_PROGRESS.store(false, Ordering::Release);
    }
}

/// Update ONLY dictation settings when activating a newly installed
/// `transcribe` streaming dictation model. Leaves `transcription.engine` and
/// `transcription.transcribe_model` untouched (Astra P1-12).
pub(crate) fn apply_dictation_transcribe_activation(cfg: &mut Config, model_id: &str) {
    cfg.dictation.backend = "transcribe".to_string();
    cfg.dictation.transcribe_model = model_id.to_string();
    cfg.dictation.auto_engine_migrated = true;
}

#[tauri::command]
pub async fn cmd_install_dictation_transcribe_model(
    app: tauri::AppHandle,
    model_id: Option<String>,
    activate: Option<bool>,
) -> Result<serde_json::Value, String> {
    if !cfg!(feature = "engine-transcribe") {
        return Err(
            "This build of Minutes was compiled without transcribe.cpp support. Nothing was downloaded."
                .to_string(),
        );
    }

    if DICTATION_TRANSCRIBE_INSTALL_IN_PROGRESS.swap(true, Ordering::AcqRel) {
        return Err("A streaming dictation model download is already in progress.".to_string());
    }
    let _guard = InstallFlightGuard;

    let requested_id = model_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(minutes_core::transcribe_engine::DEFAULT_DICTATION_STREAM_MODEL_ID);

    let model = minutes_core::transcribe_engine::catalog_model_for_dictation(requested_id)
        .filter(|m| m.allow_streaming_dictation)
        .ok_or_else(|| format!("model '{requested_id}' is not eligible for streaming dictation"))?;

    let total_bytes = model.total_download_bytes();
    let _ = app.emit(
        INSTALL_EVENT,
        serde_json::json!({
            "state": "installing",
            "model_id": model.id,
            "display_name": model.display_name,
            "total_bytes": total_bytes,
            "attribution": NVIDIA_ATTRIBUTION,
        }),
    );

    let config = Config::load();
    let app_for_progress = app.clone();
    let model_id_for_progress = model.id;
    let display_name_for_progress = model.display_name;
    let install_result = tauri::async_runtime::spawn_blocking(move || {
        let mut last_emit = std::time::Instant::now();
        let mut last_done: u64 = 0;
        minutes_core::transcribe_engine::install_catalog_model_with_progress(
            &config,
            model,
            &mut |done, total| {
                let complete = total > 0 && done >= total;
                let bytes_step = done.saturating_sub(last_done) >= 2 * 1024 * 1024;
                let time_step = last_emit.elapsed() >= std::time::Duration::from_millis(200);
                if complete || last_done == 0 || bytes_step || time_step {
                    last_done = done;
                    last_emit = std::time::Instant::now();
                    let percent = done
                        .saturating_mul(100)
                        .checked_div(total)
                        .unwrap_or(0)
                        .min(100);
                    let _ = app_for_progress.emit(
                        INSTALL_EVENT,
                        serde_json::json!({
                            "state": "downloading",
                            "model_id": model_id_for_progress,
                            "display_name": display_name_for_progress,
                            "done_bytes": done,
                            "total_bytes": total,
                            "percent": percent,
                        }),
                    );
                }
            },
        )
    })
    .await
    .map_err(|e| format!("dictation model installer task failed: {e}"))?;

    let weights_path = match install_result {
        Ok(path) => path,
        Err(err) => {
            let _ = app.emit(
                INSTALL_EVENT,
                serde_json::json!({
                    "state": "error",
                    "model_id": model.id,
                    "display_name": model.display_name,
                    "error": err,
                }),
            );
            return Err(err);
        }
    };

    let plugin_present = minutes_core::dictation_transcribe::transcribe_plugin_present();
    let mut updated_cfg = Config::load();
    let mut activated = false;
    let ready = if plugin_present {
        let mut candidate = updated_cfg.clone();
        candidate.dictation.transcribe_model = model.id.to_string();
        minutes_core::dictation_transcribe::transcribe_dictation_ready(&candidate)
    } else {
        false
    };

    if activate.unwrap_or(false) && ready {
        apply_dictation_transcribe_activation(&mut updated_cfg, model.id);
        updated_cfg
            .save()
            .map_err(|e| format!("Model installed, but saving dictation settings failed: {e}"))?;
        activated = true;
    }

    let payload = serde_json::json!({
        "state": "installed",
        "model_id": model.id,
        "display_name": model.display_name,
        "license_id": model.license_id,
        "attribution": NVIDIA_ATTRIBUTION,
        "weights_path": weights_path.display().to_string(),
        "plugin_present": plugin_present,
        "ready": ready,
        "activated": activated,
    });
    let _ = app.emit(INSTALL_EVENT, payload.clone());
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictation_activation_never_mutates_meeting_transcription_settings() {
        let mut cfg = Config::default();
        cfg.transcription.engine = "whisper".to_string();
        cfg.transcription.transcribe_model = "parakeet-tdt-0.6b-v3-q8_0".to_string();
        cfg.dictation.backend = "auto".to_string();
        cfg.dictation.auto_engine_migrated = false;

        apply_dictation_transcribe_activation(
            &mut cfg,
            minutes_core::transcribe_engine::DEFAULT_DICTATION_STREAM_MODEL_ID,
        );

        assert_eq!(cfg.dictation.backend, "transcribe");
        assert_eq!(
            cfg.dictation.transcribe_model,
            minutes_core::transcribe_engine::DEFAULT_DICTATION_STREAM_MODEL_ID
        );
        assert!(cfg.dictation.auto_engine_migrated);
        // Meeting settings must remain strictly unchanged (Astra P1-12).
        assert_eq!(cfg.transcription.engine, "whisper");
        assert_eq!(
            cfg.transcription.transcribe_model,
            "parakeet-tdt-0.6b-v3-q8_0"
        );
    }
}
