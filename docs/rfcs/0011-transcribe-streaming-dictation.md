# RFC 0011: Persistent Supervised Streaming Dictation Worker & Parakeet Unified EN

- **Status:** Revised (All 24 Astra 6.3 Findings Addressed)
- **Parent Epic:** `minutes-z0g0` (RFC 0010: Cross-platform `transcribe.cpp` speech engine)
- **Task:** `minutes-z0g0.5` (Phase 1.5)
- **Depends on:**
  - [RFC 0010: Cross-platform `transcribe.cpp` speech engine](0010-transcribe-cpp-engine.md) (Phase 1 merged in PR #1630; Settings UI in open PR #1638)
  - [RFC 0004: Copilot real-time stream & capture failure-isolation boundary](0004-copilot-realtime-stream.md)
- **Upstream pin:** `anomalyco/transcribe.cpp` commit `ead6971ec1fc537786df1c668cffced9e764fba9`

---

## 1. Context, Motivation & Phase 1 Benchmark Evidence

RFC 0010 Phase 1 shipped opt-in offline meeting transcription (`engine = "transcribe"`) using `parakeet-tdt-0.6b-v3-q8_0` (CC BY 4.0) inside an isolated `libminutes_transcribe` plugin (`MINUTES_TRANSCRIBE_ABI_VERSION = 1`) executed inside a supervised child process (`crates/core/src/transcribe_worker.rs`).

A paired benchmark executed on the packaged signed bundle `~/Applications/Minutes Dev.app/Contents/MacOS/minutes` (built with `parakeet,metal,engine-sherpa,engine-transcribe` on Apple Silicon) motivated investigating persistent worker reuse:

| Fixture | Engine | Cold (ms) | Warm Median (ms) | Warm RTF | Peak Process RSS (MB) | Fallback |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| `demo.wav` (10.63 s) | `transcribe_metal` | 4913.5 | 1527.5 | 0.1438 | 280.3 | no |
| `demo.wav` (10.63 s) | `transcribe_cpu` | 1660.5 | 1690.1 | 0.1591 | 1185.0 | no |
| `demo.wav` (10.63 s) | `whisper_small` | 6800.2 | 573.8 | 0.0540 | 713.2 | no |
| `demo.wav` (10.63 s) | `sherpa_parakeet_v3_int8` | 1900.5 | 1811.6 | 0.1705 | 1891.8 | no |
| `parity_three_utterances.wav` (7.10 s) | `transcribe_metal` | 1550.0 | 1514.4 | 0.2133 | 258.7 | no |
| `parity_three_utterances.wav` (7.10 s) | `transcribe_cpu` | 1587.3 | 2276.3 | 0.3206 | 1168.8 | no |
| `parity_three_utterances.wav` (7.10 s) | `whisper_small` | 559.2 | 562.8 | 0.0793 | 705.6 | no |
| `parity_three_utterances.wav` (7.10 s) | `sherpa_parakeet_v3_int8` | 1768.8 | 1798.0 | 0.2532 | 1993.6 | no |

Important caveat (`P2-5`): the `13.1 ms` delta between these two short offline v3 clips suggests substantial fixed per-process overhead (spawn, 705 MiB SHA-256 verification, model load, GPU initialization), but does **not** decompose each stage or benchmark `parakeet-unified-en-0.6b-q8_0` streaming. Phase 1.5 adds instrumented stage timings and numeric acceptance thresholds (Section 7) before any default promotion.

Sidecar footprint inside `Contents/MacOS/`: `libminutes_transcribe.dylib` (embedded Metal shaders) is **9.3 MB**, compared with **~66.7 MB** for `libonnxruntime.dylib` (58 MB) + `libsherpa-onnx-c-api.dylib` (8.3 MB) + `libminutes_sherpa.dylib` (431 KB). Peak process RSS was ~260 MB on `transcribe_metal` (Metal unified GPU memory is not fully attributed to process RSS) versus ~1.9 GB on `sherpa_parakeet_v3_int8`.

### Goals

- Add **opt-in** `dictation.backend = "transcribe"` backed by a **persistent supervised worker** that keeps a verified GGUF model loaded across utterances and sessions.
- Keep the **v1 plugin base ABI (`MINUTES_TRANSCRIBE_ABI_VERSION = 1`) completely binary-compatible** (`P1-4`) and add an independently versioned **optional streaming extension (`MINUTES_TRANSCRIBE_STREAM_ABI_VERSION = 1`)**.
- Add **`parakeet-unified-en-0.6b-q8_0`** as a **dictation-only** curated catalog entry (`P1-11`) with complete NVIDIA Open Model License compliance and verified `LICENSE` + `NOTICE` digests (`P2-3`).
- Decouple microphone capture and recovery WAV writes from worker inference (`P0-1`), enforce atomic per-session cancellation and delivery (`P0-2`), track session completeness via explicit `UtteranceOutcome` (`P0-3`), and authorize `AudioTrustBoundary` on every warm-worker request (`P0-4`).
- Preserve strict separation between **recognition biasing (canonical vocabulary values)** and **destructive post-ASR replacements** (`P2-2`).

### Non-Goals

- **Do not change `dictation.backend = "auto"` defaults** (default promotion stays in Phase 2 / `minutes-z0g0.6`).
- **Do not retire `crates/sherpa-plugin`** or change existing Sherpa MCP/release archive layouts.
- **Do not introduce multicall binary consolidation** (separate Phase 2B RFC).
- **Do not add arbitrary user-supplied GGUF paths** or unreviewed multilingual streaming models.

---

## 2. Curated Streaming Model, Eligibility & NVIDIA Open Model License Compliance

### 2.1 Pinned Catalog Record

`crates/core/src/transcribe_engine.rs` (`CATALOG`) adds a second immutable, content-addressed entry alongside `parakeet-tdt-0.6b-v3-q8_0`:

| Field | Value |
| --- | --- |
| `id` | `parakeet-unified-en-0.6b-q8_0` |
| `display_name` | `Parakeet Unified EN 0.6B (Q8_0 GGUF)` |
| `hf_repo` | `handy-computer/parakeet-unified-en-0.6b-gguf` (ungated) |
| `hf_revision` | `843b1b175ace04f5a89d379c79e2518c0d065b25` |
| `upstream_base_model` | `nvidia/parakeet-unified-en-0.6b` (commit `d4ac992`) |
| `license_id` | `NVIDIA-Open-Model-License` (Agreement dated October 24, 2025) |
| `allow_meeting` | `false` (dictation-only until meeting timestamp/attribution parity is verified, `P1-11`) |
| `allow_offline_dictation` | `true` |
| `allow_streaming_dictation` | `true` |
| `supports_streaming` | `true` (buffered mode; qualified NeMo parity per upstream fixture/preset/revision, `Nit-2`) |
| `supports_word_timestamps` | `false` (token timing marked unverified in upstream catalog, `P1-11`) |
| `languages` | `["en"]` |
| `weights.filename` | `parakeet-unified-en-0.6b-Q8_0.gguf` |
| `weights.bytes` | `731_357_568` |
| `weights.sha256` | `4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795` |
| `license_file.filename` | `LICENSE` |
| `license_file.bytes` | `10_597` |
| `license_file.sha256` | `99d771ff4869fcddca4907a360e04d4c0a4627dcdc0d74f6618acabe64da5e75` |
| `notice_file.filename` | `NOTICE` |
| `notice_file.bytes` | `472` |
| `notice_file.sha256` | `7ba185c5fee7bce29bf44ced41a7baa5bdd4393a6f394cd1d11bada44956b3a2` |

### 2.2 Storage Layout, Atomic Completion & `CatalogModel` Extension (`P2-3`)

Extend `CatalogModel` in `crates/core/src/transcribe_engine.rs` with:

- `pub allow_meeting: bool`
- `pub allow_offline_dictation: bool`
- `pub allow_streaming_dictation: bool`
- `pub supports_streaming: bool`
- `pub languages: &'static [&'static str]`
- `pub notice_file: Option<CatalogFile>`
- `pub stream_presets: &'static [StreamPreset]`

All artifacts install into the immutable content-addressed directory:

```text
<model_path>/gguf/parakeet-unified-en-0.6b-q8_0/4b50b6dd862b/
  parakeet-unified-en-0.6b-Q8_0.gguf
  LICENSE
  NOTICE
  ATTRIBUTION.txt
  .complete
```

- Every file is downloaded to a temp sibling with an exact byte ceiling and SHA-256 verification before atomic persist.
- `ATTRIBUTION.txt` and `.complete` are written **only after** `weights`, `license_file`, and `notice_file` (when `Some`) all verify cleanly.
- Progress totals include `weights.bytes + license_file.bytes + notice_file.bytes`.
- `model_installed_fast` and `verify_installed_model_strict` verify `notice_file` whenever `model.notice_file.is_some()`, and require `.complete` on models that require a `NOTICE` file. Existing Phase 1 v3 directories without `notice_file` remain readable for backwards compatibility.

### 2.3 License, Trustworthy AI & Trademark Guardrails (`P2-3`)

Per the NVIDIA Open Model License Agreement (Last Modified October 24, 2025):

- Models are commercially usable, derivatives (including GGUF repackaging/quantization) are permitted, and NVIDIA claims no ownership of outputs.
- Redistribution requires delivering both the full `LICENSE` text and the `NOTICE` file containing the verbatim attribution line:
  > `Licensed by NVIDIA Corporation under the NVIDIA Open Model License`
  The pinned `NOTICE` at commit `843b1b175ace04f5a89d379c79e2518c0d065b25` contains that exact line plus the `handy-computer` conversion disclosure.
- Release review records the incorporated **NVIDIA Trustworthy AI terms** (`https://www.nvidia.com/en-us/agreements/trustworthy-ai/terms/`), updated-license provisions, and separate-component obligations.
- **On-demand user download only:** Minutes installers and release archives do **not** bundle these weights.
- **No implied endorsement:** UI labels and docs use NVIDIA's model name solely to describe origin and display `"NVIDIA Open Model License"` in the Settings installer row and `NOTICE`.

### 2.4 Eligibility & English-Only Language Guard (`P1-11`)

- `configured_meeting_catalog_model(config)` rejects any model with `allow_meeting == false`, so `parakeet-unified-en-0.6b-q8_0` can **never** leak into meeting transcription or meeting Settings.
- `model_fits_language(model, language)` checks `model.languages` for **every** catalog entry (no catch-all `true`). Supported tags match bare BCP-47 codes or primary subtags (`en`, `en-US`, `en_GB`).
- `normalize_native_language_hint(model, language)` maps `None`/`""`/`"auto"` to `Ok(None)` (unset native hint), normalizes accepted regional English tags (`en-US`, `EN_gb`) to `Ok(Some("en"))`, and returns `Err` for unsupported languages so upstream exact-string matching never rejects valid host tags.
- When `config.transcription.language` is `None` or `"auto"` for Unified EN, it is explicitly documented as an English assumption (Unified EN cannot detect language). If `config.ui.language` is explicitly non-English, Settings displays an English-only hint.
- On disallowed explicit non-English language tags (e.g. `"es"`, `"de"`, `"ja"`), Unified EN streaming is refused with a structured log (`step: "dictation_final_engine"`) and resolves once across preflight, preload, live decode, fallback, and recovery:
  1. `parakeet-tdt-0.6b-v3-q8_0` warm offline dictation if installed and language fits its 25 European languages.
  2. Otherwise Whisper with truthful provenance (`whisper:<model>`).

---

## 3. Backward-Compatible Streaming Plugin Extension ABI (`P1-4`)

### 3.1 Preserving v1 Base ABI + Optional Streaming Extension

Keep `#define MINUTES_TRANSCRIBE_ABI_VERSION 1u` and all **10 existing v1 symbols** completely untouched so v1 hosts and v1 plugins remain binary-compatible for offline meetings across separate plugin distribution skew (`P1-4`).

Add an independently versioned optional streaming extension in `crates/transcribe-plugin/include/minutes_transcribe.h` and `crates/transcribe-plugin/src/lib.rs`:

```c
#define MINUTES_TRANSCRIBE_ABI_VERSION 1u
#define MINUTES_TRANSCRIBE_STREAM_ABI_VERSION 1u

uint32_t minutes_transcribe_stream_abi_version(void);

uint64_t minutes_transcribe_stream_begin(void *engine,
                                         uint64_t model_id,
                                         uint64_t op_id,
                                         const char *options_json,
                                         char *err_buf,
                                         size_t err_len);

char *minutes_transcribe_stream_feed(void *engine,
                                     uint64_t stream_id,
                                     const float *samples,
                                     size_t n_samples,
                                     char *err_buf,
                                     size_t err_len);

char *minutes_transcribe_stream_finalize(void *engine,
                                         uint64_t stream_id,
                                         char *err_buf,
                                         size_t err_len);

int32_t minutes_transcribe_stream_reset(void *engine, uint64_t stream_id);
```

- **Host loader (`crates/core/src/transcribe_plugin.rs`):** Keep `EXPECTED_ABI_VERSION = 1`. Resolve `minutes_transcribe_stream_abi_version` and the 4 streaming symbols as an **optional** `Option<StreamPluginApi>`. If absent or version-mismatched (`EXPECTED_STREAM_ABI_VERSION = 1`), offline v1 operations continue normally; only streaming dictation fails closed with an actionable plugin-update error.
- **Additive probe field:** `ProbeResponse` adds `stream_abi_version: u32` (defaults to `0` when deserializing older v1 probe JSON).

### 3.2 Owning Inference Actor for Safe Rust Stream Ownership (`P1-1`)

Upstream `transcribe_cpp::Stream<'a>` holds an exclusive `&'a mut Session`. Do **not** use `transmute` or an unsafe self-referential struct.

Each admitted stream spawns a dedicated **owning inference actor** thread inside `crates/transcribe-plugin/src/lib.rs`:

- `Session` and `Stream<'_>` live as **stack-local variables** inside the actor loop.
- The engine's `streams` table stores only `{ op_id, model_id, cancel: CancelToken, tx: SyncSender<StreamCmd>, join: Option<JoinHandle<()>> }` with bounded queue depth `1`.
- The actor signals `Ok(())` / `Err(msg)` on a startup oneshot **before** `minutes_transcribe_stream_begin` publishes `stream_id`. If begin fails, no `stream_id` is published and the `op_id` + model lease are released immediately.
- On `engine_destroy`, the engine cancels, closes, and joins all remaining stream actors before dropping models so no actor thread can outlive `Engine`.

### 3.3 Exact State Transitions, Truncation & Lease Ownership (`P1-2`, `P1-3`, `Nit-2`)

Native `transcribe_stream_state` has exactly four states: `idle`, `active`, `finished`, `failed`. (Reset is a command that retires the host `stream_id` and returns the native session to `idle`; there is no `"reset"` JSON response state.)

| Condition | State / Lease Disposition |
| --- | --- |
| `stream_begin` fails | No `stream_id` published; `op_id` finished; owner-checked lease released |
| `stream_feed` rejected by pre-native validation (NULL, non-finite, out-of-range, oversized, cumulative cap) | Error written to `err_buf`; stream remains `active` and keeps its lease |
| Native `stream.feed()` fails and native state becomes `Failed` | Terminal failure reported in JSON/error; actor exits; owner-checked lease released; `stream_id` retired |
| `stream_finalize` completes | Capture `StreamUpdate`, `StreamText`, `StreamState`, `was_aborted`, `last_status`; **drop `stream` to end borrow**; read **`session.was_truncated()`** (`P1-2`); emit JSON envelope; actor exits; owner-checked lease released; `stream_id` retired |
| `stream_reset` during execution | Signals `CancelToken`, queues/signals exit, awaits actor exit (or defers drop until in-flight native call returns), releases lease only if `ModelState::Running { op_id }` matches this stream's `op_id`, removes `stream_id` |
| Stale or duplicate `stream_reset` | Harmless no-op returning `1` |
| `stream_feed` / `stream_finalize` after terminal state or reset | Rejected cleanly without native access |

A finalized streaming result is accepted **only** when ALL of the following hold:

```rust
update.is_final
    && update.state == "finished"
    && !update.was_aborted
    && !update.truncated
    && update.error_kind.is_none()
    && !session_cancelled
```

### 3.4 Curated Presets, PCM Bounds & Vocabulary (`P2-2`, `P2-5`, `Nit-1`)

Selectable Parakeet Unified EN presets (from `catalog/parakeet-unified-en-0.6b.json`; **`70-1-0` is excluded** because upstream documents 5.76% F32 WER vs 1.64% for `70-2-2`):

| Preset | `left_ms` | `chunk_ms` | `right_ms` | `lookahead_ms` | Role |
| --- | ---: | ---: | ---: | ---: | --- |
| `70-1-1` | 5600 | 80 | 80 | 160 | Low-latency dictation |
| `70-2-2` | 5600 | 160 | 160 | 320 | **Candidate default** (pending eval gate) |
| `70-2-4` | 5600 | 160 | 320 | 480 | Higher right context |
| `70-7-7` | 5600 | 560 | 560 | 1120 | High accuracy |
| `70-13-13` | 5600 | 1040 | 1040 | 2080 | Reference window preset |

PCM and payload constants (exact arithmetic, `Nit-1`):

- `MAX_STREAM_FEED_SAMPLES = 16_000 * 4` (`64_000` samples / 4 s)
- `MAX_STREAM_FEED_BYTES = MAX_STREAM_FEED_SAMPLES * size_of::<f32>()` = **`256_000` bytes** (exactly **250 KiB**)
- `MAX_STREAM_TOTAL_SAMPLES = 16_000 * 180` (`2_880_000` samples / 180 s ceiling)
- `samples` must be finite `f32` in `[-1.0, 1.0]`.
- `vocabulary` is passed into `RunOptions.vocabulary` **only** when `model.supports(Feature::Vocabulary)` is `true`, using canonical terms only (never setting `ParakeetVocabularyOptions::sounds_like` spelling-replacement extensions, `P2-2`).

### 3.5 Streaming Response JSON Schema (`schema_version = 1`)

```json
{
  "schema_version": 1,
  "revision": 7,
  "state": "active",
  "committed_text": "We should ship ",
  "tentative_text": "phase one",
  "full_text": "We should ship phase one",
  "committed_changed": true,
  "tentative_changed": true,
  "is_final": false,
  "was_aborted": false,
  "truncated": false,
  "input_received_ms": 1400,
  "audio_committed_ms": 960,
  "buffered_ms": 440,
  "error_kind": null
}
```

Valid `state`: `"idle" | "active" | "finished" | "failed"`.
Valid `error_kind`: `null | "aborted" | "output_truncated" | "output_repetition" | "failed"`.
Note (`P2-1`): `committed_text + tentative_text` is a display view only; final `full_text` is authoritative.

---

## 4. Persistent Supervised Worker Supervisor (`P0-4`, `P1-5`, `P1-6`, `P1-7`, `P2-4`)

### 4.1 Single Lifecycle Supervisor State Machine (`P1-7`)

Replace ad-hoc worker globals with a single supervisor state machine:

```text
Empty -> Loading -> Ready -> Leased -> Ready
            |          |        |
            +----------+--------+--> Retiring -> Empty
```

- **Monotonic worker generations (`worker_gen: u64`):** Every spawned child gets a unique generation. All async completions, preload results, cancel handles, and eviction checks validate `(worker_gen)`.
- **Single-flight preload:** Concurrent preload and dictation start join one shared `Loading` attempt; teardown immediately invalidates any in-flight preload completion.
- **No global mutex across IPC/kill/reap:** Release the supervisor lock before blocking pipe I/O, thread joins, process termination, or reaping.
- **Actual idle timer thread:** After **10 minutes** (`DEFAULT_IDLE_TTL = 600s`) with zero active leases and matching `worker_gen`, transition `Ready -> Retiring`, send `Shutdown`, wait up to `2 s` grace, force-kill + reap (`<= 2 s`), and transition to `Empty`.
- **Guaranteed exit cleanup:** Wire shutdown directly into `cleanup_before_process_exit` (covering restarts and normal exits), not only `RunEvent::Exit`.

### 4.2 Per-Request Privacy Authorization & Verified Cache Identity (`P0-4`, `P2-4`)

- **Authorize every request BEFORE cache lookup and PCM dispatch**, including fallback and recovery reprocessing.
- Include `AudioTrustBoundary` (`Standard` vs `PrivateRestricted`) in the worker cache identity alongside `(canonical_plugin_path, verified_plugin_sha256, model_id, model_sha256, requested_backend)`.
- On Linux, `PrivateRestricted` requests are refused **even when a warmed standard worker is already running** (zero PCM bytes cross the pipe).
- **Dictation recovery WAV classification:** Owner-only recovery WAVs created during dictation inherit the strictest policy applicable to the session (`PrivateRestricted` on Linux when restricted policy applies).
- **Verified handshake response:** `ModelLoaded` returns `{ model_id, verified_plugin_sha256, verified_model_sha256, actual_backend }` so the host never guesses the loaded backend or digest.

### 4.3 Correlated Bounded IPC & Independent Cancellation (`P1-5`, `P1-6`)

- Every streaming/control request and response carries `(worker_gen, req_id, stream_id)` (where applicable). Reject malformed, duplicate, stale, or unexpected responses immediately.
- At most **one outstanding compute request** per worker.
- Checked payload validation: `checked_mul(n_samples, 4) == Some(payload.len())` and `payload.len() <= MAX_STREAM_FEED_BYTES`.
- **Bounded aggregate queue:** Bound queued PCM in both bytes and duration; coalesce preview updates so slow HUD consumers cannot back up the worker.
- **Immutable cancellation handles (`P1-5`):** Bind each cancel handle to immutable `(worker_gen, op_id)`. Register `op_id` admission before acknowledging `StreamStarted`, retain early cancellations until admission resolves, and never share a worker-wide sticky `cancelled` boolean across utterances.
- **Blocked write authority:** Supervisor retains independent handle authority to terminate and reap the child when stdin writes stall behind a wedged pipe; cooperative `Cancel` is strictly best-effort.

### 4.4 Deadlines & Generation-Independent Crash Latch (`P2-4`)

| Operation | Hard Deadline |
| --- | ---: |
| `LoadModel` (incl. SHA-256 + Metal warmup) | 30 s |
| `StreamBegin` | 5 s |
| `StreamFeed` | 2 s |
| `StreamFinalize` | 10 s |
| `StreamReset` | 2 s |
| `RunPcm` (warm offline mode) | 30 s |
| `Shutdown` grace before kill + reap | 2 s (kill + reap `<= 2 s`) |

Session crash latch counts **only** unexpected exits, protocol corruption, and hard timeouts (excluding user cancellation, policy refusal, planned retirement, and unsupported config). Tracked per session independently of `worker_gen`: allow at most **1 automatic restart** per session; a 2nd failure latches Whisper for the remainder of the session. Asynchronous preload cannot bypass the latch.

---

## 5. Dictation Integration, Capture Isolation & Transactional Delivery

### 5.1 Capture / Recovery / Inference Separation (`P0-1`, `P1-10`)

The microphone capture channel holds ~64 chunks (~6.4 s) and its producer drops silently on overflow. Never run blocking worker IPC on the capture/recovery/VAD thread:

```text
Microphone
    |
    v
Capture -> Incremental Recovery WAV -> VAD & Pre-roll (400 ms)
    |
    +--> Bounded nonblocking inference queue --> Worker supervisor --> Native worker
```

- Capture writes every sample to the incremental recovery WAV and polls Escape **without ever waiting for worker completion**.
- One authoritative `UtteranceAudio` object owns exact PCM from 400 ms pre-roll through finalization and deferred fallback. Clear it only after complete delivery, explicit discard, or verified transfer to recoverable storage.
- If the inference queue saturates or the worker stalls/fails, abandon streaming for that utterance and recover from complete retained PCM (using `StreamingWhisper::from_complete_audio` for Whisper fallback, never an empty `streaming.finalize()` buffer).
- Treat device reconnection as an explicit utterance discontinuity.

### 5.2 Atomic Cancellation & Session Completeness (`P0-2`, `P0-3`)

Replace shared cancellation flags and ambiguous `Option<FinalizedDictation>` returns with:

- **Fresh per-session cancellation token** allocated **before** publishing the active session (never clearing a shared flag after activation).
- **Atomic session state machine:**
  ```text
  Capturing -> Finalizing -> ReadyToCommit -> Committing -> Delivered
       |           |               |
       +-----------+---------------+----> Cancelled
  ```
  Every async completion carries the session generation. Cancellation before `Committing` wins atomically: suppresses fallback, clipboard/insertion, history records, hooks, and retains zero delivery record (and discards recovery audio). Explicitly document that already-committed CLI stdout or per-phrase output cannot be recalled.
- **Explicit utterance outcome:**
  ```rust
  enum UtteranceOutcome {
      Complete(FinalizedDictation),
      NoSpeech,
      Cancelled,
      RecoverableFailure(FailureReason),
  }
  ```
  Track completeness across the entire accumulated session. Any unresolved speech-bearing `RecoverableFailure` **blocks** automatic combined delivery and recovery WAV retirement.

### 5.3 Unconditional Recording Yield Priority (`P1-8`)

On meeting recording start (`RecordingActive`), give recording unconditional priority:

1. Stop dictation capture immediately and release the microphone.
2. Preserve authorized recovery audio and invalidate the dictation worker lease immediately (no 10 s wait on `stream_finalize` or Whisper fallback).
3. Allow only already-completed results to follow normal delivery rules; defer unfinished recovery until recording ends, and block stale preload/fallback from spawning a worker during active recording.

### 5.4 Bounded Dictation & Recovery Decoder (`P1-9`)

Align the 60 s (`960_000` sample) offline `run_pcm` ceiling, 120 s default `max_utterance_secs`, and 180 s streaming cap via one shared bounded decoder compiled under `engine-transcribe` independently of `engine-sherpa`:

- Stream recovery WAVs through bounded buffers (never load whole multi-minute WAVs into RAM at once).
- Split long offline utterances at safe boundaries while preserving chunk order.
- Enforce checked sample arithmetic and cumulative streaming limits before feeding.
- Carry resolved per-utterance provenance (`transcribe:<actual_model_id>` vs `whisper:<model>`) and preserve `mixed` session provenance semantics.

### 5.5 HUD, Redaction & Separate Settings Installer (`P1-12`, `P2-1`)

- Separate mandatory streaming inference from optional preview publication (desktop compact overlay defaults to `emit_partials: false`).
- Keep `DictationEvent::PartialText` and `"dictation:partial"` intact; add `DictationEvent::StreamingPartial { session_gen, utterance_id, committed, tentative, revision }` redacted to `""` in both overlay replay state and diagnostic logs.
- Update CLI exhaustive event match and latency trace.
- **Separate model install from engine activation (`P1-12`):** Accept an explicit validated `model_id` and usage (`meeting` vs `dictation`). Installing a dictation model never mutates `transcription.engine` or any meeting setting. Reconcile cleanly with PR #1638 once merged.

### 5.6 Production Desktop Distribution (`P1-13`)

Before release users can activate `dictation.backend = "transcribe"`, stage and verify `libminutes_transcribe.{dylib,so,dll}` in all desktop release pipelines (matching `scripts/install-dev-app.sh`):

- `.github/workflows/release-macos.yml` (inside-out sign `libminutes_transcribe.dylib` before outer bundle sign; CPU-only on Intel Mac)
- `.github/workflows/release-windows-desktop.yml` and `tauri/src-tauri/tauri.windows.conf.json` (stage `minutes_transcribe.dll` for NSIS and desktop ZIP; restricted DLL load)
- `.github/workflows/release-cli.yml` and Linux Debian 12 runtime artifact verification

---

## 6. Personal Vocabulary vs. Replacement Separation (`P2-2`)

Centralize recognition-hint construction with explicit `DictationTextMode` and parsed cleanup policy so live and recovery paths behave identically:

| Stage | Source | Allowed on `DictationFinalBackend::Transcribe`? |
| --- | --- | --- |
| **Recognition biasing** (`RunOptions.vocabulary`) | `dictation.experience.dictionary` canonical **values** only (never keys) | **Only** when `model.supports(Feature::Vocabulary)` is `true`; never sets `sounds_like` replacement extensions |
| **Explicit post-ASR replacements** | `dictation.experience.dictionary` `(surface, canonical)` | Yes, except when `cleanup_engine == "none"` or `text_mode == TerminalCode` |
| **Vocabulary-store replacements** | `VocabularyKind::Term \| VocabularyKind::Acronym` only (`cleanup_apply_vocabulary == true`) | Yes; `Person`, `Org`, and `Project` remain excluded from blind substitution |
| **Formatting normalization** (`space_before_currency`) | Parakeet `$<digit>` spacing quirk | Yes, applied **after** capturing verbatim `raw_text` |

`DictationResult.raw_text` always preserves the exact un-modified final model output before currency spacing, trimming, cleanup, or voice commands.

---

## 7. Verification, Fault-Injection & Benchmark Gates

1. **Catalog & license:** Verified exact byte length + SHA-256 for `weights`, `LICENSE`, `NOTICE`, and `.complete` marker; NVIDIA attribution string check; English-only rejection & tag normalization (`en-US` -> `en`, `"auto"` -> unset); `allow_meeting == false` rejects Unified EN from meeting paths.
2. **Plugin streaming ABI (`crates/transcribe-plugin/tests/`):** C11 + C++17 `-Werror` header compile smoke covering both v1 and streaming extension symbols; exact v1 host/plugin skew compatibility tests; streaming lifecycle test (`stream_begin` -> `stream_feed` -> `stream_finalize` -> drop stream -> `session.was_truncated()`); validation rejection vs native `Failed` distinction; owner-checked lease release; NaN/Inf/out-of-range/oversized (>64,000 samples) rejection; unknown preset (`70-1-0`) rejected; `MAX_STREAM_FEED_SAMPLES * 4 == 256_000`.
3. **Capture isolation & transactional delivery:** 15 s stalled inference with zero dropped recovery WAV samples (`P0-1`); Escape injected at every transition including post-reply and pre-flush (`P0-2`); failed middle utterance blocks paste and keeps full 3-utterance WAV (`P0-3`); warmed standard worker rejects Linux `PrivateRestricted` with zero PCM bytes sent (`P0-4`).
4. **Worker lifecycle & recovery:** Preload race, idle TTL expiry, blocked stdin pipe termination, `cleanup_before_process_exit` shutdown, recording yield priority (`P1-8`), 59.9 s/60 s/60.1 s/120 s/180 s and >10 min recovery WAV tests (`P1-9`), deferred `StreamingWhisper::from_complete_audio` fallback (`P1-10`).
5. **Privacy & UI:** Sentinel-string diagnostic log redaction test (`P2-1`), dictation install leaves all meeting config unchanged (`P1-12`), `audit_tauri_ui.mjs --stress` + `check_design_tokens.mjs`, signed `~/Applications/Minutes Dev.app` click-test, and packaged macOS/Linux/Windows smoke verification (`P1-13`).
6. **Evaluation gate (`P2-5`):** Instrumented stage timings (spawn, hash, load, GPU init, first-preview p50/p95, release-to-paste p50/p95, GPU memory, WER) on `parakeet-unified-en-0.6b-q8_0` (`70-2-2` candidate default) across silence, final consonants, numbers, names, negations, vocabulary rescoring, long utterances, and exact chunk-boundary endings, with numeric acceptance thresholds declared prior to execution.

---

## 8. Astra 6.3 Review Disposition

Reviewed by Astra 6.3 (`gpt-6.3-astra`) against Minutes `1bbe2e59cfce48e1251b3dbffa00ba97c0be706c` and pinned `transcribe.cpp` `ead6971ec1fc537786df1c668cffced9e764fba9`. All 24 findings are incorporated:

| ID | Severity | Resolution |
| --- | --- | --- |
| `P0-1` | P0 | Decoupled capture/recovery WAV/VAD from bounded nonblocking inference queue (Section 5.1) |
| `P0-2` | P0 | Fresh per-session cancel token + atomic `Capturing..Delivered \| Cancelled` state machine (Section 5.2) |
| `P0-3` | P0 | Explicit `UtteranceOutcome`; unresolved failure blocks combined paste and WAV retirement (Section 5.2) |
| `P0-4` | P0 | Per-request `AudioTrustBoundary` authorization + trust policy in worker identity (Section 4.2) |
| `P1-1` | P1 | Owning per-stream actor thread with stack-local `Session`/`Stream` (Section 3.2) |
| `P1-2` | P1 | Drop `Stream` and inspect `Session::was_truncated()` before accepting final text (Section 3.3) |
| `P1-3` | P1 | Complete transition table, native 4-state model, owner-ID-checked lease release (Section 3.3) |
| `P1-4` | P1 | Preserve v1 base ABI + add optional versioned streaming extension (`STREAM_ABI_VERSION = 1`) (Section 3.1) |
| `P1-5` | P1 | Immutable `(worker_gen, op_id)` cancel handles, pre-ack admission, early-cancel retention (Section 4.3) |
| `P1-6` | P1 | Correlated `(worker_gen, req_id, stream_id)` IPC, bounded aggregate queue, kill-on-blocked-write (Section 4.3) |
| `P1-7` | P1 | Single lifecycle supervisor state machine, real idle timer, `cleanup_before_process_exit` (Section 4.1) |
| `P1-8` | P1 | Unconditional recording priority on yield; immediate mic release & lease invalidation (Section 5.3) |
| `P1-9` | P1 | Shared bounded chunking decoder independent of Sherpa for 60 s/120 s/180 s & long WAVs (Section 5.4) |
| `P1-10` | P1 | Single `UtteranceAudio` owner + `StreamingWhisper::from_complete_audio` fallback (Section 5.1) |
| `P1-11` | P1 | Explicit catalog eligibility (`allow_meeting: false`), universal `model_fits_language`, bare `en` normalization (Section 2.4) |
| `P1-12` | P1 | Separate model install from engine activation; track PR #1638 reconciliation (Section 5.5) |
| `P1-13` | P1 | Stage & verify `libminutes_transcribe.{dylib,so,dll}` in production release workflows (Section 5.6) |
| `P2-1` | P2 | Separate inference from optional preview publication; sentinel log-redaction tests (Section 5.5) |
| `P2-2` | P2 | Centralized `DictationTextMode`-aware hints, `Feature::Vocabulary` canonical-only, verbatim `raw_text` (Section 6) |
| `P2-3` | P2 | Exact `LICENSE`/`NOTICE` verification, atomic `.complete` marker, Trustworthy AI terms recorded (Sections 2.2, 2.3) |
| `P2-4` | P2 | Verified handshake metadata, per-utterance resolved provenance, generation-independent crash latch (Sections 4.2, 4.4) |
| `P2-5` | P2 | Removed `70-1-0`, qualified Phase 1 benchmark caveat, defined numeric eval plan (Sections 1, 3.4, 7) |
| `Nit-1` | Nit | Exact `64_000 * 4 = 256_000` bytes (`250 KiB`) arithmetic (Section 3.4) |
| `Nit-2` | Nit | Qualified NeMo parity and corrected native 4-state reset terminology (Sections 2.1, 3.3) |
