//! Local neural audio front-end: DeepFilterNet3 (48 kHz speech enhancement,
//! MIT) and voiceprint-gated MossFormer2-SS-16K target speaker extraction
//! (16 kHz 2-speaker separation + WeSpeaker CAM++ selector, Apache-2.0).
//!
//! Hardware feasibility numbers (Apple M4 Max, real human LibriSpeech speech +
//! production `minutes transcribe`, see `docs/plans/rd-bets-2026-12.md`):
//! - **DeepFilterNet3-ONNX** (8.6 MB, MIT, 48 kHz): `nn_RTF ≈ 0.0047` (~200x
//!   real-time), `+5.8` to `+8.4 dB` SI-SDR noise suppression, `0.00%` clean
//!   WER regression. Works across both Whisper and Sherpa/Parakeet paths.
//! - **MossFormer2-SS-16K INT8** (90.9 MB, Apache-2.0, 16 kHz) + Minutes'
//!   `WeSpeaker CAM++`: `+15` to `+18 dB` SI-SDR, turning `45–100%` WER
//!   overlapping 2-speaker mixtures into `3.03%` WER (`Δcos = 0.50–0.69`), at
//!   `RTF ≈ 0.81–0.92` on M4 Max CPU. Therefore **strictly gated / on-demand**
//!   (never always-on continuous live CPU): bypasses clean solo speech when
//!   voiceprint similarity is already high, and requires a clear cosine margin
//!   before replacing audio ("a wrong rewrite is worse than none").

use crate::config::Config;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Subdirectory under `~/.minutes/models/` storing enhancement ONNX models.
pub const ENHANCE_MODELS_SUBDIR: &str = "enhance";

/// DeepFilterNet3 FP32 ONNX graph (~8.6 MB, MIT license, native 48 kHz).
pub const DEEPFILTERNET3_MODEL_FILENAME: &str = "deepfilternet3.onnx";
pub const DEEPFILTERNET3_MODEL_URL: &str =
    "https://huggingface.co/soniqo/DeepFilterNet3-ONNX/resolve/main/deepfilter.onnx";
pub const DEEPFILTERNET3_MODEL_SHA256: &str =
    "e1157049059434ae0d5857e32c812abea227b975e946b2eb64d001abbce156d3";

/// DeepFilterNet3 canonical ERB filterbank matrices + 960-sample Vorbis window (~127 KB, MIT).
pub const DEEPFILTERNET3_AUX_FILENAME: &str = "deepfilter-auxiliary.bin";
pub const DEEPFILTERNET3_AUX_URL: &str =
    "https://huggingface.co/soniqo/DeepFilterNet3-ONNX/resolve/main/deepfilter-auxiliary.bin";
pub const DEEPFILTERNET3_AUX_SHA256: &str =
    "47e84480f823ab95bee69d9f8a2344074e3d8e7dbb4370d44785b91698a4dca1";

/// MossFormer2-SS-16K quantized INT8 ONNX model (~90.9 MB, Apache-2.0, native 16 kHz).
pub const MOSSFORMER2_SS_FILENAME: &str = "mossformer2-ss-16k-int8.onnx";
pub const MOSSFORMER2_SS_URL: &str =
    "https://huggingface.co/ipsilondev/MossFormer2-SS-16K-ONNX/resolve/main/model.int8.onnx";
pub const MOSSFORMER2_SS_SHA256: &str =
    "1776c854784a2400feb7582ac4e9f922073cd706cb4fd216c98abad937d642b1";

/// Valid values for `[transcription].denoise_engine`.
pub const VALID_DENOISE_ENGINES: &[&str] = &["auto", "deepfilternet3", "rnnoise", "off"];

// DeepFilterNet3 DSP constants (soniqo/DeepFilterNet3-ONNX verified contract).
#[cfg(test)]
const DF_SAMPLE_RATE: usize = 48_000;
const DF_FFT_SIZE: usize = 960;
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
const DF_HOP_SIZE: usize = 480;
const DF_FREQ_BINS: usize = DF_FFT_SIZE / 2 + 1; // 481
const DF_ERB_BANDS: usize = 32;
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
const DF_NB_DF: usize = 96;
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
const DF_ORDER: usize = 5;
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
const DF_LOOKAHEAD: usize = 2;
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
const DF_NORM_ALPHA: f32 = 0.99;
const DF_AUX_FLOATS: usize = DF_FREQ_BINS * DF_ERB_BANDS * 2 + DF_FFT_SIZE;
const DF_AUX_BYTES: usize = DF_AUX_FLOATS * 4;

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
const DF_WINDOWS: DfWindows = DfWindows {
    core: 3_000,
    warmup: 300,
    crossfade: 50,
    lookahead: 50,
};

/// How a long recording is split for DeepFilterNet3, in 10 ms frames.
///
/// The model keeps recurrent state only inside one inference call, so every
/// window after the first starts early enough to rebuild it (`warmup`), and
/// blends into the previous one (`crossfade`). `lookahead` gives the last frames
/// of a window real audio to look at. Memory depends on these numbers, not on
/// how long the recording is. Audio that fits one window is run in one call.
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
#[derive(Debug, Clone, Copy)]
struct DfWindows {
    core: usize,
    warmup: usize,
    crossfade: usize,
    lookahead: usize,
}

#[cfg(test)]
impl DfWindows {
    /// The most frames one inference call can get.
    fn max_frames(&self) -> usize {
        self.warmup + self.core + self.crossfade + self.lookahead
    }
}

// MossFormer2-SS-16K chunking & voiceprint gating constants.
#[cfg(feature = "diarize")]
const TSE_SAMPLE_RATE: usize = 16_000;
#[cfg(feature = "diarize")]
const TSE_CHUNK_SAMPLES: usize = TSE_SAMPLE_RATE * 4; // 4.0 s
#[cfg(feature = "diarize")]
const TSE_HOP_SAMPLES: usize = (TSE_SAMPLE_RATE * 7) / 2; // 3.5 s (0.5 s crossfade)
#[cfg(feature = "diarize")]
const TSE_MIN_CHUNK_SAMPLES: usize = TSE_SAMPLE_RATE; // 1.0 s minimum pad
/// If the raw input already exceeds this cosine similarity against the enrolled
/// voiceprint, treat it as clean solo speech and bypass heavy separation.
/// Calibrated on real LibriSpeech speakers with WeSpeaker CAM++:
/// clean solo = 0.83+, 6 dB crosstalk = 0.77, 0 dB crosstalk = 0.09-0.40.
pub const DEFAULT_TSE_CLEAN_BYPASS_COSINE: f32 = 0.80;
/// ASR-safe attenuation floor (dB) blended into DeepFilterNet3 output in the
/// transcription front-end (`y = (1 - lim) * enh + lim * raw`, where
/// `lim = 10^(-dB / 20)`). Mirrors DeepFilterNet3's `--atten-lim-db 12` flag:
/// prevents low-SNR over-suppression on band-limited 16 kHz audio from tripping
/// Whisper / Silero VAD (calibrated on real `-3 dB` speech: cuts raw ASR WER
/// from 18.2% to 9.1% vs 75.8% unclamped, with 0.0% clean WER regression).
pub const DEFAULT_ASR_ATTEN_LIM_DB: f32 = 12.0;
/// Minimum cosine similarity required on the winning separated track before
/// replacing the original chunk.
pub const DEFAULT_TSE_MIN_TARGET_COSINE: f32 = 0.35;
/// Minimum separation margin `|cos(spk0) - cos(spk1)|` required to select a
/// separated track safely.
pub const DEFAULT_TSE_MIN_COSINE_MARGIN: f32 = 0.08;

/// Errors from neural audio enhancement or target speaker extraction.
#[derive(Debug, thiserror::Error)]
pub enum EnhanceError {
    #[error("enhancement model not installed: {0}")]
    ModelMissing(PathBuf),
    #[error("invalid auxiliary constants at {path}: {reason}")]
    InvalidAux { path: PathBuf, reason: String },
    #[error("enhancement runtime unavailable in this build ({0})")]
    RuntimeUnavailable(&'static str),
    #[error("ONNX inference failed: {0}")]
    Inference(String),
    #[error("voiceprint selection failed: {0}")]
    Voiceprint(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Default directory where enhancement ONNX models live (`~/.minutes/models/enhance`).
pub fn enhance_models_dir(config: &Config) -> PathBuf {
    config.transcription.model_path.join(ENHANCE_MODELS_SUBDIR)
}

/// Resolve installed DeepFilterNet3 `(model_path, aux_path)` if both files exist.
pub fn resolve_deepfilternet3_paths(config: &Config) -> Option<(PathBuf, PathBuf)> {
    let dir = enhance_models_dir(config);
    let model = dir.join(DEEPFILTERNET3_MODEL_FILENAME);
    let aux = dir.join(DEEPFILTERNET3_AUX_FILENAME);
    (model.is_file() && aux.is_file()).then_some((model, aux))
}

/// Resolve installed MossFormer2-SS-16K ONNX model path if present.
pub fn resolve_mossformer2_path(config: &Config) -> Option<PathBuf> {
    let model = enhance_models_dir(config).join(MOSSFORMER2_SS_FILENAME);
    model.is_file().then_some(model)
}

/// Verify a downloaded model file against an expected lowercase hex SHA-256
/// digest using bounded streaming reads.
pub fn verify_sha256(path: &Path, expected_hex: &str) -> std::io::Result<bool> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(expected_hex))
}

/// Parsed DeepFilterNet3 auxiliary matrices and 960-sample Vorbis window.
#[derive(Debug, Clone)]
pub struct DeepFilterAux {
    /// Forward ERB matrix `[481, 32]` row-major.
    pub erb_fb: Vec<f32>,
    /// Inverse ERB matrix `[32, 481]` row-major.
    pub erb_inv: Vec<f32>,
    /// 960-sample Vorbis analysis/synthesis window.
    pub vorbis_window: Vec<f32>,
}

impl DeepFilterAux {
    pub fn load(path: &Path) -> Result<Self, EnhanceError> {
        let bytes = std::fs::read(path)?;
        if bytes.len() != DF_AUX_BYTES {
            return Err(EnhanceError::InvalidAux {
                path: path.to_path_buf(),
                reason: format!("expected {DF_AUX_BYTES} bytes, got {}", bytes.len()),
            });
        }
        let mut floats = Vec::with_capacity(DF_AUX_FLOATS);
        for chunk in bytes.chunks_exact(4) {
            let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if !v.is_finite() {
                return Err(EnhanceError::InvalidAux {
                    path: path.to_path_buf(),
                    reason: "non-finite float in auxiliary binary".into(),
                });
            }
            floats.push(v);
        }
        let erb_len = DF_FREQ_BINS * DF_ERB_BANDS;
        let erb_fb = floats[..erb_len].to_vec();
        let erb_inv = floats[erb_len..2 * erb_len].to_vec();
        let vorbis_window = floats[2 * erb_len..2 * erb_len + DF_FFT_SIZE].to_vec();
        Ok(Self {
            erb_fb,
            erb_inv,
            vorbis_window,
        })
    }
}

/// Outcome of voiceprint-gated target speaker extraction.
#[derive(Debug, Clone)]
pub struct TseResult {
    /// Extracted (or bypassed original) 16 kHz mono f32 samples.
    pub samples: Vec<f32>,
    /// Number of 4 s windows processed.
    pub chunks_processed: usize,
    /// Number of windows where a separated track met the target cosine + margin
    /// thresholds and replaced the mixture.
    pub chunks_separated: usize,
    /// Mean `|cos(spk0) - cos(spk1)|` across processed windows.
    pub mean_cosine_gap: f32,
    /// True when the raw clip already matched the enrolled voiceprint cleanly
    /// above the bypass threshold and separation was skipped.
    pub bypassed_clean: bool,
}

/// Options controlling voiceprint-gated target speaker extraction.
#[derive(Debug, Clone, Copy)]
pub struct TseOptions {
    /// Skip separation when raw clip cosine similarity to the target voiceprint
    /// is at least this high (`None` disables the clean bypass).
    pub clean_bypass_cosine: Option<f32>,
    /// Minimum cosine similarity required on the winning separated track.
    pub min_target_cosine: f32,
    /// Minimum gap between `spk0` and `spk1` cosine similarities.
    pub min_cosine_margin: f32,
}

impl Default for TseOptions {
    fn default() -> Self {
        Self {
            clean_bypass_cosine: Some(DEFAULT_TSE_CLEAN_BYPASS_COSINE),
            min_target_cosine: DEFAULT_TSE_MIN_TARGET_COSINE,
            min_cosine_margin: DEFAULT_TSE_MIN_COSINE_MARGIN,
        }
    }
}

/// `(erb_mask, df_coefs)` for one window: `[T, 32]` and `[5, T, 96, 2]`.
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
type DfPrediction = (Vec<f32>, Vec<f32>);

/// Runs the network on ERB features `[T, 32]`, complex features `[2, T, 96]`, `T`.
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
type DfInfer<'a> = dyn FnMut(&[f32], &[f32], usize) -> Result<DfPrediction, EnhanceError> + 'a;

/// Spectra and normalized features of consecutive frames, starting at `first`.
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
#[derive(Default)]
struct DfFrames {
    first: usize,
    spec: Vec<[Complex; DF_FREQ_BINS]>,
    feat_erb: Vec<f32>,
    feat_re: Vec<f32>,
    feat_im: Vec<f32>,
}

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
impl DfFrames {
    fn end(&self) -> usize {
        self.first + self.spec.len()
    }

    fn drop_before(&mut self, frame: usize) {
        let n = frame.saturating_sub(self.first).min(self.spec.len());
        self.spec.drain(..n);
        self.feat_erb.drain(..n * DF_ERB_BANDS);
        self.feat_re.drain(..n * DF_NB_DF);
        self.feat_im.drain(..n * DF_NB_DF);
        self.first += n;
    }

    /// Apply the ERB gain mask across 481 bins and the order-5, lookahead-2
    /// complex deep filter on the first 96 bins to frame `t`.
    fn enhance(
        &self,
        t: usize,
        aux: &DeepFilterAux,
        (mask, coefs): &DfPrediction,
    ) -> [Complex; DF_FREQ_BINS] {
        let n_frames = self.spec.len();
        let local = t - self.first;
        let mut out = [Complex::ZERO; DF_FREQ_BINS];
        let mask_row = &mask[local * DF_ERB_BANDS..(local + 1) * DF_ERB_BANDS];
        for (k, bin) in out.iter_mut().enumerate().skip(DF_NB_DF) {
            let mut gain = 0.0f32;
            for (band, &m) in mask_row.iter().enumerate() {
                let w = aux.erb_inv[band * DF_FREQ_BINS + k];
                if w != 0.0 {
                    gain += m * w;
                }
            }
            let noisy = self.spec[local][k];
            *bin = Complex::new(noisy.re * gain, noisy.im * gain);
        }
        for (k, bin) in out.iter_mut().enumerate().take(DF_NB_DF) {
            let mut acc = Complex::ZERO;
            for tap in 0..DF_ORDER {
                // tap 0..4 aligns with frame t - 2 + tap (lookahead = 2).
                let Some(src) = (local + tap).checked_sub(DF_LOOKAHEAD) else {
                    continue;
                };
                if src < n_frames {
                    // df_coefs layout: [1, 5, T, 96, 2]
                    let base = ((tap * n_frames + local) * DF_NB_DF + k) * 2;
                    acc = acc + self.spec[src][k] * Complex::new(coefs[base], coefs[base + 1]);
                }
            }
            *bin = acc;
        }
        out
    }
}

/// Turns audio into [`DfFrames`]. The running feature normalization lives here,
/// so it carries across windows exactly as in one pass over the recording.
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
struct DfAnalyzer {
    state_erb: [f32; DF_ERB_BANDS],
    state_unit: [f32; DF_NB_DF],
    previous_hop: [f32; DF_HOP_SIZE],
}

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
impl DfAnalyzer {
    fn new() -> Self {
        Self {
            state_erb: std::array::from_fn(|i| {
                -60.0 + (-30.0) * (i as f32 / (DF_ERB_BANDS - 1) as f32)
            }),
            state_unit: std::array::from_fn(|i| {
                0.001 + (-0.0009) * (i as f32 / (DF_NB_DF - 1) as f32)
            }),
            previous_hop: [0.0; DF_HOP_SIZE],
        }
    }

    /// Add the frame that ends with `hop`. Hops must arrive in order.
    fn push(
        &mut self,
        hop: &[f32; DF_HOP_SIZE],
        aux: &DeepFilterAux,
        fft: &Fft960,
        frames: &mut DfFrames,
    ) {
        let mut windowed = [0.0f32; DF_FFT_SIZE];
        for (i, slot) in windowed.iter_mut().enumerate() {
            let sample = if i < DF_HOP_SIZE {
                self.previous_hop[i]
            } else {
                hop[i - DF_HOP_SIZE]
            };
            *slot = sample * aux.vorbis_window[i];
        }
        self.previous_hop = *hop;

        // Forward STFT scaled by 1 / 960 to match DeepFilterNet3's contract.
        let inv_nfft = 1.0f32 / DF_FFT_SIZE as f32;
        let mut bins = fft.rfft(&windowed);
        for bin in &mut bins {
            bin.re *= inv_nfft;
            bin.im *= inv_nfft;
        }

        for (band, state) in self.state_erb.iter_mut().enumerate() {
            let mut energy = 0.0f32;
            for (k, bin) in bins.iter().enumerate() {
                let w = aux.erb_fb[k * DF_ERB_BANDS + band];
                if w != 0.0 {
                    energy += (bin.re * bin.re + bin.im * bin.im) * w;
                }
            }
            let db = 10.0 * energy.max(1e-10).log10();
            *state = db * (1.0 - DF_NORM_ALPHA) + *state * DF_NORM_ALPHA;
            frames.feat_erb.push((db - *state) / 40.0);
        }
        for (bin, state) in bins.iter().zip(self.state_unit.iter_mut()) {
            let mag = (bin.re * bin.re + bin.im * bin.im).sqrt();
            *state = mag * (1.0 - DF_NORM_ALPHA) + *state * DF_NORM_ALPHA;
            let denom = state.max(1e-10).sqrt();
            frames.feat_re.push(bin.re / denom);
            frames.feat_im.push(bin.im / denom);
        }
        frames.spec.push(bins);
    }
}

/// Run DeepFilterNet3 over `total` samples of 48 kHz audio in bounded windows.
///
/// `read(start, buf)` fills `buf` with input samples from `start`. `infer` gets
/// the ERB features `[T, 32]`, the complex features `[2, T, 96]` and `T`.
/// `write` gets the enhanced samples in order, `total` in all.
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
fn deepfilter_in_windows(
    aux: &DeepFilterAux,
    windows: DfWindows,
    total: usize,
    read: &mut dyn FnMut(usize, &mut [f32]),
    infer: &mut DfInfer<'_>,
    write: &mut dyn FnMut(&[f32]),
) -> Result<(), EnhanceError> {
    if total == 0 {
        return Ok(());
    }
    let fft = Fft960::new();
    // One hop of alignment lead, and a tail long enough to flush the overlap.
    let n_frames = 1 + (DF_HOP_SIZE + total) / DF_HOP_SIZE;
    let mut analyzer = DfAnalyzer::new();
    let mut frames = DfFrames::default();
    let mut overlap = [0.0f32; DF_HOP_SIZE];
    let mut written = 0usize;
    // The previous window's version of the first frames of this one.
    let mut previous: Vec<[Complex; DF_FREQ_BINS]> = Vec::new();
    let mut core_start = 0usize;

    loop {
        let full_end = core_start + windows.core + windows.crossfade + windows.lookahead;
        let last = n_frames <= full_end;
        let (core_end, window_end) = if last {
            (n_frames, n_frames)
        } else {
            (core_start + windows.core, full_end)
        };

        while frames.end() < window_end {
            let start = frames.end() * DF_HOP_SIZE;
            let mut hop = [0.0f32; DF_HOP_SIZE];
            if start < total {
                let n = DF_HOP_SIZE.min(total - start);
                read(start, &mut hop[..n]);
            }
            analyzer.push(&hop, aux, &fft, &mut frames);
        }

        let t_len = frames.spec.len();
        let mut feat_spec = Vec::with_capacity(2 * t_len * DF_NB_DF);
        feat_spec.extend_from_slice(&frames.feat_re);
        feat_spec.extend_from_slice(&frames.feat_im);
        let prediction = infer(&frames.feat_erb, &feat_spec, t_len)?;
        if prediction.0.len() < t_len * DF_ERB_BANDS
            || prediction.1.len() < DF_ORDER * t_len * DF_NB_DF * 2
        {
            return Err(EnhanceError::Inference(format!(
                "unexpected DeepFilterNet3 output sizes: erb_mask={}, df_coefs={}",
                prediction.0.len(),
                prediction.1.len()
            )));
        }

        for t in core_start..core_end {
            let mut bins = frames.enhance(t, aux, &prediction);
            if let Some(old) = previous.get(t - core_start) {
                let new_share = (t - core_start + 1) as f32 / (previous.len() + 1) as f32;
                for (bin, old) in bins.iter_mut().zip(old) {
                    bin.re = bin.re * new_share + old.re * (1.0 - new_share);
                    bin.im = bin.im * new_share + old.im * (1.0 - new_share);
                }
            }
            for bin in &mut bins {
                bin.re *= DF_FFT_SIZE as f32;
                bin.im *= DF_FFT_SIZE as f32;
            }
            let synth = fft.irfft(&bins);
            let mut hop = [0.0f32; DF_HOP_SIZE];
            for i in 0..DF_HOP_SIZE {
                hop[i] = overlap[i] + synth[i] * aux.vorbis_window[i];
                overlap[i] = synth[DF_HOP_SIZE + i] * aux.vorbis_window[DF_HOP_SIZE + i];
            }
            // The first hop is the alignment lead, not audio.
            if t > 0 && written < total {
                let n = DF_HOP_SIZE.min(total - written);
                write(&hop[..n]);
                written += n;
            }
        }
        if last {
            return Ok(());
        }
        previous = (core_end..core_end + windows.crossfade)
            .map(|t| frames.enhance(t, aux, &prediction))
            .collect();
        frames.drop_before(core_end.saturating_sub(windows.warmup));
        core_start = core_end;
    }
}

/// A loaded DeepFilterNet3 model. Loading is the slow part, so one batch
/// operation keeps one of these for all its audio (see [`AudioFrontEnd`]).
#[cfg(any(feature = "diarize", feature = "vad-ort"))]
pub struct DeepFilterNet3 {
    session: ort::session::Session,
    aux: DeepFilterAux,
}

#[cfg(any(feature = "diarize", feature = "vad-ort"))]
impl DeepFilterNet3 {
    pub fn load(model_path: &Path, aux_path: &Path) -> Result<Self, EnhanceError> {
        use ort::session::builder::GraphOptimizationLevel;

        for path in [model_path, aux_path] {
            if !path.is_file() {
                return Err(EnhanceError::ModelMissing(path.to_path_buf()));
            }
        }
        let aux = DeepFilterAux::load(aux_path)?;
        let session = ort::session::Session::builder()
            .map_err(|e| EnhanceError::Inference(format!("session builder: {e}")))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| EnhanceError::Inference(format!("opt level: {e}")))?
            .commit_from_file(model_path)
            .map_err(|e| EnhanceError::Inference(format!("load deepfilternet3: {e}")))?;
        Ok(Self { session, aux })
    }

    fn run(
        &mut self,
        windows: DfWindows,
        total: usize,
        read: &mut dyn FnMut(usize, &mut [f32]),
        write: &mut dyn FnMut(&[f32]),
    ) -> Result<(), EnhanceError> {
        let session = &mut self.session;
        deepfilter_in_windows(
            &self.aux,
            windows,
            total,
            read,
            &mut |erb, spec, t| df_infer(session, erb, spec, t),
            write,
        )
    }

    /// Enhance 48 kHz mono audio.
    pub fn enhance_48k(&mut self, samples_48k: &[f32]) -> Result<Vec<f32>, EnhanceError> {
        self.enhance_48k_in(DF_WINDOWS, samples_48k)
    }

    fn enhance_48k_in(
        &mut self,
        windows: DfWindows,
        samples_48k: &[f32],
    ) -> Result<Vec<f32>, EnhanceError> {
        let mut out = Vec::with_capacity(samples_48k.len());
        self.run(
            windows,
            samples_48k.len(),
            &mut |start, buf| buf.copy_from_slice(&samples_48k[start..start + buf.len()]),
            &mut |chunk| out.extend_from_slice(chunk),
        )?;
        Ok(out)
    }

    /// Enhance 16 kHz mono audio by resampling `16 kHz -> 48 kHz ->
    /// DeepFilterNet3 -> 16 kHz` with zero-phase Blackman-windowed sinc
    /// filters. The 48 kHz audio is never held in memory as a whole.
    pub fn enhance_16k(&mut self, samples_16k: &[f32]) -> Result<Vec<f32>, EnhanceError> {
        let up = Upsampler3x::new(samples_16k);
        let mut down = Decimator3x::new(samples_16k.len() * 3);
        self.run(
            DF_WINDOWS,
            samples_16k.len() * 3,
            &mut |start, buf| up.fill(start, buf),
            &mut |chunk| down.push(chunk),
        )?;
        Ok(down.out)
    }
}

#[cfg(any(feature = "diarize", feature = "vad-ort"))]
fn df_infer(
    session: &mut ort::session::Session,
    feat_erb: &[f32],
    feat_spec: &[f32],
    n_frames: usize,
) -> Result<DfPrediction, EnhanceError> {
    use ndarray::ArrayView4;

    let erb = ArrayView4::from_shape((1, 1, n_frames, DF_ERB_BANDS), feat_erb)
        .map_err(|e| EnhanceError::Inference(format!("feat_erb shape: {e}")))?;
    let spec = ArrayView4::from_shape((1, 2, n_frames, DF_NB_DF), feat_spec)
        .map_err(|e| EnhanceError::Inference(format!("feat_spec shape: {e}")))?;
    let inputs = ort::inputs! {
        "feat_erb" => ort::value::TensorRef::from_array_view(erb.into_dyn())
            .map_err(|e| EnhanceError::Inference(format!("feat_erb tensor: {e}")))?,
        "feat_spec" => ort::value::TensorRef::from_array_view(spec.into_dyn())
            .map_err(|e| EnhanceError::Inference(format!("feat_spec tensor: {e}")))?,
    };
    let outputs = session
        .run(inputs)
        .map_err(|e| EnhanceError::Inference(format!("deepfilternet3 run: {e}")))?;
    let tensor = |name: &str| -> Result<Vec<f32>, EnhanceError> {
        let (_, data) = outputs
            .get(name)
            .ok_or_else(|| EnhanceError::Inference(format!("missing {name} output")))?
            .try_extract_tensor::<f32>()
            .map_err(|e| EnhanceError::Inference(format!("extract {name}: {e}")))?;
        Ok(data.to_vec())
    };
    Ok((tensor("erb_mask")?, tensor("df_coefs")?))
}

/// Placeholder for builds without an ONNX runtime; it can never be loaded.
#[cfg(not(any(feature = "diarize", feature = "vad-ort")))]
pub struct DeepFilterNet3 {}

#[cfg(not(any(feature = "diarize", feature = "vad-ort")))]
impl DeepFilterNet3 {
    pub fn load(_model_path: &Path, _aux_path: &Path) -> Result<Self, EnhanceError> {
        Err(EnhanceError::RuntimeUnavailable(
            "compile with `diarize` or `vad-ort` to enable ONNX DeepFilterNet3",
        ))
    }

    pub fn enhance_16k(&mut self, _samples_16k: &[f32]) -> Result<Vec<f32>, EnhanceError> {
        Err(EnhanceError::RuntimeUnavailable(
            "compile with `diarize` or `vad-ort` to enable ONNX DeepFilterNet3",
        ))
    }
}

/// Blend `enhanced` with `raw` using DeepFilterNet3's canonical attenuation
/// floor (`atten_lim_db`, e.g., `12.0` dB -> `lim ≈ 0.2512`) so low-SNR
/// enhancement preserves speech cues for downstream VAD/ASR.
pub fn apply_attenuation_limit(enhanced: &[f32], raw: &[f32], atten_lim_db: f32) -> Vec<f32> {
    if !atten_lim_db.is_finite() || atten_lim_db <= 0.0 {
        return raw.to_vec();
    }
    let lim = 10.0f32.powf(-atten_lim_db / 20.0).clamp(0.0, 1.0);
    let wet = 1.0 - lim;
    enhanced
        .iter()
        .zip(raw.iter())
        .map(|(&e, &r)| (wet * e + lim * r).clamp(-1.0, 1.0))
        .collect()
}

/// What a piece of audio is, so preprocessing cannot remove speech that belongs
/// in the transcript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AudioPurpose {
    /// Not known. Treated like a meeting: everyone's words stay.
    #[default]
    Unspecified,
    /// The user speaking to their computer.
    Dictation,
    /// The microphone stem of a dual-source recording.
    VoiceStem,
    /// The call or system stem of a dual-source recording: other people.
    SystemStem,
    /// A recording with everyone in one track.
    MeetingMix,
}

impl AudioPurpose {
    /// Extraction keeps one person and drops whoever talks over them, so it is
    /// only for audio that is meant to hold just the user.
    pub fn allows_target_speaker_extraction(self) -> bool {
        matches!(self, Self::Dictation | Self::VoiceStem)
    }
}

/// A model that is loaded at most once for each path. A failed load is
/// remembered too, so a broken file is not opened again for every decode group.
struct LoadedOnce<T> {
    path: PathBuf,
    model: Option<T>,
}

impl<T> LoadedOnce<T> {
    /// The model for `path`, or `None` when loading it failed, now or before.
    fn get_or_load<'a>(
        slot: &'a mut Option<Self>,
        path: &Path,
        load: impl FnOnce() -> Option<T>,
    ) -> Option<&'a mut T> {
        if slot.as_ref().is_none_or(|loaded| loaded.path != path) {
            *slot = Some(Self {
                path: path.to_path_buf(),
                model: load(),
            });
        }
        slot.as_mut().and_then(|loaded| loaded.model.as_mut())
    }
}

/// The neural stages in front of ASR, with the models they loaded. One batch
/// operation owns one of these, so its decode groups share a single session.
#[derive(Default)]
pub(crate) struct AudioFrontEnd {
    deepfilternet3: Option<LoadedOnce<DeepFilterNet3>>,
}

impl AudioFrontEnd {
    /// Best-effort DeepFilterNet3 enhancement of 16 kHz audio when configured
    /// and installed. Returns `None` when disabled, unavailable, or on failure
    /// so transcription falls back cleanly.
    #[cfg_attr(
        not(any(feature = "whisper", feature = "engine-sherpa")),
        allow(dead_code)
    )]
    pub(crate) fn try_enhance(&mut self, samples_16k: &[f32], config: &Config) -> Option<Vec<f32>> {
        if samples_16k.is_empty() || !config.transcription.noise_reduction {
            return None;
        }
        let engine = config.transcription.denoise_engine.trim();
        if engine.eq_ignore_ascii_case("off") || engine.eq_ignore_ascii_case("rnnoise") {
            return None;
        }
        let Some((model_path, aux_path)) = resolve_deepfilternet3_paths(config) else {
            if engine.eq_ignore_ascii_case("deepfilternet3") {
                tracing::warn!(
                    dir = %enhance_models_dir(config).display(),
                    "transcription.denoise_engine = \"deepfilternet3\" requested, \
                     but model files are not installed (run `minutes setup --enhance`); \
                     continuing without DeepFilterNet3"
                );
            }
            return None;
        };
        let model = LoadedOnce::get_or_load(&mut self.deepfilternet3, &model_path, || {
            DeepFilterNet3::load(&model_path, &aux_path)
                .map_err(|error| {
                    tracing::warn!(%error, "could not load DeepFilterNet3; using raw audio");
                })
                .ok()
        })?;
        match model.enhance_16k(samples_16k) {
            Ok(enhanced) => {
                let blended =
                    apply_attenuation_limit(&enhanced, samples_16k, DEFAULT_ASR_ATTEN_LIM_DB);
                tracing::info!(
                    samples = blended.len(),
                    atten_lim_db = DEFAULT_ASR_ATTEN_LIM_DB,
                    "applied DeepFilterNet3 neural noise reduction"
                );
                Some(blended)
            }
            Err(error) => {
                tracing::warn!(%error, "DeepFilterNet3 enhancement failed; falling back to raw audio");
                None
            }
        }
    }
}

/// Extract a target speaker from a 16 kHz mono recording using
/// `MossFormer2-SS-16K` (INT8, Apache-2.0) + Minutes' `WeSpeaker CAM++`
/// speaker embedding selector.
#[cfg(feature = "diarize")]
pub fn extract_target_speaker(
    samples_16k: &[f32],
    target_embedding: &[f32],
    model_path: &Path,
    config: &Config,
    options: TseOptions,
) -> Result<TseResult, EnhanceError> {
    use ndarray::Array2;
    use ort::session::builder::GraphOptimizationLevel;
    use ort::session::Session;

    if samples_16k.is_empty() {
        return Ok(TseResult {
            samples: Vec::new(),
            chunks_processed: 0,
            chunks_separated: 0,
            mean_cosine_gap: 0.0,
            bypassed_clean: true,
        });
    }
    if target_embedding.is_empty() {
        return Err(EnhanceError::Voiceprint("empty target voiceprint".into()));
    }
    if !model_path.is_file() {
        return Err(EnhanceError::ModelMissing(model_path.to_path_buf()));
    }

    let mut emb_session = crate::diarize::SpeakerEmbeddingSession::load(config)
        .map_err(|e| EnhanceError::Voiceprint(e.to_string()))?;

    // Voiceprint pre-gate: skip expensive separation on clean solo speech that
    // already strongly matches the enrolled user.
    if let Some(bypass_thresh) = options.clean_bypass_cosine {
        let probe_len = samples_16k.len().min(TSE_SAMPLE_RATE * 6);
        let raw_i16 = f32_to_normalized_i16(&samples_16k[..probe_len]);
        if let Ok(raw_emb) = emb_session.extract_window(&raw_i16) {
            let raw_cos = crate::voice::cosine_similarity(&raw_emb, target_embedding);
            if raw_cos >= bypass_thresh {
                return Ok(TseResult {
                    samples: samples_16k.to_vec(),
                    chunks_processed: 0,
                    chunks_separated: 0,
                    mean_cosine_gap: 0.0,
                    bypassed_clean: true,
                });
            }
        }
    }

    let mut session = Session::builder()
        .map_err(|e| EnhanceError::Inference(format!("session builder: {e}")))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| EnhanceError::Inference(format!("opt level: {e}")))?
        .commit_from_file(model_path)
        .map_err(|e| EnhanceError::Inference(format!("load mossformer2: {e}")))?;

    let total = samples_16k.len();
    let ovl = TSE_CHUNK_SAMPLES - TSE_HOP_SAMPLES;
    let mut out = vec![0.0f32; total + TSE_CHUNK_SAMPLES];
    let mut wsum = vec![0.0f32; total + TSE_CHUNK_SAMPLES];
    let mut chunks_processed = 0usize;
    let mut chunks_separated = 0usize;
    let mut cos_gap_sum = 0.0f32;

    let mut pos = 0usize;
    while pos < total {
        let end = (pos + TSE_CHUNK_SAMPLES).min(total);
        let orig_len = end - pos;
        let run_len = orig_len.max(TSE_MIN_CHUNK_SAMPLES);
        let mut input = Array2::<f32>::zeros((1, run_len));
        for i in 0..orig_len {
            input[[0, i]] = samples_16k[pos + i];
        }

        let outputs = {
            let inputs = ort::inputs! {
                "inputs" => ort::value::TensorRef::from_array_view(input.view().into_dyn())
                    .map_err(|e| EnhanceError::Inference(format!("mossformer2 input: {e}")))?,
            };
            session
                .run(inputs)
                .map_err(|e| EnhanceError::Inference(format!("mossformer2 run: {e}")))?
        };

        let (_, spk0_data) = outputs
            .get("spk0")
            .ok_or_else(|| EnhanceError::Inference("missing spk0 output".into()))?
            .try_extract_tensor::<f32>()
            .map_err(|e| EnhanceError::Inference(format!("extract spk0: {e}")))?;
        let (_, spk1_data) = outputs
            .get("spk1")
            .ok_or_else(|| EnhanceError::Inference("missing spk1 output".into()))?
            .try_extract_tensor::<f32>()
            .map_err(|e| EnhanceError::Inference(format!("extract spk1: {e}")))?;
        if spk0_data.len() < orig_len || spk1_data.len() < orig_len {
            return Err(EnhanceError::Inference(
                "mossformer2 output shorter than input window".into(),
            ));
        }

        // MossFormer2-SS-16K outputs unnormalized waveforms (often peak 20..80)
        // with consistent internal gain across chunks. Score speakers on
        // RMS-normalized i16, then match separated track level cleanly for
        // overlap-add synthesis.
        let s0_raw = &spk0_data[..orig_len];
        let s1_raw = &spk1_data[..orig_len];
        let e0 = emb_session
            .extract_window(&f32_to_normalized_i16(s0_raw))
            .map_err(|e| EnhanceError::Voiceprint(e.to_string()))?;
        let e1 = emb_session
            .extract_window(&f32_to_normalized_i16(s1_raw))
            .map_err(|e| EnhanceError::Voiceprint(e.to_string()))?;

        let c0 = crate::voice::cosine_similarity(&e0, target_embedding);
        let c1 = crate::voice::cosine_similarity(&e1, target_embedding);
        let gap = (c0 - c1).abs();
        cos_gap_sum += gap;
        let (best_cos, winner_raw) = if c0 >= c1 { (c0, s0_raw) } else { (c1, s1_raw) };
        let chunk_rms = rms_f32(&samples_16k[pos..end]);
        let scaled_winner: Vec<f32>;
        let chosen: &[f32] =
            if best_cos >= options.min_target_cosine && gap >= options.min_cosine_margin {
                chunks_separated += 1;
                // Preserve MossFormer2's natural energy ratio between the two
                // separated sources (`s0` + `s1` ≈ mixture), scaling by the
                // mixture's combined RMS rather than forcing quiet tails up.
                let combined_rms =
                    ((rms_f32(s0_raw).powi(2) + rms_f32(s1_raw).powi(2)).sqrt()).max(1e-7);
                let gain = (chunk_rms / combined_rms)
                    .min(0.95 / winner_raw.iter().fold(1e-7f32, |m, &s| m.max(s.abs())));
                scaled_winner = winner_raw
                    .iter()
                    .map(|&s| (s * gain).clamp(-1.0, 1.0))
                    .collect();
                &scaled_winner
            } else {
                &samples_16k[pos..end]
            };

        chunks_processed += 1;
        let has_left = pos > 0 && orig_len >= ovl;
        let has_right = pos + TSE_CHUNK_SAMPLES < total && orig_len >= ovl;
        for i in 0..orig_len {
            let mut w = 1.0f32;
            if has_left && i < ovl {
                w *= i as f32 / ovl as f32;
            }
            if has_right && i >= orig_len - ovl {
                w *= (orig_len - 1 - i) as f32 / ovl as f32;
            }
            out[pos + i] += chosen[i] * w;
            wsum[pos + i] += w;
        }
        pos += TSE_HOP_SAMPLES;
    }

    let mut extracted = Vec::with_capacity(total);
    for i in 0..total {
        let v = if wsum[i] > 1e-6 {
            (out[i] / wsum[i]).clamp(-1.0, 1.0)
        } else {
            samples_16k[i]
        };
        extracted.push(v);
    }

    let mean_cosine_gap = if chunks_processed > 0 {
        cos_gap_sum / chunks_processed as f32
    } else {
        0.0
    };

    Ok(TseResult {
        samples: extracted,
        chunks_processed,
        chunks_separated,
        mean_cosine_gap,
        bypassed_clean: false,
    })
}

#[cfg(not(feature = "diarize"))]
pub fn extract_target_speaker(
    _samples_16k: &[f32],
    _target_embedding: &[f32],
    _model_path: &Path,
    _config: &Config,
    _options: TseOptions,
) -> Result<TseResult, EnhanceError> {
    Err(EnhanceError::RuntimeUnavailable(
        "compile with `diarize` to enable voiceprint-gated target speaker extraction",
    ))
}

/// Resolve the local user's enrolled voiceprint embedding from `~/.minutes/voices.db`.
///
/// Follows "Every Name, Right":
/// - When `config.identity.name` is configured, matches ONLY that identity for
///   the active embedding model and abstains (`Ok(None)`) if not found (never
///   substituting another person's profile after a model version upgrade).
/// - When `config.identity.name` is unset/blank, falls back to the sole enrolled
///   profile only when exactly one active profile exists; abstains otherwise.
pub fn load_enrolled_self_embedding(config: &Config) -> Result<Option<Vec<f32>>, EnhanceError> {
    let conn = crate::voice::open_db().map_err(|e| EnhanceError::Voiceprint(e.to_string()))?;
    let model_id = crate::voice::model_version(config);
    let profiles = crate::voice::list_active_profiles(&conn, model_id)
        .map_err(|e| EnhanceError::Voiceprint(e.to_string()))?;
    Ok(select_self_embedding_from_profiles(
        &profiles,
        config.identity.name.as_deref(),
    ))
}

fn select_self_embedding_from_profiles(
    profiles: &[crate::voice::ActiveProfile],
    identity_name: Option<&str>,
) -> Option<Vec<f32>> {
    if profiles.is_empty() {
        return None;
    }
    if let Some(needle) = identity_name.map(str::trim).filter(|s| !s.is_empty()) {
        let needle_slug = crate::voice::person_slug(needle);
        return profiles
            .iter()
            .find(|p| {
                p.name.eq_ignore_ascii_case(needle)
                    || p.person_slug.eq_ignore_ascii_case(needle)
                    || (!needle_slug.is_empty() && p.person_slug == needle_slug)
            })
            .map(|p| p.embedding.clone());
    }
    if profiles.len() == 1 {
        return Some(profiles[0].embedding.clone());
    }
    None
}

/// Best-effort voiceprint-gated TSE when `transcription.target_speaker_extraction`
/// is enabled, the MossFormer2 model is installed, and an unambiguous enrolled
/// voiceprint exists. Fails open to the original audio on any missing prerequisite.
///
/// Never runs on audio that other people are meant to be heard in: see
/// [`AudioPurpose::allows_target_speaker_extraction`].
pub fn try_extract_enrolled_target(
    samples_16k: &[f32],
    config: &Config,
    purpose: AudioPurpose,
) -> Option<TseResult> {
    try_extract_target_with(samples_16k, config, purpose, extract_enrolled_target)
}

/// The purpose and config gate, apart from the models, so it can be tested.
fn try_extract_target_with(
    samples_16k: &[f32],
    config: &Config,
    purpose: AudioPurpose,
    extract: impl FnOnce(&[f32], &Config) -> Option<TseResult>,
) -> Option<TseResult> {
    if samples_16k.is_empty() || !config.transcription.target_speaker_extraction {
        return None;
    }
    if !purpose.allows_target_speaker_extraction() {
        tracing::debug!(
            ?purpose,
            "target speaker extraction skipped: this audio can hold other people's words"
        );
        return None;
    }
    extract(samples_16k, config)
}

fn extract_enrolled_target(samples_16k: &[f32], config: &Config) -> Option<TseResult> {
    let Some(model_path) = resolve_mossformer2_path(config) else {
        tracing::warn!(
            dir = %enhance_models_dir(config).display(),
            "transcription.target_speaker_extraction is enabled, but \
             mossformer2-ss-16k-int8.onnx is not installed (run `minutes setup --enhance --model mossformer2-tse`); \
             continuing with raw audio"
        );
        return None;
    };
    let target_emb = match load_enrolled_self_embedding(config) {
        Ok(Some(emb)) => emb,
        Ok(None) => {
            tracing::warn!(
                "transcription.target_speaker_extraction is enabled, but no unambiguous \
                 enrolled voiceprint was found in voices.db; continuing with raw audio"
            );
            return None;
        }
        Err(error) => {
            tracing::warn!(%error, "could not load enrolled voiceprint for TSE; continuing with raw audio");
            return None;
        }
    };
    match extract_target_speaker(
        samples_16k,
        &target_emb,
        &model_path,
        config,
        TseOptions::default(),
    ) {
        Ok(res) => {
            tracing::info!(
                bypassed_clean = res.bypassed_clean,
                chunks_separated = res.chunks_separated,
                chunks_processed = res.chunks_processed,
                mean_cosine_gap = format!("{:.3}", res.mean_cosine_gap),
                "voiceprint-gated target speaker extraction completed"
            );
            Some(res)
        }
        Err(error) => {
            tracing::warn!(%error, "target speaker extraction failed; falling back to raw audio");
            None
        }
    }
}

#[cfg(feature = "diarize")]
fn rms_f32(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let energy: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (energy / samples.len() as f64).sqrt() as f32
}

/// Convert `f32` audio to RMS-normalized `i16` (`target RMS = 0.1`, matching
/// `voice::solo_embedding_windows`) for `pyannote-rs` / `WeSpeaker CAM++`.
#[cfg(feature = "diarize")]
fn f32_to_normalized_i16(samples: &[f32]) -> Vec<i16> {
    let rms = rms_f32(samples);
    let gain = if rms > 1e-6 {
        (0.1 / rms).min(20.0)
    } else {
        1.0
    };
    samples
        .iter()
        .map(|&s| ((s * gain).clamp(-1.0, 1.0) * 32767.0).round() as i16)
        .collect()
}

/// Zero-phase Blackman-windowed sinc FIR kernel for exact 3x resampling
/// (`16 kHz <-> 48 kHz`, cutoff ~7.2 kHz, ~58 dB stopband rejection).
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
const RESAMPLE_3X_HALF_TAPS: usize = 24;
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
const RESAMPLE_3X_TAPS: usize = RESAMPLE_3X_HALF_TAPS * 2 + 1;

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
fn sinc_3x_kernel() -> [f32; RESAMPLE_3X_TAPS] {
    use std::f64::consts::PI;

    // Normalized cutoff in cycles/sample at 48 kHz: 0.45 / 3.0 = 0.15 (7.2 kHz).
    let fc = 0.45 / 3.0;
    let half = RESAMPLE_3X_HALF_TAPS as f64;
    let span = (RESAMPLE_3X_TAPS - 1) as f64;
    let mut k = [0.0f32; RESAMPLE_3X_TAPS];
    for (idx, slot) in k.iter_mut().enumerate() {
        let t = idx as f64 - half;
        let sinc = if t == 0.0 {
            2.0 * fc
        } else {
            (2.0 * PI * fc * t).sin() / (PI * t)
        };
        let n = idx as f64 / span;
        let win = 0.42 - 0.5 * (2.0 * PI * n).cos() + 0.08 * (4.0 * PI * n).cos();
        *slot = (sinc * win) as f32;
    }
    k
}

/// Zero-phase 3x polyphase upsampler (`16 kHz -> 48 kHz`) with unity DC gain
/// on each polyphase branch. Any range of the output can be made on its own.
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
struct Upsampler3x<'a> {
    samples_16k: &'a [f32],
    kernel: [f32; RESAMPLE_3X_TAPS],
    phase_sums: [f32; 3],
}

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
impl<'a> Upsampler3x<'a> {
    fn new(samples_16k: &'a [f32]) -> Self {
        let kernel = sinc_3x_kernel();
        let phase_sums = std::array::from_fn(|phase| {
            let sum: f32 = kernel
                .iter()
                .enumerate()
                .filter(|(idx, _)| {
                    let offset = *idx as isize - RESAMPLE_3X_HALF_TAPS as isize;
                    (phase as isize - offset).rem_euclid(3) == 0
                })
                .map(|(_, &w)| w)
                .sum();
            if sum.abs() > 1e-6 {
                sum
            } else {
                1.0
            }
        });
        Self {
            samples_16k,
            kernel,
            phase_sums,
        }
    }

    /// Fill `out` with 48 kHz samples from output position `start`.
    fn fill(&self, start: usize, out: &mut [f32]) {
        let max_idx = self.samples_16k.len() as isize - 1;
        for (i, slot) in out.iter_mut().enumerate() {
            let out_pos = (start + i) as isize;
            let mut acc = 0.0f32;
            for (k_idx, &w) in self.kernel.iter().enumerate() {
                let tap_pos = out_pos - (k_idx as isize - RESAMPLE_3X_HALF_TAPS as isize);
                if tap_pos.rem_euclid(3) == 0 {
                    let src_i = (tap_pos / 3).clamp(0, max_idx) as usize;
                    acc += self.samples_16k[src_i] * w;
                }
            }
            *slot = acc / self.phase_sums[(start + i) % 3];
        }
    }
}

/// Zero-phase 3x anti-aliased decimator (`48 kHz -> 16 kHz`) for audio that
/// arrives in pieces. Keeps only the input the filter still needs.
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
struct Decimator3x {
    kernel: [f32; RESAMPLE_3X_TAPS],
    inv_sum: f32,
    total_48k: usize,
    /// Input from position `base` on.
    pending: Vec<f32>,
    base: usize,
    out: Vec<f32>,
}

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
impl Decimator3x {
    fn new(total_48k: usize) -> Self {
        let kernel = sinc_3x_kernel();
        let sum: f32 = kernel.iter().sum();
        Self {
            kernel,
            inv_sum: if sum.abs() > 1e-6 { 1.0 / sum } else { 1.0 },
            total_48k,
            pending: Vec::new(),
            base: 0,
            out: Vec::with_capacity(total_48k / 3),
        }
    }

    fn push(&mut self, chunk: &[f32]) {
        self.pending.extend_from_slice(chunk);
        let received = self.base + self.pending.len();
        let max_idx = self.total_48k as isize - 1;
        while self.out.len() < self.total_48k / 3 {
            let center = self.out.len() * 3;
            if received < self.total_48k && center + RESAMPLE_3X_HALF_TAPS >= received {
                break;
            }
            let mut acc = 0.0f32;
            for (k_idx, &w) in self.kernel.iter().enumerate() {
                let src = (center as isize + k_idx as isize - RESAMPLE_3X_HALF_TAPS as isize)
                    .clamp(0, max_idx) as usize;
                acc += self.pending[src - self.base] * w;
            }
            self.out.push(acc * self.inv_sum);
        }
        let needed_from = (self.out.len() * 3).saturating_sub(RESAMPLE_3X_HALF_TAPS);
        let done = needed_from
            .saturating_sub(self.base)
            .min(self.pending.len());
        self.pending.drain(..done);
        self.base += done;
    }
}

// ── Zero-dependency mixed-radix 960-point FFT (`960 = 15 * 64`) ──────────

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
#[derive(Debug, Clone, Copy, Default)]
struct Complex {
    re: f32,
    im: f32,
}

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
impl Complex {
    const ZERO: Self = Self { re: 0.0, im: 0.0 };
    #[inline]
    fn new(re: f32, im: f32) -> Self {
        Self { re, im }
    }
    #[inline]
    fn conj(self) -> Self {
        Self {
            re: self.re,
            im: -self.im,
        }
    }
}

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
impl std::ops::Add for Complex {
    type Output = Self;
    #[inline]
    fn add(self, rhs: Self) -> Self {
        Self {
            re: self.re + rhs.re,
            im: self.im + rhs.im,
        }
    }
}

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
impl std::ops::Sub for Complex {
    type Output = Self;
    #[inline]
    fn sub(self, rhs: Self) -> Self {
        Self {
            re: self.re - rhs.re,
            im: self.im - rhs.im,
        }
    }
}

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
impl std::ops::Mul for Complex {
    type Output = Self;
    #[inline]
    fn mul(self, rhs: Self) -> Self {
        Self {
            re: self.re * rhs.re - self.im * rhs.im,
            im: self.re * rhs.im + self.im * rhs.re,
        }
    }
}

/// Precomputed mixed-radix (`15 × 64`) 960-point real FFT/IFFT matching
/// `numpy.fft.rfft` / `numpy.fft.irfft` conventions with zero external crates.
#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
struct Fft960 {
    twiddle_64: [Complex; 32],
    twiddle_15: [[Complex; 15]; 15],
    twiddle_960: [[Complex; 64]; 15],
}

#[cfg(any(feature = "diarize", feature = "vad-ort", test))]
impl Fft960 {
    fn new() -> Self {
        use std::f64::consts::PI;

        let mut twiddle_64 = [Complex::ZERO; 32];
        for (k, slot) in twiddle_64.iter_mut().enumerate() {
            let ang = -2.0 * PI * (k as f64) / 64.0;
            *slot = Complex::new(ang.cos() as f32, ang.sin() as f32);
        }

        let mut twiddle_15 = [[Complex::ZERO; 15]; 15];
        for (p, row) in twiddle_15.iter_mut().enumerate() {
            for (m, slot) in row.iter_mut().enumerate() {
                let ang = -2.0 * PI * ((p * m) as f64) / 15.0;
                *slot = Complex::new(ang.cos() as f32, ang.sin() as f32);
            }
        }

        let mut twiddle_960 = [[Complex::ZERO; 64]; 15];
        for (m, row) in twiddle_960.iter_mut().enumerate() {
            for (r, slot) in row.iter_mut().enumerate() {
                let ang = -2.0 * PI * ((m * r) as f64) / 960.0;
                *slot = Complex::new(ang.cos() as f32, ang.sin() as f32);
            }
        }

        Self {
            twiddle_64,
            twiddle_15,
            twiddle_960,
        }
    }

    fn fft64_inplace(&self, buf: &mut [Complex; 64]) {
        // Bit-reversal permutation for N = 64 (6 bits).
        for i in 0..64usize {
            let j = i.reverse_bits() >> (usize::BITS - 6);
            if i < j {
                buf.swap(i, j);
            }
        }
        let mut size = 2usize;
        while size <= 64 {
            let half = size / 2;
            let step = 64 / size;
            for start in (0..64).step_by(size) {
                for k in 0..half {
                    let w = self.twiddle_64[k * step];
                    let u = buf[start + k];
                    let v = buf[start + k + half] * w;
                    buf[start + k] = u + v;
                    buf[start + k + half] = u - v;
                }
            }
            size *= 2;
        }
    }

    fn fft_complex(&self, input: &[Complex; DF_FFT_SIZE]) -> [Complex; DF_FFT_SIZE] {
        // Factor N = 15 * 64: input[15*k + m] -> 15 FFTs of length 64.
        let mut sub = [[Complex::ZERO; 64]; 15];
        for m in 0..15 {
            let mut row = [Complex::ZERO; 64];
            for k in 0..64 {
                row[k] = input[15 * k + m];
            }
            self.fft64_inplace(&mut row);
            for r in 0..64 {
                sub[m][r] = row[r] * self.twiddle_960[m][r];
            }
        }

        // Combine along m = 0..15 for each r = 0..64 -> output[r + 64*p].
        let mut out = [Complex::ZERO; DF_FFT_SIZE];
        for r in 0..64 {
            for p in 0..15 {
                let mut acc = Complex::ZERO;
                let tw = &self.twiddle_15[p];
                for m in 0..15 {
                    acc = acc + sub[m][r] * tw[m];
                }
                out[r + 64 * p] = acc;
            }
        }
        out
    }

    fn rfft(&self, input: &[f32; DF_FFT_SIZE]) -> [Complex; DF_FREQ_BINS] {
        let mut c_in = [Complex::ZERO; DF_FFT_SIZE];
        for i in 0..DF_FFT_SIZE {
            c_in[i] = Complex::new(input[i], 0.0);
        }
        let full = self.fft_complex(&c_in);
        let mut out = [Complex::ZERO; DF_FREQ_BINS];
        out.copy_from_slice(&full[..DF_FREQ_BINS]);
        out
    }

    fn irfft(&self, spec: &[Complex; DF_FREQ_BINS]) -> [f32; DF_FFT_SIZE] {
        // Inverse via conjugate trick: IFFT(X) = conj(FFT(conj(X))) / N.
        let mut c_in = [Complex::ZERO; DF_FFT_SIZE];
        c_in[0] = spec[0].conj();
        c_in[DF_FFT_SIZE / 2] = spec[DF_FFT_SIZE / 2].conj();
        for k in 1..(DF_FFT_SIZE / 2) {
            c_in[k] = spec[k].conj();
            c_in[DF_FFT_SIZE - k] = spec[k];
        }
        let full = self.fft_complex(&c_in);
        let inv_n = 1.0f32 / DF_FFT_SIZE as f32;
        let mut out = [0.0f32; DF_FFT_SIZE];
        for i in 0..DF_FFT_SIZE {
            out[i] = full[i].re * inv_n;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[test]
    fn fft960_matches_direct_dft_and_round_trips_accurately() {
        let plan = Fft960::new();
        let mut x = [0.0f32; DF_FFT_SIZE];
        for (i, slot) in x.iter_mut().enumerate() {
            let t = i as f64 / DF_SAMPLE_RATE as f64;
            *slot =
                (0.6 * (2.0 * PI * 440.0 * t).sin() + 0.3 * (2.0 * PI * 1750.0 * t).cos()) as f32;
        }
        let spec = plan.rfft(&x);

        // Spot-check selected frequency bins against naive O(N) DFT formula.
        for &bin in &[0usize, 1, 7, 35, 95, 240, 480] {
            let mut re = 0.0f64;
            let mut im = 0.0f64;
            for (n, &sample) in x.iter().enumerate() {
                let ang = -2.0 * PI * (bin * n) as f64 / DF_FFT_SIZE as f64;
                re += f64::from(sample) * ang.cos();
                im += f64::from(sample) * ang.sin();
            }
            assert!(
                (spec[bin].re as f64 - re).abs() < 1e-3,
                "bin {bin} re mismatch: {} vs {re}",
                spec[bin].re
            );
            assert!(
                (spec[bin].im as f64 - im).abs() < 1e-3,
                "bin {bin} im mismatch: {} vs {im}",
                spec[bin].im
            );
        }

        // Inverse round-trip must reconstruct the signal to < 1e-5.
        let recon = plan.irfft(&spec);
        let max_err = x
            .iter()
            .zip(recon.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_err < 1e-5,
            "irfft(rfft(x)) max_err too large: {max_err}"
        );
    }

    #[test]
    fn aux_loader_rejects_wrong_size_and_parses_valid_binary() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.bin");
        std::fs::write(&bad, [0u8; 16]).unwrap();
        assert!(matches!(
            DeepFilterAux::load(&bad),
            Err(EnhanceError::InvalidAux { .. })
        ));

        let good = dir.path().join("good.bin");
        let bytes = vec![0u8; DF_AUX_BYTES];
        std::fs::write(&good, &bytes).unwrap();
        let aux = DeepFilterAux::load(&good).unwrap();
        assert_eq!(aux.erb_fb.len(), DF_FREQ_BINS * DF_ERB_BANDS);
        assert_eq!(aux.erb_inv.len(), DF_FREQ_BINS * DF_ERB_BANDS);
        assert_eq!(aux.vorbis_window.len(), DF_FFT_SIZE);
    }

    #[test]
    fn resample_16k_to_48k_and_back_preserves_length_and_dc() {
        let input = vec![0.42f32; 1600];
        let mut up = vec![0.0f32; 4800];
        Upsampler3x::new(&input).fill(0, &mut up);
        let mut down = Decimator3x::new(4800);
        down.push(&up);
        assert_eq!(down.out.len(), 1600);
        assert!(down.out.iter().all(|s| (s - 0.42).abs() < 1e-5));
    }

    #[test]
    fn try_enhance_fails_open_when_models_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.transcription.model_path = dir.path().to_path_buf();
        config.transcription.noise_reduction = true;
        config.transcription.denoise_engine = "deepfilternet3".into();
        assert!(AudioFrontEnd::default()
            .try_enhance(&[0.1f32; 1600], &config)
            .is_none());

        // preprocess_samples_for_transcription must pass through untouched when
        // engine is explicit "deepfilternet3" with missing models or when "off".
        let raw = vec![0.125f32; 160];
        let out = crate::transcribe::preprocess_samples_for_transcription(
            &raw,
            &config,
            AudioPurpose::Dictation,
            &mut AudioFrontEnd::default(),
        );
        assert_eq!(out, raw);

        config.transcription.denoise_engine = "off".into();
        let out_off = crate::transcribe::preprocess_samples_for_transcription(
            &raw,
            &config,
            AudioPurpose::Dictation,
            &mut AudioFrontEnd::default(),
        );
        assert_eq!(out_off, raw);

        config.transcription.target_speaker_extraction = true;
        assert!(try_extract_enrolled_target(&raw, &config, AudioPurpose::Dictation).is_none());
    }

    /// Filterbanks and window shaped like the real ones: 15-bin bands and the
    /// power-complementary Vorbis window.
    fn synthetic_aux() -> DeepFilterAux {
        let mut erb_fb = vec![0.0f32; DF_FREQ_BINS * DF_ERB_BANDS];
        let mut erb_inv = vec![0.0f32; DF_FREQ_BINS * DF_ERB_BANDS];
        for k in 0..DF_FREQ_BINS {
            let band = (k / 15).min(DF_ERB_BANDS - 1);
            erb_fb[k * DF_ERB_BANDS + band] = 1.0 / 15.0;
            erb_inv[band * DF_FREQ_BINS + k] = 1.0;
        }
        let vorbis_window = (0..DF_FFT_SIZE)
            .map(|i| {
                let inner = (PI * (i as f64 + 0.5) / DF_FFT_SIZE as f64).sin();
                (PI / 2.0 * inner * inner).sin() as f32
            })
            .collect();
        DeepFilterAux {
            erb_fb,
            erb_inv,
            vorbis_window,
        }
    }

    fn noisy_speechlike(len: usize) -> Vec<f32> {
        let mut lcg: u64 = 7;
        (0..len)
            .map(|i| {
                lcg = lcg
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let noise = ((lcg >> 33) as f32 / (1u64 << 31) as f32) * 2.0 - 1.0;
                let t = i as f64 / DF_SAMPLE_RATE as f64;
                let level = 0.2 + 0.15 * (2.0 * PI * 1.3 * t).sin();
                (level * (2.0 * PI * 330.0 * t).sin()) as f32 + 0.05 * noise
            })
            .collect()
    }

    /// Stands in for the network: its output follows the features, so wrong
    /// normalization or alignment changes the audio, and it has recurrent state
    /// that starts from zero on each call, like the real one.
    fn fake_network(memory: f32, feat_erb: &[f32], feat_spec: &[f32], t: usize) -> DfPrediction {
        let mut state = [0.0f32; DF_ERB_BANDS];
        let mut mask = Vec::with_capacity(t * DF_ERB_BANDS);
        for row in feat_erb.chunks(DF_ERB_BANDS) {
            for (s, x) in state.iter_mut().zip(row) {
                *s = memory * *s + (1.0 - memory) * x;
                mask.push(0.6 + 0.3 * s.tanh());
            }
        }
        let mut coefs = vec![0.0f32; DF_ORDER * t * DF_NB_DF * 2];
        for tap in 0..DF_ORDER {
            for i in 0..t * DF_NB_DF {
                coefs[(tap * t * DF_NB_DF + i) * 2] = 0.2 + 0.05 * feat_spec[i].tanh();
            }
        }
        (mask, coefs)
    }

    fn run_fake(windows: DfWindows, samples: &[f32], memory: f32) -> (Vec<f32>, Vec<usize>) {
        let mut out = Vec::new();
        let mut calls = Vec::new();
        deepfilter_in_windows(
            &synthetic_aux(),
            windows,
            samples.len(),
            &mut |start, buf| buf.copy_from_slice(&samples[start..start + buf.len()]),
            &mut |erb, spec, t| {
                calls.push(t);
                Ok(fake_network(memory, erb, spec, t))
            },
            &mut |chunk| out.extend_from_slice(chunk),
        )
        .unwrap();
        (out, calls)
    }

    const SMALL_WINDOWS: DfWindows = DfWindows {
        core: 40,
        warmup: 30,
        crossfade: 6,
        lookahead: 4,
    };

    #[test]
    fn windowed_deepfilter_matches_one_pass_and_bounds_every_call() {
        // Not a whole number of hops, so the tail is covered too.
        let samples = noisy_speechlike(3 * DF_SAMPLE_RATE + 137);
        let (whole, calls) = run_fake(DF_WINDOWS, &samples, 0.0);
        assert_eq!(calls.len(), 1, "short audio still runs in one call");

        let (windowed, calls) = run_fake(SMALL_WINDOWS, &samples, 0.0);
        assert!(calls.len() > 5);
        assert!(calls.iter().all(|&t| t <= SMALL_WINDOWS.max_frames()));
        assert_eq!(windowed.len(), samples.len());
        let worst = whole
            .iter()
            .zip(&windowed)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 1e-5, "windows change the audio by {worst}");
        assert!(whole.iter().any(|s| s.abs() > 0.05));
    }

    #[test]
    fn deepfilter_warmup_hides_recurrent_state_resets() {
        let samples = noisy_speechlike(2 * DF_SAMPLE_RATE);
        let (whole, _) = run_fake(DF_WINDOWS, &samples, 0.8);
        let worst = |windows| {
            run_fake(windows, &samples, 0.8)
                .0
                .iter()
                .zip(&whole)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max)
        };
        let cold = worst(DfWindows {
            warmup: DF_LOOKAHEAD,
            ..SMALL_WINDOWS
        });
        let warm = worst(SMALL_WINDOWS);
        assert!(warm < 1e-3, "{warm}");
        assert!(warm * 10.0 < cold, "warm {warm}, cold {cold}");
    }

    #[test]
    fn deepfilter_window_edges_keep_every_sample() {
        let hop = DF_HOP_SIZE;
        let edge = (SMALL_WINDOWS.core + SMALL_WINDOWS.crossfade + SMALL_WINDOWS.lookahead) * hop;
        for len in [1, hop - 1, hop, edge - hop, edge, edge + 1, 2 * edge] {
            assert_eq!(
                run_fake(SMALL_WINDOWS, &noisy_speechlike(len), 0.0).0.len(),
                len
            );
        }
        assert!(run_fake(SMALL_WINDOWS, &[], 0.0).0.is_empty());
    }

    #[test]
    fn streaming_resamplers_do_not_depend_on_chunk_size() {
        let input: Vec<f32> = noisy_speechlike(2_000);
        let up = Upsampler3x::new(&input);
        let mut whole = vec![0.0f32; 6_000];
        up.fill(0, &mut whole);
        let mut pieces = vec![0.0f32; 6_000];
        for (i, piece) in pieces.chunks_mut(481).enumerate() {
            up.fill(i * 481, piece);
        }
        assert_eq!(whole, pieces);

        let mut one = Decimator3x::new(6_000);
        one.push(&whole);
        let mut many = Decimator3x::new(6_000);
        for piece in whole.chunks(77) {
            many.push(piece);
            assert!(many.pending.len() < 77 + RESAMPLE_3X_TAPS + 3);
        }
        assert_eq!(one.out.len(), 2_000);
        assert_eq!(one.out, many.out);
    }

    #[test]
    fn a_model_loads_once_even_when_it_fails() {
        let mut loads = 0;
        let mut slot = None;
        for _ in 0..3 {
            let model = LoadedOnce::get_or_load(&mut slot, Path::new("a"), || {
                loads += 1;
                Some(5)
            });
            assert_eq!(model.copied(), Some(5));
        }
        assert_eq!(loads, 1);
        for _ in 0..3 {
            let model = LoadedOnce::get_or_load(&mut slot, Path::new("broken"), || {
                loads += 1;
                None
            });
            assert!(model.is_none());
        }
        assert_eq!(loads, 2);
    }

    #[test]
    fn target_extraction_never_runs_where_other_people_belong() {
        let mut config = Config::default();
        let ran = |config: &Config, purpose| {
            let mut ran = false;
            try_extract_target_with(&[0.1; 160], config, purpose, |_, _| {
                ran = true;
                None
            });
            ran
        };
        use AudioPurpose::*;
        for purpose in [Unspecified, Dictation, VoiceStem, SystemStem, MeetingMix] {
            assert!(!ran(&config, purpose), "off by default");
        }
        config.transcription.target_speaker_extraction = true;
        for purpose in [Unspecified, SystemStem, MeetingMix] {
            assert!(!ran(&config, purpose), "{purpose:?} holds other people");
        }
        for purpose in [Dictation, VoiceStem] {
            assert!(ran(&config, purpose));
        }
        assert_eq!(AudioPurpose::default(), Unspecified);
    }

    /// Set `MINUTES_DFN3_DIR` to a folder with the two pinned model files.
    #[cfg(any(feature = "diarize", feature = "vad-ort"))]
    #[test]
    #[ignore = "requires the DeepFilterNet3 model via MINUTES_DFN3_DIR"]
    fn real_deepfilternet3_windows_match_one_pass() {
        let dir = PathBuf::from(std::env::var("MINUTES_DFN3_DIR").unwrap());
        let mut model = DeepFilterNet3::load(
            &dir.join(DEEPFILTERNET3_MODEL_FILENAME),
            &dir.join(DEEPFILTERNET3_AUX_FILENAME),
        )
        .unwrap();
        // Real speech: the model all but silences a synthetic tone, and then a
        // ratio says nothing.
        let mut speech = Vec::new();
        let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets/demo.wav");
        let mut reader = hound::WavReader::open(demo).unwrap();
        assert_eq!(reader.spec().sample_rate, 16_000);
        speech.extend(
            reader
                .samples::<i16>()
                .map(|s| f32::from(s.unwrap()) / 32_768.0),
        );
        while speech.len() < 70 * 16_000 {
            speech.extend_from_within(..);
        }
        let mut samples = vec![0.0f32; speech.len() * 3];
        Upsampler3x::new(&speech).fill(0, &mut samples);
        let one_pass = DfWindows {
            core: usize::MAX / 4,
            ..DF_WINDOWS
        };
        let whole = model.enhance_48k_in(one_pass, &samples).unwrap();
        let windowed = model.enhance_48k(&samples).unwrap();
        let energy = |v: &mut dyn Iterator<Item = f32>| v.map(|x| f64::from(x * x)).sum::<f64>();
        let error = energy(&mut whole.iter().zip(&windowed).map(|(a, b)| a - b));
        let snr_db = 10.0 * (energy(&mut whole.iter().copied()) / error.max(1e-20)).log10();
        println!("windowed vs one pass: {snr_db:.1} dB");
        assert!(snr_db > 40.0, "{snr_db:.1} dB");
    }

    #[test]
    fn verify_sha256_matches_known_digest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.bin");
        std::fs::write(&path, b"minutes-enhance").unwrap();
        // sha256("minutes-enhance")
        let mut hasher = Sha256::new();
        hasher.update(b"minutes-enhance");
        let expected = format!("{:x}", hasher.finalize());
        assert!(verify_sha256(&path, &expected).unwrap());
        assert!(!verify_sha256(&path, "0000000000000000").unwrap());
    }

    #[test]
    fn attenuation_limit_blends_with_expected_gain() {
        let enh = vec![0.0f32; 4];
        let raw = vec![1.0f32; 4];
        let out = apply_attenuation_limit(&enh, &raw, 12.0);
        // 10^(-12/20) = 0.25118864
        assert!((out[0] - 0.25118864).abs() < 1e-4);
        let passthrough = apply_attenuation_limit(&enh, &raw, 0.0);
        assert_eq!(passthrough, raw);
    }

    #[test]
    fn select_self_embedding_abstains_when_explicit_identity_lacks_active_profile() {
        let guest = crate::voice::ActiveProfile {
            person_slug: "alice-guest".into(),
            name: "Alice Guest".into(),
            model_id: "wespeaker_en_voxceleb_CAM++_v0.4".into(),
            embedding: vec![0.1, 0.2, 0.3],
            embedding_dim: 3,
            sample_count: 1,
        };
        // Explicit identity configured as "Mat Silverstein" must NOT fall back to Alice.
        assert!(select_self_embedding_from_profiles(
            std::slice::from_ref(&guest),
            Some("Mat Silverstein")
        )
        .is_none());
        // Matching identity name or slug returns the profile.
        assert_eq!(
            select_self_embedding_from_profiles(std::slice::from_ref(&guest), Some("Alice Guest")),
            Some(vec![0.1, 0.2, 0.3])
        );
        // Unset identity falls back when exactly one profile exists.
        assert_eq!(
            select_self_embedding_from_profiles(std::slice::from_ref(&guest), None),
            Some(vec![0.1, 0.2, 0.3])
        );
    }

    #[cfg(feature = "diarize")]
    #[test]
    #[ignore = "requires local ONNX models and real-speech fixtures via MINUTES_ENHANCE_DOGFOOD_DIR"]
    fn dogfood_real_audio_deepfilternet3_and_tse() {
        let root = std::path::PathBuf::from(
            std::env::var("MINUTES_ENHANCE_DOGFOOD_DIR")
                .expect("set MINUTES_ENHANCE_DOGFOOD_DIR to rd-spike directory"),
        );
        let models_dir = root.join("models");
        let audio_dir = root.join("results/spike2_audio");
        let out_dir = root.join("results/rust_dogfood");
        std::fs::create_dir_all(&out_dir).unwrap();

        let read_wav = |path: &Path| -> (u32, Vec<f32>) {
            let mut reader = hound::WavReader::open(path).unwrap();
            let spec = reader.spec();
            let samples: Vec<f32> = match spec.sample_format {
                hound::SampleFormat::Int => reader
                    .samples::<i16>()
                    .map(|s| s.unwrap() as f32 / 32768.0)
                    .collect(),
                hound::SampleFormat::Float => reader.samples::<f32>().map(|s| s.unwrap()).collect(),
            };
            (spec.sample_rate, samples)
        };
        let write_wav = |path: &Path, sr: u32, samples: &[f32]| {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: sr,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(path, spec).unwrap();
            for &s in samples {
                writer
                    .write_sample((s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
                    .unwrap();
            }
            writer.finalize().unwrap();
        };
        let si_sdr = |est: &[f32], ref_sig: &[f32]| -> f64 {
            let n = est.len().min(ref_sig.len());
            let est_mean: f64 = est[..n].iter().map(|&x| f64::from(x)).sum::<f64>() / n as f64;
            let ref_mean: f64 = ref_sig[..n].iter().map(|&x| f64::from(x)).sum::<f64>() / n as f64;
            let mut dot = 0.0f64;
            let mut ref_e = 0.0f64;
            for i in 0..n {
                let e = f64::from(est[i]) - est_mean;
                let r = f64::from(ref_sig[i]) - ref_mean;
                dot += e * r;
                ref_e += r * r;
            }
            let alpha = dot / (ref_e + 1e-12);
            let mut sig_e = 0.0f64;
            let mut noise_e = 0.0f64;
            for i in 0..n {
                let e = f64::from(est[i]) - est_mean;
                let r = f64::from(ref_sig[i]) - ref_mean;
                let t = alpha * r;
                let err = e - t;
                sig_e += t * t;
                noise_e += err * err;
            }
            10.0 * ((sig_e + 1e-12) / (noise_e + 1e-12)).log10()
        };

        let df_model = models_dir.join("deepfilternet3.onnx");
        let df_aux = models_dir.join("deepfilter-auxiliary.bin");
        assert!(verify_sha256(&df_model, DEEPFILTERNET3_MODEL_SHA256).unwrap());
        assert!(verify_sha256(&df_aux, DEEPFILTERNET3_AUX_SHA256).unwrap());

        // 1. DeepFilterNet3 on -3 dB noisy speech (16 kHz -> 48 kHz -> 16 kHz)
        let (sr_clean, clean_16k) = read_wav(&audio_dir.join("target_clean_16k.wav"));
        assert_eq!(sr_clean, 16_000);
        let (sr_noisy, noisy_16k) = read_wav(&audio_dir.join("df_noisy_m3_in.wav"));
        assert_eq!(sr_noisy, 16_000);

        let t0 = std::time::Instant::now();
        let mut dfn = DeepFilterNet3::load(&df_model, &df_aux).unwrap();
        let enh_16k = dfn.enhance_16k(&noisy_16k).unwrap();
        let df_elapsed = t0.elapsed().as_secs_f64();
        let dur_s = noisy_16k.len() as f64 / 16_000.0;
        let sdr_in = si_sdr(&noisy_16k, &clean_16k);
        let sdr_out = si_sdr(&enh_16k, &clean_16k);
        println!(
            "RUST DeepFilterNet3 (-3 dB 16k): in={:.2} dB -> out={:.2} dB (delta={:+.2} dB), elapsed={:.3}s, RTF={:.4}",
            sdr_in,
            sdr_out,
            sdr_out - sdr_in,
            df_elapsed,
            df_elapsed / dur_s
        );
        write_wav(&out_dir.join("rust_df_noisy_m3_out.wav"), 16_000, &enh_16k);
        let asr_16k = apply_attenuation_limit(&enh_16k, &noisy_16k, DEFAULT_ASR_ATTEN_LIM_DB);
        write_wav(
            &out_dir.join("rust_df_noisy_m3_asr_12db.wav"),
            16_000,
            &asr_16k,
        );
        assert!(
            sdr_out - sdr_in > 4.0,
            "expected > +4 dB SI-SDR gain from Rust DeepFilterNet3, got {:+.2} dB",
            sdr_out - sdr_in
        );

        // 2. DeepFilterNet3 native 48 kHz parity test on real human speech
        let (sr48, clean_48k) = read_wav(&root.join("fixtures/human_stems/spk_6930_1_48k.wav"));
        assert_eq!(sr48, 48_000);
        // Deterministic white-ish noise at ~0 dB SNR for 48 kHz parity check.
        let rms_clean = (clean_48k
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / clean_48k.len() as f64)
            .sqrt() as f32;
        let mut lcg: u64 = 0x1234_5678_9abc_def0;
        let noisy_48k: Vec<f32> = clean_48k
            .iter()
            .map(|&s| {
                lcg = lcg
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let u = ((lcg >> 33) as f32 / (1u64 << 31) as f32) * 2.0 - 1.0;
                (s + u * rms_clean * 1.732).clamp(-0.99, 0.99)
            })
            .collect();
        write_wav(&out_dir.join("rust_48k_noisy_in.wav"), 48_000, &noisy_48k);
        let t1 = std::time::Instant::now();
        let rust_48k = dfn.enhance_48k(&noisy_48k).unwrap();
        let df48_elapsed = t1.elapsed().as_secs_f64();
        write_wav(&out_dir.join("rust_48k_noisy_out.wav"), 48_000, &rust_48k);
        let sdr_48_in = si_sdr(&noisy_48k, &clean_48k);
        let sdr_48_rust = si_sdr(&rust_48k, &clean_48k);
        println!(
            "RUST DeepFilterNet3 (0 dB native 48k): in={:.2} dB -> rust={:.2} dB (delta={:+.2} dB), elapsed={:.3}s, RTF={:.4}",
            sdr_48_in,
            sdr_48_rust,
            sdr_48_rust - sdr_48_in,
            df48_elapsed,
            df48_elapsed / (noisy_48k.len() as f64 / 48_000.0)
        );
        assert!(
            sdr_48_rust - sdr_48_in > 8.0,
            "expected > +8 dB SI-SDR gain on native 48 kHz white noise, got {:+.2} dB",
            sdr_48_rust - sdr_48_in
        );

        // 3. MossFormer2-SS-16K + WeSpeaker CAM++ TSE
        let mf_model = models_dir.join("mossformer2-ss-16k-int8.onnx");
        assert!(verify_sha256(&mf_model, MOSSFORMER2_SS_SHA256).unwrap());
        let config = Config::default();

        // Enroll target speaker through production `voice::embed_solo_samples`
        // (3.0 s windows = T=298) and confirm clean cross-speaker separation
        // against LibriSpeech speaker 260 (regression test for minutes-04fi).
        let enroll_path = root.join("fixtures/human_stems/spk_6930_0_16k.wav");
        assert!(enroll_path.is_file(), "missing held-out enrollment stem");
        let (_, enroll_samples) = read_wav(&enroll_path);
        let (_, spk260_samples) = read_wav(&root.join("fixtures/human_stems/spk_260_0_16k.wav"));
        let enroll_solo = crate::voice::embed_solo_samples(&enroll_samples, &config)
            .expect("enroll speaker 6930 via voice::embed_solo_samples");
        let clean_solo = crate::voice::embed_solo_samples(&clean_16k, &config)
            .expect("embed clean target via voice::embed_solo_samples");
        let spk260_solo = crate::voice::embed_solo_samples(&spk260_samples, &config)
            .expect("embed interferer 260 via voice::embed_solo_samples");
        let same_spk_cos =
            crate::voice::cosine_similarity(&enroll_solo.embedding, &clean_solo.embedding);
        let diff_spk_cos =
            crate::voice::cosine_similarity(&enroll_solo.embedding, &spk260_solo.embedding);
        println!(
            "RUST voice::embed_solo_samples ({}): same_spk={:.4}, diff_spk={:.4}",
            enroll_solo.model_id, same_spk_cos, diff_spk_cos
        );
        assert!(
            same_spk_cos > 0.75,
            "expected same-speaker solo cosine > 0.75, got {same_spk_cos:.4}"
        );
        assert!(
            diff_spk_cos < 0.45,
            "expected different-speaker solo cosine < 0.45, got {diff_spk_cos:.4}"
        );
        let target_emb = enroll_solo.embedding;
        let mut probe_sess = crate::diarize::SpeakerEmbeddingSession::load(&config).unwrap();

        for (label, wav_path) in [
            ("clean_solo", audio_dir.join("target_clean_16k.wav")),
            ("noisy_-3db", audio_dir.join("df_noisy_m3_in.wav")),
            ("mix_6db_pairA", audio_dir.join("mix_6db_pairA_raw.wav")),
            ("mix_0db_pairA", audio_dir.join("mix_0db_pairA_raw.wav")),
            ("mix_0db_pairB", audio_dir.join("mix_0db_pairB_raw.wav")),
        ] {
            let (_, s) = read_wav(&wav_path);
            let probe = &s[..s.len().min(16_000 * 6)];
            let e = probe_sess
                .extract_window(&f32_to_normalized_i16(probe))
                .unwrap();
            let c = crate::voice::cosine_similarity(&e, &target_emb);
            println!("RUST CAM++ cos vs enroll [{label}]: {c:.4}");
        }

        // 3a. Clean solo speech must trigger clean bypass!
        let clean_res = extract_target_speaker(
            &clean_16k,
            &target_emb,
            &mf_model,
            &config,
            TseOptions::default(),
        )
        .unwrap();
        println!(
            "RUST TSE clean solo: bypassed_clean={}, chunks_processed={}",
            clean_res.bypassed_clean, clean_res.chunks_processed
        );
        assert!(
            clean_res.bypassed_clean,
            "clean solo speech of enrolled speaker should bypass heavy MossFormer2 separation"
        );

        // 3b. 0 dB 2-speaker crosstalk mixture must separate target cleanly!
        let (_, mix_16k) = read_wav(&audio_dir.join("mix_0db_pairA_raw.wav"));
        let t2 = std::time::Instant::now();
        let mix_res = extract_target_speaker(
            &mix_16k,
            &target_emb,
            &mf_model,
            &config,
            TseOptions::default(),
        )
        .unwrap();
        let tse_elapsed = t2.elapsed().as_secs_f64();
        let mix_sdr_in = si_sdr(&mix_16k, &clean_16k);
        let mix_sdr_out = si_sdr(&mix_res.samples, &clean_16k);
        println!(
            "RUST TSE (0 dB 2-spk): bypassed={}, separated={}/{}, mean_cos_gap={:.3}, in={:.2} dB -> out={:.2} dB (delta={:+.2} dB), RTF={:.3}",
            mix_res.bypassed_clean,
            mix_res.chunks_separated,
            mix_res.chunks_processed,
            mix_res.mean_cosine_gap,
            mix_sdr_in,
            mix_sdr_out,
            mix_sdr_out - mix_sdr_in,
            tse_elapsed / (mix_16k.len() as f64 / 16_000.0)
        );
        write_wav(
            &out_dir.join("rust_tse_mix_0db_pairA_out.wav"),
            16_000,
            &mix_res.samples,
        );
        assert!(!mix_res.bypassed_clean);
        assert!(mix_res.chunks_separated > 0);
        assert!(
            mix_sdr_out - mix_sdr_in > 10.0,
            "expected > +10 dB SI-SDR gain from Rust TSE, got {:+.2} dB",
            mix_sdr_out - mix_sdr_in
        );
    }
}
