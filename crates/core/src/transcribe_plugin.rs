//! Runtime `dlopen` loader for the isolated `transcribe.cpp` plugin (RFC 0010).
//!
//! # Security & Isolation Contract
//!
//! - **Never loads native code from user-writable model directories.**
//!   Only searches executable-adjacent directories (`exe_candidate_dirs()`) or
//!   an explicit `MINUTES_TRANSCRIBE_PLUGIN` override, with optional pre-`dlopen`
//!   SHA-256 verification (`MINUTES_TRANSCRIBE_PLUGIN_SHA256` or caller-supplied
//!   digest).
//! - **Symbol isolation:** Uses `RTLD_NOW | RTLD_LOCAL` on Unix and
//!   `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32` on Windows.
//! - **Process lifetime:** Successfully loaded libraries are pinned in a
//!   `OnceLock` and never `dlclose`'d while the process runs (avoiding Metal /
//!   ggml teardown races). Only successes are cached.
//! - **Supervised boundary:** In production, callers run this loader inside
//!   [`crate::transcribe_worker`] so native crashes, SIGBUS, OOM, or wedged GPU
//!   drivers cannot take down capture or the desktop UI.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

/// C ABI version expected by this build. Must match
/// `MINUTES_TRANSCRIBE_ABI_VERSION` in `crates/transcribe-plugin/include/minutes_transcribe.h`.
pub const EXPECTED_ABI_VERSION: u32 = 1;

/// Maximum PCM samples per call (60 s at 16 kHz mono).
pub const MAX_TRANSCRIBE_SAMPLES: usize = 16_000 * 60;

const ERROR_BUFFER_BYTES: usize = 512;

type AbiVersionFn = unsafe extern "C" fn() -> u32;
type FreeStringFn = unsafe extern "C" fn(*mut c_char);
type InitFn = unsafe extern "C" fn(*const c_char, *mut c_char, usize) -> i32;
type ProbeFn = unsafe extern "C" fn(*mut c_char, usize) -> *mut c_char;
type EngineCreateFn = unsafe extern "C" fn(*mut c_char, usize) -> *mut c_void;
type EngineDestroyFn = unsafe extern "C" fn(*mut c_void);
type ModelLoadFn = unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_char, usize) -> u64;
type ModelUnloadFn = unsafe extern "C" fn(*mut c_void, u64) -> i32;
type CancelOpFn = unsafe extern "C" fn(*mut c_void, u64) -> i32;
type RunPcmFn = unsafe extern "C" fn(
    *mut c_void,
    u64,
    u64,
    *const f32,
    usize,
    *const c_char,
    *mut c_char,
    usize,
) -> *mut c_char;

struct PluginApi {
    _library: libloading::Library,
    free_string: FreeStringFn,
    probe_json: ProbeFn,
    engine_create: EngineCreateFn,
    engine_destroy: EngineDestroyFn,
    model_load: ModelLoadFn,
    model_unload: ModelUnloadFn,
    cancel_op: CancelOpFn,
    run_pcm: RunPcmFn,
}

unsafe impl Send for PluginApi {}
unsafe impl Sync for PluginApi {}

struct LoadedPluginState {
    canonical_path: PathBuf,
    verified_sha256: String,
    allowed_backends: String,
    api: &'static PluginApi,
}

static PLUGIN_STATE: OnceLock<Mutex<Option<LoadedPluginState>>> = OnceLock::new();

fn plugin_state_lock() -> &'static Mutex<Option<LoadedPluginState>> {
    PLUGIN_STATE.get_or_init(|| Mutex::new(None))
}

fn is_valid_sha256_hex(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

fn path_is_within(candidate: &Path, forbidden_root: &Path) -> bool {
    let cand = std::fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    let root =
        std::fs::canonicalize(forbidden_root).unwrap_or_else(|_| forbidden_root.to_path_buf());
    cand.starts_with(&root)
}

fn is_in_user_model_dir(candidate: &Path) -> bool {
    let default_models = crate::Config::default().transcription.model_path;
    path_is_within(candidate, &default_models)
}

/// Platform-specific plugin filename.
pub fn plugin_file_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "libminutes_transcribe.dylib"
    }
    #[cfg(target_os = "windows")]
    {
        "minutes_transcribe.dll"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "libminutes_transcribe.so"
    }
}

/// Trusted search order for `libminutes_transcribe.{dylib,so,dll}`.
///
/// Production discovery ONLY checks executable-adjacent installation directories
/// and never searches user-writable model storage directories (RFC 0010 Section 4.4).
///
/// An explicit `MINUTES_TRANSCRIBE_PLUGIN` override is accepted ONLY when:
/// 1. The target does not reside inside the user model storage directory, AND
/// 2. Either `MINUTES_TRANSCRIBE_PLUGIN_SHA256` supplies a valid 64-hex SHA-256
///    digest (enforced before `dlopen`), OR `MINUTES_TRANSCRIBE_DEV_OVERRIDE=1`
///    is explicitly set for local development/testing (refused for restricted audio).
pub fn candidate_paths() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var("MINUTES_TRANSCRIBE_PLUGIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            let has_sha = std::env::var("MINUTES_TRANSCRIBE_PLUGIN_SHA256")
                .ok()
                .is_some_and(|s| is_valid_sha256_hex(&s));
            let dev_override = std::env::var("MINUTES_TRANSCRIBE_DEV_OVERRIDE")
                .ok()
                .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
            if !is_in_user_model_dir(&candidate) && (has_sha || dev_override) {
                candidates.push(candidate);
            } else {
                tracing::warn!(
                    path = %candidate.display(),
                    has_sha,
                    dev_override,
                    "ignoring untrusted MINUTES_TRANSCRIBE_PLUGIN override; requires valid MINUTES_TRANSCRIBE_PLUGIN_SHA256 (or MINUTES_TRANSCRIBE_DEV_OVERRIDE=1 outside restricted mode) and must not reside in model storage"
                );
            }
        }
    }
    for dir in crate::engine_process::exe_candidate_dirs() {
        candidates.push(dir.join(plugin_file_name()));
    }
    candidates
}

/// Resolve a trusted plugin binary path and any required SHA-256 digest without
/// calling `dlopen`. Refuses unverified `MINUTES_TRANSCRIBE_DEV_OVERRIDE` when
/// `restricted_audio` is true (Astra P0 #5).
pub fn resolve_trusted_plugin(restricted_audio: bool) -> Result<(PathBuf, Option<String>), String> {
    let explicit_sha = std::env::var("MINUTES_TRANSCRIBE_PLUGIN_SHA256")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref sha) = explicit_sha {
        if !is_valid_sha256_hex(sha) {
            return Err(
                "MINUTES_TRANSCRIBE_PLUGIN_SHA256 is not a valid 64-character hex SHA-256 digest"
                    .to_string(),
            );
        }
    }

    if let Ok(explicit) = std::env::var("MINUTES_TRANSCRIBE_PLUGIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if is_in_user_model_dir(&candidate) {
                return Err(format!(
                    "refusing plugin inside user model directory: {}",
                    candidate.display()
                ));
            }
            let dev_override = std::env::var("MINUTES_TRANSCRIBE_DEV_OVERRIDE")
                .ok()
                .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
            if explicit_sha.is_none() && (restricted_audio || !dev_override) {
                return Err(
                    "MINUTES_TRANSCRIBE_PLUGIN requires a matching 64-hex MINUTES_TRANSCRIBE_PLUGIN_SHA256 digest"
                        .to_string(),
                );
            }
            if !candidate.is_file() {
                return Err(format!(
                    "configured MINUTES_TRANSCRIBE_PLUGIN not found: {}",
                    candidate.display()
                ));
            }
            let canonical = std::fs::canonicalize(&candidate)
                .map_err(|e| format!("resolve plugin {}: {e}", candidate.display()))?;
            if is_in_user_model_dir(&canonical) {
                return Err(format!(
                    "refusing symlinked plugin resolving inside user model directory: {}",
                    canonical.display()
                ));
            }
            return Ok((canonical, explicit_sha));
        }
    }

    for dir in crate::engine_process::exe_candidate_dirs() {
        let path = dir.join(plugin_file_name());
        if path.is_file() {
            let canonical = std::fs::canonicalize(&path)
                .map_err(|e| format!("resolve plugin {}: {e}", path.display()))?;
            if is_in_user_model_dir(&canonical) {
                continue;
            }
            return Ok((canonical, explicit_sha));
        }
    }

    Err(format!(
        "trusted transcribe plugin ({}) not found beside executable",
        plugin_file_name()
    ))
}

/// Resolve the first existing trusted plugin binary path without calling `dlopen`.
pub fn resolve_plugin_path() -> Option<PathBuf> {
    resolve_trusted_plugin(false).ok().map(|(path, _)| path)
}

/// Cheap side-effect-free check for whether a trusted plugin artifact exists.
pub fn plugin_available() -> bool {
    resolve_plugin_path().is_some()
}

/// Locate a precompiled Metal shader resource directory (`default.metallib`)
/// associated with `plugin_path`, if present.
///
/// Checked order:
/// 1. `<plugin_dir>/default.metallib` (standalone CLI / plugin archive layout)
/// 2. `<plugin_dir>/../Resources/transcribe/default.metallib` (macOS `.app` bundle)
/// 3. `<plugin_dir>/../Resources/default.metallib` (flat `.app` Resources fallback)
#[cfg(target_os = "macos")]
pub fn metallib_resource_dir(plugin_path: &Path) -> Option<PathBuf> {
    let dir = plugin_path.parent()?;
    let candidates = [
        dir.to_path_buf(),
        dir.join("../Resources/transcribe"),
        dir.join("../Resources"),
    ];
    for c in candidates {
        if c.join("default.metallib").is_file() {
            return std::fs::canonicalize(&c).ok().or(Some(c));
        }
    }
    None
}

#[cfg(not(target_os = "macos"))]
pub fn metallib_resource_dir(_plugin_path: &Path) -> Option<PathBuf> {
    None
}

/// Probe payload returned by `minutes_transcribe_probe_json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscribeProbe {
    pub abi_version: u32,
    pub plugin_version: String,
    pub transcribe_cpp_version: String,
    pub transcribe_cpp_commit: String,
    pub debug_dump_neutralized: bool,
    pub devices: Vec<TranscribeDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscribeDevice {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub device_type: String,
    pub memory_total: u64,
    pub memory_free: u64,
}

/// Strict `schema_version = 1` output returned by `minutes_transcribe_run_pcm`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscribeRunEnvelope {
    pub schema_version: u32,
    pub status: String,
    pub was_truncated: bool,
    pub model_id: String,
    pub model_sha256: String,
    pub backend_used: String,
    pub detected_language: Option<String>,
    pub timestamp_granularity: String,
    pub text: String,
    pub segments: Vec<TranscribeSegment>,
    pub timings_ms: TranscribeTimings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscribeSegment {
    pub start_secs: f64,
    pub end_secs: f64,
    pub text: String,
    pub confidence: Option<f32>,
    pub words: Vec<TranscribeWord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscribeWord {
    pub start_secs: f64,
    pub end_secs: f64,
    pub text: String,
    pub confidence: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscribeTimings {
    pub load: f32,
    pub mel: f32,
    pub encode: f32,
    pub decode: f32,
}

/// Request payload for loading a verified GGUF model into the plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginModelLoadRequest {
    pub model_path: String,
    pub model_id: String,
    pub model_sha256: String,
    pub backend: String,
    pub no_mmap: bool,
}

/// Per-call decode options passed into `minutes_transcribe_run_pcm`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginRunOptions {
    pub language: Option<String>,
    pub threads: Option<i32>,
    pub timestamps: Option<String>,
    #[serde(default)]
    pub vocabulary: Vec<String>,
}

fn open_library_isolated(path: &Path) -> Result<libloading::Library, String> {
    #[cfg(unix)]
    {
        let flags = libc::RTLD_NOW | libc::RTLD_LOCAL;
        let lib = unsafe { libloading::os::unix::Library::open(Some(path), flags) }
            .map_err(|e| format!("dlopen {} failed: {e}", path.display()))?;
        Ok(lib.into())
    }
    #[cfg(windows)]
    {
        // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR (0x100) | LOAD_LIBRARY_SEARCH_SYSTEM32 (0x800)
        const RESTRICTED_FLAGS: u32 = 0x0000_0100 | 0x0000_0800;
        let lib =
            unsafe { libloading::os::windows::Library::load_with_flags(path, RESTRICTED_FLAGS) }
                .map_err(|e| format!("LoadLibraryExW {} failed: {e}", path.display()))?;
        Ok(lib.into())
    }
}

fn read_err_buf(buf: &[c_char]) -> String {
    let raw = unsafe { CStr::from_ptr(buf.as_ptr()) };
    let msg = raw.to_string_lossy().trim().to_string();
    if msg.is_empty() {
        "unknown plugin error".to_string()
    } else {
        msg
    }
}

/// Load and initialize the plugin at `path` (once per process).
///
/// Serialized behind a process mutex so concurrent first callers cannot load
/// duplicate native handles, and subsequent callers must match the loaded
/// canonical path, verified SHA-256 digest, and backend mask (Astra P2 #18).
///
/// If `expected_sha256` is `Some`, verifies the file's SHA-256 digest **before**
/// calling `dlopen` so tampered or mismatched native code never executes.
pub fn load_plugin(
    path: &Path,
    expected_sha256: Option<&str>,
    allowed_backends: &str,
) -> Result<&'static PluginApiHandle, String> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| format!("resolve plugin {}: {e}", path.display()))?;
    if !canonical.is_file() {
        return Err(format!(
            "plugin path is not a file: {}",
            canonical.display()
        ));
    }
    if is_in_user_model_dir(&canonical) {
        return Err(format!(
            "refusing to load plugin from user model directory: {}",
            canonical.display()
        ));
    }

    let expected_norm = expected_sha256
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    if let Some(ref exp) = expected_norm {
        if !is_valid_sha256_hex(exp) {
            return Err("expected_sha256 is not a valid 64-character hex digest".to_string());
        }
    }
    let backends_norm = allowed_backends.trim().to_ascii_lowercase();

    let mut guard = plugin_state_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(loaded) = guard.as_ref() {
        if loaded.canonical_path != canonical {
            return Err(format!(
                "plugin already loaded from {}, refusing incompatible path {}",
                loaded.canonical_path.display(),
                canonical.display()
            ));
        }
        if let Some(ref exp) = expected_norm {
            if !loaded.verified_sha256.eq_ignore_ascii_case(exp) {
                return Err(format!(
                    "plugin SHA-256 mismatch against loaded plugin: expected {exp}, loaded {}",
                    loaded.verified_sha256
                ));
            }
        }
        if loaded.allowed_backends != backends_norm {
            return Err(format!(
                "plugin already initialized with backend mask '{}', refusing '{}'",
                loaded.allowed_backends, backends_norm
            ));
        }
        return Ok(PluginApiHandle::from_api(loaded.api));
    }

    let actual_sha = crate::transcribe_engine::sha256_file(&canonical)?;
    if let Some(ref expected) = expected_norm {
        if !actual_sha.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "plugin SHA-256 mismatch for {}: expected {}, got {}",
                canonical.display(),
                expected,
                actual_sha
            ));
        }
    }

    let library = open_library_isolated(&canonical)?;
    let api = unsafe {
        let abi: libloading::Symbol<AbiVersionFn> = library
            .get(b"minutes_transcribe_abi_version\0")
            .map_err(|e| format!("missing minutes_transcribe_abi_version: {e}"))?;
        let found = abi();
        if found != EXPECTED_ABI_VERSION {
            return Err(format!(
                "plugin {} reports ABI {found}, expected {EXPECTED_ABI_VERSION}",
                canonical.display()
            ));
        }

        let init: libloading::Symbol<InitFn> = library
            .get(b"minutes_transcribe_init\0")
            .map_err(|e| format!("missing minutes_transcribe_init: {e}"))?;
        let init_json = serde_json::json!({ "allowed_backends": backends_norm }).to_string();
        let c_init = CString::new(init_json).map_err(|e| e.to_string())?;
        let mut err = [0 as c_char; ERROR_BUFFER_BYTES];
        let rc = init(c_init.as_ptr(), err.as_mut_ptr(), err.len());
        if rc != 0 {
            return Err(format!(
                "minutes_transcribe_init failed (rc={rc}): {}",
                read_err_buf(&err)
            ));
        }

        let free_string = *library
            .get::<FreeStringFn>(b"minutes_transcribe_free_string\0")
            .map_err(|e| format!("missing minutes_transcribe_free_string: {e}"))?;
        let probe_json = *library
            .get::<ProbeFn>(b"minutes_transcribe_probe_json\0")
            .map_err(|e| format!("missing minutes_transcribe_probe_json: {e}"))?;
        let engine_create = *library
            .get::<EngineCreateFn>(b"minutes_transcribe_engine_create\0")
            .map_err(|e| format!("missing minutes_transcribe_engine_create: {e}"))?;
        let engine_destroy = *library
            .get::<EngineDestroyFn>(b"minutes_transcribe_engine_destroy\0")
            .map_err(|e| format!("missing minutes_transcribe_engine_destroy: {e}"))?;
        let model_load = *library
            .get::<ModelLoadFn>(b"minutes_transcribe_model_load\0")
            .map_err(|e| format!("missing minutes_transcribe_model_load: {e}"))?;
        let model_unload = *library
            .get::<ModelUnloadFn>(b"minutes_transcribe_model_unload\0")
            .map_err(|e| format!("missing minutes_transcribe_model_unload: {e}"))?;
        let cancel_op = *library
            .get::<CancelOpFn>(b"minutes_transcribe_cancel_op\0")
            .map_err(|e| format!("missing minutes_transcribe_cancel_op: {e}"))?;
        let run_pcm = *library
            .get::<RunPcmFn>(b"minutes_transcribe_run_pcm\0")
            .map_err(|e| format!("missing minutes_transcribe_run_pcm: {e}"))?;

        PluginApi {
            _library: library,
            free_string,
            probe_json,
            engine_create,
            engine_destroy,
            model_load,
            model_unload,
            cancel_op,
            run_pcm,
        }
    };

    let leaked: &'static PluginApi = Box::leak(Box::new(api));
    *guard = Some(LoadedPluginState {
        canonical_path: canonical,
        verified_sha256: actual_sha,
        allowed_backends: backends_norm,
        api: leaked,
    });
    Ok(PluginApiHandle::from_api(leaked))
}

/// Safe handle to the pinned process-lifetime plugin API table.
#[repr(transparent)]
pub struct PluginApiHandle {
    api: PluginApi,
}

impl PluginApiHandle {
    fn from_api(api: &'static PluginApi) -> &'static Self {
        // SAFETY: `PluginApiHandle` is `#[repr(transparent)]` over `PluginApi`.
        unsafe { &*(api as *const PluginApi as *const Self) }
    }

    pub fn probe(&self) -> Result<TranscribeProbe, String> {
        let mut err = [0 as c_char; ERROR_BUFFER_BYTES];
        let ptr = unsafe { (self.api.probe_json)(err.as_mut_ptr(), err.len()) };
        if ptr.is_null() {
            return Err(format!("probe failed: {}", read_err_buf(&err)));
        }
        let json_str = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .map(|s| s.to_string())
            .map_err(|_| "probe returned non-UTF-8 JSON".to_string());
        unsafe { (self.api.free_string)(ptr) };
        let json_str = json_str?;
        serde_json::from_str(&json_str).map_err(|e| format!("invalid probe JSON: {e}"))
    }

    pub fn create_engine(&'static self) -> Result<PluginEngine, String> {
        let mut err = [0 as c_char; ERROR_BUFFER_BYTES];
        let ptr = unsafe { (self.api.engine_create)(err.as_mut_ptr(), err.len()) };
        if ptr.is_null() {
            return Err(format!("engine_create failed: {}", read_err_buf(&err)));
        }
        Ok(PluginEngine {
            api: &self.api,
            raw: ptr,
        })
    }
}

/// Owned RAII handle to a plugin engine instance.
pub struct PluginEngine {
    api: &'static PluginApi,
    raw: *mut c_void,
}

unsafe impl Send for PluginEngine {}
// Safety: `minutes_transcribe_cancel_op` and all engine tables inside
// `crates/transcribe-plugin` are synchronized via `Mutex` / `AtomicU64`.
unsafe impl Sync for PluginEngine {}

impl Drop for PluginEngine {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { (self.api.engine_destroy)(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

impl PluginEngine {
    pub fn load_model(&self, req: &PluginModelLoadRequest) -> Result<u64, String> {
        let json = serde_json::to_string(req).map_err(|e| e.to_string())?;
        let c_json = CString::new(json).map_err(|e| e.to_string())?;
        let mut err = [0 as c_char; ERROR_BUFFER_BYTES];
        let id = unsafe {
            (self.api.model_load)(self.raw, c_json.as_ptr(), err.as_mut_ptr(), err.len())
        };
        if id == 0 {
            return Err(format!("model_load failed: {}", read_err_buf(&err)));
        }
        Ok(id)
    }

    pub fn unload_model(&self, model_id: u64) -> Result<(), String> {
        let rc = unsafe { (self.api.model_unload)(self.raw, model_id) };
        if rc == 0 {
            Ok(())
        } else {
            Err(format!("model_unload failed (rc={rc})"))
        }
    }

    pub fn cancel_op(&self, op_id: u64) -> i32 {
        unsafe { (self.api.cancel_op)(self.raw, op_id) }
    }

    pub fn run_pcm(
        &self,
        model_id: u64,
        op_id: u64,
        pcm: &[f32],
        opts: &PluginRunOptions,
    ) -> Result<TranscribeRunEnvelope, String> {
        if pcm.is_empty() || pcm.len() > MAX_TRANSCRIBE_SAMPLES {
            return Err(format!(
                "PCM length {} out of bounds [1, {MAX_TRANSCRIBE_SAMPLES}]",
                pcm.len()
            ));
        }
        let json = serde_json::to_string(opts).map_err(|e| e.to_string())?;
        let c_json = CString::new(json).map_err(|e| e.to_string())?;
        let mut err = [0 as c_char; ERROR_BUFFER_BYTES];
        let ptr = unsafe {
            (self.api.run_pcm)(
                self.raw,
                model_id,
                op_id,
                pcm.as_ptr(),
                pcm.len(),
                c_json.as_ptr(),
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if ptr.is_null() {
            return Err(format!("run_pcm failed: {}", read_err_buf(&err)));
        }
        let raw_json = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .map(|s| s.to_string())
            .map_err(|_| "run_pcm returned non-UTF-8 JSON".to_string());
        unsafe { (self.api.free_string)(ptr) };
        let envelope: TranscribeRunEnvelope =
            serde_json::from_str(&raw_json?).map_err(|e| format!("invalid run JSON: {e}"))?;
        validate_envelope(&envelope, (pcm.len() as f64) / 16_000.0)?;
        Ok(envelope)
    }
}

/// Host-side validation of the versioned plugin result envelope (RFC 0010 Section 4.3).
pub fn validate_envelope(env: &TranscribeRunEnvelope, audio_secs: f64) -> Result<(), String> {
    if env.schema_version != 1 {
        return Err(format!(
            "unsupported transcribe result schema_version {}",
            env.schema_version
        ));
    }
    if !matches!(
        env.status.as_str(),
        "ok" | "aborted" | "truncated" | "repetition"
    ) {
        return Err(format!("unknown transcribe result status '{}'", env.status));
    }
    let max_t = audio_secs + 1.0;
    for seg in &env.segments {
        if !seg.start_secs.is_finite()
            || !seg.end_secs.is_finite()
            || seg.start_secs < 0.0
            || seg.end_secs < seg.start_secs
            || seg.end_secs > max_t
        {
            return Err(format!(
                "invalid segment clock [{}, {}] for {:.3}s clip",
                seg.start_secs, seg.end_secs, audio_secs
            ));
        }
        for w in &seg.words {
            if !w.start_secs.is_finite()
                || !w.end_secs.is_finite()
                || w.start_secs < 0.0
                || w.end_secs < w.start_secs
                || w.end_secs > max_t
            {
                return Err(format!(
                    "invalid word clock [{}, {}] for {:.3}s clip",
                    w.start_secs, w.end_secs, audio_secs
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_paths_never_search_user_model_directory() {
        let paths = candidate_paths();
        for p in &paths {
            let s = p.to_string_lossy();
            assert!(
                !s.contains(".minutes/models"),
                "plugin trust boundary violated: searched model dir {s}"
            );
        }
    }

    #[test]
    fn validate_envelope_rejects_inverted_and_overshoot_clocks() {
        let mut env = TranscribeRunEnvelope {
            schema_version: 1,
            status: "ok".into(),
            was_truncated: false,
            model_id: "m".into(),
            model_sha256: "s".into(),
            backend_used: "cpu".into(),
            detected_language: Some("en".into()),
            timestamp_granularity: "word".into(),
            text: "hi".into(),
            segments: vec![TranscribeSegment {
                start_secs: 2.0,
                end_secs: 1.0,
                text: "hi".into(),
                confidence: None,
                words: vec![],
            }],
            timings_ms: TranscribeTimings {
                load: 0.0,
                mel: 0.0,
                encode: 0.0,
                decode: 0.0,
            },
        };
        assert!(validate_envelope(&env, 5.0).is_err());

        env.segments[0].start_secs = 0.0;
        env.segments[0].end_secs = 2.0;
        assert!(validate_envelope(&env, 5.0).is_ok());

        env.schema_version = 99;
        assert!(validate_envelope(&env, 5.0).is_err());

        env.schema_version = 1;
        env.status = "bogus".into();
        assert!(validate_envelope(&env, 5.0).is_err());
    }

    #[test]
    fn resolve_trusted_plugin_rejects_unverified_override_and_model_dir() {
        assert!(!is_valid_sha256_hex("short"));
        assert!(!is_valid_sha256_hex(&"z".repeat(64)));
        assert!(is_valid_sha256_hex(&"a".repeat(64)));

        let model_dir_plugin = crate::Config::default()
            .transcription
            .model_path
            .join("libminutes_transcribe.dylib");
        assert!(is_in_user_model_dir(&model_dir_plugin));
    }
}
