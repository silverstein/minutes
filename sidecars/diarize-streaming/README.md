# minutes-diarize-sidecar

Persistent **streaming speaker-diarization** sidecar for Minutes' live path.
NVIDIA Sortformer (streaming, 4-speaker) via [`parakeet-rs`](https://crates.io/crates/parakeet-rs) + ONNX `ort`. No Python at runtime.

## Why a separate process / workspace

`parakeet-rs` needs `ort 2.0.0-rc.12` (ndarray 0.17); Minutes' `pyannote-rs` needs
`ort 2.0.0-rc.10` (ndarray 0.16). They cannot coexist in one binary (the `ort-sys`
`links = "onnxruntime"` manifest + the ndarray major bump). Tracked upstream as
`thewh1teagle/pyannote-rs#27`. Until that lands, this diarizer lives in its **own
cargo workspace** and is reached only across the process boundary. The Minutes
side (`crates/core/src/streaming_diarize.rs`, feature `streaming-diarize`) is pure
subprocess IPC + JSON and pulls none of these deps, so there is no conflict.

## Build

```bash
cargo build --release          # from this directory (its own workspace)
```

## Models (manual download or `minutes setup --diarization --model sortformer-ll`)

```bash
# Recommended: low-latency Sortformer v2.1-LL (4-speaker streaming, ~1.04 s lag, ~469 MB fp32):
minutes setup --diarization --model sortformer-ll

# Or download manually:
curl -L -o ~/.minutes/models/diarization/diar_streaming_sortformer_4spk-v2.1-ll.onnx \
  https://huggingface.co/skymoore/diar_streaming_sortformer_4spk-v2.1-ll-onnx/resolve/main/diar_streaming_sortformer_4spk-v2.1-ll.onnx
# SHA-256: e8a1ad4933337df011e13eb905c44b57e6df9a4b702cac0e66a457720fb96b58
```

Benchmark notes (Apple M4 Max, real human LibriSpeech 3/4-speaker crosstalk; see `docs/plans/rd-bets-2026-12.md`):
- Use `--config callhome` (the default) with `v2.1-ll`: `7.06%` DER, `0.0%` speaker confusion, `86.7%` exact overlap recovery at `RTF 0.179` (`5.6x` real-time). Avoid `dihard3` on `v2.1-ll` (~19% missed speech penalty).
- Optional dynamic INT8 quantization (`diar_streaming_sortformer_4spk-v2.1-ll-int8.onnx`) shrinks disk size `492 MB -> 141 MB` and is auto-preferred by Minutes when present (`8.49%` DER on 4-speaker crosstalk, `RTF 0.271`).
- The standard HQ export (`diar_streaming_sortformer_4spk-v2.1.onnx`, `chunk_len=124`, ~10 s lag) also works as a drop-in fallback.

Enable live attribution in `~/.config/minutes/config.toml`:

```toml
[live_transcript]
streaming_diarize = true
streaming_diarize_config = "callhome"
```

## Protocol (v1)

- **args:** `--model <path.onnx>` (required), `--config callhome|dihard3` (default `callhome`).
- **stdin:** repeated frames = `u32` LE byte-length `L`, then `L` bytes of `f32` LE PCM (16 kHz mono). A clean EOF flushes and exits 0.
- **stdout:** NDJSON. First line `{"event":"ready","latency_s":F,"chunk_len":N,"progress":true}`; then one `{"start_ms":U,"end_ms":U,"speaker":N}` per segment (absolute offsets), and `{"event":"progress","processed_ms":U}` after the segments of each step (everything before `U` is diarized, silence included); on EOF `{"event":"flush_done","segments":N}`.
- **stderr:** logs / fatal errors; nonzero exit on fatal error.
- **Contract:** the consumer MUST drain stdout concurrently with writing stdin (separate threads), or a full stdout pipe can deadlock the single-threaded sidecar. Output is low-volume, so this is a correctness contract, not throughput.

## Test

```bash
cargo test --release                         # frame-codec unit tests
python3 test_harness.py target/release/minutes-diarize-sidecar sortformer.onnx <16k_mono.wav>
# asserts: ready event, >= min_segments, == expected_speakers (default 4), flush count matches
```

Limits: 4-speaker ceiling (NUM_SPEAKERS=4); ~10s latency on the standard export.
