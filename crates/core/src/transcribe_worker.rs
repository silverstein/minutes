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
use std::sync::{Arc, Mutex};
#[cfg(feature = "engine-transcribe")]
use std::thread::JoinHandle;
#[cfg(feature = "engine-transcribe")]
use std::time::{Duration, Instant};

#[cfg(feature = "engine-transcribe")]
use serde::{Deserialize, Serialize};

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
    LoadModel {
        request: crate::transcribe_plugin::PluginModelLoadRequest,
    },
    RunPcm {
        model_id: u64,
        op_id: u64,
        options: crate::transcribe_plugin::PluginRunOptions,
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
    ModelLoaded {
        model_id: u64,
    },
    RunOk {
        envelope: crate::transcribe_plugin::TranscribeRunEnvelope,
    },
    Ok,
    Error {
        message: String,
    },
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
enum WorkerJob {
    Probe,
    LoadModel {
        request: crate::transcribe_plugin::PluginModelLoadRequest,
    },
    RunPcm {
        model_id: u64,
        op_id: u64,
        pcm: Vec<f32>,
        options: crate::transcribe_plugin::PluginRunOptions,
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
    let engine = match api.create_engine() {
        Ok(e) => Arc::new(e),
        Err(e) => {
            emit_startup_error(&stdout, format!("engine create failed: {e}"));
            return 75;
        }
    };

    // Execute blocking model load / inference on a dedicated thread so the
    // stdin reader stays responsive to `WorkerRequest::Cancel { op_id }`
    // control frames in real time (Astra P1 #8).
    let (job_tx, job_rx) = mpsc::channel::<WorkerJob>();
    let exec_engine = Arc::clone(&engine);
    let exec_stdout = Arc::clone(&stdout);
    let exec_thread = std::thread::Builder::new()
        .name("minutes-transcribe-worker-exec".into())
        .spawn(move || {
            for job in job_rx {
                let resp = match job {
                    WorkerJob::Probe => match api.probe() {
                        Ok(probe) => WorkerResponse::ProbeOk { probe },
                        Err(message) => WorkerResponse::Error { message },
                    },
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
                                    Ok(model_id) => WorkerResponse::ModelLoaded { model_id },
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
                    } => match exec_engine.run_pcm(model_id, op_id, &pcm, &options) {
                        Ok(envelope) => WorkerResponse::RunOk { envelope },
                        Err(message) => WorkerResponse::Error { message },
                    },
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
                let _ = engine.cancel_op(op_id);
            }
            WorkerRequest::Probe => {
                if job_tx.send(WorkerJob::Probe).is_err() {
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
            } => {
                if payload.len() % 4 != 0 {
                    let _ = send_response_locked(
                        &stdout,
                        &WorkerResponse::Error {
                            message: format!("unaligned PCM byte length {}", payload.len()),
                        },
                    );
                } else {
                    let pcm: Vec<f32> = payload
                        .chunks_exact(4)
                        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                        .collect();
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

/// Persistent supervised transcribe worker owning one isolated child process.
#[cfg(feature = "engine-transcribe")]
pub struct SupervisedTranscribeWorker {
    child: Child,
    writer_tx: Option<Sender<WriteJob>>,
    responses: Receiver<Result<WorkerResponse, String>>,
    _reader_thread: JoinHandle<()>,
    _writer_thread: JoinHandle<()>,
    active_op_id: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    next_op_id: u64,
    dead: bool,
}

#[cfg(feature = "engine-transcribe")]
impl std::fmt::Debug for SupervisedTranscribeWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupervisedTranscribeWorker")
            .field("pid", &self.child.id())
            .field("next_op_id", &self.next_op_id)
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
            child,
            writer_tx: Some(writer_tx),
            responses: rx,
            _reader_thread: reader_thread,
            _writer_thread: writer_thread,
            active_op_id: Arc::new(AtomicU64::new(0)),
            cancelled: Arc::new(AtomicBool::new(false)),
            next_op_id: 1,
            dead: false,
        })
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
                "unexpected probe response: {other:?}"
            ))),
        }
    }

    pub fn load_model(
        &mut self,
        request: crate::transcribe_plugin::PluginModelLoadRequest,
        deadline: Duration,
    ) -> Result<u64, TranscribeWorkerError> {
        match self.send_and_wait(&WorkerRequest::LoadModel { request }, &[], deadline)? {
            WorkerResponse::ModelLoaded { model_id } => Ok(model_id),
            WorkerResponse::Error { message } => Err(TranscribeWorkerError::EngineError(message)),
            other => Err(TranscribeWorkerError::WorkerCrashed(format!(
                "unexpected load response: {other:?}"
            ))),
        }
    }

    pub fn run_pcm(
        &mut self,
        model_id: u64,
        pcm: &[f32],
        options: crate::transcribe_plugin::PluginRunOptions,
        deadline: Duration,
    ) -> Result<crate::transcribe_plugin::TranscribeRunEnvelope, TranscribeWorkerError> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(TranscribeWorkerError::Cancelled(
                "worker operation cancelled before dispatch".into(),
            ));
        }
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
                "unexpected run response: {other:?}"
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
                "unexpected unload response: {other:?}"
            ))),
        }
    }

    /// Gracefully shut down the worker, falling back to `kill_and_reap`.
    pub fn shutdown(mut self) {
        if !self.dead {
            let _ = self.send_and_wait(&WorkerRequest::Shutdown, &[], Duration::from_secs(3));
        }
        self.kill_and_reap();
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
