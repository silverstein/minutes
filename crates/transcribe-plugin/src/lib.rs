//! Isolated `transcribe.cpp` speech engine plugin for Minutes (RFC 0010).
//!
//! # Isolation & Safety Contract
//!
//! - Statically links `transcribe-cpp` (and its private `ggml`) inside this
//!   `cdylib`, isolating it from the host's `whisper-rs` (`ggml`) and `ort`.
//! - Links `cpp/transcribe_debug_noop.cpp` with `+whole-archive` ahead of
//!   `libtranscribe.a` so upstream `src/transcribe-debug.cpp` (and its
//!   `TRANSCRIBE_DUMP_DIR` env hook + unsynchronized globals) is never linked
//!   into production artifacts.
//! - Uses opaque non-zero `uint64_t` model and operation IDs owned by a single
//!   `Engine` struct so concurrent `cancel_op` / `model_unload` calls can never
//!   cause use-after-free.
//! - Every `extern "C"` entry point wraps its entire body in `catch_unwind`.

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};
use transcribe_cpp::{
    Backend, BackendMask, CancelToken, CommitPolicy, DeviceType, Error, Feature, Model,
    ModelOptions, ParakeetBufferedStreamOptions, RunOptions, SessionOptions, StreamExtension,
    StreamOptions, StreamState, TimestampKind, Transcript,
};

/// C ABI version implemented by this plugin. Must match
/// `MINUTES_TRANSCRIBE_ABI_VERSION` in `include/minutes_transcribe.h`.
pub const MINUTES_TRANSCRIBE_ABI_VERSION: u32 = 1;

/// Optional streaming extension C ABI version (RFC 0011 Section 3).
/// Must match `MINUTES_TRANSCRIBE_STREAM_ABI_VERSION` in `include/minutes_transcribe.h`.
pub const MINUTES_TRANSCRIBE_STREAM_ABI_VERSION: u32 = 1;

/// Maximum PCM samples accepted per `minutes_transcribe_run_pcm` call:
/// 60 seconds at 16 kHz mono.
pub const MAX_TRANSCRIBE_SAMPLES: usize = 16_000 * 60;

/// Maximum PCM samples accepted per `minutes_transcribe_stream_feed` call:
/// 4 seconds at 16 kHz mono (64,000 samples * 4 bytes = 256,000 bytes = 250 KiB).
pub const MAX_STREAM_FEED_SAMPLES: usize = 16_000 * 4;

/// Exact byte ceiling corresponding to `MAX_STREAM_FEED_SAMPLES` (`256_000` bytes).
pub const MAX_STREAM_FEED_BYTES: usize = MAX_STREAM_FEED_SAMPLES * std::mem::size_of::<f32>();

/// Hard cumulative audio ceiling per streaming session: 180 seconds at 16 kHz mono.
pub const MAX_STREAM_TOTAL_SAMPLES: usize = 16_000 * 180;

/// Maximum serialized JSON output size (4 MiB).
pub const MAX_OUTPUT_JSON_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of custom vocabulary terms per decode call.
pub const MAX_VOCABULARY_TERMS: usize = 512;

/// Maximum UTF-8 byte length of any single vocabulary term.
pub const MAX_VOCABULARY_TERM_BYTES: usize = 128;

/// Timestamp overshoot tolerance past audio duration (seconds) allowed for
/// frame-padding rounding before rejecting as corrupted.
const TIMESTAMP_OVERSHOOT_TOLERANCE_SECS: f64 = 1.0;

static STARTUP_INIT: OnceLock<Result<(), String>> = OnceLock::new();

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct InitRequest {
    allowed_backends: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LoadRequest {
    model_path: String,
    #[serde(default)]
    model_id: String,
    #[serde(default)]
    model_sha256: String,
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    no_mmap: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RunRequest {
    language: Option<String>,
    threads: Option<i32>,
    timestamps: Option<String>,
    vocabulary: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ProbeResponse {
    abi_version: u32,
    stream_abi_version: u32,
    plugin_version: &'static str,
    transcribe_cpp_version: String,
    transcribe_cpp_commit: String,
    debug_dump_neutralized: bool,
    devices: Vec<ProbeDevice>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StreamBeginRequest {
    preset: Option<String>,
    language: Option<String>,
    threads: Option<i32>,
    commit_policy: Option<String>,
    max_audio_samples: Option<u64>,
    vocabulary: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct StreamEnvelope {
    schema_version: u32,
    revision: i32,
    state: &'static str,
    committed_text: String,
    tentative_text: String,
    full_text: String,
    committed_changed: bool,
    tentative_changed: bool,
    is_final: bool,
    was_aborted: bool,
    truncated: bool,
    input_received_ms: i64,
    audio_committed_ms: i64,
    buffered_ms: i64,
    error_kind: Option<&'static str>,
}

enum StreamCmd {
    Feed {
        pcm: Vec<f32>,
        reply: mpsc::SyncSender<Result<(StreamEnvelope, bool), String>>,
    },
    Finalize {
        reply: mpsc::SyncSender<Result<StreamEnvelope, String>>,
    },
    Reset,
}

struct StreamHandle {
    op_id: u64,
    cancel: CancelToken,
    max_audio_samples: usize,
    total_samples: usize,
    terminal: bool,
    tx: Option<mpsc::SyncSender<StreamCmd>>,
    join: Option<JoinHandle<()>>,
}

struct StreamSlot {
    cancel: CancelToken,
    inner: Mutex<StreamHandle>,
}

impl StreamHandle {
    fn shutdown_and_join(&mut self) {
        self.cancel.cancel();
        if let Some(tx) = self.tx.take() {
            let _ = tx.try_send(StreamCmd::Reset);
            drop(tx);
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.terminal = true;
    }
}

#[derive(Debug, Serialize)]
struct ProbeDevice {
    name: String,
    description: String,
    kind: String,
    device_type: &'static str,
    memory_total: u64,
    memory_free: u64,
}

#[derive(Debug, Serialize)]
struct RunEnvelope {
    schema_version: u32,
    status: &'static str,
    was_truncated: bool,
    model_id: String,
    model_sha256: String,
    backend_used: String,
    detected_language: Option<String>,
    timestamp_granularity: &'static str,
    text: String,
    segments: Vec<EnvelopeSegment>,
    timings_ms: EnvelopeTimings,
}

#[derive(Debug, Serialize)]
struct EnvelopeSegment {
    start_secs: f64,
    end_secs: f64,
    text: String,
    confidence: Option<f32>,
    words: Vec<EnvelopeWord>,
}

#[derive(Debug, Serialize)]
struct EnvelopeWord {
    start_secs: f64,
    end_secs: f64,
    text: String,
    confidence: Option<f32>,
}

#[derive(Debug, Serialize)]
struct EnvelopeTimings {
    load: f32,
    mel: f32,
    encode: f32,
    decode: f32,
}

enum ModelState {
    Idle,
    Running { op_id: u64, cancel: CancelToken },
    Closing,
    Closed,
}

struct ModelSlot {
    model: Model,
    model_id_name: String,
    model_sha256: String,
    backend_used: String,
    state: Mutex<ModelState>,
}

const MAX_EARLY_CANCELS: usize = 64;

struct OpRegistry {
    max_seen_op_id: u64,
    active: HashMap<u64, CancelToken>,
    early_cancels: VecDeque<u64>,
}

impl OpRegistry {
    fn new() -> Self {
        Self {
            max_seen_op_id: 0,
            active: HashMap::new(),
            early_cancels: VecDeque::new(),
        }
    }

    fn admit(&mut self, op_id: u64, token: CancelToken) -> Result<(), String> {
        if op_id == 0 {
            return Err("op_id must be non-zero".to_string());
        }
        if op_id <= self.max_seen_op_id {
            return Err(format!(
                "op_id ({op_id}) must be strictly greater than previously admitted op_id ({})",
                self.max_seen_op_id
            ));
        }
        self.max_seen_op_id = op_id;
        // Reconcile any early cancellation atomically before exposing the op (Astra P2-14).
        if let Some(pos) = self.early_cancels.iter().position(|&id| id == op_id) {
            self.early_cancels.remove(pos);
            token.cancel();
        }
        self.active.insert(op_id, token);
        Ok(())
    }

    fn finish(&mut self, op_id: u64) {
        self.active.remove(&op_id);
    }

    fn cancel(&mut self, op_id: u64) -> bool {
        if let Some(token) = self.active.get(&op_id) {
            token.cancel();
            true
        } else {
            if op_id > self.max_seen_op_id && !self.early_cancels.contains(&op_id) {
                if self.early_cancels.len() >= MAX_EARLY_CANCELS {
                    self.early_cancels.pop_front();
                }
                self.early_cancels.push_back(op_id);
            }
            false
        }
    }
}

struct Engine {
    next_model_id: AtomicU64,
    next_stream_id: AtomicU64,
    models: Mutex<HashMap<u64, Arc<ModelSlot>>>,
    ops: Mutex<OpRegistry>,
    streams: Mutex<HashMap<u64, Arc<StreamSlot>>>,
}

impl Engine {
    fn new() -> Self {
        Self {
            next_model_id: AtomicU64::new(1),
            next_stream_id: AtomicU64::new(1),
            models: Mutex::new(HashMap::new()),
            ops: Mutex::new(OpRegistry::new()),
            streams: Mutex::new(HashMap::new()),
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Signal cancellation across all streams first so active feeds wake
        // up immediately, then lock and join each actor before dropping models.
        let slots: Vec<Arc<StreamSlot>> = self
            .streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain()
            .map(|(_, s)| s)
            .collect();
        for slot in &slots {
            slot.cancel.cancel();
        }
        for slot in slots {
            let mut locked = slot
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            locked.shutdown_and_join();
        }
    }
}

struct OwnedLeaseGuard {
    ops: *const Mutex<OpRegistry>,
    slot: Arc<ModelSlot>,
    op_id: u64,
}

// SAFETY: Only constructed inside a stream actor thread owned and joined by
// `Engine::drop` before `Engine` (and its `ops` mutex) is freed.
unsafe impl Send for OwnedLeaseGuard {}

impl Drop for OwnedLeaseGuard {
    fn drop(&mut self) {
        let ops = unsafe { &*self.ops };
        ops.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .finish(self.op_id);

        let mut state = self
            .slot
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match *state {
            ModelState::Running { op_id, .. } if op_id == self.op_id => {
                *state = ModelState::Idle;
            }
            ModelState::Closing => {
                *state = ModelState::Closed;
            }
            _ => {}
        }
    }
}

struct RunGuard<'a> {
    engine: &'a Engine,
    slot: Arc<ModelSlot>,
    op_id: u64,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.engine
            .ops
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .finish(self.op_id);

        let mut state = self
            .slot
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match *state {
            ModelState::Running { op_id, .. } if op_id == self.op_id => {
                *state = ModelState::Idle;
            }
            ModelState::Closing => {
                *state = ModelState::Closed;
            }
            _ => {}
        }
    }
}

/// Write a UTF-8 safe, NUL-terminated error message into `err_buf` without
/// splitting multi-byte codepoints.
fn write_err(err_buf: *mut c_char, err_len: usize, msg: &str) {
    if err_buf.is_null() || err_len == 0 {
        return;
    }
    let clean = msg.replace('\0', " ");
    let max_bytes = err_len - 1;
    let mut end = clean.len().min(max_bytes);
    while end > 0 && !clean.is_char_boundary(end) {
        end -= 1;
    }
    let bytes = &clean.as_bytes()[..end];
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), err_buf.cast::<u8>(), bytes.len());
        *err_buf.add(bytes.len()) = 0;
    }
}

fn cstr_opt<'a>(ptr: *const c_char) -> Result<Option<&'a str>, String> {
    if ptr.is_null() {
        return Ok(None);
    }
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| "input string is not valid UTF-8".to_string())?;
    Ok(Some(s))
}

fn cstr_req<'a>(ptr: *const c_char, name: &str) -> Result<&'a str, String> {
    cstr_opt(ptr)?.ok_or_else(|| format!("{name} must not be NULL"))
}

fn into_c_string(s: String) -> Result<*mut c_char, String> {
    if s.len() > MAX_OUTPUT_JSON_BYTES {
        return Err(format!(
            "serialized output ({} bytes) exceeds limit ({MAX_OUTPUT_JSON_BYTES} bytes)",
            s.len()
        ));
    }
    let c = CString::new(s).map_err(|_| "output JSON contained interior NUL".to_string())?;
    Ok(c.into_raw())
}

fn parse_backend(spec: Option<&str>) -> Result<Backend, String> {
    match spec.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("auto") => Ok(Backend::Auto),
        Some("cpu") => Ok(Backend::Cpu),
        Some("metal") => Ok(Backend::Metal),
        Some("vulkan") => Ok(Backend::Vulkan),
        Some(other) => Err(format!("unsupported backend: {other}")),
    }
}

fn parse_backend_mask(spec: Option<&str>) -> Result<BackendMask, String> {
    let backend = parse_backend(spec)?;
    Ok(BackendMask::for_backend(backend))
}

fn parse_timestamp_kind(spec: Option<&str>) -> Result<TimestampKind, String> {
    match spec.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("word") => Ok(TimestampKind::Word),
        Some("segment") => Ok(TimestampKind::Segment),
        Some("auto") => Ok(TimestampKind::Auto),
        Some("none") => Ok(TimestampKind::None),
        Some(other) => Err(format!("unsupported timestamps granularity: {other}")),
    }
}

fn timestamp_granularity_str(kind: TimestampKind) -> &'static str {
    match kind {
        TimestampKind::None => "none",
        TimestampKind::Auto => "auto",
        TimestampKind::Segment => "segment",
        TimestampKind::Word => "word",
        TimestampKind::Token => "token",
    }
}

fn device_type_str(dt: DeviceType) -> &'static str {
    match dt {
        DeviceType::Cpu => "cpu",
        DeviceType::Gpu => "gpu",
        DeviceType::Igpu => "igpu",
        DeviceType::Accel => "accel",
        DeviceType::Unknown => "unknown",
    }
}

fn ensure_startup_init(init_req: Option<InitRequest>) -> Result<(), String> {
    let res = STARTUP_INIT.get_or_init(|| {
        // Silence native/ggml stderr/stdout emission once at startup before any
        // model or thread exists (RFC 0010 Section 3.2, issue #163).
        transcribe_cpp::disable_logging();

        let mask = match init_req
            .as_ref()
            .and_then(|r| r.allowed_backends.as_deref())
        {
            Some(spec) => parse_backend_mask(Some(spec))?,
            None => BackendMask::ALL,
        };
        transcribe_cpp::init_backends_with(None::<&Path>, mask)
            .map_err(|e| format!("failed to initialize compute backends: {e}"))?;
        Ok(())
    });
    res.clone()
}

fn validate_and_convert_ms(ms: i64, max_secs: f64) -> Result<f64, String> {
    if ms < 0 {
        return Err(format!("negative timestamp from engine: {ms} ms"));
    }
    let secs = (ms as f64) / 1000.0;
    if !secs.is_finite() {
        return Err("non-finite timestamp from engine".to_string());
    }
    if secs > max_secs + TIMESTAMP_OVERSHOOT_TOLERANCE_SECS {
        return Err(format!(
            "timestamp {secs:.3}s exceeds audio duration {max_secs:.3}s"
        ));
    }
    Ok(secs.min(max_secs))
}

fn build_envelope(
    transcript: Transcript,
    status: &'static str,
    was_truncated: bool,
    slot: &ModelSlot,
    audio_secs: f64,
) -> Result<RunEnvelope, String> {
    let mut segments = Vec::with_capacity(transcript.segments.len());

    if transcript.segments.is_empty() && !transcript.text.trim().is_empty() {
        let mut words = Vec::with_capacity(transcript.words.len());
        for w in &transcript.words {
            let start = validate_and_convert_ms(w.t0_ms, audio_secs)?;
            let end = validate_and_convert_ms(w.t1_ms, audio_secs)?;
            if end < start {
                return Err(format!("inverted word timestamp: {start:.3}s > {end:.3}s"));
            }
            words.push(EnvelopeWord {
                start_secs: start,
                end_secs: end,
                text: w.text.clone(),
                confidence: None,
            });
        }
        segments.push(EnvelopeSegment {
            start_secs: words.first().map_or(0.0, |w| w.start_secs),
            end_secs: words.last().map_or(audio_secs, |w| w.end_secs),
            text: transcript.text.clone(),
            confidence: None,
            words,
        });
    } else {
        for (seg_idx, seg) in transcript.segments.iter().enumerate() {
            let seg_start = validate_and_convert_ms(seg.t0_ms, audio_secs)?;
            let seg_end = validate_and_convert_ms(seg.t1_ms, audio_secs)?;
            if seg_end < seg_start {
                return Err(format!(
                    "inverted segment timestamp: {seg_start:.3}s > {seg_end:.3}s"
                ));
            }

            let mut words = Vec::new();
            if seg.first_word >= 0 && seg.n_words > 0 {
                let first = seg.first_word as usize;
                let count = seg.n_words as usize;
                let end_idx = first.saturating_add(count).min(transcript.words.len());
                if first < transcript.words.len() {
                    for w in &transcript.words[first..end_idx] {
                        let ws = validate_and_convert_ms(w.t0_ms, audio_secs)?;
                        let we = validate_and_convert_ms(w.t1_ms, audio_secs)?;
                        if we < ws {
                            return Err(format!("inverted word timestamp: {ws:.3}s > {we:.3}s"));
                        }
                        words.push(EnvelopeWord {
                            start_secs: ws,
                            end_secs: we,
                            text: w.text.clone(),
                            confidence: None,
                        });
                    }
                }
            } else if !transcript.words.is_empty() {
                for w in transcript
                    .words
                    .iter()
                    .filter(|w| w.seg_index == seg_idx as i32)
                {
                    let ws = validate_and_convert_ms(w.t0_ms, audio_secs)?;
                    let we = validate_and_convert_ms(w.t1_ms, audio_secs)?;
                    if we < ws {
                        return Err(format!("inverted word timestamp: {ws:.3}s > {we:.3}s"));
                    }
                    words.push(EnvelopeWord {
                        start_secs: ws,
                        end_secs: we,
                        text: w.text.clone(),
                        confidence: None,
                    });
                }
            }

            segments.push(EnvelopeSegment {
                start_secs: seg_start,
                end_secs: seg_end,
                text: seg.text.clone(),
                confidence: None,
                words,
            });
        }
    }

    Ok(RunEnvelope {
        schema_version: 1,
        status,
        was_truncated,
        model_id: slot.model_id_name.clone(),
        model_sha256: slot.model_sha256.clone(),
        backend_used: slot.backend_used.clone(),
        detected_language: transcript.language,
        timestamp_granularity: timestamp_granularity_str(transcript.timestamp_kind),
        text: transcript.text,
        segments,
        timings_ms: EnvelopeTimings {
            load: transcript.timings.load_ms,
            mel: transcript.timings.mel_ms,
            encode: transcript.timings.encode_ms,
            decode: transcript.timings.decode_ms,
        },
    })
}

/// Report the C ABI version implemented by this plugin.
#[no_mangle]
pub extern "C" fn minutes_transcribe_abi_version() -> u32 {
    MINUTES_TRANSCRIBE_ABI_VERSION
}

/// Free a UTF-8 string returned by this plugin. Safe to call with NULL.
///
/// # Safety
/// `ptr` must be NULL or a pointer previously returned by this plugin that has
/// not already been freed.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_free_string(ptr: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() {
            unsafe {
                drop(CString::from_raw(ptr));
            }
        }
    }));
}

/// Startup-only initialization. Returns 0 on success, non-zero on error.
///
/// # Safety
/// `init_json` must be NULL or a valid NUL-terminated C string. `err_buf` must
/// be NULL or point to `err_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_init(
    init_json: *const c_char,
    err_buf: *mut c_char,
    err_len: usize,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
        let req = match cstr_opt(init_json)? {
            Some(s) if !s.trim().is_empty() => Some(
                serde_json::from_str::<InitRequest>(s)
                    .map_err(|e| format!("invalid init_json: {e}"))?,
            ),
            _ => None,
        };
        ensure_startup_init(req)
    }));

    match res {
        Ok(Ok(())) => 0,
        Ok(Err(msg)) => {
            let _ = catch_unwind(AssertUnwindSafe(|| write_err(err_buf, err_len, &msg)));
            1
        }
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                write_err(err_buf, err_len, "panic inside minutes_transcribe_init")
            }));
            2
        }
    }
}

/// Return a newly allocated JSON string describing plugin version and compute devices.
///
/// # Safety
/// `err_buf` must be NULL or point to `err_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_probe_json(
    err_buf: *mut c_char,
    err_len: usize,
) -> *mut c_char {
    let res = catch_unwind(AssertUnwindSafe(|| -> Result<*mut c_char, String> {
        ensure_startup_init(None)?;
        let devices = transcribe_cpp::devices()
            .into_iter()
            .map(|d| ProbeDevice {
                name: d.name,
                description: d.description,
                kind: d.kind,
                device_type: device_type_str(d.device_type),
                memory_total: d.memory_total,
                memory_free: d.memory_free,
            })
            .collect();

        let payload = ProbeResponse {
            abi_version: MINUTES_TRANSCRIBE_ABI_VERSION,
            stream_abi_version: MINUTES_TRANSCRIBE_STREAM_ABI_VERSION,
            plugin_version: env!("CARGO_PKG_VERSION"),
            transcribe_cpp_version: transcribe_cpp::version().to_string(),
            transcribe_cpp_commit: transcribe_cpp::version_commit().to_string(),
            debug_dump_neutralized: true,
            devices,
        };
        let json =
            serde_json::to_string(&payload).map_err(|e| format!("probe serialize failed: {e}"))?;
        into_c_string(json)
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(msg)) => {
            let _ = catch_unwind(AssertUnwindSafe(|| write_err(err_buf, err_len, &msg)));
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                write_err(
                    err_buf,
                    err_len,
                    "panic inside minutes_transcribe_probe_json",
                )
            }));
            std::ptr::null_mut()
        }
    }
}

/// Create an opaque engine instance owning model and active-operation tables.
///
/// # Safety
/// `err_buf` must be NULL or point to `err_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_engine_create(
    err_buf: *mut c_char,
    err_len: usize,
) -> *mut c_void {
    let res = catch_unwind(AssertUnwindSafe(|| -> Result<*mut c_void, String> {
        ensure_startup_init(None)?;
        Ok(Box::into_raw(Box::new(Engine::new())).cast::<c_void>())
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(msg)) => {
            let _ = catch_unwind(AssertUnwindSafe(|| write_err(err_buf, err_len, &msg)));
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                write_err(
                    err_buf,
                    err_len,
                    "panic inside minutes_transcribe_engine_create",
                )
            }));
            std::ptr::null_mut()
        }
    }
}

/// Destroy an engine instance. Safe to call with NULL.
///
/// # Safety
/// `engine` must be NULL or a live pointer returned by
/// `minutes_transcribe_engine_create` with no concurrent callers using it.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_engine_destroy(engine: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !engine.is_null() {
            unsafe {
                drop(Box::from_raw(engine.cast::<Engine>()));
            }
        }
    }));
}

/// Load a GGUF model into `engine`. Returns a non-zero `model_id` on success, or 0 on error.
///
/// # Safety
/// `engine` must be NULL or a live engine handle; `load_json` must be NULL or a
/// valid NUL-terminated C string; `err_buf` must be NULL or `err_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_model_load(
    engine: *mut c_void,
    load_json: *const c_char,
    err_buf: *mut c_char,
    err_len: usize,
) -> u64 {
    let res = catch_unwind(AssertUnwindSafe(|| -> Result<u64, String> {
        if engine.is_null() {
            return Err("engine must not be NULL".to_string());
        }
        ensure_startup_init(None)?;
        let raw_json = cstr_req(load_json, "load_json")?;
        let req: LoadRequest =
            serde_json::from_str(raw_json).map_err(|e| format!("invalid load_json: {e}"))?;

        let path_str = req.model_path.trim();
        if path_str.is_empty() {
            return Err("model_path must not be empty".to_string());
        }
        let path = Path::new(path_str);
        if !path.is_file() {
            return Err("model_path does not exist or is not a regular file".to_string());
        }

        let backend = parse_backend(req.backend.as_deref())?;
        let opts = ModelOptions {
            backend,
            device: None,
            no_mmap: req.no_mmap,
            metadata_only: false,
        };

        let model =
            Model::load_with(path, &opts).map_err(|e| format!("failed to load model: {e}"))?;
        let backend_used = model.backend().to_string();
        let model_id_name = if req.model_id.trim().is_empty() {
            model.variant().to_string()
        } else {
            req.model_id
        };

        let slot = Arc::new(ModelSlot {
            model,
            model_id_name,
            model_sha256: req.model_sha256,
            backend_used,
            state: Mutex::new(ModelState::Idle),
        });

        let eng = unsafe { &*engine.cast::<Engine>() };
        let id = eng.next_model_id.fetch_add(1, Ordering::Relaxed);
        if id == 0 {
            return Err("model_id counter overflowed".to_string());
        }
        let mut models = eng
            .models
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        models.insert(id, slot);
        Ok(id)
    }));

    match res {
        Ok(Ok(id)) => id,
        Ok(Err(msg)) => {
            let _ = catch_unwind(AssertUnwindSafe(|| write_err(err_buf, err_len, &msg)));
            0
        }
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                write_err(
                    err_buf,
                    err_len,
                    "panic inside minutes_transcribe_model_load",
                )
            }));
            0
        }
    }
}

/// Close admission for `model_id`, cancel any active op on it, and remove from the table.
///
/// # Safety
/// `engine` must be NULL or a live engine handle.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_model_unload(
    engine: *mut c_void,
    model_id: u64,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| -> i32 {
        if engine.is_null() || model_id == 0 {
            return -1;
        }
        let eng = unsafe { &*engine.cast::<Engine>() };
        let slot = {
            let mut models = eng
                .models
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            models.remove(&model_id)
        };
        let Some(slot) = slot else {
            return 1;
        };
        let mut state = slot
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state {
            ModelState::Running { cancel, .. } => {
                cancel.cancel();
                *state = ModelState::Closing;
            }
            ModelState::Idle | ModelState::Closing | ModelState::Closed => {
                *state = ModelState::Closed;
            }
        }
        0
    }));

    res.unwrap_or(-2)
}

/// Cooperatively cancel an active operation ID. Returns 0 if signaled, 1 if stale/unknown, -1 on bad args.
///
/// # Safety
/// `engine` must be NULL or a live engine handle.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_cancel_op(engine: *mut c_void, op_id: u64) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| -> i32 {
        if engine.is_null() || op_id == 0 {
            return -1;
        }
        let eng = unsafe { &*engine.cast::<Engine>() };
        let mut ops = eng
            .ops
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if ops.cancel(op_id) {
            0
        } else {
            1
        }
    }));

    res.unwrap_or(-2)
}

/// Synchronously transcribe a bounded 16 kHz mono f32 PCM slice.
///
/// # Safety
/// `engine` must be NULL or a live engine handle; `samples` must point to at
/// least `sample_count` readable `f32` values; `run_options_json` must be NULL
/// or a valid NUL-terminated C string; `err_buf` must be NULL or `err_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_run_pcm(
    engine: *mut c_void,
    model_id: u64,
    op_id: u64,
    samples: *const f32,
    sample_count: usize,
    run_options_json: *const c_char,
    err_buf: *mut c_char,
    err_len: usize,
) -> *mut c_char {
    let res = catch_unwind(AssertUnwindSafe(|| -> Result<*mut c_char, String> {
        if engine.is_null() {
            return Err("engine must not be NULL".to_string());
        }
        if model_id == 0 {
            return Err("model_id must be non-zero".to_string());
        }
        if op_id == 0 {
            return Err("op_id must be non-zero".to_string());
        }
        if samples.is_null() {
            return Err("samples must not be NULL".to_string());
        }
        if sample_count == 0 {
            return Err("sample_count must be greater than zero".to_string());
        }
        if sample_count > MAX_TRANSCRIBE_SAMPLES {
            return Err(format!(
                "sample_count ({sample_count}) exceeds per-call limit ({MAX_TRANSCRIBE_SAMPLES})"
            ));
        }
        if i32::try_from(sample_count).is_err() {
            return Err("sample_count exceeds i32::MAX".to_string());
        }

        let pcm = unsafe { std::slice::from_raw_parts(samples, sample_count) };
        if pcm.iter().any(|s| !s.is_finite()) {
            return Err("samples contain NaN or infinite values".to_string());
        }
        if pcm.iter().any(|&s| !(-1.0..=1.0).contains(&s)) {
            return Err("samples must be within [-1.0, 1.0]".to_string());
        }

        let req = match cstr_opt(run_options_json)? {
            Some(s) if !s.trim().is_empty() => serde_json::from_str::<RunRequest>(s)
                .map_err(|e| format!("invalid run_options_json: {e}"))?,
            _ => RunRequest::default(),
        };

        if req.vocabulary.len() > MAX_VOCABULARY_TERMS {
            return Err(format!(
                "vocabulary count ({}) exceeds limit ({MAX_VOCABULARY_TERMS})",
                req.vocabulary.len()
            ));
        }
        if req
            .vocabulary
            .iter()
            .any(|t| t.len() > MAX_VOCABULARY_TERM_BYTES)
        {
            return Err(format!(
                "vocabulary term exceeds {MAX_VOCABULARY_TERM_BYTES} bytes"
            ));
        }

        let timestamps = parse_timestamp_kind(req.timestamps.as_deref())?;

        let eng = unsafe { &*engine.cast::<Engine>() };
        let slot = {
            let models = eng
                .models
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            models
                .get(&model_id)
                .cloned()
                .ok_or_else(|| format!("unknown model_id: {model_id}"))?
        };

        let cancel = CancelToken::new();
        {
            let mut ops = eng
                .ops
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ops.admit(op_id, cancel.clone())?;
        }

        // Transition model slot state Idle -> Running(op_id). If this fails,
        // remove op_id from active ops before returning.
        {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match *state {
                ModelState::Idle => {
                    *state = ModelState::Running {
                        op_id,
                        cancel: cancel.clone(),
                    };
                }
                ModelState::Running { op_id: busy_op, .. } => {
                    let mut ops = eng
                        .ops
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    ops.finish(op_id);
                    return Err(format!("model busy: operation {busy_op} is active"));
                }
                ModelState::Closing | ModelState::Closed => {
                    let mut ops = eng
                        .ops
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    ops.finish(op_id);
                    return Err("model is unloading or closed".to_string());
                }
            }
        }

        // RAII guard ensures active_ops cleanup and state transition on every exit path.
        let _guard = RunGuard {
            engine: eng,
            slot: Arc::clone(&slot),
            op_id,
        };

        let mut sess_opts = SessionOptions::default();
        if let Some(threads) = req.threads {
            if threads > 0 {
                sess_opts.n_threads = threads;
            }
        }
        let mut session = slot
            .model
            .session_with(&sess_opts)
            .map_err(|e| format!("failed to create session: {e}"))?;
        session.set_cancel_token(&cancel);

        let run_opts = RunOptions {
            timestamps,
            language: req.language.filter(|l| !l.trim().is_empty()),
            vocabulary: req.vocabulary,
            ..Default::default()
        };

        let audio_secs = (sample_count as f64) / 16_000.0;
        let (transcript, status, was_truncated) = match session.run(pcm, &run_opts) {
            Ok(t) => {
                let trunc = session.was_truncated();
                (t, "ok", trunc)
            }
            Err(Error::Aborted { partial, .. }) => {
                (partial.map(|p| *p).unwrap_or_default(), "aborted", true)
            }
            Err(Error::OutputTruncated { partial, .. }) => {
                (partial.map(|p| *p).unwrap_or_default(), "truncated", true)
            }
            Err(Error::OutputRepetition { partial, .. }) => {
                (partial.map(|p| *p).unwrap_or_default(), "repetition", true)
            }
            Err(other) => return Err(format!("transcription failed: {other}")),
        };

        let envelope = build_envelope(transcript, status, was_truncated, &slot, audio_secs)?;
        let json = serde_json::to_string(&envelope)
            .map_err(|e| format!("result serialize failed: {e}"))?;
        into_c_string(json)
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(msg)) => {
            let _ = catch_unwind(AssertUnwindSafe(|| write_err(err_buf, err_len, &msg)));
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                write_err(err_buf, err_len, "panic inside minutes_transcribe_run_pcm")
            }));
            std::ptr::null_mut()
        }
    }
}

/// Report the optional streaming extension C ABI version.
#[no_mangle]
pub extern "C" fn minutes_transcribe_stream_abi_version() -> u32 {
    MINUTES_TRANSCRIBE_STREAM_ABI_VERSION
}

fn stream_state_str(state: StreamState) -> &'static str {
    match state {
        StreamState::Idle => "idle",
        StreamState::Active => "active",
        StreamState::Finished => "finished",
        StreamState::Failed => "failed",
    }
}

fn parse_stream_preset(spec: Option<&str>) -> Result<ParakeetBufferedStreamOptions, String> {
    match spec.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("70-2-2") => Ok(ParakeetBufferedStreamOptions {
            left_ms: Some(5600),
            chunk_ms: Some(160),
            right_ms: Some(160),
        }),
        Some("70-1-1") => Ok(ParakeetBufferedStreamOptions {
            left_ms: Some(5600),
            chunk_ms: Some(80),
            right_ms: Some(80),
        }),
        Some("70-2-4") => Ok(ParakeetBufferedStreamOptions {
            left_ms: Some(5600),
            chunk_ms: Some(160),
            right_ms: Some(320),
        }),
        Some("70-7-7") => Ok(ParakeetBufferedStreamOptions {
            left_ms: Some(5600),
            chunk_ms: Some(560),
            right_ms: Some(560),
        }),
        Some("70-13-13") => Ok(ParakeetBufferedStreamOptions {
            left_ms: Some(5600),
            chunk_ms: Some(1040),
            right_ms: Some(1040),
        }),
        Some(other) => Err(format!(
            "unsupported streaming preset '{other}'; expected one of: 70-1-1, 70-2-2, 70-2-4, 70-7-7, 70-13-13"
        )),
    }
}

fn parse_commit_policy(spec: Option<&str>) -> Result<CommitPolicy, String> {
    match spec.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("auto") => Ok(CommitPolicy::Auto),
        Some(other) => Err(format!(
            "unsupported commit_policy '{other}'; expected 'auto'"
        )),
    }
}

fn validate_pcm_slice(pcm: &[f32], max_samples: usize, label: &str) -> Result<(), String> {
    if pcm.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if pcm.len() > max_samples {
        return Err(format!(
            "{label} ({}) exceeds per-call limit ({max_samples})",
            pcm.len()
        ));
    }
    if i32::try_from(pcm.len()).is_err() {
        return Err(format!("{label} exceeds i32::MAX"));
    }
    if pcm.iter().any(|s| !s.is_finite()) {
        return Err("samples contain NaN or infinite values".to_string());
    }
    if pcm.iter().any(|&s| !(-1.0..=1.0).contains(&s)) {
        return Err("samples must be within [-1.0, 1.0]".to_string());
    }
    Ok(())
}

fn validate_vocabulary(vocab: &[String]) -> Result<(), String> {
    if vocab.len() > MAX_VOCABULARY_TERMS {
        return Err(format!(
            "vocabulary count ({}) exceeds limit ({MAX_VOCABULARY_TERMS})",
            vocab.len()
        ));
    }
    if vocab.iter().any(|t| t.len() > MAX_VOCABULARY_TERM_BYTES) {
        return Err(format!(
            "vocabulary term exceeds {MAX_VOCABULARY_TERM_BYTES} bytes"
        ));
    }
    Ok(())
}

fn stream_error_kind(
    state: StreamState,
    was_aborted: bool,
    truncated: bool,
    last_status: Option<&Error>,
) -> Option<&'static str> {
    if was_aborted || matches!(last_status, Some(Error::Aborted { .. })) {
        return Some("aborted");
    }
    if matches!(last_status, Some(Error::OutputRepetition { .. })) {
        return Some("output_repetition");
    }
    if truncated || matches!(last_status, Some(Error::OutputTruncated { .. })) {
        return Some("output_truncated");
    }
    if state == StreamState::Failed || last_status.is_some() {
        return Some("failed");
    }
    None
}

fn release_admission_on_fail(eng: &Engine, slot: &Arc<ModelSlot>, op_id: u64) {
    eng.ops
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .finish(op_id);
    let mut state = slot
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match *state {
        ModelState::Running { op_id: cur, .. } if cur == op_id => {
            *state = ModelState::Idle;
        }
        ModelState::Closing => {
            *state = ModelState::Closed;
        }
        _ => {}
    }
}

/// Begin a streaming session inside an owning per-stream actor thread (RFC 0011).
///
/// # Safety
/// `engine` must be NULL or a live engine handle; `options_json` must be NULL or
/// a valid NUL-terminated C string; `err_buf` must be NULL or `err_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_stream_begin(
    engine: *mut c_void,
    model_id: u64,
    op_id: u64,
    options_json: *const c_char,
    err_buf: *mut c_char,
    err_len: usize,
) -> u64 {
    let res = catch_unwind(AssertUnwindSafe(|| -> Result<u64, String> {
        if engine.is_null() {
            return Err("engine must not be NULL".to_string());
        }
        if model_id == 0 {
            return Err("model_id must be non-zero".to_string());
        }
        if op_id == 0 {
            return Err("op_id must be non-zero".to_string());
        }

        let req = match cstr_opt(options_json)? {
            Some(s) if !s.trim().is_empty() => serde_json::from_str::<StreamBeginRequest>(s)
                .map_err(|e| format!("invalid options_json: {e}"))?,
            _ => StreamBeginRequest::default(),
        };

        let preset_opts = parse_stream_preset(req.preset.as_deref())?;
        let commit_policy = parse_commit_policy(req.commit_policy.as_deref())?;
        validate_vocabulary(&req.vocabulary)?;

        let max_audio_samples = match req.max_audio_samples {
            Some(0) => return Err("max_audio_samples must be greater than zero".to_string()),
            Some(n) => {
                let n = usize::try_from(n)
                    .map_err(|_| "max_audio_samples exceeds platform usize".to_string())?;
                if n > MAX_STREAM_TOTAL_SAMPLES {
                    return Err(format!(
                        "max_audio_samples ({n}) exceeds ceiling ({MAX_STREAM_TOTAL_SAMPLES})"
                    ));
                }
                n
            }
            None => MAX_STREAM_TOTAL_SAMPLES,
        };

        let eng = unsafe { &*engine.cast::<Engine>() };
        let slot = {
            let models = eng
                .models
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            models
                .get(&model_id)
                .cloned()
                .ok_or_else(|| format!("unknown model_id: {model_id}"))?
        };

        let caps = slot
            .model
            .capabilities()
            .map_err(|e| format!("failed to probe model capabilities: {e}"))?;
        if !caps.supports_streaming {
            return Err(format!(
                "model '{}' does not support streaming",
                slot.model_id_name
            ));
        }

        // Canonical vocabulary ONLY when supported; never pass spelling
        // replacement extensions (RFC 0011, Astra P2-2).
        let vocab = if slot.model.supports(Feature::Vocabulary) {
            req.vocabulary
        } else {
            Vec::new()
        };

        let cancel = CancelToken::new();
        {
            let mut ops = eng
                .ops
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ops.admit(op_id, cancel.clone())?;
        }

        {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match *state {
                ModelState::Idle => {
                    *state = ModelState::Running {
                        op_id,
                        cancel: cancel.clone(),
                    };
                }
                ModelState::Running { op_id: busy_op, .. } => {
                    eng.ops
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .finish(op_id);
                    return Err(format!("model busy: operation {busy_op} is active"));
                }
                ModelState::Closing | ModelState::Closed => {
                    eng.ops
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .finish(op_id);
                    return Err("model is unloading or closed".to_string());
                }
            }
        }

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<StreamCmd>(1);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let ops_ptr: *const Mutex<OpRegistry> = &eng.ops;
        let ops_ptr_usize = ops_ptr as usize;
        let slot_for_actor = Arc::clone(&slot);
        let cancel_for_actor = cancel.clone();
        let threads = req.threads;
        let language = req.language.filter(|l| !l.trim().is_empty());

        let join = std::thread::Builder::new()
            .name(format!("minutes-tx-stream-{op_id}"))
            .spawn(move || {
                let _lease = OwnedLeaseGuard {
                    ops: ops_ptr_usize as *const Mutex<OpRegistry>,
                    slot: Arc::clone(&slot_for_actor),
                    op_id,
                };

                let mut sess_opts = SessionOptions::default();
                if let Some(t) = threads {
                    if t > 0 {
                        sess_opts.n_threads = t;
                    }
                }
                let mut session = match slot_for_actor.model.session_with(&sess_opts) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("failed to create session: {e}")));
                        return;
                    }
                };
                session.set_cancel_token(&cancel_for_actor);

                let run_opts = RunOptions {
                    language,
                    vocabulary: vocab,
                    ..Default::default()
                };
                let stream_opts = StreamOptions {
                    commit_policy,
                    stable_prefix_agreement_n: 0,
                    family: Some(StreamExtension::ParakeetBuffered(preset_opts)),
                };

                let mut stream = match session.stream(&run_opts, &stream_opts) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("failed to start stream: {e}")));
                        return;
                    }
                };

                // Signal successful begin BEFORE publishing stream_id.
                if ready_tx.send(Ok(())).is_err() {
                    return;
                }

                let mut last_update = transcribe_cpp::StreamUpdate::default();

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        StreamCmd::Feed { pcm, reply } => match stream.feed(&pcm) {
                            Ok(update) => {
                                last_update = update;
                                let text = stream.text();
                                let st = stream.state();
                                let aborted = stream.was_aborted();
                                let last_err = stream.last_status();
                                let terminal =
                                    matches!(st, StreamState::Failed | StreamState::Finished);
                                let err_kind =
                                    stream_error_kind(st, aborted, false, last_err.as_ref());
                                let env = StreamEnvelope {
                                    schema_version: 1,
                                    revision: update.revision,
                                    state: stream_state_str(st),
                                    committed_text: text.committed,
                                    tentative_text: text.tentative,
                                    full_text: text.full,
                                    committed_changed: update.committed_changed,
                                    tentative_changed: update.tentative_changed,
                                    is_final: update.is_final,
                                    was_aborted: aborted,
                                    truncated: false,
                                    input_received_ms: update.input_received_ms,
                                    audio_committed_ms: update.audio_committed_ms,
                                    buffered_ms: update.buffered_ms,
                                    error_kind: err_kind,
                                };
                                let _ = reply.send(Ok((env, terminal)));
                                if terminal {
                                    drop(stream);
                                    return;
                                }
                            }
                            Err(e) => {
                                let st = stream.state();
                                let aborted = stream.was_aborted();
                                let last_err = stream.last_status();
                                let terminal = st == StreamState::Failed || aborted;
                                if terminal {
                                    let text = stream.text();
                                    let err_kind = stream_error_kind(
                                        st,
                                        aborted,
                                        false,
                                        last_err.as_ref().or(Some(&e)),
                                    );
                                    let env = StreamEnvelope {
                                        schema_version: 1,
                                        revision: last_update.revision,
                                        state: stream_state_str(st),
                                        committed_text: text.committed,
                                        tentative_text: text.tentative,
                                        full_text: text.full,
                                        committed_changed: false,
                                        tentative_changed: false,
                                        is_final: false,
                                        was_aborted: aborted,
                                        truncated: matches!(
                                            e,
                                            Error::OutputTruncated { .. }
                                                | Error::OutputRepetition { .. }
                                        ),
                                        input_received_ms: last_update.input_received_ms,
                                        audio_committed_ms: last_update.audio_committed_ms,
                                        buffered_ms: last_update.buffered_ms,
                                        error_kind: err_kind,
                                    };
                                    let _ = reply.send(Ok((env, true)));
                                    drop(stream);
                                    return;
                                }
                                let _ = reply.send(Err(format!("stream_feed failed: {e}")));
                            }
                        },
                        StreamCmd::Finalize { reply } => {
                            let fin_res = stream.finalize();
                            let text = stream.text();
                            let st = stream.state();
                            let aborted = stream.was_aborted();
                            let last_err = stream.last_status();
                            let rev = stream.revision();
                            // Drop `stream` to end the mutable borrow on `session`
                            // before inspecting `session.was_truncated()` (Astra P1-2).
                            drop(stream);
                            let truncated = session.was_truncated()
                                || matches!(
                                    fin_res,
                                    Err(Error::OutputTruncated { .. })
                                        | Err(Error::OutputRepetition { .. })
                                );

                            let (update, fin_err) = match fin_res {
                                Ok(u) => (u, None),
                                Err(e) => (last_update, Some(e)),
                            };
                            let err_kind = stream_error_kind(
                                st,
                                aborted,
                                truncated,
                                last_err.as_ref().or(fin_err.as_ref()),
                            );
                            let env = StreamEnvelope {
                                schema_version: 1,
                                revision: if fin_err.is_none() {
                                    update.revision
                                } else {
                                    rev
                                },
                                state: stream_state_str(st),
                                committed_text: text.committed,
                                tentative_text: text.tentative,
                                full_text: text.full,
                                committed_changed: update.committed_changed,
                                tentative_changed: update.tentative_changed,
                                is_final: fin_err.is_none() && update.is_final,
                                was_aborted: aborted,
                                truncated,
                                input_received_ms: update.input_received_ms,
                                audio_committed_ms: update.audio_committed_ms,
                                buffered_ms: update.buffered_ms,
                                error_kind: err_kind,
                            };
                            let _ = reply.send(Ok(env));
                            return;
                        }
                        StreamCmd::Reset => {
                            drop(stream);
                            return;
                        }
                    }
                }
            });

        let join = match join {
            Ok(j) => j,
            Err(e) => {
                release_admission_on_fail(eng, &slot, op_id);
                return Err(format!("failed to spawn stream actor: {e}"));
            }
        };

        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => {
                let _ = join.join();
                return Err(msg);
            }
            Err(_) => {
                let _ = join.join();
                return Err("stream actor exited before signaling ready".to_string());
            }
        }

        let stream_id = eng.next_stream_id.fetch_add(1, Ordering::Relaxed);
        if stream_id == 0 {
            let mut tmp = StreamHandle {
                op_id,
                cancel,
                max_audio_samples,
                total_samples: 0,
                terminal: false,
                tx: Some(cmd_tx),
                join: Some(join),
            };
            tmp.shutdown_and_join();
            return Err("stream_id counter overflowed".to_string());
        }

        let slot = Arc::new(StreamSlot {
            cancel: cancel.clone(),
            inner: Mutex::new(StreamHandle {
                op_id,
                cancel,
                max_audio_samples,
                total_samples: 0,
                terminal: false,
                tx: Some(cmd_tx),
                join: Some(join),
            }),
        });
        eng.streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(stream_id, slot);
        Ok(stream_id)
    }));

    match res {
        Ok(Ok(id)) => id,
        Ok(Err(msg)) => {
            let _ = catch_unwind(AssertUnwindSafe(|| write_err(err_buf, err_len, &msg)));
            0
        }
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                write_err(
                    err_buf,
                    err_len,
                    "panic inside minutes_transcribe_stream_begin",
                )
            }));
            0
        }
    }
}

/// Feed 1..64000 samples of 16 kHz mono float32 PCM in [-1.0, 1.0] to `stream_id`.
///
/// # Safety
/// `engine` must be NULL or a live engine handle; `samples` must point to at
/// least `n_samples` readable `f32` values; `err_buf` must be NULL or `err_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_stream_feed(
    engine: *mut c_void,
    stream_id: u64,
    samples: *const f32,
    n_samples: usize,
    err_buf: *mut c_char,
    err_len: usize,
) -> *mut c_char {
    let res = catch_unwind(AssertUnwindSafe(|| -> Result<*mut c_char, String> {
        if engine.is_null() {
            return Err("engine must not be NULL".to_string());
        }
        if stream_id == 0 {
            return Err("stream_id must be non-zero".to_string());
        }
        if samples.is_null() {
            return Err("samples must not be NULL".to_string());
        }
        if n_samples == 0 || n_samples > MAX_STREAM_FEED_SAMPLES {
            return Err(format!(
                "n_samples ({n_samples}) out of bounds [1, {MAX_STREAM_FEED_SAMPLES}]"
            ));
        }

        let pcm = unsafe { std::slice::from_raw_parts(samples, n_samples) };
        validate_pcm_slice(pcm, MAX_STREAM_FEED_SAMPLES, "n_samples")?;

        let eng = unsafe { &*engine.cast::<Engine>() };
        let slot = eng
            .streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&stream_id)
            .cloned()
            .ok_or_else(|| format!("unknown or closed stream_id: {stream_id}"))?;

        let (env, terminal) = {
            let mut locked = slot
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if locked.terminal {
                return Err(format!("stream {stream_id} is already finished or failed"));
            }
            let next_total = locked
                .total_samples
                .checked_add(n_samples)
                .ok_or_else(|| "cumulative stream sample count overflowed".to_string())?;
            if next_total > locked.max_audio_samples {
                return Err(format!(
                    "cumulative stream samples ({next_total}) exceeds ceiling ({})",
                    locked.max_audio_samples
                ));
            }
            let tx = locked
                .tx
                .clone()
                .ok_or_else(|| format!("stream {stream_id} is closed"))?;
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            tx.send(StreamCmd::Feed {
                pcm: pcm.to_vec(),
                reply: reply_tx,
            })
            .map_err(|_| format!("stream {stream_id} actor exited unexpectedly"))?;
            let outcome = reply_rx
                .recv()
                .map_err(|_| format!("stream {stream_id} actor disconnected during feed"))??;
            locked.total_samples = next_total;
            if outcome.1 {
                locked.shutdown_and_join();
            }
            outcome
        };

        if terminal {
            eng.streams
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&stream_id);
        }

        let json = serde_json::to_string(&env)
            .map_err(|e| format!("stream JSON serialize failed: {e}"))?;
        into_c_string(json)
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(msg)) => {
            let _ = catch_unwind(AssertUnwindSafe(|| write_err(err_buf, err_len, &msg)));
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                write_err(
                    err_buf,
                    err_len,
                    "panic inside minutes_transcribe_stream_feed",
                )
            }));
            std::ptr::null_mut()
        }
    }
}

/// Flush buffered audio, inspect `session.was_truncated()`, retire `stream_id`,
/// and release the model lease.
///
/// # Safety
/// `engine` must be NULL or a live engine handle; `err_buf` must be NULL or `err_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_stream_finalize(
    engine: *mut c_void,
    stream_id: u64,
    err_buf: *mut c_char,
    err_len: usize,
) -> *mut c_char {
    let res = catch_unwind(AssertUnwindSafe(|| -> Result<*mut c_char, String> {
        if engine.is_null() {
            return Err("engine must not be NULL".to_string());
        }
        if stream_id == 0 {
            return Err("stream_id must be non-zero".to_string());
        }

        let eng = unsafe { &*engine.cast::<Engine>() };
        let slot = eng
            .streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&stream_id)
            .ok_or_else(|| format!("unknown or closed stream_id: {stream_id}"))?;

        let env = {
            let mut locked = slot
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if locked.terminal {
                return Err(format!("stream {stream_id} is already finished or failed"));
            }
            let tx = locked
                .tx
                .take()
                .ok_or_else(|| format!("stream {stream_id} is closed"))?;
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            let send_res = tx.send(StreamCmd::Finalize { reply: reply_tx });
            drop(tx);
            let outcome = match send_res {
                Ok(()) => reply_rx
                    .recv()
                    .map_err(|_| format!("stream {stream_id} actor disconnected during finalize")),
                Err(_) => Err(format!("stream {stream_id} actor exited before finalize")),
            };
            locked.shutdown_and_join();
            outcome??
        };

        let json = serde_json::to_string(&env)
            .map_err(|e| format!("stream JSON serialize failed: {e}"))?;
        into_c_string(json)
    }));

    match res {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(msg)) => {
            let _ = catch_unwind(AssertUnwindSafe(|| write_err(err_buf, err_len, &msg)));
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                write_err(
                    err_buf,
                    err_len,
                    "panic inside minutes_transcribe_stream_finalize",
                )
            }));
            std::ptr::null_mut()
        }
    }
}

/// Signal cancellation, retire `stream_id`, join its actor, and release its lease.
/// Returns 0 if reset, 1 if stale/unknown (safe no-op), negative on invalid args/panic.
///
/// # Safety
/// `engine` must be NULL or a live engine handle.
#[no_mangle]
pub unsafe extern "C" fn minutes_transcribe_stream_reset(
    engine: *mut c_void,
    stream_id: u64,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| -> i32 {
        if engine.is_null() || stream_id == 0 {
            return -1;
        }
        let eng = unsafe { &*engine.cast::<Engine>() };
        let slot = eng
            .streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&stream_id);
        let Some(slot) = slot else {
            return 1;
        };
        // Signal cancellation OUTSIDE `slot.inner` so a concurrent in-flight
        // `stream_feed` holding the mutex is interrupted immediately (Astra P1-5).
        slot.cancel.cancel();
        let mut locked = slot
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = locked.op_id;
        locked.shutdown_and_join();
        0
    }));

    res.unwrap_or(-2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_err_truncates_utf8_safely_and_nul_terminates() {
        // Multi-byte UTF-8 ("é" is 2 bytes, "🚀" is 4 bytes).
        let msg = "aé🚀z";
        let mut buf = [0x55 as c_char; 5]; // room for 4 bytes + NUL -> "aé" (3 bytes) fits, "🚀" won't split.
        write_err(buf.as_mut_ptr(), buf.len(), msg);
        let cstr = unsafe { CStr::from_ptr(buf.as_ptr()) };
        assert_eq!(cstr.to_str().unwrap(), "aé");
    }

    #[test]
    fn write_err_handles_null_and_zero_len() {
        write_err(std::ptr::null_mut(), 16, "ignored");
        let mut buf = [0x42 as c_char; 1];
        write_err(buf.as_mut_ptr(), 0, "ignored");
        assert_eq!(buf[0], 0x42 as c_char);
        write_err(buf.as_mut_ptr(), 1, "abc");
        assert_eq!(buf[0], 0);
    }

    #[test]
    fn abi_validation_rejects_bad_arguments_cleanly() {
        assert_eq!(minutes_transcribe_abi_version(), 1);
        unsafe {
            minutes_transcribe_free_string(std::ptr::null_mut());
            minutes_transcribe_engine_destroy(std::ptr::null_mut());

            assert_eq!(
                minutes_transcribe_init(std::ptr::null(), std::ptr::null_mut(), 0),
                0
            );

            let mut err = [0 as c_char; 256];
            let probe = minutes_transcribe_probe_json(err.as_mut_ptr(), err.len());
            assert!(
                !probe.is_null(),
                "probe failed: {:?}",
                CStr::from_ptr(err.as_ptr())
            );
            let probe_str = CStr::from_ptr(probe).to_str().unwrap().to_string();
            minutes_transcribe_free_string(probe);
            let v: serde_json::Value = serde_json::from_str(&probe_str).unwrap();
            assert_eq!(v["abi_version"], 1);
            assert_eq!(v["stream_abi_version"], 1);
            assert_eq!(v["debug_dump_neutralized"], true);

            let eng = minutes_transcribe_engine_create(err.as_mut_ptr(), err.len());
            assert!(!eng.is_null());

            // Stale / unknown cancel is a safe no-op (returns 1).
            assert_eq!(minutes_transcribe_cancel_op(eng, 999), 1);
            assert_eq!(minutes_transcribe_cancel_op(eng, 0), -1);
            assert_eq!(minutes_transcribe_cancel_op(std::ptr::null_mut(), 1), -1);

            // Unload unknown model returns 1.
            assert_eq!(minutes_transcribe_model_unload(eng, 42), 1);

            // Reject NaN PCM.
            let nan_pcm = [0.0f32, f32::NAN, 0.0f32];
            let out = minutes_transcribe_run_pcm(
                eng,
                1,
                1,
                nan_pcm.as_ptr(),
                nan_pcm.len(),
                std::ptr::null(),
                err.as_mut_ptr(),
                err.len(),
            );
            assert!(out.is_null());
            let err_s = CStr::from_ptr(err.as_ptr()).to_str().unwrap();
            assert!(err_s.contains("NaN"), "unexpected error: {err_s}");

            // Reject out-of-range PCM (> 1.0 or < -1.0).
            let oob_pcm = [0.0f32, 1.5f32, -0.5f32];
            let out = minutes_transcribe_run_pcm(
                eng,
                1,
                1,
                oob_pcm.as_ptr(),
                oob_pcm.len(),
                std::ptr::null(),
                err.as_mut_ptr(),
                err.len(),
            );
            assert!(out.is_null());
            let err_s = CStr::from_ptr(err.as_ptr()).to_str().unwrap();
            assert!(err_s.contains("[-1.0, 1.0]"), "unexpected error: {err_s}");

            // Reject oversized PCM.
            let one = [0.0f32; 1];
            let out = minutes_transcribe_run_pcm(
                eng,
                1,
                2,
                one.as_ptr(),
                MAX_TRANSCRIBE_SAMPLES + 1,
                std::ptr::null(),
                err.as_mut_ptr(),
                err.len(),
            );
            assert!(out.is_null());
            let err_s = CStr::from_ptr(err.as_ptr()).to_str().unwrap();
            assert!(
                err_s.contains("exceeds per-call limit"),
                "unexpected error: {err_s}"
            );

            // Reject missing model file.
            let bad_load = CString::new(r#"{"model_path":"/nonexistent/model.gguf"}"#).unwrap();
            assert_eq!(
                minutes_transcribe_model_load(eng, bad_load.as_ptr(), err.as_mut_ptr(), err.len()),
                0
            );

            minutes_transcribe_engine_destroy(eng);
        }
    }

    #[test]
    fn op_registry_rejects_completed_and_reused_op_ids() {
        let mut reg = OpRegistry::new();
        let t1 = CancelToken::new();
        reg.admit(10, t1).unwrap();
        assert!(reg.cancel(10));
        reg.finish(10);
        // Stale cancel after finish is a no-op.
        assert!(!reg.cancel(10));
        // Reusing completed op_id 10 or any lower ID is rejected.
        assert!(reg.admit(10, CancelToken::new()).is_err());
        assert!(reg.admit(9, CancelToken::new()).is_err());
        // Strictly higher op_id is accepted.
        assert!(reg.admit(11, CancelToken::new()).is_ok());

        // Early cancellation arriving before admit marks the token cancelled atomically.
        assert!(!reg.cancel(15));
        let t15 = CancelToken::new();
        assert!(!t15.is_cancelled());
        reg.admit(15, t15.clone()).unwrap();
        assert!(t15.is_cancelled());
    }

    #[test]
    fn stream_slot_cancel_does_not_block_on_held_inner_mutex() {
        let cancel = CancelToken::new();
        let slot = Arc::new(StreamSlot {
            cancel: cancel.clone(),
            inner: Mutex::new(StreamHandle {
                op_id: 1,
                cancel,
                max_audio_samples: 16_000,
                total_samples: 0,
                terminal: false,
                tx: None,
                join: None,
            }),
        });
        let held = slot.inner.lock().unwrap();
        let slot_for_thread = Arc::clone(&slot);
        let j = std::thread::spawn(move || {
            slot_for_thread.cancel.cancel();
        });
        j.join().unwrap();
        assert!(held.cancel.is_cancelled());
        drop(held);
    }

    #[test]
    fn stream_extension_constants_and_validators() {
        assert_eq!(minutes_transcribe_stream_abi_version(), 1);
        assert_eq!(MAX_STREAM_FEED_SAMPLES, 64_000);
        assert_eq!(MAX_STREAM_FEED_BYTES, 256_000);
        assert_eq!(MAX_STREAM_TOTAL_SAMPLES, 16_000 * 180);

        assert!(parse_stream_preset(None).is_ok());
        assert!(parse_stream_preset(Some("70-1-1")).is_ok());
        assert!(parse_stream_preset(Some("70-2-2")).is_ok());
        assert!(parse_stream_preset(Some("70-13-13")).is_ok());
        // 70-1-0 excluded due to upstream WER regression (Astra P2-5).
        assert!(parse_stream_preset(Some("70-1-0")).is_err());
        assert!(parse_stream_preset(Some("bogus")).is_err());

        assert_eq!(stream_state_str(StreamState::Idle), "idle");
        assert_eq!(stream_state_str(StreamState::Active), "active");
        assert_eq!(stream_state_str(StreamState::Finished), "finished");
        assert_eq!(stream_state_str(StreamState::Failed), "failed");

        assert_eq!(
            stream_error_kind(StreamState::Finished, false, true, None),
            Some("output_truncated")
        );
        assert_eq!(
            stream_error_kind(StreamState::Failed, true, false, None),
            Some("aborted")
        );
        assert_eq!(
            stream_error_kind(StreamState::Finished, false, false, None),
            None
        );

        unsafe {
            let mut err = [0 as c_char; 256];
            let eng = minutes_transcribe_engine_create(err.as_mut_ptr(), err.len());
            assert!(!eng.is_null());

            // Stale / unknown stream reset is a safe no-op returning 1.
            assert_eq!(minutes_transcribe_stream_reset(eng, 999), 1);
            assert_eq!(minutes_transcribe_stream_reset(eng, 0), -1);
            assert_eq!(minutes_transcribe_stream_reset(std::ptr::null_mut(), 1), -1);

            // Reject excluded preset 70-1-0 at stream_begin.
            let bad_preset = CString::new(r#"{"preset":"70-1-0"}"#).unwrap();
            assert_eq!(
                minutes_transcribe_stream_begin(
                    eng,
                    1,
                    1,
                    bad_preset.as_ptr(),
                    err.as_mut_ptr(),
                    err.len()
                ),
                0
            );
            let err_s = CStr::from_ptr(err.as_ptr()).to_str().unwrap();
            assert!(err_s.contains("70-1-0"), "unexpected err: {err_s}");

            // Reject oversized feed chunk.
            let one = [0.0f32; 1];
            let out = minutes_transcribe_stream_feed(
                eng,
                1,
                one.as_ptr(),
                MAX_STREAM_FEED_SAMPLES + 1,
                err.as_mut_ptr(),
                err.len(),
            );
            assert!(out.is_null());

            // Reject finalizing unknown stream.
            assert!(
                minutes_transcribe_stream_finalize(eng, 1, err.as_mut_ptr(), err.len()).is_null()
            );

            minutes_transcribe_engine_destroy(eng);
        }
    }
}
