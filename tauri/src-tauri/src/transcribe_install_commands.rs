//! One-click install of curated `transcribe.cpp` GGUF models from the desktop app.
//!
//! Mirrors `parakeet_install_commands.rs`: downloads the pinned catalog weights
//! and license file into immutable content-addressed storage with byte-bounded
//! SHA-256 verification ([`minutes_core::transcribe_engine::install_catalog_model_with_progress`]),
//! and activates `engine = "transcribe"` once `transcribe_selectable` succeeds.
use minutes_core::config::Config;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct InstallProgress {
    /// "idle", "downloading", "done" or "error".
    phase: &'static str,
    done: u64,
    total: u64,
    error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscribeInstallStatus {
    in_build: bool,
    plugin_present: bool,
    model_installed: bool,
    offered: bool,
    model_id: String,
    model_display_name: String,
    license_id: String,
    download_bytes: u64,
    phase: &'static str,
    done: u64,
    total: u64,
    error: Option<String>,
}

static INSTALLING: AtomicBool = AtomicBool::new(false);
static PROGRESS: Mutex<InstallProgress> = Mutex::new(InstallProgress {
    phase: "idle",
    done: 0,
    total: 0,
    error: None,
});

fn set_progress(update: impl FnOnce(&mut InstallProgress)) {
    if let Ok(mut progress) = PROGRESS.lock() {
        update(&mut progress);
    }
}

fn target_model(config: &Config) -> &'static minutes_core::transcribe_engine::CatalogModel {
    minutes_core::transcribe_engine::configured_catalog_model(config)
        .unwrap_or(&minutes_core::transcribe_engine::CATALOG[0])
}

#[tauri::command]
pub fn cmd_transcribe_install_status() -> TranscribeInstallStatus {
    let config = Config::load();
    let model = target_model(&config);
    let in_build = cfg!(feature = "engine-transcribe");
    let plugin_present = minutes_core::transcribe::transcribe_plugin_present();
    let model_installed = minutes_core::transcribe_engine::model_installed_fast(&config, model);
    let installing = INSTALLING.load(Ordering::SeqCst);
    let offered = installing || minutes_core::transcribe::transcribe_install_offered(&config);
    let progress = PROGRESS.lock().map(|p| p.clone()).unwrap_or_default();
    TranscribeInstallStatus {
        in_build,
        plugin_present,
        model_installed,
        offered,
        model_id: model.id.to_string(),
        model_display_name: model.display_name.to_string(),
        license_id: model.license_id.to_string(),
        download_bytes: model.weights.bytes + model.license_file.bytes,
        phase: progress.phase,
        done: progress.done,
        total: progress.total,
        error: progress.error,
    }
}

/// Start the GGUF download in the background; poll [`cmd_transcribe_install_status`].
#[tauri::command]
pub fn cmd_install_transcribe() -> Result<(), String> {
    if !cfg!(feature = "engine-transcribe") {
        return Err("This build of Minutes was compiled without `engine-transcribe`.".into());
    }
    if !minutes_core::transcribe::transcribe_plugin_present() {
        return Err(
            "The transcribe.cpp plugin library is not installed beside this app yet.".into(),
        );
    }
    if INSTALLING.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    set_progress(|p| {
        *p = InstallProgress {
            phase: "downloading",
            ..InstallProgress::default()
        }
    });
    std::thread::spawn(|| {
        let result = install();
        log_result(&result);
        set_progress(|p| match result {
            Ok(()) => {
                p.phase = "done";
                p.error = None;
            }
            Err(error) => {
                p.phase = "error";
                p.error = Some(error);
            }
        });
        INSTALLING.store(false, Ordering::SeqCst);
    });
    Ok(())
}

fn install() -> Result<(), String> {
    let config = Config::load();
    let model = target_model(&config);
    minutes_core::transcribe_engine::install_catalog_model_with_progress(
        &config,
        model,
        &mut |done, total| {
            set_progress(|p| {
                p.done = done;
                p.total = total;
            });
        },
    )?;

    let mut config = Config::load();
    config.transcription.transcribe_model = model.id.to_string();
    if minutes_core::transcribe::transcribe_selectable(&config) {
        config.transcription.engine = "transcribe".into();
        config.save().map_err(|e| {
            format!(
                "{} is installed, but switching transcription.engine failed: {e}",
                model.display_name
            )
        })?;
    }
    Ok(())
}

fn log_result(result: &Result<(), String>) {
    minutes_core::logging::append_log(&serde_json::json!({
        "ts": chrono::Local::now().to_rfc3339(),
        "level": if result.is_ok() { "info" } else { "warn" },
        "step": "transcribe_install",
        "file": "",
        "extra": { "error": result.as_ref().err() },
    }))
    .ok();
}
