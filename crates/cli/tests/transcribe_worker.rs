//! End-to-end integration tests for the supervised `transcribe.cpp` worker
//! spawned from the real `minutes` CLI binary (RFC 0010 Section 4.3).
//!
//! Deterministic tests (always executed in CI when `engine-transcribe` is built):
//! - `worker_enforces_deadline_when_child_stops_reading_stdin` (Astra P1 #7)
//! - `worker_preserves_structured_startup_error_on_bad_plugin_digest` (Astra P2 #23)
//! - `cli_health_reports_attention_honestly_when_plugin_missing` (Astra P1 #11/#12)
//!
//! Live native model tests (run when `MINUTES_TEST_TRANSCRIBE_PLUGIN`,
//! `MINUTES_TEST_PARAKEET_GGUF`, and `MINUTES_TEST_WAV` are supplied):
//! - `supervised_worker_probe_and_real_decode`
//! - `cli_health_and_transcribe_json_end_to_end_with_transcribe_engine`

#![cfg(feature = "engine-transcribe")]

use std::path::PathBuf;
use std::time::Duration;

use minutes_core::transcribe_engine::{catalog_model, DEFAULT_TRANSCRIBE_MODEL_ID};
use minutes_core::transcribe_plugin::{PluginModelLoadRequest, PluginRunOptions};
use minutes_core::transcribe_worker::{
    AudioTrustBoundary, SupervisedTranscribeWorker, TranscribeWorkerError, WorkerSpawnConfig,
};

fn minutes_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_minutes"))
}

/// Prove that a child process that never reads stdin cannot hang the supervisor
/// on a large (>1 MiB) PCM write, and is killed and reaped within the hard
/// deadline (Astra P1 #7).
#[test]
fn worker_enforces_deadline_when_child_stops_reading_stdin() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let fake_plugin = tmp.path().join("fake_plugin.bin");
    std::fs::write(&fake_plugin, b"placeholder").unwrap();

    // Cross-platform sleeper executable that ignores stdin.
    #[cfg(unix)]
    let sleeper = {
        let p = PathBuf::from("/bin/sleep");
        if !p.exists() {
            PathBuf::from("/usr/bin/sleep")
        } else {
            p
        }
    };
    #[cfg(windows)]
    let sleeper = {
        // On Windows, `timeout.exe` or `ping.exe` ignores stdin; skip only if unavailable.
        let p = PathBuf::from(r"C:\Windows\System32\ping.exe");
        if !p.exists() {
            return;
        }
        p
    };

    // Spawn the sleeper directly as the worker executable? Note: `sleep` with
    // no args exits immediately, so use a tiny script on Unix that sleeps 30 s.
    #[cfg(unix)]
    let exec_path = {
        use std::os::unix::fs::PermissionsExt;
        let script = tmp.path().join("stall_worker.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nexec {} 30\n", sleeper.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    };
    #[cfg(windows)]
    let exec_path = {
        let bat = tmp.path().join("stall_worker.cmd");
        std::fs::write(
            &bat,
            format!(
                "@echo off\r\n\"{}\" -n 30 127.0.0.1 >NUL\r\n",
                sleeper.display()
            ),
        )
        .unwrap();
        bat
    };

    let cfg = WorkerSpawnConfig {
        executable: exec_path,
        plugin_path: fake_plugin,
        plugin_sha256: None,
        allowed_backends: "cpu".into(),
        trust_boundary: AudioTrustBoundary::Standard,
    };

    let mut worker = SupervisedTranscribeWorker::spawn(&cfg).expect("spawn stalling child");
    // 500,000 f32 samples = 2,000,000 bytes, far exceeding OS pipe buffer (~64 KiB)
    // so a synchronous write would deadlock indefinitely without a writer thread.
    let big_pcm = vec![0.0f32; 500_000];
    let started = std::time::Instant::now();
    let err = worker
        .run_pcm(
            1,
            &big_pcm,
            PluginRunOptions::default(),
            Duration::from_millis(600),
        )
        .expect_err("stalling worker must time out");
    let elapsed = started.elapsed();

    assert!(
        matches!(err, TranscribeWorkerError::TimedOut(_)),
        "expected TimedOut, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "deadline kill/reap took too long: {elapsed:?}"
    );
}

/// Prove that a worker startup failure (e.g., plugin SHA-256 mismatch) returns
/// a structured diagnostic error rather than a generic EOF crash (Astra P2 #23).
#[test]
fn worker_preserves_structured_startup_error_on_bad_plugin_digest() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let fake_plugin = tmp.path().join("fake_plugin.bin");
    std::fs::write(&fake_plugin, b"not-a-matching-plugin").unwrap();

    let cfg = WorkerSpawnConfig {
        executable: minutes_bin(),
        plugin_path: fake_plugin,
        plugin_sha256: Some("0".repeat(64)),
        allowed_backends: "cpu".into(),
        trust_boundary: AudioTrustBoundary::Standard,
    };

    let mut worker = SupervisedTranscribeWorker::spawn(&cfg).expect("spawn worker");
    let err = worker
        .probe(Duration::from_secs(10))
        .expect_err("mismatched SHA-256 must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("SHA-256 mismatch"),
        "expected preserved SHA-256 diagnostic, got: {msg}"
    );
}

/// Prove that `minutes health --json` truthfully reports attention and fallback
/// readiness when `engine = "transcribe"` is configured without a plugin, using
/// properly serialized TOML so Windows paths never break escaping (Astra P2 #22).
#[test]
fn cli_health_reports_attention_honestly_when_plugin_missing() {
    let tmp_home = tempfile::tempdir().expect("temp home");
    let cfg_path = tmp_home.path().join("config.toml");
    let models_dir = tmp_home.path().join("models");
    std::fs::create_dir_all(&models_dir).unwrap();

    let mut cfg = minutes_core::Config::default();
    cfg.transcription.engine = "transcribe".into();
    cfg.transcription.transcribe_model = DEFAULT_TRANSCRIBE_MODEL_ID.into();
    cfg.transcription.transcribe_backend = "cpu".into();
    cfg.transcription.model_path = models_dir;
    cfg.save_to(&cfg_path).expect("serialize Config to TOML");

    let out = std::process::Command::new(minutes_bin())
        .args(["health", "--json"])
        .env("HOME", tmp_home.path())
        .env("USERPROFILE", tmp_home.path())
        .env("MINUTES_CONFIG_PATH", &cfg_path)
        .env_remove("MINUTES_TRANSCRIBE_PLUGIN")
        .env_remove("MINUTES_TRANSCRIBE_PLUGIN_SHA256")
        .env_remove("MINUTES_TRANSCRIBE_DEV_OVERRIDE")
        .output()
        .expect("run minutes health --json");
    assert!(
        out.status.success(),
        "health failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let health: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse health JSON");
    assert_eq!(health["engine"], "transcribe");
    assert_eq!(health["effective_engine"], "whisper");
    let items = health["data"]["items"]
        .as_array()
        .expect("data.items array");
    let speech = items
        .iter()
        .find(|i| i["label"] == "Speech model")
        .expect("Speech model item");
    assert_eq!(speech["state"], "attention");
    let detail = speech["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("Whisper fallback"),
        "expected Whisper fallback readiness in health detail: {detail}"
    );
}

#[test]
fn supervised_worker_probe_and_real_decode() {
    let Ok(plugin_path) = std::env::var("MINUTES_TEST_TRANSCRIBE_PLUGIN") else {
        return;
    };

    let cfg = WorkerSpawnConfig {
        executable: minutes_bin(),
        plugin_path: PathBuf::from(&plugin_path),
        plugin_sha256: None,
        allowed_backends: "auto".into(),
        trust_boundary: AudioTrustBoundary::Standard,
    };

    let mut worker = SupervisedTranscribeWorker::spawn(&cfg).expect("spawn transcribe worker");
    let probe = worker
        .probe(Duration::from_secs(15))
        .expect("probe through supervised worker");
    assert_eq!(probe.abi_version, 1);
    assert!(probe.debug_dump_neutralized);
    assert!(!probe.devices.is_empty());

    if let (Ok(model_path), Ok(wav_path)) = (
        std::env::var("MINUTES_TEST_PARAKEET_GGUF"),
        std::env::var("MINUTES_TEST_WAV"),
    ) {
        let model = catalog_model(DEFAULT_TRANSCRIBE_MODEL_ID).expect("default catalog model");
        let model_id = worker
            .load_model(
                PluginModelLoadRequest {
                    model_path,
                    model_id: model.id.into(),
                    model_sha256: model.weights.sha256.into(),
                    backend: "auto".into(),
                    no_mmap: false,
                },
                Duration::from_secs(60),
            )
            .expect("load Parakeet v3 GGUF inside worker");
        assert_ne!(model_id, 0);

        let mut reader = hound::WavReader::open(&wav_path).expect("open test wav");
        let pcm: Vec<f32> = reader
            .samples::<i16>()
            .map(|s| s.unwrap() as f32 / 32768.0)
            .collect();

        let env = worker
            .run_pcm(
                model_id,
                &pcm,
                PluginRunOptions {
                    language: None,
                    threads: Some(4),
                    timestamps: Some("word".into()),
                    vocabulary: Vec::new(),
                },
                Duration::from_secs(60),
            )
            .expect("transcribe via supervised worker");

        assert_eq!(env.schema_version, 1);
        assert_eq!(env.status, "ok");
        assert!(!env.was_truncated);
        let lower = env.text.to_lowercase();
        assert!(
            lower.contains("fellow americans") && lower.contains("country"),
            "unexpected transcript: {}",
            env.text
        );
        assert!(!env.segments.is_empty());
        assert!(env.segments[0].words.len() >= 15);

        worker
            .unload_model(model_id, Duration::from_secs(10))
            .expect("unload model");
    }

    worker.shutdown();
}

#[test]
fn cli_health_and_transcribe_json_end_to_end_with_transcribe_engine() {
    let (Ok(plugin_path), Ok(model_path), Ok(wav_path)) = (
        std::env::var("MINUTES_TEST_TRANSCRIBE_PLUGIN"),
        std::env::var("MINUTES_TEST_PARAKEET_GGUF"),
        std::env::var("MINUTES_TEST_WAV"),
    ) else {
        return;
    };

    let tmp_home = tempfile::tempdir().expect("temp home");
    let cfg_path = tmp_home.path().join("config.toml");
    let models_dir = tmp_home.path().join("models");
    std::fs::create_dir_all(&models_dir).unwrap();

    let model = catalog_model(DEFAULT_TRANSCRIBE_MODEL_ID).expect("default catalog model");
    let mut cfg = minutes_core::Config::default();
    cfg.transcription.engine = "transcribe".into();
    cfg.transcription.transcribe_model = model.id.into();
    cfg.transcription.transcribe_backend = "auto".into();
    cfg.transcription.model_path = models_dir.clone();
    cfg.transcription.noise_reduction = false;

    let gen_dir = minutes_core::transcribe_engine::model_generation_dir(&cfg, model);
    std::fs::create_dir_all(&gen_dir).unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(&model_path, gen_dir.join(model.weights.filename)).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(&model_path, gen_dir.join(model.weights.filename)).unwrap();
    std::fs::write(
        gen_dir.join(model.license_file.filename),
        vec![b'L'; model.license_file.bytes as usize],
    )
    .unwrap();

    cfg.save_to(&cfg_path).expect("serialize TOML");

    let plugin_sha =
        minutes_core::transcribe_engine::sha256_file(std::path::Path::new(&plugin_path))
            .expect("hash test plugin");

    let health_out = std::process::Command::new(minutes_bin())
        .args(["health", "--json"])
        .env("HOME", tmp_home.path())
        .env("USERPROFILE", tmp_home.path())
        .env("MINUTES_CONFIG_PATH", &cfg_path)
        .env("MINUTES_TRANSCRIBE_PLUGIN", &plugin_path)
        .env("MINUTES_TRANSCRIBE_PLUGIN_SHA256", &plugin_sha)
        .output()
        .expect("run minutes health --json");
    assert!(
        health_out.status.success(),
        "health failed: {}",
        String::from_utf8_lossy(&health_out.stderr)
    );
    let health: serde_json::Value =
        serde_json::from_slice(&health_out.stdout).expect("parse health json");
    assert_eq!(health["engine"], "transcribe");
    assert_eq!(health["effective_engine"], "transcribe");
    assert_eq!(health["data"]["model"], model.id);

    let tx_out = std::process::Command::new(minutes_bin())
        .args(["transcribe", &wav_path, "--json"])
        .env("HOME", tmp_home.path())
        .env("USERPROFILE", tmp_home.path())
        .env("MINUTES_CONFIG_PATH", &cfg_path)
        .env("MINUTES_TRANSCRIBE_PLUGIN", &plugin_path)
        .env("MINUTES_TRANSCRIBE_PLUGIN_SHA256", &plugin_sha)
        .output()
        .expect("run minutes transcribe --json");
    assert!(
        tx_out.status.success(),
        "transcribe failed: {}",
        String::from_utf8_lossy(&tx_out.stderr)
    );
    let tx: serde_json::Value =
        serde_json::from_slice(&tx_out.stdout).expect("parse transcribe json");
    let text = tx["data"]["text"].as_str().unwrap_or("").to_lowercase();
    assert!(
        text.contains("fellow americans") && text.contains("country"),
        "unexpected CLI transcript: {tx}"
    );
}
