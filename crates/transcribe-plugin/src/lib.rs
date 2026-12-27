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

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use transcribe_cpp::{
    Backend, BackendMask, CancelToken, DeviceType, Error, Model, ModelOptions, RunOptions,
    SessionOptions, TimestampKind, Transcript,
};

/// C ABI version implemented by this plugin. Must match
/// `MINUTES_TRANSCRIBE_ABI_VERSION` in `include/minutes_transcribe.h`.
pub const MINUTES_TRANSCRIBE_ABI_VERSION: u32 = 1;

/// Maximum PCM samples accepted per `minutes_transcribe_run_pcm` call:
/// 60 seconds at 16 kHz mono.
pub const MAX_TRANSCRIBE_SAMPLES: usize = 16_000 * 60;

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
    plugin_version: &'static str,
    transcribe_cpp_version: String,
    transcribe_cpp_commit: String,
    debug_dump_neutralized: bool,
    devices: Vec<ProbeDevice>,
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

struct OpRegistry {
    max_seen_op_id: u64,
    active: HashMap<u64, CancelToken>,
}

impl OpRegistry {
    fn new() -> Self {
        Self {
            max_seen_op_id: 0,
            active: HashMap::new(),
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
        self.active.insert(op_id, token);
        Ok(())
    }

    fn finish(&mut self, op_id: u64) {
        self.active.remove(&op_id);
    }

    fn cancel(&self, op_id: u64) -> bool {
        if let Some(token) = self.active.get(&op_id) {
            token.cancel();
            true
        } else {
            false
        }
    }
}

struct Engine {
    next_model_id: AtomicU64,
    models: Mutex<HashMap<u64, Arc<ModelSlot>>>,
    ops: Mutex<OpRegistry>,
}

impl Engine {
    fn new() -> Self {
        Self {
            next_model_id: AtomicU64::new(1),
            models: Mutex::new(HashMap::new()),
            ops: Mutex::new(OpRegistry::new()),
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
        let ops = eng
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
    }
}
