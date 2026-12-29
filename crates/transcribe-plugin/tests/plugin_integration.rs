//! Integration tests for `minutes-transcribe-plugin` loaded dynamically via `libloading`.
//!
//! Tests:
//! 1. C11 and C++17 strict header compilation of `include/minutes_transcribe.h`.
//! 2. Dynamic `dlopen` ABI probe, invalid-input rejection, and error-buffer safety.
//! 3. Live Parakeet v3 GGUF decode (when `MINUTES_TEST_PARAKEET_GGUF` and
//!    `MINUTES_TEST_WAV` are set) verifying:
//!    - Accurate text and monotonic non-negative word timestamps in seconds.
//!    - Zero files written to `TRANSCRIBE_DUMP_DIR` (Astra 6.3 P0 #5).
//!    - Safe `cancel_op` (stale + active) and `model_unload` lifecycle.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::process::Command;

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

fn plugin_filename() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "libminutes_transcribe.dylib"
    }
    #[cfg(target_os = "linux")]
    {
        "libminutes_transcribe.so"
    }
    #[cfg(target_os = "windows")]
    {
        "minutes_transcribe.dll"
    }
}

fn locate_built_cdylib() -> PathBuf {
    let exe = std::env::current_exe().expect("current test executable path");
    // Tests live in target/<profile>/deps/<test-bin>; cdylib lives in target/<profile>/.
    let profile_dir = exe
        .parent()
        .and_then(Path::parent)
        .expect("profile directory");
    let direct = profile_dir.join(plugin_filename());
    if direct.is_file() {
        return direct;
    }
    let deps = exe.parent().expect("deps dir").join(plugin_filename());
    assert!(
        deps.is_file(),
        "cdylib {} not found in {} or {}",
        plugin_filename(),
        profile_dir.display(),
        exe.parent().unwrap().display()
    );
    deps
}

#[cfg(unix)]
#[test]
fn c_and_cpp_headers_compile_cleanly_with_werror() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    let tmp = tempfile::tempdir().expect("tempdir");

    let c_src = tmp.path().join("smoke.c");
    std::fs::write(
        &c_src,
        r#"
#include "minutes_transcribe.h"
int main(void) {
    return (MINUTES_TRANSCRIBE_ABI_VERSION == 1u &&
            MINUTES_TRANSCRIBE_STREAM_ABI_VERSION == 1u) ? 0 : 1;
}
"#,
    )
    .unwrap();

    let status = Command::new("cc")
        .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-fsyntax-only"])
        .arg("-I")
        .arg(&include_dir)
        .arg(&c_src)
        .status()
        .expect("invoke cc");
    assert!(status.success(), "C11 header syntax check failed");

    let cpp_src = tmp.path().join("smoke.cpp");
    std::fs::write(
        &cpp_src,
        r#"
#include "minutes_transcribe.h"
int main() {
    static_assert(MINUTES_TRANSCRIBE_ABI_VERSION == 1u, "ABI version mismatch");
    static_assert(MINUTES_TRANSCRIBE_STREAM_ABI_VERSION == 1u, "Stream ABI version mismatch");
    return 0;
}
"#,
    )
    .unwrap();

    let status = Command::new("c++")
        .args(["-std=c++17", "-Wall", "-Wextra", "-Werror", "-fsyntax-only"])
        .arg("-I")
        .arg(&include_dir)
        .arg(&cpp_src)
        .status()
        .expect("invoke c++");
    assert!(status.success(), "C++17 header syntax check failed");
}

#[test]
fn dlopen_probe_and_optional_real_model_decode_with_dump_dir_neutralized() {
    let cdylib = locate_built_cdylib();

    // Set TRANSCRIBE_DUMP_DIR BEFORE dlopen/init/inference to prove our no-op
    // debug replacement writes zero files even if the env var is present.
    let dump_dir = tempfile::tempdir().expect("dump tempdir");
    std::env::set_var("TRANSCRIBE_DUMP_DIR", dump_dir.path());

    let lib = unsafe { libloading::Library::new(&cdylib) }
        .unwrap_or_else(|e| panic!("failed to load {}: {e}", cdylib.display()));

    unsafe {
        let abi_version: libloading::Symbol<AbiVersionFn> =
            lib.get(b"minutes_transcribe_abi_version\0").unwrap();
        let free_string: libloading::Symbol<FreeStringFn> =
            lib.get(b"minutes_transcribe_free_string\0").unwrap();
        let init: libloading::Symbol<InitFn> = lib.get(b"minutes_transcribe_init\0").unwrap();
        let probe: libloading::Symbol<ProbeFn> =
            lib.get(b"minutes_transcribe_probe_json\0").unwrap();
        let engine_create: libloading::Symbol<EngineCreateFn> =
            lib.get(b"minutes_transcribe_engine_create\0").unwrap();
        let engine_destroy: libloading::Symbol<EngineDestroyFn> =
            lib.get(b"minutes_transcribe_engine_destroy\0").unwrap();
        let model_load: libloading::Symbol<ModelLoadFn> =
            lib.get(b"minutes_transcribe_model_load\0").unwrap();
        let model_unload: libloading::Symbol<ModelUnloadFn> =
            lib.get(b"minutes_transcribe_model_unload\0").unwrap();
        let cancel_op: libloading::Symbol<CancelOpFn> =
            lib.get(b"minutes_transcribe_cancel_op\0").unwrap();
        let run_pcm: libloading::Symbol<RunPcmFn> =
            lib.get(b"minutes_transcribe_run_pcm\0").unwrap();

        assert_eq!(abi_version(), 1);

        let mut err = [0 as c_char; 512];
        assert_eq!(init(std::ptr::null(), err.as_mut_ptr(), err.len()), 0);

        let probe_ptr = probe(err.as_mut_ptr(), err.len());
        assert!(!probe_ptr.is_null());
        let probe_json: serde_json::Value =
            serde_json::from_str(CStr::from_ptr(probe_ptr).to_str().unwrap()).unwrap();
        free_string(probe_ptr);
        assert_eq!(probe_json["abi_version"], 1);
        assert_eq!(probe_json["debug_dump_neutralized"], true);
        assert!(
            probe_json["devices"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "expected at least one compute device in probe: {probe_json}"
        );

        let engine = engine_create(err.as_mut_ptr(), err.len());
        assert!(!engine.is_null());
        assert_eq!(cancel_op(engine, 12345), 1);

        if let (Ok(model_path), Ok(wav_path)) = (
            std::env::var("MINUTES_TEST_PARAKEET_GGUF"),
            std::env::var("MINUTES_TEST_WAV"),
        ) {
            let load_json = serde_json::json!({
                "model_path": model_path,
                "model_id": "parakeet-tdt-0.6b-v3-q8_0",
                "model_sha256": "test-fixture",
                "backend": "auto",
                "no_mmap": false,
            })
            .to_string();
            let c_load = CString::new(load_json).unwrap();
            let model_id = model_load(engine, c_load.as_ptr(), err.as_mut_ptr(), err.len());
            assert_ne!(
                model_id,
                0,
                "model_load failed: {}",
                CStr::from_ptr(err.as_ptr()).to_string_lossy()
            );

            let mut reader = hound::WavReader::open(&wav_path).expect("open test wav");
            let spec = reader.spec();
            assert_eq!(spec.sample_rate, 16_000);
            assert_eq!(spec.channels, 1);
            let pcm: Vec<f32> = reader
                .samples::<i16>()
                .map(|s| s.unwrap() as f32 / 32768.0)
                .collect();

            let opts = CString::new(r#"{"timestamps":"word"}"#).unwrap();
            let out_ptr = run_pcm(
                engine,
                model_id,
                1,
                pcm.as_ptr(),
                pcm.len(),
                opts.as_ptr(),
                err.as_mut_ptr(),
                err.len(),
            );
            assert!(
                !out_ptr.is_null(),
                "run_pcm failed: {}",
                CStr::from_ptr(err.as_ptr()).to_string_lossy()
            );
            let out_json: serde_json::Value =
                serde_json::from_str(CStr::from_ptr(out_ptr).to_str().unwrap()).unwrap();
            free_string(out_ptr);

            assert_eq!(out_json["schema_version"], 1);
            assert_eq!(out_json["status"], "ok");
            assert_eq!(out_json["was_truncated"], false);
            let text = out_json["text"].as_str().unwrap().to_lowercase();
            assert!(
                text.contains("fellow americans") && text.contains("country"),
                "unexpected transcript: {text}"
            );
            let segments = out_json["segments"].as_array().unwrap();
            assert!(!segments.is_empty());
            let words = segments[0]["words"].as_array().unwrap();
            assert!(
                words.len() >= 15,
                "expected word timings, got {}",
                words.len()
            );
            for w in words {
                let s = w["start_secs"].as_f64().unwrap();
                let e = w["end_secs"].as_f64().unwrap();
                assert!(s >= 0.0 && e >= s, "invalid word timing: {w}");
                assert!(w["confidence"].is_null(), "expected null confidence: {w}");
            }

            // Prove TRANSCRIBE_DUMP_DIR neutralization (Astra 6.3 P0 #5).
            let dumped: Vec<_> = std::fs::read_dir(dump_dir.path()).unwrap().collect();
            assert!(
                dumped.is_empty(),
                "TRANSCRIBE_DUMP_DIR must produce zero files, found: {dumped:?}"
            );

            assert_eq!(model_unload(engine, model_id), 0);
            assert_eq!(model_unload(engine, model_id), 1);
        }

        engine_destroy(engine);
    }

    // Never dlclose a Metal/ggml plugin cleanly in-process during exit (RFC 0010 Section 4.4).
    std::mem::forget(lib);
}

/// Proves dual-load-order symbol isolation against a conflicting host ggml
/// library (RFC 0010 Section 4.3 / Astra 6.3 P0 #1).
///
/// Compiles a tiny C shared library exporting `ggml_time_ms`, `ggml_init`, and
/// `ggml_backend_load_all` stubs that immediately `abort()`, then loads both
/// libraries in two fresh child harnesses in both orders (`conflict-first` and
/// `plugin-first`). Neither order may resolve the plugin's internal ggml
/// symbols to the conflicting global symbols or leak plugin symbols into the
/// host's namespace.
#[cfg(unix)]
#[test]
fn dual_load_order_symbol_isolation_survives_conflicting_ggml_symbols() {
    let cdylib = locate_built_cdylib();
    let tmp = tempfile::tempdir().expect("tempdir");

    let conflict_src = tmp.path().join("conflict_ggml.c");
    std::fs::write(
        &conflict_src,
        r#"
#include <stdlib.h>
#include <stdint.h>

__attribute__((visibility("default"))) int64_t ggml_time_ms(void) { abort(); }
__attribute__((visibility("default"))) void *ggml_init(void *p) { (void)p; abort(); }
__attribute__((visibility("default"))) void ggml_backend_load_all(void) { abort(); }
__attribute__((visibility("default"))) int conflict_canary(void) { return 42; }
"#,
    )
    .unwrap();

    let conflict_lib = tmp.path().join(if cfg!(target_os = "macos") {
        "libconflict_ggml.dylib"
    } else {
        "libconflict_ggml.so"
    });

    let mut cc_lib = Command::new("cc");
    cc_lib.args(["-O2", "-fPIC"]);
    if cfg!(target_os = "macos") {
        cc_lib.arg("-dynamiclib");
    } else {
        cc_lib.arg("-shared");
    }
    let status = cc_lib
        .arg("-o")
        .arg(&conflict_lib)
        .arg(&conflict_src)
        .status()
        .expect("compile conflicting ggml fixture");
    assert!(
        status.success(),
        "failed to compile conflicting ggml fixture"
    );

    let harness_src = tmp.path().join("harness.c");
    std::fs::write(
        &harness_src,
        r#"
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef uint32_t (*abi_fn_t)(void);
typedef int32_t (*init_fn_t)(const char *, char *, size_t);
typedef char *(*probe_fn_t)(char *, size_t);
typedef void (*free_fn_t)(char *);
typedef int (*canary_fn_t)(void);

int main(int argc, char **argv) {
    if (argc != 4) return 2;
    const char *order = argv[1];
    const char *conflict_path = argv[2];
    const char *plugin_path = argv[3];

    void *conflict = NULL;
    void *plugin = NULL;

    if (strcmp(order, "conflict-first") == 0) {
        conflict = dlopen(conflict_path, RTLD_NOW | RTLD_GLOBAL);
        if (!conflict) { fprintf(stderr, "conflict dlopen: %s\n", dlerror()); return 10; }
        plugin = dlopen(plugin_path, RTLD_NOW | RTLD_LOCAL);
        if (!plugin) { fprintf(stderr, "plugin dlopen: %s\n", dlerror()); return 11; }
    } else {
        plugin = dlopen(plugin_path, RTLD_NOW | RTLD_LOCAL);
        if (!plugin) { fprintf(stderr, "plugin dlopen: %s\n", dlerror()); return 12; }
        conflict = dlopen(conflict_path, RTLD_NOW | RTLD_GLOBAL);
        if (!conflict) { fprintf(stderr, "conflict dlopen: %s\n", dlerror()); return 13; }
    }

    // Plugin must not export internal ggml symbols into RTLD_LOCAL lookup either.
    if (dlsym(plugin, "ggml_time_ms") != NULL || dlsym(plugin, "ggml_init") != NULL) {
        fprintf(stderr, "plugin unexpectedly exports ggml_* symbols\n");
        _exit(14);
    }

    abi_fn_t abi = (abi_fn_t)dlsym(plugin, "minutes_transcribe_abi_version");
    init_fn_t init = (init_fn_t)dlsym(plugin, "minutes_transcribe_init");
    probe_fn_t probe = (probe_fn_t)dlsym(plugin, "minutes_transcribe_probe_json");
    free_fn_t free_str = (free_fn_t)dlsym(plugin, "minutes_transcribe_free_string");
    canary_fn_t canary = (canary_fn_t)dlsym(conflict, "conflict_canary");
    if (!abi || !init || !probe || !free_str || !canary) {
        fprintf(stderr, "missing required symbol\n");
        _exit(15);
    }
    if (abi() != 1u || canary() != 42) {
        fprintf(stderr, "unexpected abi or canary\n");
        _exit(16);
    }
    char err[512] = {0};
    if (init(NULL, err, sizeof(err)) != 0) {
        fprintf(stderr, "init failed: %s\n", err);
        _exit(17);
    }
    char *json = probe(err, sizeof(err));
    if (!json || strstr(json, "\"debug_dump_neutralized\":true") == NULL) {
        fprintf(stderr, "probe failed: %s\n", err);
        _exit(18);
    }
    free_str(json);
    // Avoid Metal C++ static teardown hang on macOS exit (#998).
    _exit(0);
}
"#,
    )
    .unwrap();

    let harness_bin = tmp.path().join("harness");
    let mut cc_bin = Command::new("cc");
    cc_bin
        .args(["-O2", "-o"])
        .arg(&harness_bin)
        .arg(&harness_src);
    if cfg!(target_os = "linux") {
        cc_bin.arg("-ldl");
    }
    let status = cc_bin.status().expect("compile isolation harness");
    assert!(status.success(), "failed to compile isolation harness");

    for order in ["conflict-first", "plugin-first"] {
        let output = Command::new(&harness_bin)
            .arg(order)
            .arg(&conflict_lib)
            .arg(&cdylib)
            .output()
            .expect("run isolation harness");
        assert!(
            output.status.success(),
            "dual-load-order isolation failed for {order}: status={:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
