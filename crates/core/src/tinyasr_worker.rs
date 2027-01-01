//! Supervised child-process client for the pure-Rust TinyASR worker (RFC 0012).
//!
//! Communicates over newline-delimited JSON on stdin/stdout with per-request
//! deadlines. On timeout, broken pipe, or malformed response the child is
//! terminated and reaped so `BatchTranscriptionSession` degrades cleanly to
//! Whisper without affecting capture (RFC 0004 failure isolation).

use crate::tinyasr_engine::TinyAsrWord;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Duration;

const HEALTH_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub struct TinyAsrWorkerError(pub String);

impl std::fmt::Display for TinyAsrWorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TinyAsrWorkerError {}

/// Parameters sent with a single `transcribe` request to the TinyASR worker.
#[derive(Debug, Clone)]
pub struct TinyAsrTranscribeParams {
    pub model_path: PathBuf,
    pub vad_path: PathBuf,
    pub lid_path: Option<PathBuf>,
    pub pack_languages: Vec<String>,
    pub language: Option<String>,
    pub hotwords: Vec<String>,
    pub threads: Option<usize>,
}

/// Successful response from the TinyASR worker `health` request.
#[derive(Debug, Clone, Deserialize)]
pub struct TinyAsrHealthResponse {
    pub ok: bool,
    #[serde(default)]
    pub worker_version: String,
    #[serde(default)]
    pub tinyasr_rev: String,
    #[serde(default)]
    pub error: Option<String>,
}

/// Response from the TinyASR worker `transcribe` request.
#[derive(Debug, Clone, Deserialize)]
pub struct TinyAsrWorkerResponse {
    pub ok: bool,
    #[serde(default)]
    pub words: Vec<TinyAsrWord>,
    #[serde(default)]
    pub detected_language: Option<String>,
    #[serde(default)]
    pub no_speech_by_lid: bool,
    #[serde(default)]
    pub load_ms: f64,
    #[serde(default)]
    pub transcribe_ms: f64,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WorkerRequest<'a> {
    Health,
    Transcribe {
        wav_path: &'a str,
        model_path: &'a str,
        vad_path: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        lid_path: Option<&'a str>,
        pack_languages: &'a [String],
        #[serde(skip_serializing_if = "Option::is_none")]
        language: Option<&'a str>,
        hotwords: &'a [String],
        #[serde(skip_serializing_if = "Option::is_none")]
        threads: Option<usize>,
    },
}

/// Private temp WAV file removed automatically on drop.
struct TempWavGuard {
    path: PathBuf,
}

impl Drop for TempWavGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn write_temp_wav_16k_i16(samples: &[f32]) -> Result<TempWavGuard, TinyAsrWorkerError> {
    let mut temp = tempfile::Builder::new()
        .prefix("minutes-tinyasr-")
        .suffix(".wav")
        .tempfile()
        .map_err(|e| TinyAsrWorkerError(format!("failed creating temp wav: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = temp
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    {
        let mut writer = hound::WavWriter::new(temp.as_file_mut(), spec)
            .map_err(|e| TinyAsrWorkerError(format!("failed initializing wav writer: {e}")))?;
        for &s in samples {
            let clamped = s.clamp(-1.0, 1.0);
            let q = (clamped * i16::MAX as f32).round() as i16;
            writer
                .write_sample(q)
                .map_err(|e| TinyAsrWorkerError(format!("failed writing wav sample: {e}")))?;
        }
        writer
            .finalize()
            .map_err(|e| TinyAsrWorkerError(format!("failed finalizing temp wav: {e}")))?;
    }
    let (_, path) = temp
        .keep()
        .map_err(|e| TinyAsrWorkerError(format!("failed persisting temp wav handle: {e}")))?;
    Ok(TempWavGuard { path })
}

/// Persistent supervised handle to a `minutes-tinyasr-worker` child process.
pub struct SupervisedTinyAsrWorker {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Result<String, String>>,
    reader_thread: Option<JoinHandle<()>>,
    pub worker_version: String,
    pub tinyasr_rev: String,
}

impl SupervisedTinyAsrWorker {
    /// Spawn the worker binary and perform a bounded `health` handshake.
    pub fn spawn(worker_bin: &Path) -> Result<Self, TinyAsrWorkerError> {
        let mut child = crate::engine_process::command(worker_bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                TinyAsrWorkerError(format!(
                    "failed spawning TinyASR worker {}: {e}",
                    worker_bin.display()
                ))
            })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| TinyAsrWorkerError("TinyASR worker stdin missing".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| TinyAsrWorkerError("TinyASR worker stdout missing".into()))?;

        let (tx, rx) = mpsc::channel();
        let reader_thread = std::thread::Builder::new()
            .name("tinyasr-worker-stdout".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            if tx.send(Ok(line)).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e.to_string()));
                            break;
                        }
                    }
                }
            })
            .map_err(|e| TinyAsrWorkerError(format!("failed spawning stdout reader: {e}")))?;

        let mut worker = Self {
            child,
            stdin: Some(stdin),
            rx,
            reader_thread: Some(reader_thread),
            worker_version: String::new(),
            tinyasr_rev: String::new(),
        };

        let line = worker.round_trip(&WorkerRequest::Health, HEALTH_DEADLINE)?;
        let health: TinyAsrHealthResponse = serde_json::from_str(&line)
            .map_err(|e| TinyAsrWorkerError(format!("invalid health JSON from worker: {e}")))?;
        if !health.ok {
            let msg = health
                .error
                .unwrap_or_else(|| "health check returned ok=false".into());
            worker.kill_and_reap();
            return Err(TinyAsrWorkerError(msg));
        }
        worker.worker_version = health.worker_version;
        worker.tinyasr_rev = health.tinyasr_rev;
        Ok(worker)
    }

    /// Transcribe 16 kHz mono PCM samples inside the supervised worker.
    pub fn transcribe_pcm(
        &mut self,
        samples: &[f32],
        params: &TinyAsrTranscribeParams,
        deadline: Duration,
    ) -> Result<TinyAsrWorkerResponse, TinyAsrWorkerError> {
        let wav_guard = write_temp_wav_16k_i16(samples)?;
        let wav_str = wav_guard.path.to_string_lossy();
        let model_str = params.model_path.to_string_lossy();
        let vad_str = params.vad_path.to_string_lossy();
        let lid_str = params
            .lid_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());

        let req = WorkerRequest::Transcribe {
            wav_path: &wav_str,
            model_path: &model_str,
            vad_path: &vad_str,
            lid_path: lid_str.as_deref(),
            pack_languages: &params.pack_languages,
            language: params.language.as_deref(),
            hotwords: &params.hotwords,
            threads: params.threads,
        };
        let line = self.round_trip(&req, deadline)?;
        let resp: TinyAsrWorkerResponse = serde_json::from_str(&line)
            .map_err(|e| TinyAsrWorkerError(format!("invalid transcribe JSON from worker: {e}")))?;
        if !resp.ok {
            let msg = resp
                .error
                .unwrap_or_else(|| "TinyASR worker returned ok=false".into());
            return Err(TinyAsrWorkerError(msg));
        }
        Ok(resp)
    }

    fn round_trip(
        &mut self,
        req: &WorkerRequest<'_>,
        deadline: Duration,
    ) -> Result<String, TinyAsrWorkerError> {
        let payload = serde_json::to_string(req)
            .map_err(|e| TinyAsrWorkerError(format!("failed serializing request: {e}")))?;
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(TinyAsrWorkerError("TinyASR worker already closed".into()));
        };
        if let Err(e) = stdin
            .write_all(payload.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
        {
            self.kill_and_reap();
            return Err(TinyAsrWorkerError(format!(
                "failed sending request to TinyASR worker: {e}"
            )));
        }

        match self.rx.recv_timeout(deadline) {
            Ok(Ok(line)) => Ok(line),
            Ok(Err(io_err)) => {
                self.kill_and_reap();
                Err(TinyAsrWorkerError(format!(
                    "TinyASR worker stdout error: {io_err}"
                )))
            }
            Err(RecvTimeoutError::Timeout) => {
                self.kill_and_reap();
                Err(TinyAsrWorkerError(format!(
                    "TinyASR worker timed out after {:.1}s",
                    deadline.as_secs_f64()
                )))
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.kill_and_reap();
                Err(TinyAsrWorkerError(
                    "TinyASR worker exited unexpectedly".into(),
                ))
            }
        }
    }

    /// Gracefully request shutdown and reap the child process.
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"{\"op\":\"shutdown\"}\n");
            let _ = stdin.flush();
            drop(stdin);
        }
        let _ = self.rx.recv_timeout(Duration::from_secs(2));
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }

    fn kill_and_reap(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SupervisedTinyAsrWorker {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_wav_writes_valid_16k_mono_pcm_and_cleans_up_on_drop() {
        let samples = vec![0.0f32, 0.25, -0.5, 1.0, -1.0];
        let path = {
            let guard = write_temp_wav_16k_i16(&samples).unwrap();
            let p = guard.path.clone();
            let mut reader = hound::WavReader::open(&p).unwrap();
            let spec = reader.spec();
            assert_eq!(spec.sample_rate, 16_000);
            assert_eq!(spec.channels, 1);
            assert_eq!(spec.bits_per_sample, 16);
            assert_eq!(reader.samples::<i16>().count(), samples.len());
            p
        };
        assert!(!path.exists(), "temp wav should be removed on drop");
    }

    #[test]
    fn worker_request_serializes_expected_op_tags() {
        let health = serde_json::to_value(WorkerRequest::Health).unwrap();
        assert_eq!(health["op"], "health");

        let tr = serde_json::to_value(WorkerRequest::Transcribe {
            wav_path: "/tmp/a.wav",
            model_path: "/tmp/m.tzf",
            vad_path: "/tmp/v.onnx",
            lid_path: None,
            pack_languages: &["en".to_string()],
            language: Some("en"),
            hotwords: &["Minutes".to_string()],
            threads: Some(4),
        })
        .unwrap();
        assert_eq!(tr["op"], "transcribe");
        assert!(tr.get("lid_path").is_none());
        assert_eq!(tr["threads"], 4);
    }

    #[test]
    fn spawn_missing_binary_returns_error() {
        let err = match SupervisedTinyAsrWorker::spawn(Path::new(
            "/nonexistent/minutes-tinyasr-worker-test-missing",
        )) {
            Ok(_) => panic!("expected spawn error for missing worker binary"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("failed spawning TinyASR worker"),
            "unexpected error: {err}"
        );
    }
}
