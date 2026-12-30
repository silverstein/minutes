//! Supervised transcribe worker process and framed stdio IPC (RFC 0010 Section 4.3).
//!
//! Runs `crates/transcribe-plugin` inside a short-lived or meeting-scoped child
//! process spawned from the signed Minutes executable with `env_clear()`,
//! keeping all `transcribe.cpp` / `ggml` native code and Metal/Vulkan drivers
//! isolated from the host process:
//!
//! - A native segfault, Metal GPU wedge, or abort kills only the worker and
//!   never degrades audio recording or WAV preservation (RFC 0004).
//! - Hard deadlines cover BOTH blocking stdin writes and worker execution;
//!   timeout terminates and reaps the child cleanly.
//! - Cooperative cancellation (`WorkerCancelHandle`) sends a control frame to
//!   the worker's stdin loop while inference runs on a dedicated worker thread,
//!   signaling `minutes_transcribe_cancel_op` in real time.
//! - On Linux, `AudioTrustBoundary::PrivateRestricted` refuses child dispatch
//!   before spawning, preserving Minutes's existing Linux private-audio boundary.
//! - On macOS, the worker exits via `exit_without_cxx_teardown` after flushing
//!   stdout to avoid `#998` ggml-metal C++ static destructor crashes.

#[cfg(feature = "engine-transcribe")]
use std::collections::VecDeque;
#[cfg(feature = "engine-transcribe")]
use std::io::{self, Read, Write};
#[cfg(feature = "engine-transcribe")]
use std::path::{Path, PathBuf};
#[cfg(feature = "engine-transcribe")]
use std::process::{Child, Stdio};
#[cfg(feature = "engine-transcribe")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(feature = "engine-transcribe")]
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
#[cfg(feature = "engine-transcribe")]
use std::sync::{Arc, Condvar, Mutex};
#[cfg(feature = "engine-transcribe")]
use std::thread::JoinHandle;
#[cfg(feature = "engine-transcribe")]
use std::time::{Duration, Instant};

#[cfg(feature = "engine-transcribe")]
use serde::{Deserialize, Serialize};

/// Monotonic process-wide worker generation counter so every spawned child and
/// cancel handle binds to an immutable generation (RFC 0011 Section 4, P1-5).
#[cfg(feature = "engine-transcribe")]
static NEXT_WORKER_GEN: AtomicU64 = AtomicU64::new(1);

/// Maximum number of pre-admission cooperative cancellations retained by a
/// worker process so early cancels cannot race past `RunPcm` / `StreamBegin`.
#[cfg(feature = "engine-transcribe")]
const MAX_EARLY_CANCELS: usize = 64;

/// Default idle TTL after which a warm dictation worker is retired (10 min).
#[cfg(feature = "engine-transcribe")]
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(600);

/// Default graceful shutdown window before forced termination (RFC 0011 Section 4.4).
#[cfg(feature = "engine-transcribe")]
pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Process re-exec environment marker checked at the very top of `main()`.
pub const WORKER_MARKER: &str = "MINUTES_TRANSCRIBE_WORKER_V1";

#[cfg(feature = "engine-transcribe")]
const WORKER_PLUGIN_PATH_ENV: &str = "MINUTES_TRANSCRIBE_WORKER_PLUGIN_PATH";
#[cfg(feature = "engine-transcribe")]
const WORKER_PLUGIN_SHA256_ENV: &str = "MINUTES_TRANSCRIBE_WORKER_PLUGIN_SHA256";
#[cfg(feature = "engine-transcribe")]
const WORKER_BACKEND_MASK_ENV: &str = "MINUTES_TRANSCRIBE_WORKER_BACKENDS";

/// Max request JSON header size (256 KiB).
#[cfg(feature = "engine-transcribe")]
const MAX_HEADER_BYTES: usize = 256 * 1024;
/// Max PCM binary payload size: 60 s @ 16 kHz f32 = 3.84 MB (4 MiB ceiling).
#[cfg(feature = "engine-transcribe")]
const MAX_PCM_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
/// Max response JSON frame size (4 MiB).
#[cfg(feature = "engine-transcribe")]
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Audio confidentiality boundary enforced before spawning a child worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTrustBoundary {
    /// Standard local meeting or file transcription.
    Standard,
    /// Sensitive/restricted or authorized private audio. On Linux, child-process
    /// dispatch is refused so private audio never crosses a child pipe.
    PrivateRestricted,
}

/// Errors surfaced by [`SupervisedTranscribeWorker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscribeWorkerError {
    PolicyRefused(String),
    PluginUnavailable(String),
    SpawnFailed(String),
    TimedOut(String),
    Cancelled(String),
    IncompleteOutput(String),
    WorkerCrashed(String),
    EngineError(String),
}

impl std::fmt::Display for TranscribeWorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PolicyRefused(m) => write!(f, "transcribe worker policy refused: {m}"),
            Self::PluginUnavailable(m) => write!(f, "transcribe plugin unavailable: {m}"),
            Self::SpawnFailed(m) => write!(f, "transcribe worker spawn failed: {m}"),
            Self::TimedOut(m) => write!(f, "transcribe worker timed out: {m}"),
            Self::Cancelled(m) => write!(f, "transcribe operation cancelled: {m}"),
            Self::IncompleteOutput(m) => write!(f, "transcribe returned incomplete output: {m}"),
            Self::WorkerCrashed(m) => write!(f, "transcribe worker crashed: {m}"),
            Self::EngineError(m) => write!(f, "transcribe engine error: {m}"),
        }
    }
}

impl std::error::Error for TranscribeWorkerError {}

/// Entrypoint invoked at the very top of `minutes` and `minutes-app` `main()`.
///
/// Returns `None` if this process was NOT spawned as a supervised transcribe
/// worker. When `MINUTES_TRANSCRIBE_WORKER_V1=1` is present, runs the framed
/// stdio loop and returns `Some(exit_code)` (or exits directly without C++
/// teardown on macOS to avoid `#998` Metal destructor aborts).
pub fn maybe_run_transcribe_worker() -> Option<i32> {
    if std::env::var_os(WORKER_MARKER).as_deref() != Some(std::ffi::OsStr::new("1")) {
        return None;
    }

    #[cfg(not(feature = "engine-transcribe"))]
    {
        eprintln!("minutes-transcribe-worker: built without `engine-transcribe` feature");
        Some(72)
    }

    #[cfg(feature = "engine-transcribe")]
    {
        let code = run_worker_main();
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        crate::exit_without_cxx_teardown(code);
    }
}

#[cfg(feature = "engine-transcribe")]
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum WorkerRequest {
    Probe,
    Ping {
        req_id: u64,
    },
    LoadModel {
        request: crate::transcribe_plugin::PluginModelLoadRequest,
    },
    RunPcm {
        model_id: u64,
        op_id: u64,
        options: crate::transcribe_plugin::PluginRunOptions,
    },
    StreamBegin {
        req_id: u64,
        model_id: u64,
        op_id: u64,
        options: crate::transcribe_plugin::PluginStreamOptions,
    },
    StreamFeed {
        req_id: u64,
        stream_id: u64,
        n_samples: u32,
    },
    StreamFinalize {
        req_id: u64,
        stream_id: u64,
    },
    StreamReset {
        req_id: u64,
        stream_id: u64,
    },
    /// Fire-and-forget cooperative cancellation control frame; produces no response.
    Cancel {
        op_id: u64,
    },
    UnloadModel {
        model_id: u64,
    },
    Shutdown,
}

#[cfg(feature = "engine-transcribe")]
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WorkerResponse {
    ProbeOk {
        probe: crate::transcribe_plugin::TranscribeProbe,
    },
    Pong {
        req_id: u64,
    },
    ModelLoaded {
        model_id: u64,
        #[serde(default)]
        verified_plugin_sha256: String,
        #[serde(default)]
        verified_model_sha256: String,
    },
    RunOk {
        envelope: crate::transcribe_plugin::TranscribeRunEnvelope,
    },
    StreamStarted {
        req_id: u64,
        stream_id: u64,
    },
    StreamUpdate {
        req_id: u64,
        stream_id: u64,
        update: crate::transcribe_plugin::PluginStreamUpdate,
    },
    StreamResetOk {
        req_id: u64,
        stream_id: u64,
    },
    Ok,
    Error {
        message: String,
    },
}

#[cfg(feature = "engine-transcribe")]
impl WorkerResponse {
    /// Bounded, transcript-free diagnostic label for protocol errors (Astra P2-12).
    fn diagnostic_summary(&self) -> String {
        match self {
            Self::ProbeOk { .. } => "ProbeOk".into(),
            Self::Pong { req_id } => format!("Pong(req_id={req_id})"),
            Self::ModelLoaded { model_id, .. } => format!("ModelLoaded(model_id={model_id})"),
            Self::RunOk { envelope } => format!("RunOk(status={})", envelope.status),
            Self::StreamStarted { req_id, stream_id } => {
                format!("StreamStarted(req_id={req_id}, stream_id={stream_id})")
            }
            Self::StreamUpdate {
                req_id,
                stream_id,
                update,
            } => format!(
                "StreamUpdate(req_id={req_id}, stream_id={stream_id}, state={}, rev={})",
                update.state, update.revision
            ),
            Self::StreamResetOk { req_id, stream_id } => {
                format!("StreamResetOk(req_id={req_id}, stream_id={stream_id})")
            }
            Self::Ok => "Ok".into(),
            Self::Error { .. } => "Error".into(),
        }
    }
}

#[cfg(feature = "engine-transcribe")]
fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(feature = "engine-transcribe")]
fn write_frame(writer: &mut impl Write, header_json: &[u8], payload: &[u8]) -> io::Result<()> {
    let hlen = u32::try_from(header_json.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "header too large"))?;
    let plen = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "payload too large"))?;
    writer.write_all(&hlen.to_le_bytes())?;
    writer.write_all(header_json)?;
    writer.write_all(&plen.to_le_bytes())?;
    if !payload.is_empty() {
        writer.write_all(payload)?;
    }
    writer.flush()
}

/// Read one framed message. Returns `Ok(None)` ONLY on a clean 0-byte EOF
/// before a frame header starts; a truncated 1-to-3-byte header returns
/// `Err(UnexpectedEof)` (Astra Nit #2).
#[cfg(feature = "engine-transcribe")]
fn read_frame(
    reader: &mut impl Read,
    max_header: usize,
    max_payload: usize,
) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut len_buf = [0u8; 4];
    loop {
        match reader.read(&mut len_buf[..1]) {
            Ok(0) => return Ok(None),
            Ok(1) => break,
            Ok(_) => unreachable!(),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    reader.read_exact(&mut len_buf[1..])?;
    let hlen = u32::from_le_bytes(len_buf) as usize;
    if hlen == 0 || hlen > max_header {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid header frame length {hlen}"),
        ));
    }
    let mut header = vec![0u8; hlen];
    reader.read_exact(&mut header)?;

    reader.read_exact(&mut len_buf)?;
    let plen = u32::from_le_bytes(len_buf) as usize;
    if plen > max_payload {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("payload frame length {plen} exceeds ceiling {max_payload}"),
        ));
    }
    let mut payload = vec![0u8; plen];
    if plen > 0 {
        reader.read_exact(&mut payload)?;
    }
    Ok(Some((header, payload)))
}

#[cfg(feature = "engine-transcribe")]
fn send_response_locked(out: &Mutex<io::Stdout>, resp: &WorkerResponse) -> bool {
    let Ok(bytes) = serde_json::to_vec(resp) else {
        return false;
    };
    let mut guard = out.lock().unwrap_or_else(|p| p.into_inner());
    write_frame(&mut *guard, &bytes, &[]).is_ok()
}

#[cfg(feature = "engine-transcribe")]
fn emit_startup_error(out: &Mutex<io::Stdout>, message: String) {
    let bounded: String = message.chars().take(512).collect();
    let _ = send_response_locked(out, &WorkerResponse::Error { message: bounded });
}

#[cfg(feature = "engine-transcribe")]
fn record_early_cancel(queue: &Mutex<VecDeque<u64>>, op_id: u64) {
    let mut guard = queue.lock().unwrap_or_else(|p| p.into_inner());
    if guard.contains(&op_id) {
        return;
    }
    if guard.len() >= MAX_EARLY_CANCELS {
        guard.pop_front();
    }
    guard.push_back(op_id);
}

#[cfg(feature = "engine-transcribe")]
fn take_early_cancel(queue: &Mutex<VecDeque<u64>>, op_id: u64) -> bool {
    let mut guard = queue.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(idx) = guard.iter().position(|&id| id == op_id) {
        guard.remove(idx);
        true
    } else {
        false
    }
}

#[cfg(feature = "engine-transcribe")]
fn decode_pcm_payload_checked(
    payload: &[u8],
    expected_samples: Option<u32>,
    max_bytes: usize,
) -> Result<Vec<f32>, String> {
    if payload.len() > max_bytes {
        return Err(format!(
            "PCM payload ({} bytes) exceeds ceiling ({max_bytes} bytes)",
            payload.len()
        ));
    }
    if let Some(n_samples) = expected_samples {
        let expected_bytes = usize::try_from(n_samples)
            .ok()
            .and_then(|n| n.checked_mul(std::mem::size_of::<f32>()))
            .ok_or_else(|| format!("n_samples ({n_samples}) overflowed byte length"))?;
        if expected_bytes != payload.len() {
            return Err(format!(
                "PCM payload length mismatch: header declares {n_samples} samples ({expected_bytes} bytes), got {} bytes",
                payload.len()
            ));
        }
    } else if !payload.len().is_multiple_of(std::mem::size_of::<f32>()) {
        return Err(format!("unaligned PCM byte length {}", payload.len()));
    }
    Ok(payload
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}

#[cfg(feature = "engine-transcribe")]
enum WorkerJob {
    Probe,
    Ping {
        req_id: u64,
    },
    LoadModel {
        request: crate::transcribe_plugin::PluginModelLoadRequest,
    },
    RunPcm {
        model_id: u64,
        op_id: u64,
        pcm: Vec<f32>,
        options: crate::transcribe_plugin::PluginRunOptions,
    },
    StreamBegin {
        req_id: u64,
        model_id: u64,
        op_id: u64,
        options: crate::transcribe_plugin::PluginStreamOptions,
    },
    StreamFeed {
        req_id: u64,
        stream_id: u64,
        pcm: Vec<f32>,
    },
    StreamFinalize {
        req_id: u64,
        stream_id: u64,
    },
    StreamReset {
        req_id: u64,
        stream_id: u64,
    },
    UnloadModel {
        model_id: u64,
    },
    Shutdown,
}

#[cfg(feature = "engine-transcribe")]
fn run_worker_main() -> i32 {
    let stdout = Arc::new(Mutex::new(io::stdout()));

    let plugin_path = match std::env::var_os(WORKER_PLUGIN_PATH_ENV) {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => {
            emit_startup_error(
                &stdout,
                format!("missing {WORKER_PLUGIN_PATH_ENV} in worker environment"),
            );
            return 73;
        }
    };
    let expected_sha = std::env::var(WORKER_PLUGIN_SHA256_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty());
    let backend_mask = std::env::var(WORKER_BACKEND_MASK_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "auto".to_string());

    let api = match crate::transcribe_plugin::load_plugin(
        &plugin_path,
        expected_sha.as_deref(),
        &backend_mask,
    ) {
        Ok(api) => api,
        Err(e) => {
            emit_startup_error(&stdout, format!("plugin load failed: {e}"));
            return 74;
        }
    };
    let verified_plugin_sha256 = api.verified_sha256().to_string();
    let engine = match api.create_engine() {
        Ok(e) => Arc::new(e),
        Err(e) => {
            emit_startup_error(&stdout, format!("engine create failed: {e}"));
            return 75;
        }
    };

    // Retain cooperative cancellations that arrive before `exec_thread`
    // registers the corresponding `op_id` with the plugin (Astra P1-5).
    let early_cancels: Arc<Mutex<VecDeque<u64>>> = Arc::new(Mutex::new(VecDeque::new()));

    // Execute blocking model load / inference on a dedicated thread so the
    // stdin reader stays responsive to `WorkerRequest::Cancel { op_id }`
    // control frames in real time (Astra P1 #8).
    let (job_tx, job_rx) = mpsc::channel::<WorkerJob>();
    let exec_engine = Arc::clone(&engine);
    let exec_stdout = Arc::clone(&stdout);
    let exec_early_cancels = Arc::clone(&early_cancels);
    let exec_thread = std::thread::Builder::new()
        .name("minutes-transcribe-worker-exec".into())
        .spawn(move || {
            for job in job_rx {
                let resp = match job {
                    WorkerJob::Probe => match api.probe() {
                        Ok(probe) => WorkerResponse::ProbeOk { probe },
                        Err(message) => WorkerResponse::Error { message },
                    },
                    WorkerJob::Ping { req_id } => WorkerResponse::Pong { req_id },
                    WorkerJob::LoadModel { mut request } => {
                        // Cryptographically verify the exact GGUF file against
                        // the pinned catalog BEFORE native Model::load_with
                        // parses it (Astra P0 #4).
                        match crate::transcribe_engine::verify_catalog_weights_file(
                            &request.model_id,
                            &request.model_sha256,
                            Path::new(&request.model_path),
                        ) {
                            Ok(catalog) => {
                                if let Ok(canonical) = std::fs::canonicalize(&request.model_path) {
                                    request.model_path = canonical.to_string_lossy().into_owned();
                                }
                                request.model_id = catalog.id.to_string();
                                request.model_sha256 = catalog.weights.sha256.to_string();
                                match exec_engine.load_model(&request) {
                                    Ok(model_id) => WorkerResponse::ModelLoaded {
                                        model_id,
                                        verified_plugin_sha256: verified_plugin_sha256.clone(),
                                        verified_model_sha256: catalog.weights.sha256.to_string(),
                                    },
                                    Err(message) => WorkerResponse::Error { message },
                                }
                            }
                            Err(message) => WorkerResponse::Error { message },
                        }
                    }
                    WorkerJob::RunPcm {
                        model_id,
                        op_id,
                        pcm,
                        options,
                    } => {
                        if take_early_cancel(&exec_early_cancels, op_id) {
                            WorkerResponse::Error {
                                message: "transcribe operation cancelled before execution".into(),
                            }
                        } else {
                            match exec_engine.run_pcm(model_id, op_id, &pcm, &options) {
                                Ok(envelope) => WorkerResponse::RunOk { envelope },
                                Err(message) => WorkerResponse::Error { message },
                            }
                        }
                    }
                    WorkerJob::StreamBegin {
                        req_id,
                        model_id,
                        op_id,
                        options,
                    } => {
                        if take_early_cancel(&exec_early_cancels, op_id) {
                            WorkerResponse::Error {
                                message: "stream_begin cancelled before admission".into(),
                            }
                        } else {
                            match exec_engine.stream_begin(model_id, op_id, &options) {
                                Ok(stream_id) => {
                                    WorkerResponse::StreamStarted { req_id, stream_id }
                                }
                                Err(message) => WorkerResponse::Error { message },
                            }
                        }
                    }
                    WorkerJob::StreamFeed {
                        req_id,
                        stream_id,
                        pcm,
                    } => match exec_engine.stream_feed(stream_id, &pcm) {
                        Ok(update) => WorkerResponse::StreamUpdate {
                            req_id,
                            stream_id,
                            update,
                        },
                        Err(message) => WorkerResponse::Error { message },
                    },
                    WorkerJob::StreamFinalize { req_id, stream_id } => {
                        match exec_engine.stream_finalize(stream_id) {
                            Ok(update) => WorkerResponse::StreamUpdate {
                                req_id,
                                stream_id,
                                update,
                            },
                            Err(message) => WorkerResponse::Error { message },
                        }
                    }
                    WorkerJob::StreamReset { req_id, stream_id } => {
                        let rc = exec_engine.stream_reset(stream_id);
                        if rc >= 0 {
                            WorkerResponse::StreamResetOk { req_id, stream_id }
                        } else {
                            WorkerResponse::Error {
                                message: format!("stream_reset failed (rc={rc})"),
                            }
                        }
                    }
                    WorkerJob::UnloadModel { model_id } => {
                        match exec_engine.unload_model(model_id) {
                            Ok(()) => WorkerResponse::Ok,
                            Err(message) => WorkerResponse::Error { message },
                        }
                    }
                    WorkerJob::Shutdown => {
                        let _ = send_response_locked(&exec_stdout, &WorkerResponse::Ok);
                        break;
                    }
                };
                if !send_response_locked(&exec_stdout, &resp) {
                    break;
                }
            }
        });

    let Ok(exec_thread) = exec_thread else {
        emit_startup_error(&stdout, "failed to spawn worker execution thread".into());
        return 76;
    };

    let mut stdin = io::stdin().lock();
    while let Ok(Some((header_bytes, payload))) =
        read_frame(&mut stdin, MAX_HEADER_BYTES, MAX_PCM_PAYLOAD_BYTES)
    {
        let req: WorkerRequest = match serde_json::from_slice(&header_bytes) {
            Ok(r) => r,
            Err(e) => {
                let _ = send_response_locked(
                    &stdout,
                    &WorkerResponse::Error {
                        message: format!("invalid worker request JSON: {e}"),
                    },
                );
                continue;
            }
        };

        match req {
            WorkerRequest::Cancel { op_id } => {
                // If the op has not yet been admitted by `exec_thread`, retain
                // the cancel ID so it aborts immediately upon dispatch.
                if engine.cancel_op(op_id) == 1 {
                    record_early_cancel(&early_cancels, op_id);
                }
            }
            WorkerRequest::Probe => {
                if job_tx.send(WorkerJob::Probe).is_err() {
                    break;
                }
            }
            WorkerRequest::Ping { req_id } => {
                if job_tx.send(WorkerJob::Ping { req_id }).is_err() {
                    break;
                }
            }
            WorkerRequest::LoadModel { request } => {
                if job_tx.send(WorkerJob::LoadModel { request }).is_err() {
                    break;
                }
            }
            WorkerRequest::RunPcm {
                model_id,
                op_id,
                options,
            } => match decode_pcm_payload_checked(&payload, None, MAX_PCM_PAYLOAD_BYTES) {
                Ok(pcm) => {
                    if job_tx
                        .send(WorkerJob::RunPcm {
                            model_id,
                            op_id,
                            pcm,
                            options,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Err(message) => {
                    let _ = send_response_locked(&stdout, &WorkerResponse::Error { message });
                }
            },
            WorkerRequest::StreamBegin {
                req_id,
                model_id,
                op_id,
                options,
            } => {
                if job_tx
                    .send(WorkerJob::StreamBegin {
                        req_id,
                        model_id,
                        op_id,
                        options,
                    })
                    .is_err()
                {
                    break;
                }
            }
            WorkerRequest::StreamFeed {
                req_id,
                stream_id,
                n_samples,
            } => match decode_pcm_payload_checked(
                &payload,
                Some(n_samples),
                crate::transcribe_plugin::MAX_STREAM_FEED_BYTES,
            ) {
                Ok(pcm) => {
                    if job_tx
                        .send(WorkerJob::StreamFeed {
                            req_id,
                            stream_id,
                            pcm,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Err(message) => {
                    let _ = send_response_locked(&stdout, &WorkerResponse::Error { message });
                }
            },
            WorkerRequest::StreamFinalize { req_id, stream_id } => {
                if job_tx
                    .send(WorkerJob::StreamFinalize { req_id, stream_id })
                    .is_err()
                {
                    break;
                }
            }
            WorkerRequest::StreamReset { req_id, stream_id } => {
                if job_tx
                    .send(WorkerJob::StreamReset { req_id, stream_id })
                    .is_err()
                {
                    break;
                }
            }
            WorkerRequest::UnloadModel { model_id } => {
                if job_tx.send(WorkerJob::UnloadModel { model_id }).is_err() {
                    break;
                }
            }
            WorkerRequest::Shutdown => {
                let _ = job_tx.send(WorkerJob::Shutdown);
                break;
            }
        }
    }

    drop(job_tx);
    let _ = exec_thread.join();
    0
}

/// Configuration for spawning a supervised transcribe worker.
#[cfg(feature = "engine-transcribe")]
#[derive(Debug, Clone)]
pub struct WorkerSpawnConfig {
    /// Executable to re-spawn (defaults to `std::env::current_exe()`).
    pub executable: PathBuf,
    /// Trusted plugin path (`libminutes_transcribe.{dylib,so,dll}`).
    pub plugin_path: PathBuf,
    /// Optional pre-`dlopen` SHA-256 digest required for `plugin_path`.
    pub plugin_sha256: Option<String>,
    /// Backend mask (`"auto"`, `"cpu"`, `"metal"`, `"vulkan"`).
    pub allowed_backends: String,
    /// Audio confidentiality policy enforced prior to spawn.
    pub trust_boundary: AudioTrustBoundary,
}

#[cfg(feature = "engine-transcribe")]
struct WriteJob {
    header: Vec<u8>,
    payload: Vec<u8>,
    done: Option<Sender<io::Result<()>>>,
}

/// Thread-safe handle allowing another thread to cooperatively cancel the
/// currently active operation in a [`SupervisedTranscribeWorker`].
#[cfg(feature = "engine-transcribe")]
#[derive(Clone)]
pub struct WorkerCancelHandle {
    writer_tx: Sender<WriteJob>,
    active_op_id: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
}

#[cfg(feature = "engine-transcribe")]
impl WorkerCancelHandle {
    /// Request cooperative cancellation of the currently active operation.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let op_id = self.active_op_id.load(Ordering::SeqCst);
        if op_id != 0 {
            if let Ok(header) = serde_json::to_vec(&WorkerRequest::Cancel { op_id }) {
                let _ = self.writer_tx.send(WriteJob {
                    header,
                    payload: Vec::new(),
                    done: None,
                });
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Thread-safe handle bound to an immutable `(worker_gen, op_id)` pair so a
/// delayed cancellation from an earlier utterance can never cancel a later one
/// (RFC 0011 Section 4.3, Astra P1-5).
#[cfg(feature = "engine-transcribe")]
#[derive(Clone)]
pub struct OperationCancelHandle {
    writer_tx: Sender<WriteJob>,
    worker_gen: u64,
    op_id: u64,
    cancelled: Arc<AtomicBool>,
}

#[cfg(feature = "engine-transcribe")]
impl OperationCancelHandle {
    pub fn worker_gen(&self) -> u64 {
        self.worker_gen
    }

    pub fn op_id(&self) -> u64 {
        self.op_id
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if self.op_id != 0 {
            if let Ok(header) = serde_json::to_vec(&WorkerRequest::Cancel { op_id: self.op_id }) {
                let _ = self.writer_tx.send(WriteJob {
                    header,
                    payload: Vec::new(),
                    done: None,
                });
            }
        }
    }
}

/// Persistent supervised transcribe worker owning one isolated child process.
#[cfg(feature = "engine-transcribe")]
pub struct SupervisedTranscribeWorker {
    worker_gen: u64,
    child: Child,
    writer_tx: Option<Sender<WriteJob>>,
    responses: Receiver<Result<WorkerResponse, String>>,
    _reader_thread: JoinHandle<()>,
    _writer_thread: JoinHandle<()>,
    active_op_id: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    next_op_id: u64,
    next_req_id: u64,
    expected_plugin_sha256: Option<String>,
    verified_plugin_sha256: Option<String>,
    dead: bool,
}

#[cfg(feature = "engine-transcribe")]
impl std::fmt::Debug for SupervisedTranscribeWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupervisedTranscribeWorker")
            .field("worker_gen", &self.worker_gen)
            .field("pid", &self.child.id())
            .field("next_op_id", &self.next_op_id)
            .field("next_req_id", &self.next_req_id)
            .field("dead", &self.dead)
            .finish()
    }
}

#[cfg(feature = "engine-transcribe")]
impl SupervisedTranscribeWorker {
    /// Spawn a fresh supervised worker with a sanitized environment.
    pub fn spawn(cfg: &WorkerSpawnConfig) -> Result<Self, TranscribeWorkerError> {
        #[cfg(target_os = "linux")]
        if cfg.trust_boundary == AudioTrustBoundary::PrivateRestricted {
            return Err(TranscribeWorkerError::PolicyRefused(
                "authorized private audio cannot cross a Linux child-process boundary".to_string(),
            ));
        }

        if !cfg.plugin_path.is_file() {
            return Err(TranscribeWorkerError::PluginUnavailable(format!(
                "plugin not found: {}",
                cfg.plugin_path.display()
            )));
        }

        let canonical_plugin = std::fs::canonicalize(&cfg.plugin_path)
            .map_err(|e| TranscribeWorkerError::PluginUnavailable(e.to_string()))?;

        let mut cmd = crate::engine_process::command(&cfg.executable);
        cmd.env_clear();
        cmd.env(WORKER_MARKER, "1");
        cmd.env(WORKER_PLUGIN_PATH_ENV, &canonical_plugin);
        cmd.env(WORKER_BACKEND_MASK_ENV, &cfg.allowed_backends);

        if let Some(sha) = cfg
            .plugin_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cmd.env(WORKER_PLUGIN_SHA256_ENV, sha);
        }

        // Scope Metal shader resource lookup strictly to the worker's startup
        // environment before dlopen (RFC 0010 Section 7.1, Astra P1 #7).
        if let Some(metallib_dir) =
            crate::transcribe_plugin::metallib_resource_dir(&canonical_plugin)
        {
            cmd.env("GGML_METAL_PATH_RESOURCES", metallib_dir);
        }

        // Preserve minimal OS system roots needed for dynamic loader resolution
        // without leaking TRANSCRIBE_DUMP_DIR, GGML_DEBUG, or secrets.
        #[cfg(windows)]
        for key in ["SystemRoot", "SYSTEMROOT", "WINDIR"] {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd
            .spawn()
            .map_err(|e| TranscribeWorkerError::SpawnFailed(format!("spawn worker: {e}")))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| TranscribeWorkerError::SpawnFailed("worker stdin missing".into()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| TranscribeWorkerError::SpawnFailed("worker stdout missing".into()))?;

        let (writer_tx, writer_rx) = mpsc::channel::<WriteJob>();
        let writer_thread = std::thread::Builder::new()
            .name("minutes-transcribe-worker-tx".into())
            .spawn(move || {
                for job in writer_rx {
                    let res = write_frame(&mut stdin, &job.header, &job.payload);
                    let failed = res.is_err();
                    if let Some(done) = job.done {
                        let _ = done.send(res);
                    }
                    if failed {
                        break;
                    }
                }
            })
            .map_err(|e| TranscribeWorkerError::SpawnFailed(format!("writer thread: {e}")))?;

        let (tx, rx) = mpsc::channel();
        let reader_thread = std::thread::Builder::new()
            .name("minutes-transcribe-worker-rx".into())
            .spawn(move || loop {
                match read_frame(&mut stdout, MAX_RESPONSE_BYTES, 0) {
                    Ok(Some((header, _))) => {
                        let parsed = serde_json::from_slice::<WorkerResponse>(&header)
                            .map_err(|e| format!("corrupt worker response JSON: {e}"));
                        if tx.send(parsed).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tx.send(Err(format!("worker stdout read error: {e}")));
                        break;
                    }
                }
            })
            .map_err(|e| TranscribeWorkerError::SpawnFailed(format!("reader thread: {e}")))?;

        Ok(Self {
            worker_gen: NEXT_WORKER_GEN.fetch_add(1, Ordering::Relaxed),
            child,
            writer_tx: Some(writer_tx),
            responses: rx,
            _reader_thread: reader_thread,
            _writer_thread: writer_thread,
            active_op_id: Arc::new(AtomicU64::new(0)),
            cancelled: Arc::new(AtomicBool::new(false)),
            next_op_id: 1,
            next_req_id: 1,
            expected_plugin_sha256: cfg.plugin_sha256.clone(),
            verified_plugin_sha256: None,
            dead: false,
        })
    }

    pub fn worker_gen(&self) -> u64 {
        self.worker_gen
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn verified_plugin_sha256(&self) -> Option<&str> {
        self.verified_plugin_sha256.as_deref()
    }

    /// Reserve the next engine-lifetime monotonic `op_id` and return a handle
    /// bound immutably to `(self.worker_gen, op_id)` (Astra P1-5).
    pub fn next_op_cancel_handle(&mut self) -> Option<(u64, OperationCancelHandle)> {
        let writer_tx = self.writer_tx.as_ref()?.clone();
        let op_id = self.next_op_id;
        self.next_op_id = self.next_op_id.saturating_add(1).max(1);
        Some((
            op_id,
            OperationCancelHandle {
                writer_tx,
                worker_gen: self.worker_gen,
                op_id,
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        ))
    }

    fn alloc_req_id(&mut self) -> u64 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.saturating_add(1).max(1);
        id
    }

    /// Obtain a cooperative cancellation handle for this worker.
    pub fn cancel_handle(&self) -> Option<WorkerCancelHandle> {
        self.writer_tx.as_ref().map(|tx| WorkerCancelHandle {
            writer_tx: tx.clone(),
            active_op_id: Arc::clone(&self.active_op_id),
            cancelled: Arc::clone(&self.cancelled),
        })
    }

    fn kill_and_reap(&mut self) {
        self.dead = true;
        self.active_op_id.store(0, Ordering::SeqCst);
        // Dropping writer_tx signals the writer thread to exit and close stdin.
        self.writer_tx.take();
        if let Err(err) = self.child.kill() {
            if err.kind() != io::ErrorKind::InvalidInput {
                tracing::warn!(error = %err, "failed to kill supervised transcribe worker");
            }
        }
        // Bounded reap loop so an uninterruptible child cannot hang the supervisor forever.
        let reap_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => {
                    if Instant::now() >= reap_deadline {
                        tracing::warn!(
                            pid = self.child.id(),
                            "supervised transcribe worker did not exit within 2s reap budget"
                        );
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    fn drain_startup_error_if_any(&self) -> Option<String> {
        match self.responses.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(WorkerResponse::Error { message })) => Some(message),
            Ok(Err(err)) => Some(err),
            _ => None,
        }
    }

    fn send_and_wait(
        &mut self,
        req: &WorkerRequest,
        payload: &[u8],
        deadline: Duration,
    ) -> Result<WorkerResponse, TranscribeWorkerError> {
        if self.dead {
            return Err(TranscribeWorkerError::WorkerCrashed(
                "worker already terminated".into(),
            ));
        }
        // Start the absolute deadline BEFORE writing so a worker that stops
        // reading stdin cannot block the supervisor indefinitely (Astra P1 #7).
        let deadline_at = Instant::now() + deadline;

        let header = serde_json::to_vec(req)
            .map_err(|e| TranscribeWorkerError::EngineError(e.to_string()))?;
        let Some(writer_tx) = self.writer_tx.as_ref() else {
            self.kill_and_reap();
            return Err(TranscribeWorkerError::WorkerCrashed(
                "worker stdin closed".into(),
            ));
        };

        let (done_tx, done_rx) = mpsc::channel();
        if writer_tx
            .send(WriteJob {
                header,
                payload: payload.to_vec(),
                done: Some(done_tx),
            })
            .is_err()
        {
            let startup_msg = self.drain_startup_error_if_any();
            self.kill_and_reap();
            return Err(match startup_msg {
                Some(msg) => TranscribeWorkerError::EngineError(msg),
                None => TranscribeWorkerError::WorkerCrashed("worker writer channel closed".into()),
            });
        }

        let write_budget = deadline_at.saturating_duration_since(Instant::now());
        match done_rx.recv_timeout(write_budget) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                // If the worker exited early during startup (e.g., digest
                // mismatch), surface its structured error frame (Astra P2 #23).
                let startup_msg = self.drain_startup_error_if_any();
                self.kill_and_reap();
                return Err(match startup_msg {
                    Some(msg) => TranscribeWorkerError::EngineError(msg),
                    None => {
                        TranscribeWorkerError::WorkerCrashed(format!("write to worker failed: {e}"))
                    }
                });
            }
            Err(RecvTimeoutError::Timeout) => {
                self.kill_and_reap();
                return Err(TranscribeWorkerError::TimedOut(format!(
                    "worker stopped reading stdin and exceeded hard deadline ({} ms)",
                    deadline.as_millis()
                )));
            }
            Err(RecvTimeoutError::Disconnected) => {
                let startup_msg = self.drain_startup_error_if_any();
                self.kill_and_reap();
                return Err(match startup_msg {
                    Some(msg) => TranscribeWorkerError::EngineError(msg),
                    None => {
                        TranscribeWorkerError::WorkerCrashed("worker writer thread exited".into())
                    }
                });
            }
        }

        let remaining = deadline_at.saturating_duration_since(Instant::now());
        match self.responses.recv_timeout(remaining) {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(e)) => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(e))
            }
            Err(RecvTimeoutError::Timeout) => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::TimedOut(format!(
                    "worker exceeded hard deadline ({} ms) and was terminated",
                    deadline.as_millis()
                )))
            }
            Err(RecvTimeoutError::Disconnected) => {
                let exit_note = self
                    .child
                    .try_wait()
                    .ok()
                    .flatten()
                    .and_then(|s| s.code())
                    .map(|c| format!(" (exit code {c})"))
                    .unwrap_or_default();
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "worker exited unexpectedly before responding{exit_note}"
                )))
            }
        }
    }

    pub fn probe(
        &mut self,
        deadline: Duration,
    ) -> Result<crate::transcribe_plugin::TranscribeProbe, TranscribeWorkerError> {
        match self.send_and_wait(&WorkerRequest::Probe, &[], deadline)? {
            WorkerResponse::ProbeOk { probe } => Ok(probe),
            WorkerResponse::Error { message } => Err(TranscribeWorkerError::EngineError(message)),
            other => Err(TranscribeWorkerError::WorkerCrashed(format!(
                "unexpected probe response: {}",
                other.diagnostic_summary()
            ))),
        }
    }

    pub fn ping(&mut self, deadline: Duration) -> Result<(), TranscribeWorkerError> {
        let req_id = self.alloc_req_id();
        match self.send_and_wait(&WorkerRequest::Ping { req_id }, &[], deadline)? {
            WorkerResponse::Pong { req_id: got } if got == req_id => Ok(()),
            WorkerResponse::Pong { req_id: got } => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "pong req_id mismatch: expected {req_id}, got {got}"
                )))
            }
            WorkerResponse::Error { message } => Err(TranscribeWorkerError::EngineError(message)),
            other => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "unexpected ping response: {}",
                    other.diagnostic_summary()
                )))
            }
        }
    }

    pub fn load_model(
        &mut self,
        request: crate::transcribe_plugin::PluginModelLoadRequest,
        deadline: Duration,
    ) -> Result<u64, TranscribeWorkerError> {
        let expected_model_sha = request.model_sha256.clone();
        match self.send_and_wait(&WorkerRequest::LoadModel { request }, &[], deadline)? {
            WorkerResponse::ModelLoaded {
                model_id,
                verified_plugin_sha256,
                verified_model_sha256,
            } => {
                if !is_sha256_hex(&verified_plugin_sha256) {
                    self.kill_and_reap();
                    return Err(TranscribeWorkerError::WorkerCrashed(
                        "model_loaded missing valid verified_plugin_sha256".into(),
                    ));
                }
                if let Some(expected) = self.expected_plugin_sha256.as_deref() {
                    if !verified_plugin_sha256.eq_ignore_ascii_case(expected) {
                        self.kill_and_reap();
                        return Err(TranscribeWorkerError::WorkerCrashed(
                            "model_loaded verified_plugin_sha256 mismatch".into(),
                        ));
                    }
                }
                if !verified_model_sha256.eq_ignore_ascii_case(&expected_model_sha) {
                    self.kill_and_reap();
                    return Err(TranscribeWorkerError::WorkerCrashed(
                        "model_loaded verified_model_sha256 mismatch".into(),
                    ));
                }
                self.verified_plugin_sha256 = Some(verified_plugin_sha256);
                Ok(model_id)
            }
            WorkerResponse::Error { message } => Err(TranscribeWorkerError::EngineError(message)),
            other => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "unexpected load response: {}",
                    other.diagnostic_summary()
                )))
            }
        }
    }

    pub fn stream_begin(
        &mut self,
        model_id: u64,
        op_id: u64,
        options: crate::transcribe_plugin::PluginStreamOptions,
        deadline: Duration,
    ) -> Result<u64, TranscribeWorkerError> {
        let req_id = self.alloc_req_id();
        match self.send_and_wait(
            &WorkerRequest::StreamBegin {
                req_id,
                model_id,
                op_id,
                options,
            },
            &[],
            deadline,
        )? {
            WorkerResponse::StreamStarted {
                req_id: got_req,
                stream_id,
            } if got_req == req_id && stream_id != 0 => Ok(stream_id),
            WorkerResponse::StreamStarted {
                req_id: got_req,
                stream_id,
            } => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "stream_started correlation mismatch: expected req_id={req_id}, got req_id={got_req} stream_id={stream_id}"
                )))
            }
            WorkerResponse::Error { message } => Err(TranscribeWorkerError::EngineError(message)),
            other => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "unexpected stream_begin response: {}",
                    other.diagnostic_summary()
                )))
            }
        }
    }

    pub fn stream_feed(
        &mut self,
        stream_id: u64,
        pcm: &[f32],
        deadline: Duration,
    ) -> Result<crate::transcribe_plugin::PluginStreamUpdate, TranscribeWorkerError> {
        if pcm.is_empty() || pcm.len() > crate::transcribe_plugin::MAX_STREAM_FEED_SAMPLES {
            return Err(TranscribeWorkerError::EngineError(format!(
                "stream_feed sample count {} out of bounds [1, {}]",
                pcm.len(),
                crate::transcribe_plugin::MAX_STREAM_FEED_SAMPLES
            )));
        }
        let n_samples = u32::try_from(pcm.len()).map_err(|_| {
            TranscribeWorkerError::EngineError("stream_feed sample count overflowed u32".into())
        })?;
        let mut payload = Vec::with_capacity(std::mem::size_of_val(pcm));
        for &s in pcm {
            let clamped = if s.is_finite() { s.clamp(-1.0, 1.0) } else { s };
            payload.extend_from_slice(&clamped.to_le_bytes());
        }
        let req_id = self.alloc_req_id();
        match self.send_and_wait(
            &WorkerRequest::StreamFeed {
                req_id,
                stream_id,
                n_samples,
            },
            &payload,
            deadline,
        )? {
            WorkerResponse::StreamUpdate {
                req_id: got_req,
                stream_id: got_stream,
                update,
            } if got_req == req_id && got_stream == stream_id => Ok(update),
            WorkerResponse::StreamUpdate {
                req_id: got_req,
                stream_id: got_stream,
                ..
            } => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "stream_feed correlation mismatch: expected ({req_id}, {stream_id}), got ({got_req}, {got_stream})"
                )))
            }
            WorkerResponse::Error { message } => Err(TranscribeWorkerError::EngineError(message)),
            other => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "unexpected stream_feed response: {}",
                    other.diagnostic_summary()
                )))
            }
        }
    }

    pub fn stream_finalize(
        &mut self,
        stream_id: u64,
        deadline: Duration,
    ) -> Result<crate::transcribe_plugin::PluginStreamUpdate, TranscribeWorkerError> {
        let req_id = self.alloc_req_id();
        match self.send_and_wait(
            &WorkerRequest::StreamFinalize { req_id, stream_id },
            &[],
            deadline,
        )? {
            WorkerResponse::StreamUpdate {
                req_id: got_req,
                stream_id: got_stream,
                update,
            } if got_req == req_id && got_stream == stream_id => Ok(update),
            WorkerResponse::StreamUpdate {
                req_id: got_req,
                stream_id: got_stream,
                ..
            } => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "stream_finalize correlation mismatch: expected ({req_id}, {stream_id}), got ({got_req}, {got_stream})"
                )))
            }
            WorkerResponse::Error { message } => Err(TranscribeWorkerError::EngineError(message)),
            other => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "unexpected stream_finalize response: {}",
                    other.diagnostic_summary()
                )))
            }
        }
    }

    pub fn stream_reset(
        &mut self,
        stream_id: u64,
        deadline: Duration,
    ) -> Result<(), TranscribeWorkerError> {
        let req_id = self.alloc_req_id();
        match self.send_and_wait(
            &WorkerRequest::StreamReset { req_id, stream_id },
            &[],
            deadline,
        )? {
            WorkerResponse::StreamResetOk {
                req_id: got_req,
                stream_id: got_stream,
            } if got_req == req_id && got_stream == stream_id => Ok(()),
            WorkerResponse::StreamResetOk {
                req_id: got_req,
                stream_id: got_stream,
            } => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "stream_reset correlation mismatch: expected ({req_id}, {stream_id}), got ({got_req}, {got_stream})"
                )))
            }
            WorkerResponse::Error { message } => Err(TranscribeWorkerError::EngineError(message)),
            other => {
                self.kill_and_reap();
                Err(TranscribeWorkerError::WorkerCrashed(format!(
                    "unexpected stream_reset response: {}",
                    other.diagnostic_summary()
                )))
            }
        }
    }

    pub fn run_pcm(
        &mut self,
        model_id: u64,
        pcm: &[f32],
        options: crate::transcribe_plugin::PluginRunOptions,
        deadline: Duration,
    ) -> Result<crate::transcribe_plugin::TranscribeRunEnvelope, TranscribeWorkerError> {
        // Clear any prior operation's cancellation flag when reusing a warm
        // worker across sequential utterances (Astra P1-5).
        self.cancelled.store(false, Ordering::SeqCst);
        let op_id = self.next_op_id;
        self.next_op_id = self.next_op_id.saturating_add(1).max(1);
        self.active_op_id.store(op_id, Ordering::SeqCst);

        let mut payload = Vec::with_capacity(pcm.len() * 4);
        for &s in pcm {
            // Clamp finite samples to the C header's [-1.0, 1.0] contract so
            // minor AGC/resampler rounding never trips ABI validation.
            let clamped = if s.is_finite() { s.clamp(-1.0, 1.0) } else { s };
            payload.extend_from_slice(&clamped.to_le_bytes());
        }
        let res = self.send_and_wait(
            &WorkerRequest::RunPcm {
                model_id,
                op_id,
                options,
            },
            &payload,
            deadline,
        );
        self.active_op_id.store(0, Ordering::SeqCst);

        match res? {
            WorkerResponse::RunOk { envelope } => {
                if envelope.status == "aborted" || self.cancelled.load(Ordering::SeqCst) {
                    return Err(TranscribeWorkerError::Cancelled(
                        "transcribe operation aborted by cancellation".into(),
                    ));
                }
                if envelope.status != "ok" || envelope.was_truncated {
                    return Err(TranscribeWorkerError::IncompleteOutput(format!(
                        "transcribe returned status='{}' was_truncated={}",
                        envelope.status, envelope.was_truncated
                    )));
                }
                Ok(envelope)
            }
            WorkerResponse::Error { message } => Err(TranscribeWorkerError::EngineError(message)),
            other => Err(TranscribeWorkerError::WorkerCrashed(format!(
                "unexpected run response: {}",
                other.diagnostic_summary()
            ))),
        }
    }

    pub fn unload_model(
        &mut self,
        model_id: u64,
        deadline: Duration,
    ) -> Result<(), TranscribeWorkerError> {
        match self.send_and_wait(&WorkerRequest::UnloadModel { model_id }, &[], deadline)? {
            WorkerResponse::Ok => Ok(()),
            WorkerResponse::Error { message } => Err(TranscribeWorkerError::EngineError(message)),
            other => Err(TranscribeWorkerError::WorkerCrashed(format!(
                "unexpected unload response: {}",
                other.diagnostic_summary()
            ))),
        }
    }

    /// Gracefully shut down the worker with a bounded grace window, falling
    /// back to `kill_and_reap`.
    pub fn shutdown_with_grace(mut self, grace: Duration) {
        if !self.dead {
            let _ = self.send_and_wait(&WorkerRequest::Shutdown, &[], grace);
        }
        self.kill_and_reap();
    }

    /// Gracefully shut down the worker, falling back to `kill_and_reap`.
    pub fn shutdown(self) {
        self.shutdown_with_grace(DEFAULT_SHUTDOWN_GRACE);
    }
}

#[cfg(feature = "engine-transcribe")]
impl Drop for SupervisedTranscribeWorker {
    fn drop(&mut self) {
        if !self.dead {
            self.kill_and_reap();
        }
    }
}

/// Resolve the executable path to re-spawn for the supervised transcribe worker.
#[cfg(feature = "engine-transcribe")]
pub fn default_worker_executable() -> Result<PathBuf, TranscribeWorkerError> {
    std::env::current_exe()
        .map_err(|e| TranscribeWorkerError::SpawnFailed(format!("cannot resolve current_exe: {e}")))
}

/// Helper to build a default [`WorkerSpawnConfig`] using the strict plugin
/// trust boundary (Astra P0 #5).
#[cfg(feature = "engine-transcribe")]
pub fn spawn_config_for_boundary(
    allowed_backends: &str,
    trust_boundary: AudioTrustBoundary,
) -> Result<WorkerSpawnConfig, TranscribeWorkerError> {
    let restricted = trust_boundary == AudioTrustBoundary::PrivateRestricted;
    let (plugin_path, plugin_sha256) = crate::transcribe_plugin::resolve_trusted_plugin(restricted)
        .map_err(TranscribeWorkerError::PluginUnavailable)?;
    Ok(WorkerSpawnConfig {
        executable: default_worker_executable()?,
        plugin_path,
        plugin_sha256,
        allowed_backends: allowed_backends.to_string(),
        trust_boundary,
    })
}

/// Helper to build a default [`WorkerSpawnConfig`] for an explicit plugin path.
#[cfg(feature = "engine-transcribe")]
pub fn spawn_config_for_plugin(
    plugin_path: &Path,
    allowed_backends: &str,
    trust_boundary: AudioTrustBoundary,
) -> Result<WorkerSpawnConfig, TranscribeWorkerError> {
    Ok(WorkerSpawnConfig {
        executable: default_worker_executable()?,
        plugin_path: plugin_path.to_path_buf(),
        plugin_sha256: std::env::var("MINUTES_TRANSCRIBE_PLUGIN_SHA256")
            .ok()
            .filter(|s| !s.trim().is_empty()),
        allowed_backends: allowed_backends.to_string(),
        trust_boundary,
    })
}

/// Enforce the platform audio confidentiality boundary on every request, even
/// when a warm worker is already resident (RFC 0011 Section 4.2, Astra P0-4).
#[cfg(feature = "engine-transcribe")]
fn authorize_trust_boundary_for_os(
    trust_boundary: AudioTrustBoundary,
    is_linux: bool,
) -> Result<(), TranscribeWorkerError> {
    if is_linux && trust_boundary == AudioTrustBoundary::PrivateRestricted {
        return Err(TranscribeWorkerError::PolicyRefused(
            "authorized private audio cannot cross a Linux child-process boundary".to_string(),
        ));
    }
    Ok(())
}

#[cfg(feature = "engine-transcribe")]
pub fn authorize_trust_boundary(
    trust_boundary: AudioTrustBoundary,
) -> Result<(), TranscribeWorkerError> {
    authorize_trust_boundary_for_os(trust_boundary, cfg!(target_os = "linux"))
}

/// Generation-independent crash latch for one dictation session (RFC 0011
/// Section 4.4, Astra P2-4). Counts ONLY unexpected exits, protocol corruption,
/// and hard timeouts; excludes cancellations, policy refusals, and config errors.
#[cfg(feature = "engine-transcribe")]
#[derive(Debug, Clone)]
pub struct SessionCrashLatch {
    max_restarts: usize,
    failures: usize,
}

#[cfg(feature = "engine-transcribe")]
impl SessionCrashLatch {
    pub fn new(max_restarts: usize) -> Self {
        Self {
            max_restarts,
            failures: 0,
        }
    }

    /// Whether another worker launch/restart is allowed in this session.
    pub fn allows_worker(&self) -> bool {
        self.failures <= self.max_restarts
    }

    /// Record an error outcome. Returns `true` if the latch is now tripped and
    /// the session must stay on Whisper fallback for its remainder.
    pub fn record_error(&mut self, err: &TranscribeWorkerError) -> bool {
        match err {
            TranscribeWorkerError::WorkerCrashed(_) | TranscribeWorkerError::TimedOut(_) => {
                self.failures = self.failures.saturating_add(1);
            }
            TranscribeWorkerError::Cancelled(_)
            | TranscribeWorkerError::PolicyRefused(_)
            | TranscribeWorkerError::EngineError(_)
            | TranscribeWorkerError::PluginUnavailable(_)
            | TranscribeWorkerError::SpawnFailed(_)
            | TranscribeWorkerError::IncompleteOutput(_) => {}
        }
        !self.allows_worker()
    }

    pub fn failure_count(&self) -> usize {
        self.failures
    }
}

#[cfg(feature = "engine-transcribe")]
impl Default for SessionCrashLatch {
    fn default() -> Self {
        // Allow at most 1 automatic restart per session (RFC 0011 Section 4.4).
        Self::new(1)
    }
}

/// Cache key identifying a warm persistent worker. Explicitly includes
/// `trust_boundary` so a warmed `Standard` worker can never satisfy a
/// `PrivateRestricted` request (Astra P0-4).
#[cfg(feature = "engine-transcribe")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistentWorkerKey {
    pub canonical_plugin_path: PathBuf,
    pub expected_plugin_sha256: Option<String>,
    pub model_id: String,
    pub model_sha256: String,
    pub allowed_backends: String,
    pub trust_boundary: AudioTrustBoundary,
}

#[cfg(feature = "engine-transcribe")]
struct WarmWorkerEntry {
    key: PersistentWorkerKey,
    gen: u64,
    model_id: u64,
    last_used: Instant,
    worker: SupervisedTranscribeWorker,
}

#[cfg(feature = "engine-transcribe")]
enum SupervisorState {
    Empty,
    Loading {
        key: PersistentWorkerKey,
        gen: u64,
    },
    Ready {
        entry: Box<WarmWorkerEntry>,
    },
    Leased {
        key: PersistentWorkerKey,
        gen: u64,
        retire_on_return: bool,
    },
    Retiring {
        gen: u64,
    },
}

#[cfg(feature = "engine-transcribe")]
struct SupervisorInner {
    state: SupervisorState,
    next_gen: u64,
    idle_ttl: Duration,
    timer_epoch: u64,
}

/// Single lifecycle owner for a persistent supervised dictation worker
/// (RFC 0011 Section 4.1, Astra P1-7).
///
/// Guarantees:
/// - Authorizes `AudioTrustBoundary` on EVERY request before cache lookup.
/// - Never holds its mutex across spawn, model load, IPC, kill, or reap.
/// - Invalidates stale preload completions if retired/replaced while loading.
/// - Enforces idle TTL eviction with a real `Condvar::wait_timeout` timer.
#[cfg(feature = "engine-transcribe")]
pub struct PersistentTranscribeSupervisor {
    inner: Arc<(Mutex<SupervisorInner>, Condvar)>,
}

#[cfg(feature = "engine-transcribe")]
impl PersistentTranscribeSupervisor {
    pub fn new(idle_ttl: Duration) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(SupervisorInner {
                    state: SupervisorState::Empty,
                    next_gen: 1,
                    idle_ttl,
                    timer_epoch: 0,
                }),
                Condvar::new(),
            )),
        }
    }

    pub fn idle_ttl(&self) -> Duration {
        let (lock, _) = &*self.inner;
        lock.lock().unwrap_or_else(|p| p.into_inner()).idle_ttl
    }

    pub fn state_label(&self) -> &'static str {
        let (lock, _) = &*self.inner;
        match &lock.lock().unwrap_or_else(|p| p.into_inner()).state {
            SupervisorState::Empty => "empty",
            SupervisorState::Loading { .. } => "loading",
            SupervisorState::Ready { .. } => "ready",
            SupervisorState::Leased { .. } => "leased",
            SupervisorState::Retiring { .. } => "retiring",
        }
    }

    /// Begin a generation-tracked loading transition without holding the lock
    /// during spawn or model load. Returns `Ok(gen)` if this caller owns the
    /// load, or `Err(PolicyRefused)` if restricted audio is denied.
    pub fn begin_load(
        &self,
        key: PersistentWorkerKey,
    ) -> Result<(u64, Option<SupervisedTranscribeWorker>), TranscribeWorkerError> {
        authorize_trust_boundary(key.trust_boundary)?;
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let to_retire = match std::mem::replace(&mut guard.state, SupervisorState::Empty) {
            SupervisorState::Empty => None,
            SupervisorState::Ready { entry } => Some(entry.worker),
            SupervisorState::Loading {
                key: existing_key,
                gen,
            } => {
                // Preserve the owning load's key and generation (Astra P1-4).
                guard.state = SupervisorState::Loading {
                    key: existing_key,
                    gen,
                };
                return Err(TranscribeWorkerError::EngineError(
                    "persistent worker preload already in progress".into(),
                ));
            }
            SupervisorState::Leased {
                key: lk,
                gen,
                retire_on_return,
            } => {
                guard.state = SupervisorState::Leased {
                    key: lk,
                    gen,
                    retire_on_return,
                };
                return Err(TranscribeWorkerError::EngineError(
                    "persistent worker is currently leased".into(),
                ));
            }
            SupervisorState::Retiring { gen } => {
                guard.state = SupervisorState::Retiring { gen };
                return Err(TranscribeWorkerError::EngineError(
                    "persistent worker is currently retiring".into(),
                ));
            }
        };
        let gen = guard.next_gen;
        guard.next_gen = guard.next_gen.saturating_add(1).max(1);
        guard.timer_epoch = guard.timer_epoch.saturating_add(1);
        guard.state = SupervisorState::Loading { key, gen };
        cv.notify_all();
        Ok((gen, to_retire))
    }

    /// Commit a completed load only if `gen` is still the active `Loading`
    /// generation. If `retire_all()` ran while loading, returns `Err(worker)`
    /// so the caller shuts down the stale worker outside the lock.
    pub fn finish_load(
        &self,
        gen: u64,
        key: PersistentWorkerKey,
        model_id: u64,
        worker: SupervisedTranscribeWorker,
    ) -> Result<(), Box<SupervisedTranscribeWorker>> {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let matches = matches!(
            &guard.state,
            SupervisorState::Loading { key: lk, gen: cur } if *cur == gen && lk == &key
        );
        if !matches {
            return Err(Box::new(worker));
        }
        guard.timer_epoch = guard.timer_epoch.saturating_add(1);
        let epoch = guard.timer_epoch;
        let ttl = guard.idle_ttl;
        guard.state = SupervisorState::Ready {
            entry: Box::new(WarmWorkerEntry {
                key,
                gen,
                model_id,
                last_used: Instant::now(),
                worker,
            }),
        };
        cv.notify_all();
        drop(guard);
        self.spawn_idle_timer(gen, epoch, ttl);
        Ok(())
    }

    /// Cancel an active `Loading` transition if its spawn/load failed.
    pub fn abort_load(&self, gen: u64) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(&guard.state, SupervisorState::Loading { gen: cur, .. } if *cur == gen) {
            guard.state = SupervisorState::Empty;
            cv.notify_all();
        }
    }

    /// Take an exclusive lease on a warm worker matching `key`. Authorizes
    /// `trust_boundary` BEFORE inspecting any cached worker (Astra P0-4).
    pub fn acquire_ready_lease(
        &self,
        key: &PersistentWorkerKey,
    ) -> Result<Option<(u64, u64, SupervisedTranscribeWorker)>, TranscribeWorkerError> {
        authorize_trust_boundary(key.trust_boundary)?;
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let is_matching_ready = matches!(
            &guard.state,
            SupervisorState::Ready { entry } if &entry.key == key && !entry.worker.dead
        );
        if !is_matching_ready {
            return Ok(None);
        }
        let SupervisorState::Ready { entry } =
            std::mem::replace(&mut guard.state, SupervisorState::Empty)
        else {
            unreachable!()
        };
        guard.timer_epoch = guard.timer_epoch.saturating_add(1);
        guard.state = SupervisorState::Leased {
            key: entry.key,
            gen: entry.gen,
            retire_on_return: false,
        };
        cv.notify_all();
        Ok(Some((entry.gen, entry.model_id, entry.worker)))
    }

    /// Wait up to `timeout` while another same-key load or lease finishes,
    /// returning a warm lease as soon as one becomes `Ready`.
    pub fn wait_and_acquire_ready_lease(
        &self,
        key: &PersistentWorkerKey,
        timeout: Duration,
    ) -> Result<Option<(u64, u64, SupervisedTranscribeWorker)>, TranscribeWorkerError> {
        authorize_trust_boundary(key.trust_boundary)?;
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            match &guard.state {
                SupervisorState::Ready { entry } if &entry.key == key && !entry.worker.dead => {
                    let SupervisorState::Ready { entry } =
                        std::mem::replace(&mut guard.state, SupervisorState::Empty)
                    else {
                        unreachable!()
                    };
                    guard.timer_epoch = guard.timer_epoch.saturating_add(1);
                    guard.state = SupervisorState::Leased {
                        key: entry.key,
                        gen: entry.gen,
                        retire_on_return: false,
                    };
                    cv.notify_all();
                    return Ok(Some((entry.gen, entry.model_id, entry.worker)));
                }
                SupervisorState::Ready { .. } | SupervisorState::Empty => {
                    return Ok(None);
                }
                SupervisorState::Loading { .. }
                | SupervisorState::Leased { .. }
                | SupervisorState::Retiring { .. } => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(None);
                    }
                    let (next, _) = cv
                        .wait_timeout(guard, remaining)
                        .unwrap_or_else(|p| p.into_inner());
                    guard = next;
                }
            }
        }
    }

    /// Clear a `Leased` slot if its owner lost the worker unexpectedly.
    pub fn release_lost_lease(&self, gen: u64) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(&guard.state, SupervisorState::Leased { gen: cur, .. } if *cur == gen) {
            guard.state = SupervisorState::Empty;
            cv.notify_all();
        }
    }

    /// Return a leased worker back to `Ready` (or retire it outside the lock
    /// if it died or `retire_all()` was called while leased).
    pub fn return_lease(
        &self,
        gen: u64,
        key: PersistentWorkerKey,
        model_id: u64,
        worker: SupervisedTranscribeWorker,
    ) {
        let should_retire = {
            let (lock, cv) = &*self.inner;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            match &guard.state {
                SupervisorState::Leased {
                    gen: cur,
                    retire_on_return,
                    ..
                } if *cur == gen => {
                    if worker.dead || *retire_on_return {
                        guard.state = SupervisorState::Empty;
                        cv.notify_all();
                        true
                    } else {
                        guard.timer_epoch = guard.timer_epoch.saturating_add(1);
                        let epoch = guard.timer_epoch;
                        let ttl = guard.idle_ttl;
                        guard.state = SupervisorState::Ready {
                            entry: Box::new(WarmWorkerEntry {
                                key,
                                gen,
                                model_id,
                                last_used: Instant::now(),
                                worker,
                            }),
                        };
                        cv.notify_all();
                        drop(guard);
                        self.spawn_idle_timer(gen, epoch, ttl);
                        return;
                    }
                }
                _ => true,
            }
        };
        if should_retire {
            worker.shutdown_with_grace(DEFAULT_SHUTDOWN_GRACE);
        }
    }

    /// Immediately retire any ready worker, invalidate any in-flight `Loading`
    /// generation, and mark any active lease for retirement on return.
    /// Shuts down and reaps the child outside the supervisor mutex (Astra P1-7).
    pub fn retire_all(&self) {
        let to_shutdown = {
            let (lock, cv) = &*self.inner;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            guard.timer_epoch = guard.timer_epoch.saturating_add(1);
            let old = std::mem::replace(&mut guard.state, SupervisorState::Empty);
            let out = match old {
                SupervisorState::Ready { entry } => {
                    guard.state = SupervisorState::Retiring { gen: entry.gen };
                    Some(entry.worker)
                }
                SupervisorState::Leased { key, gen, .. } => {
                    guard.state = SupervisorState::Leased {
                        key,
                        gen,
                        retire_on_return: true,
                    };
                    None
                }
                SupervisorState::Loading { .. }
                | SupervisorState::Retiring { .. }
                | SupervisorState::Empty => None,
            };
            cv.notify_all();
            out
        };
        if let Some(worker) = to_shutdown {
            worker.shutdown_with_grace(DEFAULT_SHUTDOWN_GRACE);
            let (lock, cv) = &*self.inner;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(guard.state, SupervisorState::Retiring { .. }) {
                guard.state = SupervisorState::Empty;
                cv.notify_all();
            }
        }
    }

    /// RAII guard guaranteeing a leased worker is always returned or cleared
    /// even if thread spawn fails or the caller unwinds (Astra P2-13).
    #[cfg(feature = "engine-transcribe")]
    pub fn wrap_lease(
        &'static self,
        gen: u64,
        key: PersistentWorkerKey,
        model_id: u64,
        worker: SupervisedTranscribeWorker,
    ) -> SupervisedWorkerLease {
        SupervisedWorkerLease {
            supervisor: self,
            inner: Some((gen, key, model_id, worker)),
        }
    }

    #[cfg(feature = "engine-transcribe")]
    fn spawn_idle_timer(&self, expected_gen: u64, expected_epoch: u64, ttl: Duration) {
        let inner = Arc::clone(&self.inner);
        let _ = std::thread::Builder::new()
            .name("minutes-transcribe-idle-ttl".into())
            .spawn(move || {
                let (lock, cv) = &*inner;
                let worker_to_retire = {
                    let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                    let deadline = Instant::now() + ttl;
                    loop {
                        if guard.timer_epoch != expected_epoch {
                            return;
                        }
                        let still_ready = matches!(
                            &guard.state,
                            SupervisorState::Ready { entry } if entry.gen == expected_gen
                        );
                        if !still_ready {
                            return;
                        }
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let (next, _) = cv
                            .wait_timeout(guard, remaining)
                            .unwrap_or_else(|p| p.into_inner());
                        guard = next;
                    }
                    if let SupervisorState::Ready { entry } =
                        std::mem::replace(&mut guard.state, SupervisorState::Empty)
                    {
                        guard.state = SupervisorState::Retiring { gen: entry.gen };
                        let _ = entry.last_used;
                        Some(entry.worker)
                    } else {
                        None
                    }
                };
                if let Some(worker) = worker_to_retire {
                    worker.shutdown_with_grace(DEFAULT_SHUTDOWN_GRACE);
                    let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                    if matches!(guard.state, SupervisorState::Retiring { gen } if gen == expected_gen)
                    {
                        guard.state = SupervisorState::Empty;
                        cv.notify_all();
                    }
                }
            });
    }
}

#[cfg(feature = "engine-transcribe")]
pub struct SupervisedWorkerLease {
    supervisor: &'static PersistentTranscribeSupervisor,
    inner: Option<(u64, PersistentWorkerKey, u64, SupervisedTranscribeWorker)>,
}

#[cfg(feature = "engine-transcribe")]
impl SupervisedWorkerLease {
    pub fn parts_mut(&mut self) -> (u64, &mut SupervisedTranscribeWorker) {
        let (_, _, model_id, worker) = self.inner.as_mut().expect("lease active until drop");
        (*model_id, worker)
    }

    pub fn release(mut self) {
        if let Some((gen, key, model_id, worker)) = self.inner.take() {
            self.supervisor.return_lease(gen, key, model_id, worker);
        }
    }
}

#[cfg(feature = "engine-transcribe")]
impl Drop for SupervisedWorkerLease {
    fn drop(&mut self) {
        if let Some((gen, key, model_id, worker)) = self.inner.take() {
            self.supervisor.return_lease(gen, key, model_id, worker);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_marker_not_set_returns_none() {
        assert_eq!(std::env::var_os(WORKER_MARKER), None);
        assert_eq!(maybe_run_transcribe_worker(), None);
    }

    #[cfg(feature = "engine-transcribe")]
    #[test]
    fn read_frame_distinguishes_clean_eof_from_truncated_header() {
        let mut empty: &[u8] = &[];
        assert!(read_frame(&mut empty, 1024, 1024).unwrap().is_none());

        let mut truncated: &[u8] = &[0x01, 0x02];
        let err = read_frame(&mut truncated, 1024, 1024).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[cfg(feature = "engine-transcribe")]
    #[test]
    fn decode_pcm_payload_checked_enforces_exact_length_and_bounds() {
        let good = [0.0f32, 0.5f32].map(f32::to_le_bytes).concat();
        assert_eq!(
            decode_pcm_payload_checked(&good, Some(2), 16).unwrap(),
            vec![0.0, 0.5]
        );
        assert!(decode_pcm_payload_checked(&good, Some(3), 16).is_err());
        assert!(decode_pcm_payload_checked(&good, Some(u32::MAX), 16).is_err());
        assert!(decode_pcm_payload_checked(&good, Some(2), 4).is_err());
        assert!(decode_pcm_payload_checked(&[0, 1, 2], None, 16).is_err());
    }

    #[cfg(feature = "engine-transcribe")]
    #[test]
    fn early_cancel_queue_retains_and_bounds_pre_admission_ids() {
        let q = Mutex::new(VecDeque::new());
        record_early_cancel(&q, 42);
        record_early_cancel(&q, 42);
        assert!(take_early_cancel(&q, 42));
        assert!(!take_early_cancel(&q, 42));

        for id in 1..=(MAX_EARLY_CANCELS as u64 + 10) {
            record_early_cancel(&q, id);
        }
        assert_eq!(q.lock().unwrap().len(), MAX_EARLY_CANCELS);
        assert!(!take_early_cancel(&q, 1));
        assert!(take_early_cancel(&q, MAX_EARLY_CANCELS as u64 + 10));
    }

    #[cfg(feature = "engine-transcribe")]
    #[test]
    fn crash_latch_counts_only_crashes_and_timeouts() {
        let mut latch = SessionCrashLatch::default();
        assert!(latch.allows_worker());
        assert!(!latch.record_error(&TranscribeWorkerError::Cancelled("esc".into())));
        assert!(!latch.record_error(&TranscribeWorkerError::PolicyRefused("linux".into())));
        assert!(!latch.record_error(&TranscribeWorkerError::EngineError("bad preset".into())));
        assert_eq!(latch.failure_count(), 0);

        // 1st crash allows 1 automatic restart.
        assert!(!latch.record_error(&TranscribeWorkerError::WorkerCrashed("sigkill".into())));
        assert!(latch.allows_worker());
        // 2nd qualifying failure trips the latch for the rest of the session.
        assert!(latch.record_error(&TranscribeWorkerError::TimedOut("2s".into())));
        assert!(!latch.allows_worker());
    }

    #[cfg(feature = "engine-transcribe")]
    #[test]
    fn trust_boundary_auth_blocks_linux_private_audio_even_without_spawn() {
        assert!(authorize_trust_boundary_for_os(AudioTrustBoundary::Standard, true).is_ok());
        assert!(
            authorize_trust_boundary_for_os(AudioTrustBoundary::PrivateRestricted, false).is_ok()
        );
        assert!(matches!(
            authorize_trust_boundary_for_os(AudioTrustBoundary::PrivateRestricted, true),
            Err(TranscribeWorkerError::PolicyRefused(_))
        ));
    }

    #[cfg(feature = "engine-transcribe")]
    #[test]
    fn supervisor_invalidates_stale_loading_generation_on_retire() {
        let sup = PersistentTranscribeSupervisor::new(Duration::from_secs(60));
        let key = PersistentWorkerKey {
            canonical_plugin_path: PathBuf::from("/opt/libminutes_transcribe.dylib"),
            expected_plugin_sha256: None,
            model_id: "parakeet-unified-en-0.6b-q8_0".into(),
            model_sha256: "abc".into(),
            allowed_backends: "auto".into(),
            trust_boundary: AudioTrustBoundary::Standard,
        };
        let (gen, old) = sup.begin_load(key.clone()).unwrap();
        assert!(old.is_none());
        assert_eq!(sup.state_label(), "loading");

        // Duplicate begin_load fails single-flight check.
        assert!(sup.begin_load(key).is_err());

        // retire_all invalidates the in-flight generation cleanly.
        sup.retire_all();
        assert_eq!(sup.state_label(), "empty");

        // Calling abort_load for the stale generation is a harmless no-op.
        sup.abort_load(gen);
        assert_eq!(sup.state_label(), "empty");
    }

    #[cfg(feature = "engine-transcribe")]
    #[test]
    fn begin_load_rejection_preserves_original_loading_key() {
        let sup = PersistentTranscribeSupervisor::new(Duration::from_secs(60));
        let key_a = PersistentWorkerKey {
            canonical_plugin_path: PathBuf::from("/opt/liba.dylib"),
            expected_plugin_sha256: Some("a".repeat(64)),
            model_id: "model-a".into(),
            model_sha256: "1".repeat(64),
            allowed_backends: "cpu".into(),
            trust_boundary: AudioTrustBoundary::Standard,
        };
        let key_b = PersistentWorkerKey {
            canonical_plugin_path: PathBuf::from("/opt/libb.dylib"),
            expected_plugin_sha256: Some("b".repeat(64)),
            model_id: "model-b".into(),
            model_sha256: "2".repeat(64),
            allowed_backends: "cpu".into(),
            trust_boundary: AudioTrustBoundary::Standard,
        };
        let (gen_a, _) = sup.begin_load(key_a.clone()).unwrap();
        assert!(sup.begin_load(key_b).is_err());

        // Supervisor must still hold key_a under gen_a so A can finish or abort cleanly.
        let (lock, _) = &*sup.inner;
        let guard = lock.lock().unwrap();
        assert!(matches!(
            &guard.state,
            SupervisorState::Loading { key, gen } if key == &key_a && *gen == gen_a
        ));
        drop(guard);

        sup.abort_load(gen_a);
        assert_eq!(sup.state_label(), "empty");
    }

    #[cfg(feature = "engine-transcribe")]
    #[test]
    fn worker_response_diagnostic_summary_redacts_transcript_sentinels() {
        const SENTINEL: &str = "PRIVATE_DICTATION_SENTINEL_73912";
        let run_resp = WorkerResponse::RunOk {
            envelope: crate::transcribe_plugin::TranscribeRunEnvelope {
                schema_version: 1,
                status: "ok".into(),
                was_truncated: false,
                model_id: "m".into(),
                model_sha256: "0".repeat(64),
                backend_used: "cpu".into(),
                detected_language: None,
                timestamp_granularity: "none".into(),
                text: SENTINEL.into(),
                segments: Vec::new(),
                timings_ms: crate::transcribe_plugin::TranscribeTimings {
                    load: 0.0,
                    mel: 0.0,
                    encode: 0.0,
                    decode: 0.0,
                },
            },
        };
        let stream_resp = WorkerResponse::StreamUpdate {
            req_id: 7,
            stream_id: 3,
            update: crate::transcribe_plugin::PluginStreamUpdate {
                schema_version: 1,
                revision: 2,
                state: "active".into(),
                committed_text: SENTINEL.into(),
                tentative_text: SENTINEL.into(),
                full_text: SENTINEL.into(),
                committed_changed: true,
                tentative_changed: true,
                is_final: false,
                was_aborted: false,
                truncated: false,
                input_received_ms: 500,
                audio_committed_ms: 200,
                buffered_ms: 300,
                error_kind: None,
            },
        };
        assert!(!run_resp.diagnostic_summary().contains(SENTINEL));
        assert!(!stream_resp.diagnostic_summary().contains(SENTINEL));
        assert!(stream_resp.diagnostic_summary().contains("req_id=7"));
        assert!(stream_resp.diagnostic_summary().contains("stream_id=3"));
    }

    #[cfg(feature = "engine-transcribe")]
    #[test]
    fn release_lost_lease_clears_leased_slot() {
        let sup = PersistentTranscribeSupervisor::new(Duration::from_secs(60));
        let key = PersistentWorkerKey {
            canonical_plugin_path: PathBuf::from("/opt/lib.dylib"),
            expected_plugin_sha256: Some("a".repeat(64)),
            model_id: "m".into(),
            model_sha256: "1".repeat(64),
            allowed_backends: "cpu".into(),
            trust_boundary: AudioTrustBoundary::Standard,
        };
        {
            let (lock, _) = &*sup.inner;
            let mut guard = lock.lock().unwrap();
            guard.state = SupervisorState::Leased {
                key,
                gen: 42,
                retire_on_return: false,
            };
        }
        assert_eq!(sup.state_label(), "leased");
        sup.release_lost_lease(42);
        assert_eq!(sup.state_label(), "empty");
    }

    #[cfg(all(feature = "engine-transcribe", target_os = "linux"))]
    #[test]
    fn linux_private_audio_cannot_cross_child_boundary() {
        let cfg = WorkerSpawnConfig {
            executable: PathBuf::from("/bin/true"),
            plugin_path: PathBuf::from("/nonexistent/libminutes_transcribe.so"),
            plugin_sha256: None,
            allowed_backends: "cpu".into(),
            trust_boundary: AudioTrustBoundary::PrivateRestricted,
        };
        assert!(matches!(
            SupervisedTranscribeWorker::spawn(&cfg),
            Err(TranscribeWorkerError::PolicyRefused(_))
        ));
    }
}
