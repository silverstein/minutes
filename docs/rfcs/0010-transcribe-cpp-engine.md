# RFC 0010: Cross-Platform `transcribe.cpp` Speech Engine (`engine-transcribe`)

Status: revised after Astra 6.3 adversarial review (ready for Phase 1 implementation)

Date: 2026-12-26

Related:
- RFC 0002 (`docs/rfcs/0002-parakeet-live-streaming.md`)
- RFC 0004 (`docs/rfcs/0004-copilot-realtime-stream.md`, capture failure isolation)
- RFC 0009 (`docs/rfcs/0009-harness-first-workspace.md`)
- Isolated plugin architecture: issues `#369`, `#683`, `#685` (`crates/sherpa-plugin/`, `crates/core/src/sherpa_plugin.rs`)
- Cross-platform baseline, privacy, and packaging invariants: `#163`, `#229`, `#657`, `#998`, `#1256`, `#1345`, `#1346`, `#1353`, `#1389`, `#1401`, `#1413`, `#1417`, `#1430`, `#1479`, `#1509`, `#1510`, `#1516`, `#1527`, `#1602`, `#1603`, `#1625`, `#1628`

## 1. Summary & Scope Decision

Minutes currently splits local speech recognition across `whisper-rs` (`whisper.cpp` + `ggml`) and `crates/sherpa-plugin` (`sherpa-onnx` + a private 58.29 MiB `libonnxruntime.dylib`, isolated via `dlopen` under `#683` / `#685` to avoid ONNX Runtime and `kaldi-native-fbank` symbol collisions with `pyannote-rs`).

In the installed macOS app (`v0.46.0`), Sherpa's private dependency chain accounts for **67.05 MiB** (`libonnxruntime.dylib` 58.29 MiB + `libsherpa-onnx-c-api.dylib` 8.34 MiB + `libminutes_sherpa.dylib` 0.42 MiB, verified not directly imported by `minutes` or `minutes-app`), and Sherpa's CPU ONNX Parakeet v3 path spends ~1.2 s initializing before decoding at ~25x to 40x realtime.

This RFC specifies a **narrow, crash-isolated, cross-platform Phase 1** integration of [`transcribe.cpp`](https://github.com/handy-computer/transcribe.cpp) (MIT) as an opt-in backend (`engine = "transcribe"`, Cargo feature `engine-transcribe`):

- **Phase 1 (this RFC's implementation target):**
  - **One curated, verified catalog model:** `parakeet-tdt-0.6b-v3` (`Q8_0` GGUF, CC BY 4.0, 25 languages, word timestamps).
  - **One workflow first:** opt-in offline meeting transcription (queued worker + foreground CLI), with **supervised worker execution** so a native crash, SIGBUS, OOM, or GPU abort can never take down active capture or the desktop app.
  - **Platforms:** Apple Silicon macOS (Metal + portable CPU fallback), Intel macOS (CPU-only), Linux `x86_64` (Debian 12 baseline, portable AVX2 CPU), Windows `x86_64` (MSVC `/MD`, portable AVX2 CPU).
  - **Hard fallback:** Existing Whisper (`whisper-rs`) remains default and untouched, with structured provenance persisted across checkpoints and dual-source merges.
- **Explicitly deferred out of Phase 1 (tracked as follow-up phases / separate RFCs):**
  - **Phase 1.5:** Supervised persistent worker for streaming dictation (`parakeet-unified-en-0.6b`, NVIDIA Open Model License notice review, live partial/committed stream protocol, HUD/recovery integration).
  - **Phase 1.6:** Optional Linux/Windows `x86_64` Vulkan artifact (kept strictly separate from the CPU-loadable plugin), plus Linux `aarch64` and Windows `aarch64` release lanes.
  - **Phase 2 (separate RFCs):** Default promotion + non-stranding Sherpa/Orukeet migration protocol; multicall `minutes` + `minutes-app` binary consolidation (requires its own Tauri/TCC/signing/XPC RFC).
  - **Phase 3 (separate RFC):** Whisper retirement (blocked until upstream `transcribe.cpp` supports Whisper word timestamps and all required `bin_load.cpp` tensor extensions) and optional VAD/diarization convergence.

## 2. Preliminary Phase 0 Measurements (Apple M4 Max)

Before drafting this RFC, we compiled `anomalyco/transcribe.cpp` (`perf/metal-parakeet-encoder`, commit `ead6971ec1fc537786df1c668cffced9e764fba9`) from source at `MACOSX_DEPLOYMENT_TARGET=11.0` with Metal enabled and ran preliminary tests against installed `/Applications/Minutes.app/Contents/MacOS/minutes` (`v0.46.0`) using isolated `HOME` configs (`noise_reduction = false`):

> [!NOTE]
> These Phase 0 figures are **preliminary directional evidence**, not final acceptance benchmarks. They compare `transcribe-cli` (shared build, single trial cold / `-r` repeats warm) against the full `minutes transcribe --json` CLI pipeline. Final Phase 1 acceptance requires reproducible paired benchmarks through the packaged Minutes binary and supervised worker with repeated trials, cold/warm GPU states, and RSS/GPU memory tracking (Section 9).

| Measured Path | `jfk.wav` (11.0 s) Cold CLI | `jfk.wav` Warm | `whole-earth.wav` (84.4 s) Cold CLI | `whole-earth.wav` Warm | `dots-full.wav` (305.9 s) Warm |
| --- | ---: | ---: | ---: | ---: | ---: |
| Minutes `v0.46.0` Whisper `small` (Metal) | 1,071 ms | n/a | 2,131 ms | n/a | n/a |
| Minutes `v0.46.0` Sherpa Parakeet v3 INT8 (CPU ONNX) | 1,819 ms (1,199 ms init) | ~620 ms (est.) | 3,289 ms (1,177 ms init) | ~2,112 ms (est.) | n/a |
| `transcribe-cli` Parakeet v3 Q8_0 (Metal, shared build) | **154.9 ms** | **39.9 ms** (275x RT) | **432.0 ms** | **316.3 ms** (267x RT) | **1,193.5 ms** (256x RT) |

Additional verified facts from Phase 0 + Astra 6.3 source audit:
- **Installed `Minutes.app` component sizes (verified):** `minutes-app` 60.17 MiB, `minutes` 44.09 MiB, `libonnxruntime.dylib` 58.29 MiB (Sherpa's private ORT), `minutes-embed-worker` 10.11 MiB, `libsherpa-onnx-c-api.dylib` 8.34 MiB, `libminutes_sherpa.dylib` 0.42 MiB.
- **Installed `Minutes.app` Mach-O minimum OS (verified):** `minutes-app`, `minutes`, `libminutes_sherpa.dylib`, `mic_check` = macOS 11.0; `system_audio_record`, `calendar-events` = macOS 14.0.
- **Native footprint (shared build reference):** `libtranscribe` + `libggml*` totaled ~10.3 MB (final static `cdylib` + optional `.metallib` size will be measured during Phase 1 packaging).
- **Whisper word-timing gap (verified):** `transcribe.cpp` Whisper advertises `max_timestamp_kind = segment` only. `whisper-rs` stays Minutes' Whisper backend so word-level speaker attribution (`#1413`) does not regress.
- **Cohere March 2026 timestamp gap (verified):** `src/arch/cohere/capabilities.cpp` advertises no timestamps at all; removed from Phase 1.

## 3. Non-Negotiable Invariants & Execution Boundaries

### 3.1 Supervised Process Boundary (Resolves Astra P0 #1 & P0 #3)

`catch_unwind` cannot contain a native `GGML_ASSERT`, segfault, SIGBUS, process-level OOM kill, or Metal/Vulkan driver crash, and detaching a thread cannot reclaim gigabytes or enforce a hard deadline. Furthermore, `transcribe.cpp`'s Parakeet implementation (`src/arch/parakeet/model.cpp:1441-1444`) only checks its abort callback **pre-run**, not mid-encoder.

Therefore, **native inference never runs inside a capture-owning process in Phase 1**. We retain the isolated `cdylib` (`crates/transcribe-plugin`) as the distribution unit so `ggml` never collides with `whisper-rs`, and execute it inside a **supervised worker process**:

```text
Minutes GUI / CLI (Capture & WAV preservation: strictly failure-isolated)
    |
    +-- Existing transcription coordinator (`transcribe.rs` / `decode_groups.rs`)
            +-- Policy, sensitivity & input authorization
            +-- Engine & verified-catalog model resolution
            +-- Supervised `minutes-transcribe-worker` child process (IPC + hard deadline kill)
            |       +-- Sanitized environment (no TRANSCRIBE_DUMP_DIR, explicit GGML_METAL_PATH_RESOURCES)
            |       +-- Single owning inference thread + opaque operation IDs
            |       +-- `crates/transcribe-plugin` (`cdylib`, private `ggml`, `transcribe.cpp`)
            +-- Authorized Whisper fallback + structured provenance + cleanup pipeline
```

| Consumer | Phase 1 Execution Policy |
| --- | --- |
| Queued meeting transcription (`jobs.rs`) | Existing supervised processing worker -> spawns/supervises bounded transcribe worker |
| Foreground CLI `minutes transcribe` | Supervised transcribe worker child (hard deadline + crash containment; falls back to Whisper on worker crash) |
| Desktop dictation | **Deferred to Phase 1.5** (will require a persistent supervised inference worker; never in-process inside `minutes-app`) |
| Capture checkpoints (`capture_checkpoint.rs`) | **Disabled for `engine-transcribe` in Phase 1** (retains existing checkpoint backend until isolated worker checkpointing is proven) |
| Recording sidecar & standalone live (`live_transcript.rs`) | **Retains existing backends in Phase 1** |

**Private-audio boundary (`pipeline.rs:3937-3948, 3979-3992`):** Minutes explicitly refuses to pass authorized private audio across a Linux child-process boundary when secure transport is unavailable. Where a caller holds authorized private audio and no policy-approved worker transport exists, the coordinator declines `engine-transcribe` cleanly and uses the existing authorized local Whisper path, recording the reason in structured provenance.

**Cancellation vs. hard deadlines vs. user cancel:**
- **Cooperative cancellation:** Per-operation `CancelToken` wired to `transcribe_set_abort_callback` (not a nonexistent `transcribe_cancel_token` C symbol), observed between chunks and pre-run.
- **Enforceable hard deadlines:** Enforced by terminating the supervised worker process (with bounded graceful grace, then `SIGKILL` / `TerminateProcess`), reclaiming all host RAM and GPU buffers immediately. Capture and GUI threads never wait on a native compute mutex.
- **User cancellation (`dictation_cancellation.rs` / job cancel):** Marks the operation ID cancelled so any late result is discarded with **zero** fallback, history write, clipboard write, or text insertion. A timeout initiates Whisper fallback only while the original request remains active and authorized.

### 3.2 Privacy & Upstream Tensor-Dump Neutralization (Resolves Astra P0 #5)

Astra 6.3 identified a critical upstream privacy and concurrency defect in `anomalyco/transcribe.cpp`: `src/transcribe-debug.cpp:31-47, 115-134, 257-280` maintains unsynchronized process-global initialization state, reads `TRANSCRIBE_DUMP_DIR`, and writes binary speech-derived tensors and JSON to disk when invoked from `src/arch/parakeet/model.cpp:1446-1471`.

**Mandatory Phase 1 controls:**
1. **Compile-time neutralization:** Carry an audited patch (and submit upstream) that disables `TRANSCRIBE_DUMP_DIR` and removes tensor file writing in production builds (`-DTRANSCRIBE_DISABLE_DEBUG_DUMP=ON` or equivalent patched build flag), plus initializes any remaining global state once before any concurrent model creation.
2. **Worker environment sanitization:** The supervised worker clears `TRANSCRIBE_DUMP_DIR`, `GGML_DEBUG`, and all non-allowlisted environment variables before `exec` / `dlopen`.
3. **Log redaction:** Install `transcribe_log_set` **once** at worker process startup (before any probe, model load, or worker thread exists, matching `transcribe.h:28-47`), routing logs to a bounded diagnostic sink that never logs raw transcripts, user vocabulary, speaker names, or sensitive paths, and never writes to stdout (`#163`).
4. **Session policy separation:** Handle `CapturePolicy::None` (no capture) and `Sensitivity::Restricted` (capture allowed, zero workspace/egress/debug artifact leakage, restricted provenance) independently, matching existing contracts in `workspace.rs`, `live_transcript.rs`, and `transcribe.rs`.
5. **Regression gate:** A CI test running production `libminutes_transcribe` with `TRANSCRIBE_DUMP_DIR=<tmpdir>` set MUST assert **zero** files created in `<tmpdir>`.

### 3.3 Safe GGUF Parsing, Immutable Storage & Resource Bounds (Resolves Astra P0 #4)

- **Catalog-only in Phase 1:** Arbitrary user-supplied `transcribe_model_path` GGUF files are **deferred** until full untrusted-parser sandboxing exists. Phase 1 only loads verified catalog models.
- **Immutable content-addressed install:** GGUF models install into `<model_path>/gguf/<model-id>/<sha256-prefix>/<filename>.gguf` via atomic temp-file write (bounded byte copy + exact SHA-256 verification, reusing `crates/core/src/orukeet.rs`'s staging discipline). A mapped GGUF file is **never** truncated or overwritten in place, preventing `mmap` `SIGBUS` / Windows `EXCEPTION_IN_PAGE_ERROR` (`transcribe.h:1094-1116`). Old generations are garbage-collected only when no active worker holds a lockfile/lease.
- **Per-model decode bounds (independent of 4-hour import budget):** `audio_budget.rs` permits up to 4 hours (~230.4M samples / ~879 MiB PCM) for file import, and WAV files are decoded directly in Minutes (not through `audio_decode_worker.rs`). Therefore, `engine-transcribe` enforces strict per-call decode window bounds (e.g., max 60 s / 960,000 samples per `run_pcm` chunk, matching Silero VAD group packing in `decode_groups.rs`), max output JSON size (e.g., 4 MiB), max vocabulary terms (capped), finite `f32` sample validation (reject NaN/Inf), and separate GPU memory telemetry alongside worker RSS monitoring.

## 4. Safe Plugin ABI & Ownership Model (Resolves Astra P0 #2, P1 #12, P1 #13, Nit #25)

### 4.1 Why No Cross-Thread Raw Stream Pointers

Exposing raw `handle` + independent raw `stream` pointers across threads permits use-after-free when `cancel(handle)` or `model_destroy(handle)` races with `stream_feed(stream)` or `stream_finish(stream)`.

Instead, `crates/transcribe-plugin` uses a **single-owner actor/engine design** backed by opaque 64-bit integer IDs (`uint64_t`) and `transcribe-cpp`'s safe Rust `Arc<Model>` ownership internally:

- **One owning engine handle (`minutes_transcribe_engine_t *`)** owns a single dedicated native compute thread (or serialized runtime state), a table of loaded models (`u64 -> Arc<ModelEntry>`), an explicit per-model state machine (`Idle`, `Running(op_id)`, `Streaming(stream_id)`, `Closing`, `Closed`), and a table of active per-operation `CancelToken`s (`op_id -> Arc<CancelToken>`).
- **Strong references:** Any active operation or stream (Phase 1.5) clones `Arc<ModelEntry>`, so `model_unload(model_id)` closes admission (`Closing`) and releases the caller's map entry without ever freeing the underlying `transcribe_model` while any operation or session is live.
- **Stale cancellation safety:** `cancel_op(engine, op_id)` looks up the exact `op_id`. Cancelling an already-finished or unknown `op_id` is a safe no-op and can never accidentally cancel a subsequent transcription.
- **Safe ABI rules (compiled into a real checked C header `crates/transcribe-plugin/include/minutes_transcribe.h`):**
  - Every `extern "C"` entry point wraps its entire body (including error formatting) in `catch_unwind`.
  - Null pointer checks, checked `size_t -> i32` conversions, UTF-8 safe truncation for `err_buf` with guaranteed NUL termination (when `err_len > 0`), and explicit ownership rules (every returned `char *` must be freed via `minutes_transcribe_free_string`, which tolerates `NULL`).
  - **Startup-only global init:** `minutes_transcribe_init(init_options_json, err_buf, err_len)` MUST be called once immediately after `dlopen` (before `probe` or `model_load`), installing the single startup `transcribe_log_set` callback and initializing static runtime state cleanly.

### 4.2 Phase 1 C ABI Surface (`MINUTES_TRANSCRIBE_ABI_VERSION = 1`)

```c
// Checked C header: crates/transcribe-plugin/include/minutes_transcribe.h
uint32_t minutes_transcribe_abi_version(void);
void     minutes_transcribe_free_string(char *ptr);

// Called once at worker startup before any probe or load. Returns 0 on success.
int32_t  minutes_transcribe_init(const char *init_json, char *err_buf, size_t err_len);

// Returns owned JSON string (free with minutes_transcribe_free_string) or NULL on error.
char *   minutes_transcribe_probe_json(char *err_buf, size_t err_len);

// Opaque engine container (one per worker process).
void *   minutes_transcribe_engine_create(char *err_buf, size_t err_len);
void     minutes_transcribe_engine_destroy(void *engine);

// Load verified GGUF model -> returns non-zero model_id (0 on error).
uint64_t minutes_transcribe_model_load(
             void *engine, const char *load_json, char *err_buf, size_t err_len);
// Closes admission and drops map handle; underlying model frees once active op exits.
int32_t  minutes_transcribe_model_unload(void *engine, uint64_t model_id);

// Cooperative cancel of a specific in-flight operation ID (safe from any thread).
int32_t  minutes_transcribe_cancel_op(void *engine, uint64_t op_id);

// Synchronous offline decode of bounded 16 kHz mono f32 PCM -> owned JSON string or NULL.
char *   minutes_transcribe_run_pcm(
             void *engine,
             uint64_t model_id,
             uint64_t op_id,
             const float *samples, size_t sample_count,
             const char *run_options_json,
             char *err_buf, size_t err_len);
```

*(Phase 1.5 will bump ABI or extend via versioned streaming calls supporting `committed_text`, `tentative_text`, `revision`, `reset`, and `was_truncated` per `transcribe.h:1925-1960`.)*

### 4.3 Versioned Result JSON Schema (Resolves Astra P1 #13)

Upstream `transcribe.h:2683-2701` provides word start/end timestamps and token index spans, not a direct word confidence field (and token probabilities are optional and model-dependent). Every `run_pcm` response returns a strict versioned schema (`schema_version = 1`):

```json
{
  "schema_version": 1,
  "status": "ok",
  "was_truncated": false,
  "model_id": "parakeet-tdt-0.6b-v3-q8_0",
  "model_sha256": "...",
  "backend_used": "metal",
  "detected_language": "en",
  "timestamp_granularity": "word",
  "text": "...",
  "segments": [
    {
      "start_secs": 0.24,
      "end_secs": 10.88,
      "text": "...",
      "confidence": null,
      "words": [
        { "start_secs": 0.24, "end_secs": 0.56, "text": "And", "confidence": null }
      ]
    }
  ],
  "timings_ms": { "mel": 1.0, "encode": 28.4, "decode": 10.5 }
}
```

Host validation rules on every response:
- Convert timestamps from upstream `int64_t` milliseconds to `f64` seconds; reject negative, NaN/Inf, or inverted (`end < start`) clocks or timestamps exceeding input duration + tolerance.
- Verify word-to-segment text reconstruction compatibility with `crates/core/src/word_timing.rs:23-52, 216-268`.
- Leave `confidence: null` whenever token probabilities are unavailable or uncalibrated; do **not** apply Whisper's `0.52` acoustic-doubt threshold (`acoustic_doubt.rs:389-412`) to uncalibrated Parakeet confidences until calibrated separately.
- Implement `allowed_languages` / language-fit checks **in the Rust host** (pinned `transcribe.h:1290-1310` does not expose `allowed_languages` on `transcribe_run_params`).

### 4.4 Plugin Trust Boundary (Resolves Astra P1 #12)

Native code runs initializers during `dlopen` before `minutes_transcribe_abi_version()` can execute. Therefore:
- **Never load native plugins from user-writable model directories** (`~/.minutes/models/...`).
- Load `libminutes_transcribe.{dylib,so,dll}` ONLY from trusted executable install locations:
  1. App bundle `Contents/MacOS/` (macOS, signed with the same Developer ID team identity as `Minutes.app`) or executable directory (`minutes.exe` / `minutes-app.exe` on Windows, install dir on Linux).
  2. Dedicated signed plugin archive installed into a verified read-only/integrity-checked location with **pre-`dlopen` SHA-256 verification against a pinned release manifest** (identical to signed release verification in `#1492`).
- Serialize plugin load cleanly inside the supervised worker (no leaked raced `dlopen` handles). Replacement of a loaded plugin takes effect on the next worker spawn (or desktop restart), never via `dlclose`.

## 5. Minutes Core, Meeting Pipeline & Provenance Integration (Resolves Astra P1 #14, #15, #16, #17, P2 #20)

### 5.1 Correct Cargo Feature Declarations

```toml
# crates/core/Cargo.toml
engine-transcribe = ["dep:libloading", "whisper"]

# crates/cli/Cargo.toml
engine-transcribe = ["minutes-core/engine-transcribe", "whisper"]

# tauri/src-tauri/Cargo.toml
engine-transcribe = ["minutes-core/engine-transcribe"]
```

- Catalog metadata, model path helpers, and setup CLI/UI validation remain **ungated** (always compiled, even with `--no-default-features`), while explicitly rejecting `engine = "transcribe"` on builds without `engine-transcribe` **before** downloading any GGUF weights.
- Preflight Whisper fallback availability too: compiling `whisper` does not guarantee a Whisper model is installed on disk (`transcribe.rs:4048-4077`). If both fail, return a clear actionable error and preserve recoverable WAV audio.

### 5.2 Config & Engine Selection Matrix (Aligned with Actual `config.rs`)

Preserve all existing Minutes config keys and values (`whisper`, `sherpa`, `apple-speech`, retained compatibility `parakeet`, `openai-compatible`, `[dictation].backend`, and live inheritance in `config.rs:284-289, 1073-1076, 1539-1546`):

| Surface | Config Key | Phase 1 Behavior when `[transcription].engine = "transcribe"` |
| --- | --- | --- |
| Offline meetings (queued & CLI) | `[transcription].engine` | Uses supervised `transcribe` worker -> Whisper fallback with provenance |
| Standalone live (`minutes live`) | `[live].engine` (`"inherit"` default) | Explicitly resolves `"inherit"` to existing live-capable backend (`whisper`/`sherpa`/`apple-speech`), never silently leaks batch-only `transcribe` |
| Recording sidecar | `[transcription].vad_engine` / sidecar | Unchanged in Phase 1 |
| Capture checkpoints | `capture_checkpoint.rs` | Unchanged in Phase 1 (disabled for `engine-transcribe`) |
| Dictation | `[dictation].backend` | Unchanged in Phase 1 (added in Phase 1.5 behind persistent supervised worker) |

Add `[transcription].transcribe_model = "parakeet-tdt-0.6b-v3-q8_0"` and `[transcription].transcribe_backend = "auto" | "metal" | "cpu"` (default `"auto"`). Note: in `transcribe.cpp` (`transcribe.h:763-815`), only `AUTO` falls back from GPU init failure to CPU automatically; explicit `METAL`/`VULKAN` returns a backend error. The worker therefore translates `"auto"` to `AUTO`, and on explicit GPU failure surfaces the backend error honestly (with optional host-controlled retry policy when configured).

### 5.3 Meeting Group Decoder Integration (`transcribe.rs` & `decode_groups.rs`)

Rather than treating `engine-transcribe` as a naive one-shot branch, generalize `MeetingGroupDecoder` (`transcribe.rs:1235-1419`, `decode_groups.rs:315-422, 577-792`) so `engine-transcribe` holds a single live supervised worker session across all Silero VAD groups, checkpoints, and gap fills:
- Preserves audio-purpose-aware preprocessing (including MossFormer2 restrictions from `#1603`/`#1625`).
- Preserves Silero VAD gating and silence short-circuit (`#1417`, `#1516`).
- Stops enforcing whole-meeting `min_words` per chunk (`#1510`).
- Preserves source-clock timestamp restoration through silence removal, group packing, and dual-source merges (`#1353`, `#1509`).
- Preserves language locking across groups (`#1516`) and retry without lexical bias on hallucination/repetition.

### 5.4 Structured Engine Provenance (`FilterStats`, Checkpoints & Dual-Source Merges)

Do not rely on a bare boolean in `FilterStats`. Add a backward-compatible (`#[serde(default)]`) `EngineProvenance` struct carried through `FilterStats`, `transcript_checkpoint.rs`, `source_transcript.rs`, and `pipeline.rs`:
- `requested_engine`, `actual_engine`, `model_id`, `model_sha256`, `backend_used`, `plugin_version`, `fallback_reason: Option<String>`, and per-span engine attribution so reused fallback checkpoint spans are never mislabeled as preferred-engine output and checkpoint fingerprints invalidate when a model digest changes.

### 5.5 CLI, Health, Tauri Settings, MCP & Release Surfaces

Phase 1 explicitly updates all wired touchpoints:
- **CLI setup & health:** `minutes setup --transcribe` (`crates/cli/src/main.rs`) and `crates/core/src/health.rs` (report active GGUF model + digest + backend truthfully instead of printing `config.transcription.model` Whisper names).
- **Desktop settings:** `tauri/src-tauri/src/commands.rs` (engine validation) and `tauri/src/index.html` (opt-in engine option + model installer status), click-tested in `~/Applications/Minutes Dev.app`.
- **MCP archive compatibility (`crates/mcp/src/autoInstall.ts`):** Existing MCP clients strictly validate archive entries and reject unexpected files. **Never modify the existing Sherpa release archive.** Publish `transcribe-plugin` as a **separate versioned release artifact** (`minutes-transcribe-plugin-<os>-<arch>.tar.gz` / `.zip` + `.sha256`) and keep existing Sherpa archives intact. MCP background setup does not implicitly opt users into `engine-transcribe`.
- **Updater & manifests:** Verify `manifest.json`, `server.json`, `docs/checklists/pre-commit.md`, and complete packaged update payload while keeping auto-update policy unchanged (`docs/investigations/auto-update-evaluation.md`).

## 6. Model Catalog, Licensing & Supply-Chain Pinning (Resolves Astra P2 #18 & #19)

### 6.1 Phase 1 Model Catalog (Verified)

Phase 1 ships **exactly one** curated model to keep licensing, timestamp parity, and eval gates airtight:

| Model ID | Upstream Source | License | Size (Q8_0) | Capabilities | Required Attribution |
| --- | --- | --- | ---: | --- | --- |
| `parakeet-tdt-0.6b-v3-q8_0` | `handy-computer/parakeet-tdt-0.6b-v3-gguf` (derived from `nvidia/parakeet-tdt-0.6b-v3`) | **CC BY 4.0** | ~740 MB | 25 languages, word timestamps | Include CC BY 4.0 attribution + `LICENSE` / `NOTICE` alongside installed model and in `NOTICE` |

Before Phase 1 merges, the catalog record in `crates/core/src/transcribe_engine.rs` must hardcode:
- Exact Hugging Face repo + immutable 40-char commit SHA
- Exact filename, exact `u64` byte length, exact lowercase SHA-256 digest
- License identifier, attribution text, upstream base model provenance, and notice file

Deferred to Phase 1.5+ (after separate license/capability checks):
- `parakeet-unified-en-0.6b` (governed by **NVIDIA Open Model License**, requires explicit redistribution/notice review before inclusion).
- `cohere-transcribe-03-2026` (Apache 2.0, ~2.41 GB, gated base model, **no timestamps** in `src/arch/cohere/capabilities.cpp` so unsuitable for timestamped meeting attribution).
- `orukeet` GGUF (requires verified GGUF parity before any Sherpa Orukeet migration).

### 6.2 Native Dependency Pinning & Notices

- Pin exact `transcribe-cpp` / `transcribe-cpp-sys` source (immutable Git SHA or crates.io version + Cargo.lock), recording the vendored `ggml` upstream commit and patch list (`ggml/UPSTREAM`), compiler versions, and exact CMake flags.
- Prohibit unreviewed `TRANSCRIBE_DIR` prebuilt overrides in CI release jobs.
- Ship `transcribe.cpp`'s MIT `LICENSE` and `THIRD-PARTY-LICENSES.md` inside `NOTICE` / packaged app notices and generate an SBOM for the packaged plugin artifacts.

## 7. Cross-Platform Build, Packaging & CI Matrix (Resolves Astra P1 #6, #7, #8, #9, #10, #11)

### 7.1 macOS (`aarch64-apple-darwin` Metal + CPU; `x86_64-apple-darwin` CPU-only)

- **Minimum OS & architecture:** Target `MACOSX_DEPLOYMENT_TARGET=11.0` for `libminutes_transcribe.dylib` (matching `minutes-app`, `minutes`, and `libminutes_sherpa.dylib`). Intel Macs run **CPU-only** (`-DTRANSCRIBE_METAL=OFF`, because `src/transcribe-load-common.cpp:52-75` documents incorrect inference on unsupported Intel/AMD Mac GPUs).
- **Metal shader packaging & discovery (fixes Astra P1 #7):**
  - By default in Phase 1, `crates/transcribe-plugin` inherits `transcribe-cpp-sys`'s self-contained macOS posture (`GGML_METAL_EMBED_LIBRARY=ON`), embedding the Metal shader kernels directly inside the single signed `libminutes_transcribe.dylib` (matching upstream `transcribe.cpp`'s macOS wheels and XCFramework) so standalone CLI and `.app` distributions cannot lose or desynchronize a sidecar `.metallib` file.
  - For custom builds that explicitly override `-DGGML_METAL_EMBED_LIBRARY=OFF -DGGML_METAL_MACOSX_VERSION_MIN=11.0`, `scripts/install-dev-app.sh`, `scripts/build.sh`, and `release-cli.yml` stage `default.metallib` into `Minutes.app/Contents/Resources/transcribe/` (or beside the plugin in standalone archives), and the supervised worker sets `GGML_METAL_PATH_RESOURCES` **exclusively inside the spawned worker's environment before `dlopen`**. Never mutate process-wide environment variables in `minutes-app`.
  - Cold vs. warm Metal pipeline state creation is measured explicitly in benchmarks (`154.9 ms` cold / `39.9 ms` warm on M4 Max for `jfk.wav`).
- **Signing & notarization:** Stage all resources before outer bundle signing, sign `libminutes_transcribe.dylib` and worker binaries inside-out with Developer ID in `release-macos.yml` and `scripts/install-dev-app.sh` (preserving `~/Applications/Minutes Dev.app` TCC identity), verify notarization and relocated `.app` execution.

### 7.2 Linux (`x86_64-unknown-linux-gnu`; `aarch64` deferred to Phase 1.6)

- **Debian 12 container & wrapper fix (fixes Astra P1 #9):** Update `.github/scripts/run-in-linux-release-debian12.sh` to forward `TRANSCRIBE_CMAKE_ARGS` explicitly into the Debian 12 container AND inspect the resulting `CMakeCache.txt` / compiler command lines in CI so flags cannot be silently dropped.
- **Portable AVX2 CPU baseline (`#1401`):** Pass `GGML_NATIVE=OFF`, `GGML_SSE42=ON`, `GGML_AVX=ON`, `GGML_AVX2=ON`, `GGML_BMI2=ON`, `GGML_FMA=ON`, `GGML_F16C=ON`, and all `GGML_AVX512*` / `GGML_AVX_VNNI` / `GGML_AMX_*` `OFF`. Enforce `-fPIC` on all static native archives.
- **Symbol isolation (fixes Astra P1 #6):** Do **not** append a conflicting anonymous linker version script alongside `rustc`'s generated `cdylib` version script (`rustc_codegen_ssa/src/back/linker.rs`). Instead:
  1. Compile static C/C++ archives with `-fvisibility=hidden -fvisibility-inlines-hidden` and `-Wl,--exclude-libs,ALL` so `rustc`'s own version script exports only `minutes_transcribe_*`.
  2. Evaluate `-Wl,-Bsymbolic-functions` (avoiding indiscriminate `-Bsymbolic` over C++ runtime globals) only if internal-binding tests require it.
  3. Load via `RTLD_NOW | RTLD_LOCAL` and prove isolation with an **executable dual-load-order test** against a host binary that deliberately exports conflicting `ggml_*` symbols.
- **Runtime ABI floor gates:** Extend `scripts/check_linux_glibc.py` to enforce all three Debian 12 stock GCC 12 symbol namespaces on `libminutes_transcribe.so`:
  - `GLIBC <= 2.36`
  - `GLIBCXX <= 3.4.30`
  - `CXXABI <= 1.3.13`
  Plus verify zero AVX-512/AMX instructions via `objdump -d`, zero unresolved `ggml_*` references, zero unexpected `DT_NEEDED`/`RUNPATH` entries, and real inference inside a clean runtime-only `debian:12` container.

### 7.3 Windows (`x86_64-pc-windows-msvc`; `aarch64` deferred to Phase 1.6)

- **MSVC `/MD` alignment (`#657`, `#1256`):** Pass `-DTRANSCRIBE_BUILD_SHARED=OFF -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreadedDLL -DGGML_NATIVE=OFF -DGGML_AVX=ON -DGGML_AVX2=ON -DGGML_AVX512=OFF` plus `/MD /O2 /Ob2 /DNDEBUG`. Verify actual `/DEFAULTLIB` directives (`dumpbin /DIRECTIVES`) on native `.obj`/`.lib` archives and final PE imports (`dumpbin /IMPORTS`) to reject `/MT` and debug CRT leakage.
- **Staging & restricted DLL loading:** Stage `minutes_transcribe.dll` separately in NSIS (`release-windows-desktop.yml`), `minutes-desktop-windows-x64.zip`, and the CLI zip. Load using `LoadLibraryExW` with restricted DLL search flags (`LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`) and canonical absolute paths.
- **Cache & path hygiene:** Clear `crates/transcribe-plugin/target/*/build/transcribe-cpp-sys-*` (and shared target paths) in Windows CI cache steps; test long paths (>260 chars) and non-ASCII model paths.
- **Why Windows ARM64 is deferred:** Upstream `ggml/src/ggml-cpu/CMakeLists.txt:119-130` rejects native MSVC ARM with `GGML_NATIVE=OFF`; Windows ARM64 requires a separate `clang-cl` toolchain evaluation in Phase 1.6.
- **Why Vulkan is deferred to Phase 1.6:** Linking `Vulkan::Vulkan` into the default plugin risks `dlopen` failure on systems lacking a Vulkan loader (`#11`). Vulkan will ship as a separate opt-in plugin artifact alongside an always-loadable CPU artifact, tested against every catalog quantization under the reduced shader subset.

## 8. Roadmap Beyond Phase 1 (Separate RFCs Required)

- **Phase 1.5 (Supervised Streaming Dictation):** Add persistent supervised dictation worker, `parakeet-unified-en-0.6b` (after NVIDIA Open Model License review), streaming ABI with committed/tentative revisions and truncation handling, HUD/recovery/cancellation wiring, and vocabulary-vs-replacement separation (`dictation.rs:1619-1633, 1902-1957`).
- **Phase 2A (Default Promotion & Non-Stranding Sherpa Migration):** Keep Sherpa operational through a migration window; provide explicit opt-in GGUF migration with disk-space preflight, atomic config switch after verified decode, rollback capability, retained ONNX weights, and verified Orukeet GGUF parity before retiring `crates/sherpa-plugin` (which reclaims the full **~67 MiB** Sherpa private ORT + plugin footprint on macOS).
- **Phase 2B (Separate RFC: Multicall Binary Consolidation):** Measure real linked binary / DMG delta and design around macOS TCC identity, entitlements, PATH symlink dispatch before Tauri/AppKit init, sandboxed Graph/Apple Speech XPC bundles, and signing/rollback before touching `minutes` + `minutes-app` packaging.
- **Phase 3 (Separate RFC: Whisper & ORT Convergence):** Evaluated only after upstream `transcribe.cpp` adds Whisper word timestamps, full `.bin` compatibility, streaming partials, and verified voiceprint compatibility with `diarize.rs:629-649`.

## 9. Acceptance & CI Gates (Mandatory Before Phase 1 Merge)

### A. Build, Feature Matrix & CI Trigger Gates
Update `.github/workflows/ci.yml` (`ci_gate`) and `tooling/test-coverage.json` so changes under `crates/transcribe-plugin/` trigger dedicated CI jobs:
```bash
cargo build -p minutes-core -p minutes-cli --no-default-features
cargo check -p minutes-core --no-default-features --features engine-transcribe
cargo check -p minutes-core --no-default-features --features engine-transcribe,engine-sherpa,diarize,vad-ort
cargo check -p minutes-cli --no-default-features --features engine-transcribe
cargo test -p minutes-core --no-default-features --features streaming,whisper,engine-transcribe --lib -- --test-threads=1
cargo build --manifest-path crates/transcribe-plugin/Cargo.toml --release --locked
cargo test --manifest-path crates/transcribe-plugin/Cargo.toml --release --locked
```
Plus default-feature clippy, Tauri check, `cargo publish --dry-run` verification for `minutes-core` and `minutes-cli` (keeping `whisper-guard` independently versioned), and C/C++ smoke compilation of `crates/transcribe-plugin/include/minutes_transcribe.h`.

### B. Cross-Platform Artifact Gates
- **macOS:** Real Metal decode + CPU fallback, Mach-O min OS (`11.0`) & arch check, `otool -L` closure (`0` sibling `@rpath` ggml dylibs), `0` exported `_ggml_*` symbols, `default.metallib` discovery + missing/corrupt/relocated `.metallib` tests, nested signing, notarization, relocated `.app` execution, Intel CPU-only verification.
- **Linux:** `GLIBC <= 2.36`, `GLIBCXX <= 3.4.30`, `CXXABI <= 1.3.13`, PIC check, `0` exported native symbols, `0` unresolved `ggml_*`, `objdump` zero AVX-512/AMX check, dual-load-order host-conflict test, clean `debian:12` runtime inference.
- **Windows:** `dumpbin /DIRECTIVES` (`/MD` only, no `/MT` or debug CRT), `dumpbin /IMPORTS` + `/EXPORTS`, restricted DLL loading, AVX2-only disassembly check, long/non-ASCII path test, clean-machine NSIS + desktop zip + CLI zip execution.

### C. Native Safety, Privacy & Lifecycle Fault-Injection Gates
Subprocess crash tests and sanitizer builds verifying:
- `TRANSCRIBE_DUMP_DIR=<tmpdir>` produces **zero** files.
- Worker `SIGKILL` / native abort / wedged decode triggers hard-deadline recovery without affecting active recording WAV preservation.
- Concurrent `cancel_op`, `model_unload`, and `engine_destroy` produce zero UAF/data races; stale `op_id` cancel does not affect next run.
- Two independently loaded models initialize concurrently without global-state races.
- Invalid JSON, NaN/Inf PCM samples, out-of-range/inverted timestamps, oversized payloads, truncated results, ABI mismatch, and missing symbols fail closed cleanly.
- Model replacement while mapped (content-addressed generations) never triggers `SIGBUS`.
- Ctrl+C with blocked stdout during active Metal inference exits cleanly (`#998`).

### D. Minutes Regression & Eval Gates
- Restricted (`Sensitivity::Restricted`) and no-capture (`CapturePolicy::None`) tests across capture, logging, fallback, and recovery.
- Timestamp reconstruction across Silero VAD gaps, checkpoints, resumed jobs, and dual-source merges, including mixed-engine checkpoint provenance after a mid-meeting fallback.
- Predeclared holdout eval gates (`tests/eval/v02`) measuring WER, word-to-speaker attribution accuracy, and proper-name regression ("Every Name, Right").
- Reproducible paired benchmark script running the actual packaged Minutes binary (`whisper`, `sherpa`, `transcribe`) across repeated trials (cold + warm GPU + RSS/GPU memory).
- Old MCP client archive compatibility test + upgrade/rollback with existing Whisper, Sherpa, and Orukeet installations.
- Click-test in `~/Applications/Minutes Dev.app` (`./scripts/install-dev-app.sh`) for Settings engine picker, GGUF download, and meeting transcription (`AGENTS.md`).

## 10. Astra 6.3 Review Disposition

Reviewed by Astra 6.3 (`gpt-6.3-astra`) against repo SHA `be4fff81b1a1302441252e03df4330e077653d98` and upstream `transcribe.cpp` SHA `ead6971ec1fc537786df1c668cffced9e764fba9`. Every finding was incorporated:

| Severity | Count | Resolution in This Revision |
| --- | ---: | --- |
| **P0** | 5 | Supervised worker boundary (3.1); opaque-ID owning-engine ABI + state machine (4.1, 4.2); cooperative cancel vs. worker-kill deadlines (3.1); catalog-only immutable GGUF storage + per-model bounds (3.3); compile-out `TRANSCRIBE_DUMP_DIR` + env sanitization + regression gate (3.2) |
| **P1** | 12 | Linux `-fvisibility=hidden` + `rustc` version script + dual-load-order test (7.2); worker-local `GGML_METAL_PATH_RESOURCES` + explicit `GGML_METAL_EMBED_LIBRARY=OFF` (7.1); Intel CPU-only + component min-OS gates (7.1); Debian wrapper forwarding `TRANSCRIBE_CMAKE_ARGS` + `GLIBCXX`/`CXXABI` floors (7.2); Windows `/MD` directives + separate staging + restricted loading (7.3); explicit `AUTO` vs. GPU error handling + separate Vulkan artifact (5.2, 7.3); pre-`dlopen` trust verification + startup-only init (4.4, 4.1); versioned JSON timing/confidence schema + host `allowed_languages` (4.3); `MeetingGroupDecoder` contract (5.3); structured `EngineProvenance` across checkpoints/merges (5.4); full surface selection matrix (5.2); corrected per-crate Cargo features (5.1) |
| **P2** | 6 | Catalog narrowed to CC BY 4.0 Parakeet v3 only, Cohere/Unified EN deferred with verified licenses (6.1); full native pin + SBOM/notices (6.2); CLI/health/Tauri/MCP separate-archive contract (5.5); multicall binary dedup split to separate RFC (8); Sherpa non-stranding migration protocol (8); corrected 67.05 MiB Sherpa ORT accounting + Phase 3 deps (1, 2, 8) |
| **Nits** | 3 | Phase 0 labeled preliminary + reproducible paired benchmark gate (2, 9D); checked C header + complete null/ownership/truncation rules (4.1, 4.2); Phase 1 narrowed to offline Parakeet v3 meetings first (1) |
