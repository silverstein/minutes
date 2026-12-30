# RFC 0012: TinyASR Multilingual Fallback and Instant-Download Tier

- **Status:** Draft (Evaluation & Benchmark Complete)
- **Tracking bead:** `minutes-n89c`
- **Date:** 2026-12-30
- **Related:** [RFC 0010](0010-transcribe-cpp-engine.md) (`transcribe.cpp` engine), [RFC 0011](0011-transcribe-streaming-dictation.md) (streaming dictation)

## 1. Summary

This RFC evaluates **Telegram's TinyASR** (`TelegramMessenger/TinyASR`, crate `github.com/dkaraush/tinyasr` @ `c2e03f2644`) as an **optional pure-Rust, ~35 to 40 MB per-pack multilingual speech engine** for Minutes.

**Bottom line:**

- **Do not replace Parakeet (`transcribe.cpp`) for meetings or calls.** On Teknium's benchmark, Parakeet v3 cuts error rates nearly in half vs TinyASR on real meetings (`8.9%` vs `17%` WER) and calls (`6.7%` vs `12%` WER). Our `transcribe.cpp` plugin already removes the 1.2 GB ONNX RAM penalty, running Parakeet v3 in **~258 to 261 MB RSS** on Apple Silicon Metal.
- **Do evaluate TinyASR to replace Whisper `base`/`small` as the fallback and 75-language instant-download tier.** In our paired Apple M4 Max prototype, TinyASR (`en-es-it-pt.tzf`, 31 MB `.gz`) ran `demo.wav` (10.63 s) in **81.2 ms on 4 CPU cores (131x real-time)** and **213.0 ms on 1 CPU core (50x real-time)** with **145.8 MB peak RSS** (including `tinylid` and `silero_vad.onnx`), zero noise hallucinations, built-in spoken language identification, and built-in hotword context biasing.

## 2. Three-Tier Speech Engine Positioning

| Tier | Engine | Primary Role | Download | Typical RAM | Coverage |
| --- | --- | --- | ---: | ---: | --- |
| Quality (Meetings & Calls) | `transcribe.cpp` (`parakeet-tdt-0.6b-v3-q8_0`) | Default-class accuracy on English & European meetings/calls | ~705 MB | ~260 MB | 25 languages |
| Low-latency EN Dictation | `transcribe.cpp` (`parakeet-unified-en-0.6b-q8_0`) | Persistent warm streaming dictation (`~24 ms` finalize) | ~731 MB | ~203 to 215 MB | English |
| Instant / Multilingual Fallback (Candidate) | **TinyASR** (`engine-tinyasr`, INT4 Zipformer + `tinylid`) | Replace Whisper `base`/`small` for CLI, low-RAM laptops, and non-Parakeet languages | **~30 to 38 MB/pack** | **~146 MB (w/ LID+VAD)** | **75 languages** |

## 3. Upstream Crate Inspection (`dkaraush/tinyasr` @ `c2e03f2644`)

- **License:** `Apache-2.0` (updated from GPL-v3 on 2026-12-29 in commit `ded454fb88`; verify exact commit and retain `LICENSE` in any shipped pack).
- **Build & Footprint:** Rust `edition = "2024"`, **zero external Cargo dependencies**, `crate-type = ["rlib", "staticlib"]`, no C++ toolchain, no ONNX Runtime DLLs, no Metal/CUDA driver coupling.
- **Safety:** `#![deny(unsafe_code)]` at crate root (`src/lib.rs:40`); `unsafe` is confined to `src/ffi.rs` (optional `c-api`) and `no_std` libm shims in `src/compat.rs`. Compiles cleanly under Rust `1.95.0` with a single dead-code warning (`LangInfo::code0`).
- **Built-in Capabilities:**
  - `Models::load_file(asr, vad)`: streams `.tzf` tensors from disk to avoid holding raw weights alongside packed tensors.
  - `Transcription` (offline full-context second pass, `beam = 4`, iterator yielding `Vec<Word>` with timestamps and `join` flags for CJK/Khmer).
  - `Session` (live streaming Zipformer2 transducer with `Event::Partial { open, tail }`, `Event::Commit`, `Event::Replace`, and `Event::Eou` end-of-turn detection).
  - `set_context_phrases(&[&str], score)`: built-in context-graph hotword biasing (compatible with Minutes' canonical dictionary values only, never spelling-replacement keys).
  - `lid::Model` (`tinylid.bin.gz`, 3.7 MB compressed / 4.2 MB raw): 78-language spoken LID gated by Silero VAD (`silero_vad.onnx.gz`, 1.8 MB compressed / 2.1 MB raw).
  - Optional `tinypar.tpar.gz` (698 KB): automatic paragraph segmentation for long text.
- **Model Packs (`models/`):** 38 quantized INT4 packs (`29 to 38 MiB` gzipped each), including `en-es-it-pt.tzf.gz` (31 MiB), `en-ru-uk.tzf.gz` (32 MiB), `fr-de.tzf.gz` (31 MiB), `ar.tzf.gz` (30 MiB), `vi.tzf.gz` (35 MiB), `zh.tzf.gz` (36 MiB), `ja.tzf.gz` (37 MiB), `ko.tzf.gz` (36 MiB), `hi-mr-ur.tzf.gz` (30 MiB), `id-ms.tzf.gz` (30 MiB), `tr-az.tzf.gz` (30 MiB).

## 4. Measured Apple M4 Max Paired Benchmark (Minutes Fixtures)

Hardware: Apple M4 Max. All runs used Minutes' own fixtures (`crates/assets/`). TinyASR ran in a standalone Rust release binary (`tinyasr-bench`) with zero GPU acceleration; `Whisper small` and `Parakeet v3 (transcribe.cpp Metal)` ran through signed `~/Applications/Minutes Dev.app/Contents/MacOS/minutes` (`5f88e686`); `Parakeet Unified EN` used the persistent Metal streaming worker (`70-2-2`).

### 4.1 Speed, Memory, and Load Time (`demo.wav`, 10.63 s)

| Engine | Mode | Wall time | RTF | Peak RSS | Download |
| --- | --- | ---: | ---: | ---: | ---: |
| **TinyASR (`en-es-it-pt`)** | CPU 4T offline (`beam=4`) | **81.2 ms** | **0.0076** | **145.8 MB** (w/ LID+VAD) | **31 MB** |
| TinyASR (`en-es-it-pt`) | CPU 1T offline (`beam=4`) | 213.0 ms | 0.0200 | 145.8 MB | 31 MB |
| TinyASR (`en-es-it-pt`) | CPU 1T streaming (`first_partial 26.6 ms`, `fin 186.3 ms`) | 1770.4 ms | 0.1666 | 145.8 MB | 31 MB |
| TinyASR (`en-ru-uk`) | CPU 4T offline (`beam=4`) | 97.2 ms | 0.0091 | 149.0 MB | 32 MB |
| `Whisper small` (Minutes Dev) | Metal (cold CLI process) | 609.2 ms | 0.0573 | 703.4 MB | ~465 MB |
| `Parakeet v3` (`transcribe.cpp`) | Metal (cold CLI process) | 1598.7 ms | 0.1505 | 261.0 MB | ~705 MB |
| `Parakeet Unified EN` (`transcribe.cpp`) | Metal warm streaming (`70-2-2`, `fin 24.4 ms`) | 2499 ms | 0.2351 | 200.1 MB | ~731 MB |

Cold model load for TinyASR (`Models::load_file`, pack + Silero VAD): **74.2 ms** (`en-ru-uk`) to **78.4 ms** (`en-es-it-pt`). `tinylid` ran in **4.0 to 52.6 ms** on speech clips and returned `None` in **1.5 ms** on `parity_brief_spike.wav`.

### 4.2 Per-Fixture Output Quality & Noise Hallucination Check

| Fixture | TinyASR `en-es-it-pt` (1T) | TinyASR `en-ru-uk` (no HW / w/ HW) | `Whisper small` | `Parakeet v3` (`transcribe.cpp`) |
| --- | --- | --- | --- | --- |
| `demo.wav` (10.63 s) | `...against Whisper and pericate...` | `...pericite...` / **`...parakeet...`** | `...Perikete...` | **`...Parakeet...`** |
| `parity_low_volume.wav` (10.63 s) | `...against Whisper and pericate...` | `...pericite...` / **`...parakeet...`** | `...perikete...` | **`...Parakeet...`** |
| `parity_three_utterances.wav` (7.10 s) | `SLER reviewing the minutes apple, they want to compare speech expectation transcriber against.` (w/ HW: `Wesley are...`) | `""` / **`Wesley are reviewing the minutes apple, they want to compare speech dictation transcriber against.`** | `are reviewing the minutes Apple, they want to compare speech transportation transcriber against` | `Are reviewing the minutes apple, they want to compare speech tractation transcriber against.` |
| `parity_trailing_partial.wav` (1.03 s) | `Matt and Wesley are revenue.` | `Matt and Wesley are revealed...` | `Matt and Wesley are available.` | `Matt and Wesley are often.` |
| `parity_brief_spike.wav` (2.08 s) | **`""`** (`tinylid=None`) | **`""`** (`tinylid=None`) | **`""`** | **`""`** |

Note: `Parakeet Unified EN` (`70-2-2` streaming) produced the cleanest trailing partial (`"Matt and Wesley are"`) across all tested engines.

### 4.3 Key Findings from the Prototype

1. **Hotword context biasing works meaningfully on `en-ru-uk`, less on `en-es-it-pt`:** Passing `["Minutes", "Parakeet", "Whisper", "Wesley", "Mat"]` at `DEFAULT_CONTEXT_SCORE` fixed `"pericite"` to `"parakeet"` on both `demo.wav` and `parity_low_volume.wav` and recovered `parity_three_utterances.wav` from empty output on `en-ru-uk.tzf`, while leaving `"pericate"` unchanged on `en-es-it-pt.tzf`.
2. **Pack-to-pack divergence is real and matters:** On `parity_three_utterances.wav` (three short phrases separated by silence gaps), `en-es-it-pt.tzf` returned partial text while `en-ru-uk.tzf` returned `""` without hotwords. Any integration must pin and evaluate **one explicit English pack** rather than treating any `en-*` pack as interchangeable.
3. **Speed & memory are extraordinary for CPU-only:** Even on 1 core, TinyASR is 3x faster than Metal-accelerated `Whisper small` on `demo.wav` and uses **4.8x less peak RSS**. On 4 cores it runs at **110x to 131x real-time**.

### 4.4 Cross-Language & Real Meeting Context (Teknium Benchmark, 2026-12-30)

From the benchmark published by Teknium (`https://x.com/Teknium/status/2138289719255736775`):

- **Meetings / Calls:** TinyASR `17%` / `12%` WER vs Parakeet v3 `8.9%` / `6.7%` WER (Parakeet remains nearly 2x more accurate for English and European meetings/calls).
- **Languages where Parakeet v3 has no coverage (TinyASR vs Whisper `small`):** AR `6.3%` vs `22%`, VI `5.3%` vs `19%`, ZH `8.7%` vs `12%`, JA `6.2%` vs `11%`, KO `3.6%` vs `4.0%`, TR `8.2%` vs `19%`, HI `14%` vs `61%`, ID `5.8%` vs `15%`.
- **Noise hallucinations (50 clips):** TinyASR `0` vs Parakeet v3 `5`, Whisper `small` `2`, Whisper `base` `2`.

## 5. Proposed Architecture (If Promoted Past Evaluation)

- **Feature Gate:** Optional Cargo feature `engine-tinyasr` (off by default during evaluation). Pure Rust integration means zero C++/CMake/DLL packaging complexity across macOS, Windows, and Linux.
- **Content-Addressed Pinned Pack Catalog:** Reuse RFC 0010/0011's immutable SHA-256 verification and atomic `.complete` marker pattern for `.tzf`, `silero_vad.onnx`, `tinylid.bin`, and optional `tinypar.tpar`. Decompress `.gz` during installation (never on the hot path) and store `LICENSE` beside each pack.
- **Language Routing (`tinylid`):** For `language = "auto"`, run `tinylid` (4.2 MB, `< 55 ms` on speech, `None` on noise) only when routing among installed packs; never silently download a pack without user consent. Explicit configured language bypasses `tinylid`.
- **Proper-Name Context Biasing:** Reuse `build_recognition_vocabulary` (canonical dictionary values only, disabled when `cleanup_engine = "none"` or `TerminalCode`). Tune `context_score` empirically so hotwords never hallucinate onto silence or non-matching speech.
- **Privacy & Failure Isolation:** Because `tinyasr` is pure Rust with `#![deny(unsafe_code)]`, it avoids the native C++/ggml static-destructor hazards (`#998`) and can run safely within Minutes' Linux private-audio boundary as well as macOS/Windows. Still preserve RFC 0004 capture isolation: inference runs off the microphone capture thread with bounded queues and recovery WAV retention.
- **Default Policy:** Keep existing defaults untouched until Phase 2 acceptance passes.

## 6. Risks & Open Questions

1. **Multi-pack UX:** Users who switch between non-overlapping languages (for example, French and Japanese) need clear, lightweight pack management (`~35 MB` per pack, zero surprise downloads).
2. **Short-utterance sensitivity:** `en-ru-uk.tzf` dropped `parity_three_utterances.wav` without hotwords; VAD/end-of-turn thresholds and pack selection need testing on a larger short-phrase dictation corpus.
3. **Edition / MSRV & workspace impact:** `tinyasr` uses `edition = "2024"`, which builds cleanly on our pinned Rust `1.95.0` toolchain. Confirm compatibility with any downstream Windows/Linux CI targets and `no_std`/feature flags before vendoring or depending on a pinned git revision.
4. **License audit:** Confirm the Apache-2.0 transition commit (`ded454fb88`) covers all runtime `.tzf` model weights, `tinylid.bin`, `tinypar.tpar`, and `silero_vad.onnx` (MIT) before shipping in desktop releases.
5. **Streaming finalization latency:** On `demo.wav` (10.63 s), TinyASR's 1T streaming `finish()` took **186.3 ms** (vs `24.4 ms` for `Parakeet Unified EN` on Metal), because `tinyasr::Session::finish` runs a full-context re-decode of the open sentence. Test `beam = 1` or 4 threads in `Session` if used for live dictation.

## 7. Phased Evaluation & Go/No-Go Criteria

1. **Phase 1 (Complete):** Standalone Apple M4 Max benchmark on all 5 Minutes fixtures vs `Whisper small`, `Parakeet v3`, and `Parakeet Unified EN` (`minutes-n89c`).
2. **Phase 2 (Opt-in Spike):**
   - Run TinyASR across a real multilingual eval set (at least `en`, `es`, `fr`, `de`, `ar`, `vi`, `zh`, `ja`, `ko`, `hi`, `tr`, `id`) plus Minutes' proper-name WER harness (`minutes-25x3.1`).
   - Benchmark CPU-only latency and peak RSS on Windows (x86_64 AVX2) and Linux (including `tinyasr` `set_threads(4)` in `Session` and `Transcription`).
   - Verify license provenance for all model artifacts at the pinned commit.
3. **Go/No-Go to promote TinyASR as Whisper fallback / instant tier:**
   - Beats `Whisper small` on **speed (>= 5x faster)** and **peak RSS (<= 250 MB)** across macOS, Windows, and Linux CPU.
   - Zero increase in noise hallucinations on quiet/non-speech eval fixtures (`minutes-r74p`).
   - Equal or better WER than `Whisper small` on CJK/RTL/SE-Asian languages and acceptable fallback accuracy on English short-phrase dictations (zero dropped utterances on `parity_three_utterances.wav` with chosen pack).
   - No regression to Parakeet v3 as the quality leader for English/European meetings and calls.
