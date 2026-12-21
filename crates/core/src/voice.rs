use crate::config::Config;
use rusqlite::{
    params, types::Type, Connection, OptionalExtension, Transaction, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Connection type used by the local voice database APIs.
pub type VoiceConnection = Connection;

#[cfg(any(feature = "diarize", test))]
const SOLO_SAMPLE_RATE: u32 = 16_000;
#[cfg(any(feature = "diarize", test))]
const SOLO_WINDOW_SECONDS: f64 = 3.0;
#[cfg(any(feature = "diarize", test))]
const SOLO_WINDOW_HOP_SECONDS: f64 = 1.5;
#[cfg(any(feature = "diarize", test))]
const SOLO_MIN_SPEECH_SECONDS: f64 = 5.0;
/// Shorter active-speech floor for read-only voice verification ("Test my voice"
/// / `minutes voice test`), which records a 5-8 s probe and never writes to
/// `voices.db`. Matches `MIN_VOICED_MS_TEST` (2500 ms) in Voice Studio while
/// still ensuring enough speech across overlapping 3 s windows.
#[cfg(any(feature = "diarize", test))]
const SOLO_TEST_MIN_SPEECH_SECONDS: f64 = 2.5;
#[cfg(any(feature = "diarize", test))]
const SOLO_MIN_WINDOW_CONSISTENCY: f32 = 0.70;
/// Uncorrupted CAM++ (v0.4+, ORT PadFusion disabled) has natural solo
/// angular spread (~0.55-0.94 within one speaker across 3 s windows vs
/// ~0.05-0.35 across speakers), so gate on both pairwise minimum and median.
#[cfg(any(feature = "diarize", test))]
const SOLO_CAM_V04_MIN_WINDOW_CONSISTENCY: f32 = 0.45;
#[cfg(any(feature = "diarize", test))]
const SOLO_CAM_V04_MEDIAN_WINDOW_CONSISTENCY: f32 = 0.65;
/// Community-1 (WeSpeaker ResNet34) embeddings have wider angular spread than
/// legacy CAM++ (~0.50-0.85 within one speaker vs ~0.0-0.35 across speakers).
/// Gating on both pairwise minimum and median accepts clean solo speech while
/// still rejecting multi-speaker contamination.
#[cfg(any(feature = "diarize", test))]
const SOLO_COMMUNITY1_MIN_WINDOW_CONSISTENCY: f32 = 0.40;
#[cfg(any(feature = "diarize", test))]
const SOLO_COMMUNITY1_MEDIAN_WINDOW_CONSISTENCY: f32 = 0.60;
/// Active-speech frame ratio required for a 3 s enrollment window so leading
/// or trailing silence is not gain-boosted 20x into the embedding model.
#[cfg(any(feature = "diarize", test))]
const SOLO_WINDOW_PREFERRED_SPEECH_FRAC: f32 = 0.40;
#[cfg(any(feature = "diarize", test))]
const SOLO_WINDOW_FALLBACK_SPEECH_FRAC: f32 = 0.25;
#[cfg(any(feature = "diarize", test))]
const SOLO_MIN_SNR_DB: f32 = 8.0;
/// Absolute 20 ms frame RMS needed before gain normalization can be trusted.
///
/// This is roughly -48 dBFS (audio meter level 8/100): low enough for a
/// genuinely quiet microphone, but above the flat noise floor that Windows
/// capture APOs can emit when they suppress the microphone entirely.
#[cfg(any(feature = "diarize", test))]
const SOLO_MIN_SIGNAL_RMS: f32 = 0.004;
#[cfg(any(feature = "diarize", test))]
const SOLO_MAX_CLIPPING_FRACTION: f32 = 0.05;

// ──────────────────────────────────────────────────────────────
// Voice profile storage and matching.
//
// Stored durably in ~/.minutes/voices.db — separate from the disposable,
// process-private relationship graph projections.
// ──────────────────────────────────────────────────────────────

/// Resolve the model version tag for the currently configured embedding model.
/// Falls back to the CAM++ version string if the legacy override is unrecognized.
pub fn model_version(config: &Config) -> &'static str {
    crate::diarize::embedding_model_for_config(config).version
}

#[derive(Debug, Error)]
pub enum VoiceError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("voice clip rejected: {reason}")]
    LowQuality { reason: String },
    #[error("{0}")]
    Other(String),
}

/// Quality evidence produced alongside a manually captured voice embedding.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VoiceQuality {
    /// Estimated signal-to-noise ratio in decibels.
    pub snr: f32,
    /// Fraction of decoded samples at or above the clipping threshold.
    pub clipping: f32,
    /// Lowest pairwise cosine similarity among the accepted windows.
    pub window_consistency: f32,
}

/// One quality-gated embedding produced from a known-single-speaker WAV.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SoloEmbedding {
    pub embedding: Vec<f32>,
    pub dim: usize,
    pub model_id: String,
    pub speech_seconds: f64,
    pub segment_count: u32,
    pub quality: VoiceQuality,
}

/// User-facing summary of an active model-scoped voice enrollment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VoiceEnrollmentSummary {
    pub person_slug: String,
    pub name: String,
    pub model_id: String,
    pub sample_count: u32,
    pub updated_at: String,
    pub last_match_similarity: Option<f32>,
    pub last_match_margin: Option<f32>,
}

/// Evidence from comparing one probe against compatible active profiles.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VoiceMatchEvidence {
    pub model_id: String,
    pub winner_slug: Option<String>,
    pub winner_name: Option<String>,
    pub similarity: Option<f32>,
    pub runner_up_similarity: Option<f32>,
    pub margin: Option<f32>,
    pub threshold: f32,
    pub accepted: bool,
    pub reason: String,
}

/// Counts returned after a complete local biometric-data sweep.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteVoiceDataReport {
    pub profiles_deleted: usize,
    pub samples_deleted: usize,
    pub active_profiles_deleted: usize,
    pub sidecars_deleted: usize,
    pub sqlite_aux_files_deleted: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceProfile {
    pub person_slug: String,
    pub name: String,
    pub enrolled_at: String,
    pub updated_at: String,
    pub sample_count: u32,
    pub source: String,
    pub model_version: String,
}

pub struct VoiceProfileWithEmbedding {
    pub person_slug: String,
    pub name: String,
    pub embedding: Vec<f32>,
    pub sample_count: u32,
}

pub fn db_path() -> PathBuf {
    let base = dirs::home_dir()
        .expect("home directory must exist")
        .join(".minutes");
    std::fs::create_dir_all(&base).ok();
    base.join("voices.db")
}

/// Slugs of people with an active voice enrollment in the store at `path`.
///
/// Opens the database read-only and selects only the slug column, never an
/// embedding, so declarative views can publish an "is enrolled" boolean
/// without touching biometric data or migrating the store.
pub fn enrolled_person_slugs(
    path: &Path,
) -> Result<std::collections::BTreeSet<String>, VoiceError> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let mut stmt = conn.prepare("SELECT DISTINCT person_slug FROM voice_active_profiles")?;
    let slugs = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    Ok(slugs)
}

pub fn open_db() -> Result<Connection, VoiceError> {
    open_db_at(&db_path())
}

pub fn open_db_at(path: &Path) -> Result<Connection, VoiceError> {
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS voice_profiles (
            id INTEGER PRIMARY KEY,
            person_slug TEXT UNIQUE NOT NULL,
            name TEXT NOT NULL,
            embedding BLOB NOT NULL,
            enrolled_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            sample_count INTEGER DEFAULT 1,
            source TEXT NOT NULL,
            model_version TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS voice_samples (
            id INTEGER PRIMARY KEY,
            person_slug TEXT NOT NULL,
            name TEXT NOT NULL,
            embedding BLOB NOT NULL,
            embedding_dim INTEGER NOT NULL,
            model_id TEXT NOT NULL,
            normalization TEXT NOT NULL DEFAULT 'l2',
            trust_class TEXT NOT NULL,
            meeting_path TEXT,
            sidecar_speaker TEXT,
            capture_source TEXT,
            speech_seconds REAL NOT NULL DEFAULT 0,
            segment_count INTEGER NOT NULL DEFAULT 0,
            quality_json TEXT,
            similarity REAL,
            top2_margin REAL,
            threshold_version TEXT,
            sensitivity TEXT NOT NULL DEFAULT 'normal',
            created_at TEXT NOT NULL,
            revoked_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_voice_samples_slug_model
            ON voice_samples(person_slug, model_id);

        CREATE TABLE IF NOT EXISTS voice_active_profiles (
            person_slug TEXT NOT NULL,
            model_id TEXT NOT NULL,
            name TEXT NOT NULL,
            embedding BLOB NOT NULL,
            embedding_dim INTEGER NOT NULL,
            sample_count INTEGER NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (person_slug, model_id)
        );

        CREATE TRIGGER IF NOT EXISTS voice_samples_prevent_delete
        BEFORE DELETE ON voice_samples
        BEGIN
            SELECT RAISE(ABORT, 'voice samples are immutable');
        END;

        CREATE TRIGGER IF NOT EXISTS voice_samples_prevent_content_update
        BEFORE UPDATE OF person_slug, name, embedding, embedding_dim, model_id,
            normalization, trust_class, meeting_path, sidecar_speaker,
            capture_source, speech_seconds, segment_count, quality_json,
            similarity, top2_margin, threshold_version, sensitivity, created_at
        ON voice_samples
        BEGIN
            SELECT RAISE(ABORT, 'voice samples are immutable');
        END;

        CREATE TRIGGER IF NOT EXISTS voice_samples_prevent_rerevoke
        BEFORE UPDATE OF revoked_at ON voice_samples
        WHEN NEW.revoked_at IS NULL OR OLD.revoked_at IS NOT NULL
        BEGIN
            SELECT RAISE(ABORT, 'voice sample revocation is immutable');
        END;",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).ok();
        }
    }
    Ok(conn)
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a * norm_b)
}

#[cfg(any(feature = "diarize", test))]
fn l2_normalize(embedding: &[f32]) -> Result<Vec<f32>, VoiceError> {
    if embedding.is_empty() || embedding.iter().any(|value| !value.is_finite()) {
        return Err(VoiceError::LowQuality {
            reason: "the embedding model returned an empty or non-finite vector".to_string(),
        });
    }
    let norm = embedding
        .iter()
        .map(|value| value * value)
        .sum::<f32>()
        .sqrt();
    if !norm.is_finite() || norm <= f32::EPSILON {
        return Err(VoiceError::LowQuality {
            reason: "the embedding model returned a zero-length vector".to_string(),
        });
    }
    Ok(embedding.iter().map(|value| value / norm).collect())
}

#[cfg(any(feature = "diarize", test))]
fn format_min_speech_seconds(seconds: f64) -> String {
    if (seconds.fract()).abs() < 1e-6 {
        format!("{seconds:.0}s")
    } else {
        format!("{seconds:.1}s")
    }
}

#[cfg(test)]
fn aggregate_solo_embeddings(
    window_embeddings: &[Vec<f32>],
    model_id: &str,
    speech_seconds: f64,
    snr: f32,
    clipping: f32,
) -> Result<SoloEmbedding, VoiceError> {
    aggregate_solo_embeddings_with_min_speech(
        window_embeddings,
        model_id,
        speech_seconds,
        snr,
        clipping,
        SOLO_MIN_SPEECH_SECONDS,
    )
}

#[cfg(any(feature = "diarize", test))]
fn aggregate_solo_embeddings_with_min_speech(
    window_embeddings: &[Vec<f32>],
    model_id: &str,
    speech_seconds: f64,
    snr: f32,
    clipping: f32,
    min_speech_seconds: f64,
) -> Result<SoloEmbedding, VoiceError> {
    if speech_seconds < min_speech_seconds {
        let min_label = format_min_speech_seconds(min_speech_seconds);
        return Err(VoiceError::LowQuality {
            reason: format!(
                "only {speech_seconds:.1}s of speech was detected; speak for at least {min_label}"
            ),
        });
    }
    if snr < SOLO_MIN_SNR_DB {
        return Err(VoiceError::LowQuality {
            reason: format!(
                "signal-to-noise ratio was {snr:.1} dB; move closer to the microphone or reduce background noise"
            ),
        });
    }
    if clipping > SOLO_MAX_CLIPPING_FRACTION {
        return Err(VoiceError::LowQuality {
            reason: format!(
                "{:.1}% of the recording was clipped; lower the microphone level or move farther away",
                clipping * 100.0
            ),
        });
    }
    if window_embeddings.len() < 2 {
        return Err(VoiceError::LowQuality {
            reason: "too few clean speech windows were available for a reliable voiceprint"
                .to_string(),
        });
    }

    let normalized = window_embeddings
        .iter()
        .map(|embedding| l2_normalize(embedding))
        .collect::<Result<Vec<_>, _>>()?;
    let dim = normalized[0].len();
    if normalized.iter().any(|embedding| embedding.len() != dim) {
        return Err(VoiceError::LowQuality {
            reason: "the embedding model returned inconsistent vector dimensions".to_string(),
        });
    }

    let mut pairwise = Vec::with_capacity(normalized.len() * (normalized.len() - 1) / 2);
    for left in 0..normalized.len() {
        for right in (left + 1)..normalized.len() {
            pairwise.push(cosine_similarity(&normalized[left], &normalized[right]));
        }
    }
    pairwise.sort_by(f32::total_cmp);
    let min_consistency = pairwise[0];
    let mid = pairwise.len() / 2;
    let median_consistency = if pairwise.len().is_multiple_of(2) {
        (pairwise[mid - 1] + pairwise[mid]) / 2.0
    } else {
        pairwise[mid]
    };

    let is_community1 = model_id.contains("community-1");
    let is_cam_v04 = model_id.contains("CAM++") && model_id.ends_with("_v0.4");
    let window_consistency = if is_community1 {
        if min_consistency < SOLO_COMMUNITY1_MIN_WINDOW_CONSISTENCY
            || median_consistency < SOLO_COMMUNITY1_MEDIAN_WINDOW_CONSISTENCY
        {
            return Err(VoiceError::LowQuality {
                reason: format!(
                    "the recording was inconsistent across speech windows (min cosine {min_consistency:.2}, median {median_consistency:.2}); make sure only one person speaks steadily"
                ),
            });
        }
        median_consistency
    } else if is_cam_v04 {
        if min_consistency < SOLO_CAM_V04_MIN_WINDOW_CONSISTENCY
            || median_consistency < SOLO_CAM_V04_MEDIAN_WINDOW_CONSISTENCY
        {
            return Err(VoiceError::LowQuality {
                reason: format!(
                    "the recording was inconsistent across speech windows (min cosine {min_consistency:.2}, median {median_consistency:.2}); make sure only one person speaks steadily"
                ),
            });
        }
        median_consistency
    } else {
        if min_consistency < SOLO_MIN_WINDOW_CONSISTENCY {
            return Err(VoiceError::LowQuality {
                reason: format!(
                    "the recording was inconsistent across speech windows (cosine {min_consistency:.2}); make sure only one person speaks"
                ),
            });
        }
        min_consistency
    };

    let mut embedding = vec![0.0f32; dim];
    for window in &normalized {
        for (sum, value) in embedding.iter_mut().zip(window) {
            *sum += value;
        }
    }
    for value in &mut embedding {
        *value /= normalized.len() as f32;
    }
    let embedding = l2_normalize(&embedding)?;
    let segment_count = u32::try_from(normalized.len())
        .map_err(|_| VoiceError::Other("voice window count exceeds u32".to_string()))?;

    Ok(SoloEmbedding {
        embedding,
        dim,
        model_id: model_id.to_string(),
        speech_seconds,
        segment_count,
        quality: VoiceQuality {
            snr,
            clipping,
            window_consistency,
        },
    })
}

#[cfg(any(feature = "diarize", test))]
fn audio_level_from_rms(rms: f32) -> u32 {
    (rms.max(0.0) * 2000.0).min(100.0) as u32
}

#[cfg(any(feature = "diarize", test))]
fn ensure_usable_microphone_signal(peak_rms: f32) -> Result<(), VoiceError> {
    if peak_rms >= SOLO_MIN_SIGNAL_RMS {
        return Ok(());
    }
    Err(VoiceError::LowQuality {
        reason: format!(
            "microphone captured no usable signal (peak level {}/100); check hardware mute and microphone input level; on Windows, turn off Audio enhancements for this microphone before retrying",
            audio_level_from_rms(peak_rms)
        ),
    })
}

#[cfg(feature = "diarize")]
fn decode_wav_mono_16khz(path: &Path) -> Result<Vec<f32>, VoiceError> {
    let mut reader = hound::WavReader::open(path)
        .map_err(|error| VoiceError::Other(format!("could not read WAV: {error}")))?;
    let spec = reader.spec();
    if spec.channels == 0 || spec.sample_rate == 0 {
        return Err(VoiceError::LowQuality {
            reason: "the WAV has an invalid channel count or sample rate".to_string(),
        });
    }

    let interleaved = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .map(|sample| {
                sample.map_err(|error| VoiceError::Other(format!("could not decode WAV: {error}")))
            })
            .collect::<Result<Vec<_>, _>>()?,
        hound::SampleFormat::Int => {
            let scale = 2_f32.powi(i32::from(spec.bits_per_sample).saturating_sub(1));
            reader
                .samples::<i32>()
                .map(|sample| {
                    sample.map(|value| value as f32 / scale).map_err(|error| {
                        VoiceError::Other(format!("could not decode WAV: {error}"))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?
        }
    };

    let channels = usize::from(spec.channels);
    let mut mono = Vec::with_capacity(interleaved.len() / channels);
    for frame in interleaved.chunks_exact(channels) {
        let sample = frame.iter().copied().sum::<f32>() / channels as f32;
        if !sample.is_finite() {
            return Err(VoiceError::LowQuality {
                reason: "the WAV contains non-finite samples".to_string(),
            });
        }
        mono.push(sample.clamp(-1.0, 1.0));
    }

    if spec.sample_rate == SOLO_SAMPLE_RATE {
        return Ok(mono);
    }

    // Capture uses `crate::resample` to produce this same canonical 16 kHz
    // stream. Imported WAVs take the equivalent in-process linear path here so
    // enrollment never shells out to ffmpeg or feeds a model the wrong rate.
    let ratio = f64::from(spec.sample_rate) / f64::from(SOLO_SAMPLE_RATE);
    let output_len = (mono.len() as f64 / ratio).floor() as usize;
    let mut resampled = Vec::with_capacity(output_len);
    for output_index in 0..output_len {
        let source_position = output_index as f64 * ratio;
        let left = source_position.floor() as usize;
        let right = (left + 1).min(mono.len().saturating_sub(1));
        let fraction = (source_position - left as f64) as f32;
        if let Some(left_sample) = mono.get(left) {
            resampled.push(*left_sample + (mono[right] - *left_sample) * fraction);
        }
    }
    Ok(resampled)
}

#[cfg(any(feature = "diarize", test))]
fn solo_frame_rms_and_floor(samples: &[f32]) -> (Vec<f32>, f32, f32, f32) {
    let frame_len = (SOLO_SAMPLE_RATE / 50) as usize;
    let mut frame_rms = samples
        .chunks(frame_len)
        .filter(|frame| frame.len() == frame_len)
        .map(|frame| {
            (frame.iter().map(|sample| sample * sample).sum::<f32>() / frame.len() as f32).sqrt()
        })
        .collect::<Vec<_>>();
    if frame_rms.is_empty() {
        return (frame_rms, 0.0, 0.0001, 0.003);
    }
    frame_rms.sort_by(f32::total_cmp);
    let peak_rms = *frame_rms.last().unwrap_or(&0.0);
    // Estimate room noise from the 5th percentile rather than the 10th so
    // short 5-8 s clips with steady speech (~0.35-0.6 s of micro-pauses) do
    // not push `noise_rms` up into quiet syllables and inflate `speech_floor`.
    let mut noise_rms = frame_rms[frame_rms.len() / 20].max(0.0001);
    if noise_rms >= peak_rms * 0.8 {
        noise_rms = 0.0001;
    }
    let speech_floor = (noise_rms * 3.0).max(0.003);
    (frame_rms, peak_rms, noise_rms, speech_floor)
}

#[cfg(any(feature = "diarize", test))]
fn solo_audio_quality(samples: &[f32]) -> (f64, f32, f32, f32) {
    let clipping = samples.iter().filter(|sample| sample.abs() >= 0.99).count() as f32
        / samples.len().max(1) as f32;
    let frame_len = (SOLO_SAMPLE_RATE / 50) as usize;
    let (frame_rms, peak_rms, noise_rms, speech_floor) = solo_frame_rms_and_floor(samples);
    if frame_rms.is_empty() {
        return (0.0, 0.0, clipping, 0.0);
    }
    let speech_frames = frame_rms
        .iter()
        .copied()
        .filter(|rms| *rms >= speech_floor)
        .collect::<Vec<_>>();
    let speech_seconds =
        speech_frames.len() as f64 * frame_len as f64 / f64::from(SOLO_SAMPLE_RATE);
    let signal_rms = if speech_frames.is_empty() {
        0.0
    } else {
        speech_frames.iter().sum::<f32>() / speech_frames.len() as f32
    };
    let snr = if signal_rms <= 0.0 {
        0.0
    } else {
        20.0 * (signal_rms / noise_rms).log10()
    };
    (speech_seconds, snr, clipping, peak_rms)
}

#[cfg(any(feature = "diarize", test))]
fn solo_embedding_windows(samples: &[f32]) -> Vec<Vec<i16>> {
    let window_len = (SOLO_WINDOW_SECONDS * f64::from(SOLO_SAMPLE_RATE)) as usize;
    let hop_len = (SOLO_WINDOW_HOP_SECONDS * f64::from(SOLO_SAMPLE_RATE)) as usize;
    let frame_len = (SOLO_SAMPLE_RATE / 50) as usize;
    if samples.len() < window_len {
        return Vec::new();
    }
    let (_, _, _, speech_floor) = solo_frame_rms_and_floor(samples);
    let candidates: Vec<(f32, Vec<i16>)> = (0..=(samples.len() - window_len))
        .step_by(hop_len)
        .filter_map(|start| {
            let window = &samples[start..start + window_len];
            let rms = (window.iter().map(|sample| sample * sample).sum::<f32>()
                / window.len() as f32)
                .sqrt();
            if rms < 0.003 {
                return None;
            }
            let total_frames = (window.len() / frame_len).max(1);
            let active_frames = window
                .chunks_exact(frame_len)
                .filter(|frame| {
                    let frame_rms = (frame.iter().map(|sample| sample * sample).sum::<f32>()
                        / frame.len() as f32)
                        .sqrt();
                    frame_rms >= speech_floor
                })
                .count();
            let speech_frac = active_frames as f32 / total_frames as f32;
            if speech_frac < SOLO_WINDOW_FALLBACK_SPEECH_FRAC {
                return None;
            }
            let gain = (0.1 / rms).min(20.0);
            let pcm = window
                .iter()
                .map(|sample| (sample * gain).clamp(-1.0, 1.0))
                .map(|sample| (sample * 32767.0) as i16)
                .collect();
            Some((speech_frac, pcm))
        })
        .collect();

    let preferred: Vec<Vec<i16>> = candidates
        .iter()
        .filter(|(frac, _)| *frac >= SOLO_WINDOW_PREFERRED_SPEECH_FRAC)
        .map(|(_, pcm)| pcm.clone())
        .collect();
    if preferred.len() >= 2 {
        preferred
    } else {
        candidates.into_iter().map(|(_, pcm)| pcm).collect()
    }
}

#[cfg(feature = "diarize")]
fn embed_solo_samples_with_min_speech(
    samples: &[f32],
    config: &Config,
    min_speech_seconds: f64,
) -> Result<SoloEmbedding, VoiceError> {
    let (speech_seconds, snr, clipping, peak_rms) = solo_audio_quality(samples);
    ensure_usable_microphone_signal(peak_rms)?;
    if speech_seconds < min_speech_seconds {
        return aggregate_solo_embeddings_with_min_speech(
            &[],
            model_version(config),
            speech_seconds,
            snr,
            clipping,
            min_speech_seconds,
        );
    }
    let windows = solo_embedding_windows(samples);
    let embeddings = crate::diarize::extract_speaker_embeddings(&windows, config)
        .map_err(|error| VoiceError::Other(format!("voice embedding failed: {error}")))?;
    aggregate_solo_embeddings_with_min_speech(
        &embeddings,
        model_version(config),
        speech_seconds,
        snr,
        clipping,
        min_speech_seconds,
    )
}

/// Embed an in-memory 16 kHz mono single-speaker clip using overlapping,
/// independently normalized windows and reject clips that cannot safely form
/// a voiceprint. Works with zero raw audio files on disk.
#[cfg(feature = "diarize")]
pub fn embed_solo_samples(samples: &[f32], config: &Config) -> Result<SoloEmbedding, VoiceError> {
    embed_solo_samples_with_min_speech(samples, config, SOLO_MIN_SPEECH_SECONDS)
}

/// Compile-safe enrollment stub for builds without the local diarization model.
#[cfg(not(feature = "diarize"))]
pub fn embed_solo_samples(_samples: &[f32], _config: &Config) -> Result<SoloEmbedding, VoiceError> {
    Err(VoiceError::Other(
        "voice enrollment requires the `diarize` feature; reinstall Minutes with diarization enabled"
            .to_string(),
    ))
}

/// Embed an in-memory 16 kHz mono single-speaker clip for read-only voice
/// verification ("Test my voice"). Uses a shorter active-speech floor
/// (`SOLO_TEST_MIN_SPEECH_SECONDS`) appropriate for 5-8 s test clips while
/// keeping SNR, clipping, and window-consistency checks intact.
#[cfg(feature = "diarize")]
pub fn embed_solo_probe_samples(
    samples: &[f32],
    config: &Config,
) -> Result<SoloEmbedding, VoiceError> {
    embed_solo_samples_with_min_speech(samples, config, SOLO_TEST_MIN_SPEECH_SECONDS)
}

/// Compile-safe verification stub for builds without the local diarization model.
#[cfg(not(feature = "diarize"))]
pub fn embed_solo_probe_samples(
    _samples: &[f32],
    _config: &Config,
) -> Result<SoloEmbedding, VoiceError> {
    Err(VoiceError::Other(
        "voice verification requires the `diarize` feature; reinstall Minutes with diarization enabled"
            .to_string(),
    ))
}

/// Embed a known-single-speaker WAV using overlapping, independently
/// normalized windows and reject clips that cannot safely form a voiceprint.
#[cfg(feature = "diarize")]
pub fn embed_solo_clip(wav_path: &Path, config: &Config) -> Result<SoloEmbedding, VoiceError> {
    let samples = decode_wav_mono_16khz(wav_path)?;
    embed_solo_samples(&samples, config)
}

/// Compile-safe enrollment stub for builds without the local diarization model.
#[cfg(not(feature = "diarize"))]
pub fn embed_solo_clip(_wav_path: &Path, _config: &Config) -> Result<SoloEmbedding, VoiceError> {
    Err(VoiceError::Other(
        "voice enrollment requires the `diarize` feature; reinstall Minutes with diarization enabled"
            .to_string(),
    ))
}

/// Embed a known-single-speaker WAV for read-only voice verification
/// (`minutes voice test`).
#[cfg(feature = "diarize")]
pub fn embed_solo_probe_clip(
    wav_path: &Path,
    config: &Config,
) -> Result<SoloEmbedding, VoiceError> {
    let samples = decode_wav_mono_16khz(wav_path)?;
    embed_solo_probe_samples(&samples, config)
}

/// Compile-safe verification stub for builds without the local diarization model.
#[cfg(not(feature = "diarize"))]
pub fn embed_solo_probe_clip(
    _wav_path: &Path,
    _config: &Config,
) -> Result<SoloEmbedding, VoiceError> {
    Err(VoiceError::Other(
        "voice verification requires the `diarize` feature; reinstall Minutes with diarization enabled"
            .to_string(),
    ))
}

fn embedding_to_bytes(embedding: &[f32]) -> Vec<u8> {
    embedding.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn bytes_to_embedding(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// The provenance and confidence class assigned to an immutable voice sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustClass {
    /// A sample captured through explicit manual enrollment.
    Manual,
    /// A candidate sample explicitly confirmed by a person.
    ManuallyConfirmed,
    /// An unconfirmed candidate inferred from its capture source.
    SourceCandidate,
    /// An unconfirmed candidate proposed by voice matching.
    VoicematchCandidate,
}

impl TrustClass {
    /// Return the stable snake_case database representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::ManuallyConfirmed => "manually_confirmed",
            Self::SourceCandidate => "source_candidate",
            Self::VoicematchCandidate => "voicematch_candidate",
        }
    }

    /// Parse a stable snake_case database representation.
    #[allow(clippy::should_implement_trait)] // The WU1 storage API explicitly requires this helper.
    pub fn from_str(value: &str) -> Result<Self, VoiceError> {
        value.parse()
    }
}

impl std::str::FromStr for TrustClass {
    type Err = VoiceError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "manual" => Ok(Self::Manual),
            "manually_confirmed" => Ok(Self::ManuallyConfirmed),
            "source_candidate" => Ok(Self::SourceCandidate),
            "voicematch_candidate" => Ok(Self::VoicematchCandidate),
            _ => Err(VoiceError::Other(format!(
                "unknown voice sample trust class: {value}"
            ))),
        }
    }
}

/// An immutable, provenance-bearing voice embedding sample.
#[derive(Debug, Clone)]
pub struct VoiceSample {
    /// Database row identifier.
    pub id: i64,
    /// Stable person slug associated with the sample.
    pub person_slug: String,
    /// Display name associated with the sample when it was captured.
    pub name: String,
    /// Voice embedding decoded as little-endian `f32` values.
    pub embedding: Vec<f32>,
    /// Number of values in the embedding.
    pub embedding_dim: usize,
    /// Identifier of the model that produced the embedding.
    pub model_id: String,
    /// Embedding normalization convention.
    pub normalization: String,
    /// Provenance and confidence class of the sample.
    pub trust_class: TrustClass,
    /// Optional meeting artifact from which the sample was derived.
    pub meeting_path: Option<String>,
    /// Optional speaker label used in the meeting sidecar.
    pub sidecar_speaker: Option<String>,
    /// Optional capture source description.
    pub capture_source: Option<String>,
    /// Amount of speech represented by the sample, in seconds.
    pub speech_seconds: f64,
    /// Number of speech segments represented by the sample.
    pub segment_count: u32,
    /// Optional serialized quality metrics.
    pub quality_json: Option<String>,
    /// Optional similarity score that produced the sample.
    pub similarity: Option<f64>,
    /// Optional margin between the two strongest matches.
    pub top2_margin: Option<f64>,
    /// Optional version of the threshold policy used for the sample.
    pub threshold_version: Option<String>,
    /// Sensitivity policy assigned to the sample.
    pub sensitivity: String,
    /// Timestamp at which the immutable sample was created.
    pub created_at: String,
    /// Timestamp at which the sample was revoked, if any.
    pub revoked_at: Option<String>,
}

/// Caller-supplied fields used to insert an immutable voice sample.
#[derive(Debug, Clone)]
pub struct VoiceSampleInput {
    /// Stable person slug associated with the sample.
    pub person_slug: String,
    /// Display name associated with the sample.
    pub name: String,
    /// Voice embedding produced by `model_id`.
    pub embedding: Vec<f32>,
    /// Identifier of the model that produced the embedding.
    pub model_id: String,
    /// Provenance and confidence class of the sample.
    pub trust_class: TrustClass,
    /// Optional meeting artifact from which the sample was derived.
    pub meeting_path: Option<String>,
    /// Optional speaker label used in the meeting sidecar.
    pub sidecar_speaker: Option<String>,
    /// Optional capture source description.
    pub capture_source: Option<String>,
    /// Amount of speech represented by the sample, in seconds.
    pub speech_seconds: f64,
    /// Number of speech segments represented by the sample.
    pub segment_count: u32,
    /// Optional serialized quality metrics.
    pub quality_json: Option<String>,
    /// Optional similarity score that produced the sample.
    pub similarity: Option<f64>,
    /// Optional margin between the two strongest matches.
    pub top2_margin: Option<f64>,
    /// Optional version of the threshold policy used for the sample.
    pub threshold_version: Option<String>,
    /// Sensitivity policy assigned to the sample.
    pub sensitivity: String,
    /// Optional deterministic creation timestamp; current local time is used when absent.
    pub created_at: Option<String>,
}

/// A model-scoped voice profile derived from non-revoked immutable samples.
#[derive(Debug, Clone)]
pub struct ActiveProfile {
    /// Stable person slug represented by the profile.
    pub person_slug: String,
    /// Identifier of the embedding model used by every contributing sample.
    pub model_id: String,
    /// Display name associated with the derived profile.
    pub name: String,
    /// Robust mean of the contributing embeddings.
    pub embedding: Vec<f32>,
    /// Number of values in the embedding.
    pub embedding_dim: usize,
    /// Number of non-outlier samples included in the robust mean.
    pub sample_count: u32,
}

#[derive(Debug)]
struct StoredSample {
    id: i64,
    name: String,
    embedding: Vec<f32>,
    embedding_dim: usize,
}

const ACTIVE_PROFILE_COSINE_FLOOR: f32 = 0.5;

fn now_timestamp() -> String {
    chrono::Local::now().to_rfc3339()
}

fn embedding_dimension_from_row(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<usize> {
    let value: i64 = row.get(column)?;
    usize::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Integer, Box::new(error))
    })
}

fn embedding_dimension_for_sql(value: usize) -> Result<i64, VoiceError> {
    i64::try_from(value)
        .map_err(|_| VoiceError::Other("voice embedding dimension exceeds SQLite INTEGER".into()))
}

fn mean_embedding(samples: &[&StoredSample]) -> Vec<f32> {
    let embedding_dim = samples[0].embedding_dim;
    let mut mean = vec![0.0; embedding_dim];
    for sample in samples {
        for (sum, value) in mean.iter_mut().zip(&sample.embedding) {
            *sum += value;
        }
    }
    let count = samples.len() as f32;
    for value in &mut mean {
        *value /= count;
    }
    mean
}

fn rebuild_active_profile_in_transaction(
    conn: &Connection,
    slug: &str,
    model_id: &str,
) -> Result<Option<ActiveProfile>, VoiceError> {
    if model_id == "unknown" {
        conn.execute(
            "DELETE FROM voice_active_profiles WHERE person_slug = ?1 AND model_id = ?2",
            params![slug, model_id],
        )?;
        return Ok(None);
    }

    let samples = {
        let mut stmt = conn.prepare(
            "SELECT id, name, embedding, embedding_dim
             FROM voice_samples
             WHERE person_slug = ?1 AND model_id = ?2 AND revoked_at IS NULL
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![slug, model_id], |row| {
            let blob: Vec<u8> = row.get(2)?;
            Ok(StoredSample {
                id: row.get(0)?,
                name: row.get(1)?,
                embedding: bytes_to_embedding(&blob),
                embedding_dim: embedding_dimension_from_row(row, 3)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    if samples.is_empty() {
        conn.execute(
            "DELETE FROM voice_active_profiles WHERE person_slug = ?1 AND model_id = ?2",
            params![slug, model_id],
        )?;
        return Ok(None);
    }

    let mut dimension_counts = std::collections::BTreeMap::<usize, (usize, i64)>::new();
    for sample in &samples {
        let entry = dimension_counts
            .entry(sample.embedding_dim)
            .or_insert((0, sample.id));
        entry.0 += 1;
        entry.1 = entry.1.min(sample.id);
    }
    let embedding_dim = dimension_counts
        .into_iter()
        .max_by(|(dim_a, (count_a, first_a)), (dim_b, (count_b, first_b))| {
            count_a
                .cmp(count_b)
                .then_with(|| first_b.cmp(first_a))
                .then_with(|| dim_b.cmp(dim_a))
        })
        .map(|(dimension, _)| dimension)
        .expect("samples is non-empty");

    let matching_samples: Vec<&StoredSample> = samples
        .iter()
        .filter(|sample| {
            sample.embedding_dim == embedding_dim && sample.embedding.len() == embedding_dim
        })
        .collect();

    if matching_samples.is_empty() {
        conn.execute(
            "DELETE FROM voice_active_profiles WHERE person_slug = ?1 AND model_id = ?2",
            params![slug, model_id],
        )?;
        return Ok(None);
    }

    let provisional_centroid = mean_embedding(&matching_samples);
    let similarities: Vec<f32> = matching_samples
        .iter()
        .map(|sample| cosine_similarity(&sample.embedding, &provisional_centroid))
        .collect();
    let mut accepted: Vec<&StoredSample> = matching_samples
        .iter()
        .zip(&similarities)
        .filter_map(|(sample, similarity)| {
            (*similarity >= ACTIVE_PROFILE_COSINE_FLOOR).then_some(*sample)
        })
        .collect();
    if accepted.is_empty() {
        let best_index = similarities
            .iter()
            .enumerate()
            .max_by(|(index_a, similarity_a), (index_b, similarity_b)| {
                similarity_a
                    .total_cmp(similarity_b)
                    .then_with(|| index_b.cmp(index_a))
            })
            .map(|(index, _)| index)
            .expect("matching samples is non-empty");
        accepted.push(matching_samples[best_index]);
    }

    let embedding = mean_embedding(&accepted);
    let name = accepted
        .iter()
        .max_by_key(|sample| sample.id)
        .expect("accepted samples is non-empty")
        .name
        .clone();
    let sample_count = u32::try_from(accepted.len())
        .map_err(|_| VoiceError::Other("voice sample count exceeds u32".to_string()))?;
    let embedding_dim_sql = embedding_dimension_for_sql(embedding_dim)?;
    let updated_at = now_timestamp();
    conn.execute(
        "INSERT INTO voice_active_profiles
            (person_slug, model_id, name, embedding, embedding_dim, sample_count, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(person_slug, model_id) DO UPDATE SET
            name = excluded.name,
            embedding = excluded.embedding,
            embedding_dim = excluded.embedding_dim,
            sample_count = excluded.sample_count,
            updated_at = excluded.updated_at",
        params![
            slug,
            model_id,
            name,
            embedding_to_bytes(&embedding),
            embedding_dim_sql,
            sample_count,
            updated_at,
        ],
    )?;

    Ok(Some(ActiveProfile {
        person_slug: slug.to_string(),
        model_id: model_id.to_string(),
        name,
        embedding,
        embedding_dim,
        sample_count,
    }))
}

/// Insert one immutable voice sample and rebuild its model-scoped active profile atomically.
pub fn insert_voice_sample(
    conn: &Connection,
    sample: &VoiceSampleInput,
) -> Result<i64, VoiceError> {
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let created_at = sample.created_at.clone().unwrap_or_else(now_timestamp);
    let embedding_dim_sql = embedding_dimension_for_sql(sample.embedding.len())?;
    transaction.execute(
        "INSERT INTO voice_samples (
            person_slug, name, embedding, embedding_dim, model_id, normalization,
            trust_class, meeting_path, sidecar_speaker, capture_source, speech_seconds,
            segment_count, quality_json, similarity, top2_margin, threshold_version,
            sensitivity, created_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, 'l2', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
            ?14, ?15, ?16, ?17
         )",
        params![
            sample.person_slug,
            sample.name,
            embedding_to_bytes(&sample.embedding),
            embedding_dim_sql,
            sample.model_id,
            sample.trust_class.as_str(),
            sample.meeting_path,
            sample.sidecar_speaker,
            sample.capture_source,
            sample.speech_seconds,
            sample.segment_count,
            sample.quality_json,
            sample.similarity,
            sample.top2_margin,
            sample.threshold_version,
            sample.sensitivity,
            created_at,
        ],
    )?;
    let id = transaction.last_insert_rowid();
    rebuild_active_profile_in_transaction(&transaction, &sample.person_slug, &sample.model_id)?;
    transaction.commit()?;
    Ok(id)
}

/// Revoke an immutable voice sample and rebuild its model-scoped active profile atomically.
pub fn revoke_voice_sample(conn: &Connection, id: i64) -> Result<(), VoiceError> {
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let sample_key: Option<(String, String, Option<String>)> = transaction
        .query_row(
            "SELECT person_slug, model_id, revoked_at FROM voice_samples WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let (slug, model_id, revoked_at) =
        sample_key.ok_or_else(|| VoiceError::Other(format!("voice sample {id} does not exist")))?;
    if revoked_at.is_none() {
        transaction.execute(
            "UPDATE voice_samples SET revoked_at = ?1 WHERE id = ?2",
            params![now_timestamp(), id],
        )?;
    }
    rebuild_active_profile_in_transaction(&transaction, &slug, &model_id)?;
    transaction.commit()?;
    Ok(())
}

/// Rebuild one model-scoped active profile transactionally from non-revoked samples.
pub fn rebuild_active_profile(
    conn: &Connection,
    slug: &str,
    model_id: &str,
) -> Result<Option<ActiveProfile>, VoiceError> {
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let profile = rebuild_active_profile_in_transaction(&transaction, slug, model_id)?;
    transaction.commit()?;
    Ok(profile)
}

fn active_profile_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ActiveProfile> {
    let blob: Vec<u8> = row.get(3)?;
    Ok(ActiveProfile {
        person_slug: row.get(0)?,
        model_id: row.get(1)?,
        name: row.get(2)?,
        embedding: bytes_to_embedding(&blob),
        embedding_dim: embedding_dimension_from_row(row, 4)?,
        sample_count: row.get(5)?,
    })
}

/// Read the cached active profile for one person and embedding model.
pub fn active_profile(
    conn: &Connection,
    slug: &str,
    model_id: &str,
) -> Result<Option<ActiveProfile>, VoiceError> {
    conn.query_row(
        "SELECT person_slug, model_id, name, embedding, embedding_dim, sample_count
         FROM voice_active_profiles
         WHERE person_slug = ?1 AND model_id = ?2",
        params![slug, model_id],
        active_profile_from_row,
    )
    .optional()
    .map_err(Into::into)
}

/// List every cached active profile produced by one embedding model.
pub fn list_active_profiles(
    conn: &Connection,
    model_id: &str,
) -> Result<Vec<ActiveProfile>, VoiceError> {
    let mut stmt = conn.prepare(
        "SELECT person_slug, model_id, name, embedding, embedding_dim, sample_count
         FROM voice_active_profiles
         WHERE model_id = ?1
         ORDER BY person_slug ASC",
    )?;
    let profiles = stmt
        .query_map(params![model_id], active_profile_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(profiles)
}

/// List all active enrollments, including the most recent stored match evidence.
pub fn list_voice_enrollments(
    conn: &Connection,
) -> Result<Vec<VoiceEnrollmentSummary>, VoiceError> {
    let mut stmt = conn.prepare(
        "SELECT active.person_slug, active.name, active.model_id,
                (SELECT COUNT(*) FROM voice_samples samples
                 WHERE samples.person_slug = active.person_slug
                   AND samples.model_id = active.model_id
                   AND samples.revoked_at IS NULL),
                active.updated_at,
                (SELECT similarity FROM voice_samples matched
                 WHERE matched.person_slug = active.person_slug
                   AND matched.model_id = active.model_id
                   AND matched.similarity IS NOT NULL
                 ORDER BY matched.created_at DESC, matched.id DESC LIMIT 1),
                (SELECT top2_margin FROM voice_samples matched
                 WHERE matched.person_slug = active.person_slug
                   AND matched.model_id = active.model_id
                   AND matched.similarity IS NOT NULL
                 ORDER BY matched.created_at DESC, matched.id DESC LIMIT 1)
         FROM voice_active_profiles active
         ORDER BY lower(active.name), active.model_id",
    )?;
    let summaries = stmt
        .query_map([], |row| {
            Ok(VoiceEnrollmentSummary {
                person_slug: row.get(0)?,
                name: row.get(1)?,
                model_id: row.get(2)?,
                sample_count: row.get(3)?,
                updated_at: row.get(4)?,
                last_match_similarity: row.get::<_, Option<f64>>(5)?.map(|value| value as f32),
                last_match_margin: row.get::<_, Option<f64>>(6)?.map(|value| value as f32),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(summaries)
}

/// List active model-scoped enrollments using the legacy `VoiceProfile` JSON shape.
///
/// `minutes voices --json` predates immutable voice samples, and the MCP
/// `list_voices` tool consumes its field names. Keep that public shape while
/// sourcing the rows from `voice_active_profiles`, which is the same canonical
/// store used by `minutes voice status`, matching, and new enrollment.
pub fn list_profiles_for_display(conn: &Connection) -> Result<Vec<VoiceProfile>, VoiceError> {
    let mut stmt = conn.prepare(
        "SELECT active.person_slug,
                active.name,
                COALESCE(
                    (SELECT MIN(samples.created_at) FROM voice_samples samples
                     WHERE samples.person_slug = active.person_slug
                       AND samples.model_id = active.model_id
                       AND samples.revoked_at IS NULL),
                    active.updated_at),
                active.updated_at,
                active.sample_count,
                COALESCE(
                    (SELECT NULLIF(samples.capture_source, '') FROM voice_samples samples
                     WHERE samples.person_slug = active.person_slug
                       AND samples.model_id = active.model_id
                       AND samples.revoked_at IS NULL
                       AND samples.capture_source IS NOT NULL
                     ORDER BY samples.created_at DESC, samples.id DESC LIMIT 1),
                    (SELECT samples.trust_class FROM voice_samples samples
                     WHERE samples.person_slug = active.person_slug
                       AND samples.model_id = active.model_id
                       AND samples.revoked_at IS NULL
                     ORDER BY samples.created_at DESC, samples.id DESC LIMIT 1),
                    'local-enrollment'),
                active.model_id
         FROM voice_active_profiles active
         ORDER BY active.updated_at DESC, lower(active.name), active.model_id",
    )?;
    let profiles = stmt
        .query_map([], |row| {
            Ok(VoiceProfile {
                person_slug: row.get(0)?,
                name: row.get(1)?,
                enrolled_at: row.get(2)?,
                updated_at: row.get(3)?,
                sample_count: row.get(4)?,
                source: row.get(5)?,
                model_version: row.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(profiles)
}

/// Compare a probe only with profiles produced by the same embedding model.
pub fn match_active_profiles(
    embedding: &[f32],
    model_id: &str,
    profiles: &[ActiveProfile],
    threshold: f32,
) -> VoiceMatchEvidence {
    let mut ranked = profiles
        .iter()
        .filter(|profile| profile.model_id == model_id && profile.embedding_dim == embedding.len())
        .map(|profile| (profile, cosine_similarity(embedding, &profile.embedding)))
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| right.1.total_cmp(&left.1));
    let Some((winner, similarity)) = ranked.first().copied() else {
        return VoiceMatchEvidence {
            model_id: model_id.to_string(),
            winner_slug: None,
            winner_name: None,
            similarity: None,
            runner_up_similarity: None,
            margin: None,
            threshold,
            accepted: false,
            reason: "no compatible active voice profiles".to_string(),
        };
    };
    let runner_up_similarity = ranked.get(1).map(|(_, score)| *score);
    let margin = runner_up_similarity.map(|runner_up| similarity - runner_up);
    let accepted = similarity >= threshold;
    VoiceMatchEvidence {
        model_id: model_id.to_string(),
        winner_slug: Some(winner.person_slug.clone()),
        winner_name: Some(winner.name.clone()),
        similarity: Some(similarity),
        runner_up_similarity,
        margin,
        threshold,
        accepted,
        reason: if accepted {
            "matched above the configured threshold".to_string()
        } else {
            "best compatible profile was below the configured threshold".to_string()
        },
    }
}

/// Minimum 16 kHz utterance samples (1.5 s) before attempting live voice matching.
/// Shorter interjections ("yeah", "right") stay anonymous rather than risking misattribution.
pub const LIVE_SPEAKER_MIN_SAMPLES: usize = 24_000;
/// Maximum 16 kHz utterance samples (10.0 s) fed into one live embedding pass
/// to keep per-utterance latency strictly bounded (~15–20 ms on CPU).
pub const LIVE_SPEAKER_MAX_SAMPLES: usize = 160_000;
/// Minimum RMS energy required for a live utterance to be considered audible speech.
const LIVE_SPEAKER_MIN_RMS: f32 = 0.005;
/// Minimum cosine-similarity lead over the runner-up enrolled profile required
/// before labeling a live utterance with a person's name.
pub const LIVE_SPEAKER_MIN_MARGIN: f32 = 0.08;

/// Utterances longer than 6.0 s are checked across multiple non-overlapping
/// windows covering the start and end of the utterance; labeling requires
/// unanimous speaker agreement so a two-speaker utterance without a silence
/// boundary stays anonymous instead of misattributing the second speaker's words.
pub const LIVE_SPEAKER_MULTI_WINDOW_THRESHOLD: usize = 96_000;
/// Maximum samples (5.0 s) per overlapping homogeneity sub-window on long utterances.
const LIVE_SPEAKER_SUBWINDOW_MAX_SAMPLES: usize = 80_000;
/// Half-window stride (2.5 s) so overlapping 5 s windows cover every sample
/// continuously with zero unchecked speaker intervals.
const LIVE_SPEAKER_SUBWINDOW_STRIDE: usize = 40_000;
/// Maximum overlapping windows evaluated per live utterance (4 × 5 s @ 2.5 s
/// stride covers up to 12.5 s completely). Utterances longer than full-coverage
/// budget stay anonymous rather than leaving unchecked interior speaker intervals.
const LIVE_SPEAKER_MAX_WINDOWS: usize = 4;
/// Maximum utterance length (12.5 s) eligible for full-coverage live speaker ID.
pub const LIVE_SPEAKER_FULL_COVERAGE_MAX_SAMPLES: usize = LIVE_SPEAKER_SUBWINDOW_MAX_SAMPLES
    + (LIVE_SPEAKER_MAX_WINDOWS - 1) * LIVE_SPEAKER_SUBWINDOW_STRIDE;

fn normalize_live_slice(slice: &[f32]) -> Option<Vec<i16>> {
    if slice.len() < LIVE_SPEAKER_MIN_SAMPLES {
        return None;
    }
    let mut sum_sq = 0.0f64;
    for &s in slice {
        if !s.is_finite() {
            return None;
        }
        let v = f64::from(s);
        sum_sq += v * v;
    }
    let rms = (sum_sq / slice.len() as f64).sqrt() as f32;
    if rms < LIVE_SPEAKER_MIN_RMS {
        return None;
    }
    let gain = (0.1 / rms).min(20.0);
    Some(
        slice
            .iter()
            .map(|&sample| (sample * gain).clamp(-1.0, 1.0))
            .map(|sample| (sample * 32767.0) as i16)
            .collect(),
    )
}

/// Prepare a bounded, RMS-normalized 16 kHz mono PCM window from a live utterance.
///
/// Returns `None` when the utterance is shorter than 1.5 s, non-finite, or silent.
pub fn prepare_live_utterance_window(samples: &[f32]) -> Option<Vec<i16>> {
    if samples.len() < LIVE_SPEAKER_MIN_SAMPLES {
        return None;
    }
    let slice = if samples.len() > LIVE_SPEAKER_MAX_SAMPLES {
        let start = (samples.len() - LIVE_SPEAKER_MAX_SAMPLES) / 2;
        &samples[start..start + LIVE_SPEAKER_MAX_SAMPLES]
    } else {
        samples
    };
    normalize_live_slice(slice)
}

/// Prepare one or more full-coverage, homogeneity-checked windows covering a
/// live utterance with zero unchecked interior intervals.
///
/// - `1.5s..=6.0s`: returns one window covering the whole utterance.
/// - `>6.0s..=12.5s`: tiles the entire utterance with overlapping 5.0 s windows
///   (2.5 s stride, final window anchored to the end) so every sample is covered.
/// - `>12.5s`: returns `None` (abstains) rather than exceeding the live latency
///   budget or leaving unchecked speaker intervals.
pub fn prepare_live_utterance_windows(samples: &[f32]) -> Option<Vec<Vec<i16>>> {
    if samples.len() < LIVE_SPEAKER_MIN_SAMPLES {
        return None;
    }
    if samples.len() <= LIVE_SPEAKER_MULTI_WINDOW_THRESHOLD {
        return Some(vec![normalize_live_slice(samples)?]);
    }
    if samples.len() > LIVE_SPEAKER_FULL_COVERAGE_MAX_SAMPLES {
        return None;
    }

    let win_len = LIVE_SPEAKER_SUBWINDOW_MAX_SAMPLES.min(samples.len());
    let mut starts: Vec<usize> = Vec::with_capacity(LIVE_SPEAKER_MAX_WINDOWS);
    let mut pos = 0usize;
    while pos + win_len < samples.len() {
        starts.push(pos);
        pos += LIVE_SPEAKER_SUBWINDOW_STRIDE;
    }
    let last_start = samples.len().saturating_sub(win_len);
    if starts.last().copied() != Some(last_start) {
        starts.push(last_start);
    }
    if starts.len() > LIVE_SPEAKER_MAX_WINDOWS {
        return None;
    }

    let mut windows = Vec::with_capacity(starts.len());
    for start in starts {
        windows.push(normalize_live_slice(&samples[start..start + win_len])?);
    }
    Some(windows)
}

/// Conservative live speaker matching policy ("a wrong rewrite is worse than none"),
/// returning `(person_slug, winner_name)` so multi-window checks compare stable
/// profile IDs rather than display labels alone.
pub fn match_live_utterance_embedding_with_slug(
    embedding: &[f32],
    model_id: &str,
    profiles: &[ActiveProfile],
    threshold: f32,
) -> Option<(String, String)> {
    if embedding.is_empty() || embedding.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let evidence = match_active_profiles(embedding, model_id, profiles, threshold);
    if !evidence.accepted {
        return None;
    }
    if evidence
        .runner_up_similarity
        .is_some_and(|runner_up| runner_up >= evidence.threshold)
    {
        return None;
    }
    if evidence
        .margin
        .is_some_and(|margin| margin < LIVE_SPEAKER_MIN_MARGIN)
    {
        return None;
    }
    let slug = evidence.winner_slug.filter(|s| !s.trim().is_empty())?;
    let name = evidence.winner_name.filter(|s| !s.trim().is_empty())?;
    Some((slug, name))
}

/// Require unanimous agreement on the exact same stable `person_slug` across
/// every checked window embedding before labeling a live utterance.
pub fn match_live_utterance_embeddings_unanimous(
    embeddings: &[Vec<f32>],
    model_id: &str,
    profiles: &[ActiveProfile],
    threshold: f32,
) -> Option<String> {
    if embeddings.is_empty() {
        return None;
    }
    let mut agreed: Option<(String, String)> = None;
    for emb in embeddings {
        let (slug, name) =
            match_live_utterance_embedding_with_slug(emb, model_id, profiles, threshold)?;
        match &agreed {
            None => agreed = Some((slug, name)),
            Some((prev_slug, _)) if prev_slug == &slug => {}
            Some(_) => return None,
        }
    }
    agreed.map(|(_, name)| name)
}

/// Conservative live speaker matching policy ("a wrong rewrite is worse than none").
///
/// Labels an utterance ONLY when:
/// 1. Every embedding element is finite,
/// 2. The best compatible profile clears `threshold`,
/// 3. No runner-up profile also clears `threshold` (unique winner), and
/// 4. When multiple profiles exist, the winner leads by at least [`LIVE_SPEAKER_MIN_MARGIN`].
pub fn match_live_utterance_embedding(
    embedding: &[f32],
    model_id: &str,
    profiles: &[ActiveProfile],
    threshold: f32,
) -> Option<String> {
    if embedding.is_empty() || embedding.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let evidence = match_active_profiles(embedding, model_id, profiles, threshold);
    if !evidence.accepted {
        return None;
    }
    if evidence
        .runner_up_similarity
        .is_some_and(|runner_up| runner_up >= evidence.threshold)
    {
        return None;
    }
    if evidence
        .margin
        .is_some_and(|margin| margin < LIVE_SPEAKER_MIN_MARGIN)
    {
        return None;
    }
    evidence.winner_name.filter(|name| !name.trim().is_empty())
}

/// Return how many active enrolled voice profiles match the active embedding model.
/// Count active enrolled voice profiles for the active embedding model without
/// loading or deserializing embedding vectors.
pub fn count_active_profiles(conn: &Connection, model_id: &str) -> Result<usize, VoiceError> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM voice_active_profiles WHERE model_id = ?1",
        params![model_id],
        |row| row.get(0),
    )?;
    Ok(usize::try_from(count).unwrap_or(0))
}

/// Fast, read-only active voice profile count for desktop polling: opens SQLite
/// read-only (never acquires a write lock or runs legacy embedding migration)
/// and executes SQL `COUNT(*)` only.
pub fn count_active_profiles_for_config(config: &Config) -> usize {
    if !config.voice.enabled {
        return 0;
    }
    let path = db_path();
    if !path.exists() {
        return 0;
    }
    let model_id = model_version(config);
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(&path, flags)
        .ok()
        .and_then(|conn| count_active_profiles(&conn, model_id).ok())
        .unwrap_or(0)
}

/// Lightweight fingerprint of currently active profiles for `model_id`
/// (reads only `person_slug` and `updated_at`, never embedding blobs). Used by
/// live matchers to detect mid-session profile revocations or deletions across
/// processes.
pub fn active_profiles_fingerprint(
    conn: &Connection,
    model_id: &str,
) -> Result<String, VoiceError> {
    let mut stmt = conn.prepare(
        "SELECT person_slug, updated_at
         FROM voice_active_profiles
         WHERE model_id = ?1
         ORDER BY person_slug ASC",
    )?;
    let rows = stmt
        .query_map(params![model_id], |row| {
            let slug: String = row.get(0)?;
            let updated: String = row.get(1)?;
            Ok(format!("{slug}:{updated}"))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.join("|"))
}

/// Failure-isolated real-time speaker identifier backed by enrolled Voice Studio profiles.
///
/// Holds the configured ONNX embedding model warm in memory for the duration of
/// a live session. When no voice profiles are enrolled or the embedding model
/// is unavailable, [`Self::try_from_config`] returns `None` so live transcription
/// incurs zero overhead. Automatically checks the SQLite profile fingerprint
/// before matching so mid-session revocations or data deletions take effect
/// immediately (including across processes).
pub struct LiveSpeakerIdentifier {
    #[cfg(feature = "diarize")]
    model_id: &'static str,
    #[cfg(feature = "diarize")]
    db_path: PathBuf,
    #[cfg(feature = "diarize")]
    profiles_fingerprint: String,
    #[cfg(feature = "diarize")]
    profiles: Vec<ActiveProfile>,
    #[cfg(feature = "diarize")]
    threshold: f32,
    #[cfg(feature = "diarize")]
    session: crate::diarize::SpeakerEmbeddingSession,
}

impl LiveSpeakerIdentifier {
    /// Load active enrolled profiles and warm the embedding session once.
    /// Returns `None` cleanly whenever voice matching is disabled, no compatible
    /// profiles exist, or the embedding model is missing/unreadable.
    #[cfg(feature = "diarize")]
    pub fn try_from_config(config: &Config) -> Option<Self> {
        if !config.voice.enabled {
            return None;
        }
        let model_id = model_version(config);
        let db_path = db_path();
        // Read active profiles and their fingerprint inside a single SQLite
        // transaction snapshot so a concurrent revocation cannot pair stale
        // embeddings with a post-revocation fingerprint.
        let (profiles, profiles_fingerprint) = open_db_at(&db_path)
            .ok()
            .and_then(|mut conn| {
                let _ = migrate_legacy_profiles(&conn);
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Deferred)
                    .ok()?;
                let profiles = list_active_profiles(&tx, model_id).ok()?;
                let fp = active_profiles_fingerprint(&tx, model_id).ok()?;
                let _ = tx.commit();
                Some((profiles, fp))
            })
            .unwrap_or_default();
        if profiles.is_empty() {
            return None;
        }
        let session = match crate::diarize::SpeakerEmbeddingSession::load(config) {
            Ok(session) => session,
            Err(error) => {
                tracing::debug!(
                    %error,
                    "live speaker identification unavailable (embedding model not ready); live transcript stays anonymous"
                );
                return None;
            }
        };
        tracing::info!(
            profiles = profiles.len(),
            model = model_id,
            threshold = config.voice.match_threshold,
            "live speaker identification active for this session"
        );
        Some(Self {
            model_id,
            db_path,
            profiles_fingerprint,
            profiles,
            threshold: config.voice.match_threshold,
            session,
        })
    }

    #[cfg(not(feature = "diarize"))]
    pub fn try_from_config(_config: &Config) -> Option<Self> {
        None
    }

    #[cfg(feature = "diarize")]
    fn refresh_profiles_if_changed(&mut self) {
        if !self.db_path.exists() {
            self.profiles.clear();
            self.profiles_fingerprint.clear();
            return;
        }
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let Ok(mut conn) = Connection::open_with_flags(&self.db_path, flags) else {
            // Fail closed: never emit cached speaker names when DB state cannot be verified.
            self.profiles.clear();
            self.profiles_fingerprint.clear();
            return;
        };
        let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Deferred) else {
            self.profiles.clear();
            self.profiles_fingerprint.clear();
            return;
        };
        let Ok(fp) = active_profiles_fingerprint(&tx, self.model_id) else {
            self.profiles.clear();
            self.profiles_fingerprint.clear();
            return;
        };
        if fp != self.profiles_fingerprint {
            match list_active_profiles(&tx, self.model_id) {
                Ok(updated) => {
                    tracing::info!(
                        profiles = updated.len(),
                        model = self.model_id,
                        "reloaded active voice profiles after mid-session change"
                    );
                    self.profiles = updated;
                    self.profiles_fingerprint = fp;
                }
                Err(error) => {
                    tracing::debug!(%error, "failed to reload voice profiles; abstaining");
                    self.profiles.clear();
                    self.profiles_fingerprint.clear();
                }
            }
        }
    }

    /// Identify the enrolled speaker for one finalized 16 kHz mono live utterance.
    /// Returns `None` on short/silent clips, revoked profiles, multi-speaker
    /// disagreement across windows, ONNX errors, or low-confidence matches.
    #[cfg(feature = "diarize")]
    pub fn identify(&mut self, samples: &[f32]) -> Option<String> {
        self.refresh_profiles_if_changed();
        if self.profiles.is_empty() {
            return None;
        }
        let windows = prepare_live_utterance_windows(samples)?;
        let mut embeddings = Vec::with_capacity(windows.len());
        for window in &windows {
            match self.session.extract_window(window) {
                Ok(emb) => embeddings.push(emb),
                Err(error) => {
                    tracing::debug!(%error, "live speaker embedding failed; leaving utterance anonymous");
                    return None;
                }
            }
        }
        // Re-verify active profiles after inference so a revocation completed
        // during embedding extraction never emits a revoked speaker's name.
        self.refresh_profiles_if_changed();
        if self.profiles.is_empty() {
            return None;
        }
        match_live_utterance_embeddings_unanimous(
            &embeddings,
            self.model_id,
            &self.profiles,
            self.threshold,
        )
    }

    #[cfg(not(feature = "diarize"))]
    pub fn identify(&mut self, _samples: &[f32]) -> Option<String> {
        None
    }
}

/// Revoke every immutable sample for one person and remove derived caches.
pub fn revoke_voice_person(conn: &Connection, slug: &str) -> Result<usize, VoiceError> {
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let revoked = transaction.execute(
        "UPDATE voice_samples SET revoked_at = ?1
         WHERE person_slug = ?2 AND revoked_at IS NULL",
        params![now_timestamp(), slug],
    )?;
    transaction.execute(
        "DELETE FROM voice_active_profiles WHERE person_slug = ?1",
        params![slug],
    )?;
    let legacy_deleted = transaction.execute(
        "DELETE FROM voice_profiles WHERE person_slug = ?1",
        params![slug],
    )?;
    transaction.commit()?;
    Ok(revoked + legacy_deleted)
}

fn sqlite_aux_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut path = db_path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

fn voice_sidecars(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut sidecars = Vec::new();
    for root in roots {
        if !root.exists() {
            continue;
        }
        for entry in walkdir::WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy();
            if name.ends_with(".embeddings") {
                sidecars.push(entry.into_path());
            }
        }
    }
    sidecars.sort();
    sidecars.dedup();
    sidecars
}

fn restore_staged_sidecars(staged: &[(PathBuf, PathBuf)]) {
    for (original, quarantine) in staged.iter().rev() {
        if quarantine.exists() {
            let _ = std::fs::rename(quarantine, original);
        }
    }
}

fn delete_all_voice_data_at(
    db_path: &Path,
    sidecar_roots: &[PathBuf],
) -> Result<DeleteVoiceDataReport, VoiceError> {
    let nonce = format!(
        "{}-{}",
        std::process::id(),
        chrono::Local::now()
            .timestamp_nanos_opt()
            .unwrap_or_default()
    );
    let mut staged = Vec::<(PathBuf, PathBuf)>::new();
    for (index, original) in voice_sidecars(sidecar_roots).into_iter().enumerate() {
        let file_name = original
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("voice-sidecar");
        let quarantine = original.with_file_name(format!(
            ".{file_name}.minutes-delete-{nonce}-{index}.embeddings"
        ));
        if let Err(error) = std::fs::rename(&original, &quarantine) {
            restore_staged_sidecars(&staged);
            return Err(VoiceError::Io(error));
        }
        staged.push((original, quarantine));
    }

    let database_result = (|| -> Result<(usize, usize, usize), VoiceError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = open_db_at(db_path)?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let transaction = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        transaction.execute_batch(
            "DROP TRIGGER IF EXISTS voice_samples_prevent_delete;
             DROP TRIGGER IF EXISTS voice_samples_prevent_content_update;
             DROP TRIGGER IF EXISTS voice_samples_prevent_rerevoke;",
        )?;
        let active_profiles_deleted =
            transaction.execute("DELETE FROM voice_active_profiles", [])?;
        let samples_deleted = transaction.execute("DELETE FROM voice_samples", [])?;
        let profiles_deleted = transaction.execute("DELETE FROM voice_profiles", [])?;
        transaction.execute_batch(
            "CREATE TRIGGER voice_samples_prevent_delete
             BEFORE DELETE ON voice_samples
             BEGIN SELECT RAISE(ABORT, 'voice samples are immutable'); END;

             CREATE TRIGGER voice_samples_prevent_content_update
             BEFORE UPDATE OF person_slug, name, embedding, embedding_dim, model_id,
                 normalization, trust_class, meeting_path, sidecar_speaker,
                 capture_source, speech_seconds, segment_count, quality_json,
                 similarity, top2_margin, threshold_version, sensitivity, created_at
             ON voice_samples
             BEGIN SELECT RAISE(ABORT, 'voice samples are immutable'); END;

             CREATE TRIGGER voice_samples_prevent_rerevoke
             BEFORE UPDATE OF revoked_at ON voice_samples
             WHEN NEW.revoked_at IS NULL OR OLD.revoked_at IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'voice sample revocation is immutable'); END;",
        )?;
        transaction.commit()?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        drop(conn);
        Ok((profiles_deleted, samples_deleted, active_profiles_deleted))
    })();

    let (profiles_deleted, samples_deleted, active_profiles_deleted) = match database_result {
        Ok(counts) => counts,
        Err(error) => {
            restore_staged_sidecars(&staged);
            return Err(error);
        }
    };

    let mut sidecars_deleted = 0;
    for (_, quarantine) in &staged {
        std::fs::remove_file(quarantine)?;
        sidecars_deleted += 1;
    }

    let mut sqlite_aux_files_deleted = 0;
    for suffix in ["-wal", "-shm"] {
        let path = sqlite_aux_path(db_path, suffix);
        if path.exists() {
            std::fs::remove_file(path)?;
            sqlite_aux_files_deleted += 1;
        }
    }

    Ok(DeleteVoiceDataReport {
        profiles_deleted,
        samples_deleted,
        active_profiles_deleted,
        sidecars_deleted,
        sqlite_aux_files_deleted,
    })
}

/// Remove all local voice profiles, immutable samples, derived caches,
/// meeting sidecars (including orphans), and SQLite WAL/SHM files.
pub fn delete_all_voice_data(config: &Config) -> Result<DeleteVoiceDataReport, VoiceError> {
    delete_all_voice_data_at(&db_path(), std::slice::from_ref(&config.output_dir))
}

const LEGACY_PROFILE_MIGRATION_QUALITY_JSON: &str = "{\"migration\":\"legacy-profile-sync-v1\"}";

/// Import legacy mutable profiles as manual immutable samples without creating duplicates.
///
/// Legacy `minutes enroll` updates one mutable centroid while retaining its
/// original enrollment timestamp. If that centroid changes, revoke the prior
/// imported snapshot and insert an immutable replacement so matching observes
/// the enrollment the CLI says it saved.
pub fn migrate_legacy_profiles(conn: &Connection) -> Result<usize, VoiceError> {
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let legacy_profiles = {
        let mut stmt = transaction.prepare(
            "SELECT person_slug, name, embedding, enrolled_at, updated_at, source, model_version
             FROM voice_profiles
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    let mut migrated = 0;
    for (slug, name, embedding, enrolled_at, updated_at, source, legacy_model_id) in legacy_profiles
    {
        let model_id = if embedding.len() % std::mem::size_of::<f32>() == 0 {
            legacy_model_id
        } else {
            "unknown".to_string()
        };

        let migrated_samples = {
            let mut stmt = transaction.prepare(
                "SELECT id, name, embedding, model_id, capture_source
                 FROM voice_samples
                 WHERE person_slug = ?1 AND trust_class = 'manual' AND revoked_at IS NULL
                   AND (quality_json = ?2 OR (created_at = ?3 AND quality_json IS NULL))
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(
                params![slug, LEGACY_PROFILE_MIGRATION_QUALITY_JSON, enrolled_at],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let current_sample_matches = migrated_samples.len() == 1
            && migrated_samples[0].1 == name
            && migrated_samples[0].2 == embedding
            && migrated_samples[0].3 == model_id
            && migrated_samples[0].4.as_deref() == Some(source.as_str());

        if !current_sample_matches {
            let revoked_at = now_timestamp();
            let embedding_dim_sql =
                embedding_dimension_for_sql(embedding.len() / std::mem::size_of::<f32>())?;
            let mut affected_models = std::collections::BTreeSet::new();
            for (id, _, _, migrated_model_id, _) in &migrated_samples {
                transaction.execute(
                    "UPDATE voice_samples SET revoked_at = ?1 WHERE id = ?2",
                    params![revoked_at, id],
                )?;
                affected_models.insert(migrated_model_id.clone());
            }
            transaction.execute(
                "INSERT INTO voice_samples (
                    person_slug, name, embedding, embedding_dim, model_id, normalization,
                    trust_class, capture_source, quality_json, sensitivity, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'l2', 'manual', ?6, ?7, 'normal', ?8)",
                params![
                    slug,
                    name,
                    embedding,
                    embedding_dim_sql,
                    model_id,
                    source,
                    LEGACY_PROFILE_MIGRATION_QUALITY_JSON,
                    updated_at,
                ],
            )?;
            for affected_model in affected_models {
                rebuild_active_profile_in_transaction(&transaction, &slug, &affected_model)?;
            }
            migrated += 1;
        }
        rebuild_active_profile_in_transaction(&transaction, &slug, &model_id)?;
    }
    transaction.commit()?;
    Ok(migrated)
}

pub fn save_profile(
    conn: &Connection,
    slug: &str,
    name: &str,
    embedding: &[f32],
    source: &str,
    model_version: &str,
) -> Result<(), VoiceError> {
    let now = chrono::Local::now().to_rfc3339();
    let blob = embedding_to_bytes(embedding);
    conn.execute(
        "INSERT INTO voice_profiles (person_slug, name, embedding, enrolled_at, updated_at, sample_count, source, model_version)
         VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7)
         ON CONFLICT(person_slug) DO UPDATE SET
            name = excluded.name, embedding = excluded.embedding, updated_at = excluded.updated_at,
            sample_count = CASE WHEN model_version = excluded.model_version THEN sample_count + 1 ELSE 1 END,
            source = excluded.source, model_version = excluded.model_version",
        params![slug, name, blob, now, now, source, model_version],
    )?;
    Ok(())
}

pub fn save_profile_blended(
    conn: &Connection,
    slug: &str,
    name: &str,
    new_embedding: &[f32],
    source: &str,
    model_version: &str,
) -> Result<(), VoiceError> {
    if let Some((existing, existing_model)) = load_profile_with_embedding_and_model(conn, slug)? {
        if existing_model == model_version && existing.embedding.len() == new_embedding.len() {
            let total = existing.sample_count as f32 + 1.0;
            let old_weight = existing.sample_count as f32;
            let blended: Vec<f32> = existing
                .embedding
                .iter()
                .zip(new_embedding.iter())
                .map(|(old, new)| (old * old_weight + new) / total)
                .collect();
            return save_profile(conn, slug, name, &blended, source, model_version);
        }
    }
    // Incompatible model version or dimension: replace cleanly with sample_count = 1
    // rather than averaging embeddings across incompatible vector spaces.
    save_profile(conn, slug, name, new_embedding, source, model_version)
}

fn load_profile_with_embedding_and_model(
    conn: &Connection,
    slug: &str,
) -> Result<Option<(VoiceProfileWithEmbedding, String)>, VoiceError> {
    let mut stmt = conn.prepare(
        "SELECT person_slug, name, embedding, sample_count, model_version
         FROM voice_profiles
         WHERE person_slug = ?1",
    )?;
    match stmt.query_row(params![slug], |row| {
        let blob: Vec<u8> = row.get(2)?;
        Ok((
            VoiceProfileWithEmbedding {
                person_slug: row.get(0)?,
                name: row.get(1)?,
                embedding: bytes_to_embedding(&blob),
                sample_count: row.get(3)?,
            },
            row.get::<_, String>(4)?,
        ))
    }) {
        Ok(p) => Ok(Some(p)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
fn load_profile_with_embedding(
    conn: &Connection,
    slug: &str,
) -> Result<Option<VoiceProfileWithEmbedding>, VoiceError> {
    Ok(load_profile_with_embedding_and_model(conn, slug)?.map(|(profile, _)| profile))
}

pub fn list_profiles(conn: &Connection) -> Result<Vec<VoiceProfile>, VoiceError> {
    let mut stmt = conn.prepare("SELECT person_slug, name, enrolled_at, updated_at, sample_count, source, model_version FROM voice_profiles ORDER BY updated_at DESC")?;
    let profiles = stmt
        .query_map([], |row| {
            Ok(VoiceProfile {
                person_slug: row.get(0)?,
                name: row.get(1)?,
                enrolled_at: row.get(2)?,
                updated_at: row.get(3)?,
                sample_count: row.get(4)?,
                source: row.get(5)?,
                model_version: row.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(profiles)
}

pub fn load_all_with_embeddings(
    conn: &Connection,
) -> Result<Vec<VoiceProfileWithEmbedding>, VoiceError> {
    let mut stmt =
        conn.prepare("SELECT person_slug, name, embedding, sample_count FROM voice_profiles")?;
    let profiles = stmt
        .query_map([], |row| {
            let blob: Vec<u8> = row.get(2)?;
            Ok(VoiceProfileWithEmbedding {
                person_slug: row.get(0)?,
                name: row.get(1)?,
                embedding: bytes_to_embedding(&blob),
                sample_count: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(profiles)
}

pub fn delete_profile(conn: &Connection, slug: &str) -> Result<bool, VoiceError> {
    Ok(revoke_voice_person(conn, slug)? > 0)
}

pub fn match_embedding(
    embedding: &[f32],
    profiles: &[VoiceProfileWithEmbedding],
    threshold: f32,
) -> Option<String> {
    let mut best_name = None;
    let mut best_sim = f32::MIN;

    for p in profiles {
        let sim = cosine_similarity(embedding, &p.embedding);
        tracing::debug!(
            profile = %p.name,
            similarity = format!("{:.4}", sim),
            "voice embedding comparison"
        );
        if sim > best_sim {
            best_sim = sim;
            if sim > threshold {
                best_name = Some(p.name.clone());
            }
        }
    }

    if let Some(ref name) = best_name {
        tracing::info!(matched = %name, similarity = format!("{:.4}", best_sim), "voice profile matched");
    } else if !profiles.is_empty() {
        tracing::info!(
            best_similarity = format!("{:.4}", best_sim),
            threshold = format!("{:.4}", threshold),
            "no voice profile matched"
        );
    }

    best_name
}

/// Versioned per-speaker embeddings sidecar saved beside a meeting markdown file.
/// Supports reading both v2 model-tagged envelopes and legacy v1 bare maps.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingEmbeddingsSidecar {
    pub version: u32,
    pub model_id: Option<String>,
    pub embeddings: std::collections::HashMap<String, Vec<f32>>,
}

/// Outcome returned when a confirmed meeting speaker is learned into `voices.db`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ConfirmedSpeakerEnrollResult {
    pub person_slug: String,
    pub name: String,
    pub model_id: String,
    pub sample_count: u32,
}

fn write_meeting_embeddings_bytes(sidecar: &std::path::Path, data: &[u8], speakers: usize) {
    if let Err(e) = std::fs::write(sidecar, data) {
        tracing::warn!(path = %sidecar.display(), error = %e, "failed to write meeting embeddings");
    } else {
        // Set 0600 permissions (embeddings are biometric-adjacent data)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(sidecar, std::fs::Permissions::from_mode(0o600)).ok();
        }
        tracing::debug!(path = %sidecar.display(), speakers, "meeting embeddings saved");
    }
}

/// Save per-speaker embeddings as a legacy v1 sidecar file next to the meeting markdown.
/// Path: ~/meetings/.2026-03-25-standup.embeddings (hidden file, same dir)
pub fn save_meeting_embeddings(
    meeting_path: &std::path::Path,
    embeddings: &std::collections::HashMap<String, Vec<f32>>,
) {
    if embeddings.is_empty() {
        return;
    }
    let sidecar = meeting_embeddings_sidecar_path(meeting_path);
    let data = serde_json::to_vec(embeddings).unwrap_or_default();
    write_meeting_embeddings_bytes(&sidecar, &data, embeddings.len());
}

/// Save per-speaker embeddings with their exact speaker-embedding `model_id` (v2 format)
/// so confirmed speaker learning never mixes embeddings across incompatible models.
pub fn save_meeting_embeddings_for_model(
    meeting_path: &std::path::Path,
    model_id: &str,
    embeddings: &std::collections::HashMap<String, Vec<f32>>,
) {
    if embeddings.is_empty() {
        return;
    }
    let sidecar = meeting_embeddings_sidecar_path(meeting_path);
    let envelope = MeetingEmbeddingsSidecar {
        version: 2,
        model_id: Some(model_id.to_string()),
        embeddings: embeddings.clone(),
    };
    let data = serde_json::to_vec(&envelope).unwrap_or_default();
    write_meeting_embeddings_bytes(&sidecar, &data, embeddings.len());
}

/// Load a meeting's per-speaker embeddings sidecar, supporting both v2 model-tagged
/// envelopes and legacy v1 bare speaker maps.
pub fn load_meeting_embeddings_sidecar(
    meeting_path: &std::path::Path,
) -> Option<MeetingEmbeddingsSidecar> {
    let sidecar = meeting_embeddings_sidecar_path(meeting_path);
    let data = std::fs::read(&sidecar).ok()?;
    if let Ok(v2) = serde_json::from_slice::<MeetingEmbeddingsSidecar>(&data) {
        if v2.version >= 2 {
            return Some(v2);
        }
    }
    let legacy: std::collections::HashMap<String, Vec<f32>> = serde_json::from_slice(&data).ok()?;
    Some(MeetingEmbeddingsSidecar {
        version: 1,
        model_id: None,
        embeddings: legacy,
    })
}

/// Load per-speaker embeddings from a meeting's sidecar file.
pub fn load_meeting_embeddings(
    meeting_path: &std::path::Path,
) -> Option<std::collections::HashMap<String, Vec<f32>>> {
    load_meeting_embeddings_sidecar(meeting_path).map(|sidecar| sidecar.embeddings)
}

fn expected_embedding_dim(model_id: &str) -> Option<usize> {
    match model_id {
        "pyannote_community-1_wespeaker_resnet34_v1" => Some(256),
        "wespeaker_en_voxceleb_CAM++_v0.3"
        | "wespeaker_en_voxceleb_CAM++_v0.4"
        | "wespeaker_voxceleb_CAM++_LM_v0.3"
        | "wespeaker_voxceleb_CAM++_LM_v0.4" => Some(512),
        _ => None,
    }
}

fn embedding_is_usable(embedding: &[f32]) -> bool {
    if embedding.is_empty() || !embedding.iter().all(|v| v.is_finite()) {
        return false;
    }
    let norm_sq: f32 = embedding.iter().map(|v| v * v).sum();
    norm_sq.is_finite() && norm_sq.sqrt() >= 1e-6
}

fn resolve_sidecar_model_id(
    sidecar: &MeetingEmbeddingsSidecar,
    embedding: &[f32],
    config: &Config,
) -> Option<String> {
    if !embedding_is_usable(embedding) {
        return None;
    }
    let active_model = model_version(config);
    if let Some(model_id) = sidecar
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        if model_id != active_model {
            return None;
        }
        if let Some(expected) = expected_embedding_dim(model_id) {
            if embedding.len() != expected {
                return None;
            }
        }
        return Some(model_id.to_string());
    }
    // Legacy v1 sidecar (no model_id): reject unversioned 512-d sidecars because
    // CAM++ v0.3, CAM++ v0.4, and CAM++ LM share 512 dims and unversioned v1
    // sidecars pre-date v0.4 (could contain ORT-corrupted v0.3 embeddings).
    if active_model == "pyannote_community-1_wespeaker_resnet34_v1" && embedding.len() == 256 {
        Some(active_model.to_string())
    } else {
        None
    }
}

fn looks_like_placeholder_speaker_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == "unknown"
        || lower == "speaker"
        || lower.starts_with("speaker_")
        || lower.starts_with("speaker ")
}

/// Return sorted speaker labels from a meeting's `.embeddings` sidecar that have
/// valid, model-compatible embeddings ready for confirmed voice learning.
pub fn learnable_speakers_for_meeting(
    meeting_path: &std::path::Path,
    config: &Config,
) -> Vec<String> {
    let Some(sidecar) = load_meeting_embeddings_sidecar(meeting_path) else {
        return Vec::new();
    };
    let mut labels: Vec<String> = sidecar
        .embeddings
        .iter()
        .filter(|(_, emb)| resolve_sidecar_model_id(&sidecar, emb, config).is_some())
        .map(|(label, _)| label.clone())
        .collect();
    labels.sort();
    labels
}

/// Learn a speaker's voiceprint from a finished meeting's `.embeddings` sidecar
/// after the user explicitly confirms who spoke (`TrustClass::ManuallyConfirmed`).
pub fn enroll_confirmed_speaker_from_meeting(
    conn: &Connection,
    config: &Config,
    meeting_path: &std::path::Path,
    speaker_label: &str,
    name: &str,
) -> Result<ConfirmedSpeakerEnrollResult, VoiceError> {
    let trimmed_name = name.trim();
    if looks_like_placeholder_speaker_name(trimmed_name) {
        return Err(VoiceError::Other(
            "Use a real person name before saving a voiceprint.".to_string(),
        ));
    }
    let slug = person_slug(trimmed_name);
    if slug.is_empty() {
        return Err(VoiceError::Other(
            "Use a valid person name before saving a voiceprint.".to_string(),
        ));
    }

    let sidecar = load_meeting_embeddings_sidecar(meeting_path).ok_or_else(|| {
        VoiceError::Other("No voice embedding sidecar was found for this meeting.".to_string())
    })?;
    let embedding = sidecar.embeddings.get(speaker_label).ok_or_else(|| {
        VoiceError::Other(format!(
            "No voice embedding was saved for {speaker_label} in this meeting."
        ))
    })?;
    let model_id = resolve_sidecar_model_id(&sidecar, embedding, config).ok_or_else(|| {
        VoiceError::Other(
            "This meeting's voiceprint was extracted with a different speaker model and cannot be mixed safely."
                .to_string(),
        )
    })?;

    migrate_legacy_profiles(conn)?;
    let sample = VoiceSampleInput {
        person_slug: slug.clone(),
        name: trimmed_name.to_string(),
        embedding: embedding.clone(),
        model_id: model_id.clone(),
        trust_class: TrustClass::ManuallyConfirmed,
        meeting_path: Some(meeting_path.display().to_string()),
        sidecar_speaker: Some(speaker_label.to_string()),
        capture_source: Some("desktop-confirm".to_string()),
        speech_seconds: 0.0,
        segment_count: 1,
        quality_json: None,
        similarity: None,
        top2_margin: None,
        threshold_version: None,
        sensitivity: "normal".to_string(),
        created_at: None,
    };
    insert_voice_sample(conn, &sample)?;
    let sample_count = list_voice_enrollments(conn)?
        .into_iter()
        .find(|entry| entry.person_slug == slug && entry.model_id == model_id)
        .map(|entry| entry.sample_count)
        .unwrap_or(1);
    Ok(ConfirmedSpeakerEnrollResult {
        person_slug: slug,
        name: trimmed_name.to_string(),
        model_id,
        sample_count,
    })
}

pub fn meeting_embeddings_sidecar_path(meeting_path: &std::path::Path) -> std::path::PathBuf {
    let dir = meeting_path.parent().unwrap_or(std::path::Path::new("."));
    let stem = meeting_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    dir.join(format!(".{}.embeddings", stem.trim_end_matches(".md")))
}

pub fn load_self_profile(config: &Config) -> Option<VoiceProfileWithEmbedding> {
    if !config.voice.enabled {
        return None;
    }
    let name = config.identity.name.as_ref()?;
    let slug = person_slug(name);
    let conn = open_db().ok()?;
    let active_model = model_version(config);
    load_profile_with_embedding_and_model(&conn, &slug)
        .ok()
        .flatten()
        .and_then(|(profile, profile_model)| (profile_model == active_model).then_some(profile))
}

/// Produce the stable slug used by voice profiles for a display name.
pub fn person_slug(text: &str) -> String {
    let slug: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let mut result = String::new();
    let mut prev_hyphen = false;
    for c in slug.chars() {
        if c == '-' {
            if !prev_hyphen && !result.is_empty() {
                result.push(c);
            }
            prev_hyphen = true;
        } else {
            result.push(c);
            prev_hyphen = false;
        }
    }
    result.trim_end_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn test_db() -> (Connection, NamedTempFile) {
        let tmp = NamedTempFile::new().unwrap();
        let conn = open_db_at(tmp.path()).unwrap();
        (conn, tmp)
    }

    fn voice_sample_input(
        slug: &str,
        name: &str,
        embedding: &[f32],
        model_id: &str,
        created_at: &str,
    ) -> VoiceSampleInput {
        VoiceSampleInput {
            person_slug: slug.to_string(),
            name: name.to_string(),
            embedding: embedding.to_vec(),
            model_id: model_id.to_string(),
            trust_class: TrustClass::Manual,
            meeting_path: None,
            sidecar_speaker: None,
            capture_source: Some("test".to_string()),
            speech_seconds: 3.0,
            segment_count: 1,
            quality_json: None,
            similarity: None,
            top2_margin: None,
            threshold_version: None,
            sensitivity: "normal".to_string(),
            created_at: Some(created_at.to_string()),
        }
    }

    fn assert_embedding_close(actual: &[f32], expected: &[f32]) {
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected) {
            assert!(
                (actual - expected).abs() < 1e-6,
                "expected {expected}, got {actual}"
            );
        }
    }

    #[test]
    fn sqlite_embedding_dimensions_reject_negative_values() {
        let conn = Connection::open_in_memory().unwrap();
        let error = conn
            .query_row("SELECT -1", [], |row| embedding_dimension_from_row(row, 0))
            .unwrap_err();
        assert!(matches!(
            error,
            rusqlite::Error::FromSqlConversionFailure(0, Type::Integer, _)
        ));
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn sqlite_embedding_dimensions_reject_values_above_i64() {
        assert!(matches!(
            embedding_dimension_for_sql(usize::MAX),
            Err(VoiceError::Other(_))
        ));
    }

    #[test]
    fn voice_samples_insert_same_model_derives_mean() {
        let (conn, _tmp) = test_db();
        insert_voice_sample(
            &conn,
            &voice_sample_input("mat", "Mat", &[1.0, 0.0], "model-a", "2026-01-01T00:00:00Z"),
        )
        .unwrap();
        insert_voice_sample(
            &conn,
            &voice_sample_input("mat", "Mat", &[0.8, 0.2], "model-a", "2026-01-02T00:00:00Z"),
        )
        .unwrap();

        let profile = active_profile(&conn, "mat", "model-a").unwrap().unwrap();
        assert_eq!(profile.sample_count, 2);
        assert_eq!(profile.embedding_dim, 2);
        assert_embedding_close(&profile.embedding, &[0.9, 0.1]);
        assert_eq!(list_active_profiles(&conn, "model-a").unwrap().len(), 1);
    }

    #[test]
    fn voice_samples_listing_uses_canonical_active_profiles() {
        let (conn, _tmp) = test_db();
        insert_voice_sample(
            &conn,
            &voice_sample_input("mat", "Mat", &[1.0, 0.0], "model-a", "2026-01-01T00:00:00Z"),
        )
        .unwrap();
        insert_voice_sample(
            &conn,
            &voice_sample_input("mat", "Mat", &[0.8, 0.2], "model-a", "2026-01-02T00:00:00Z"),
        )
        .unwrap();

        let profiles = list_profiles_for_display(&conn).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].person_slug, "mat");
        assert_eq!(profiles[0].sample_count, 2);
        assert_eq!(profiles[0].model_version, "model-a");
        assert_eq!(profiles[0].source, "test");
        assert_eq!(profiles[0].enrolled_at, "2026-01-01T00:00:00Z");
        assert!(!profiles[0].updated_at.is_empty());
    }

    #[test]
    fn voice_samples_different_models_are_isolated() {
        let (conn, _tmp) = test_db();
        insert_voice_sample(
            &conn,
            &voice_sample_input("mat", "Mat", &[1.0, 0.0], "model-a", "2026-01-01T00:00:00Z"),
        )
        .unwrap();
        insert_voice_sample(
            &conn,
            &voice_sample_input("mat", "Mat", &[0.0, 1.0], "model-b", "2026-01-02T00:00:00Z"),
        )
        .unwrap();

        let model_a = active_profile(&conn, "mat", "model-a").unwrap().unwrap();
        let model_b = active_profile(&conn, "mat", "model-b").unwrap().unwrap();
        assert_embedding_close(&model_a.embedding, &[1.0, 0.0]);
        assert_embedding_close(&model_b.embedding, &[0.0, 1.0]);
        assert_eq!(model_a.sample_count, 1);
        assert_eq!(model_b.sample_count, 1);
    }

    #[test]
    fn voice_samples_revocation_rebuilds_and_removes_profile() {
        let (conn, _tmp) = test_db();
        let first = insert_voice_sample(
            &conn,
            &voice_sample_input("mat", "Mat", &[1.0, 0.0], "model-a", "2026-01-01T00:00:00Z"),
        )
        .unwrap();
        let second = insert_voice_sample(
            &conn,
            &voice_sample_input("mat", "Mat", &[0.8, 0.2], "model-a", "2026-01-02T00:00:00Z"),
        )
        .unwrap();

        revoke_voice_sample(&conn, first).unwrap();
        let profile = active_profile(&conn, "mat", "model-a").unwrap().unwrap();
        assert_eq!(profile.sample_count, 1);
        assert_embedding_close(&profile.embedding, &[0.8, 0.2]);

        revoke_voice_sample(&conn, second).unwrap();
        assert!(active_profile(&conn, "mat", "model-a").unwrap().is_none());
    }

    #[test]
    fn voice_samples_rebuild_rejects_outlier() {
        let (conn, _tmp) = test_db();
        for (index, embedding) in [
            vec![1.0, 0.0, 0.0],
            vec![0.98, 0.02, 0.0],
            vec![0.97, -0.03, 0.0],
            vec![0.0, 1.0, 0.0],
        ]
        .iter()
        .enumerate()
        {
            insert_voice_sample(
                &conn,
                &voice_sample_input(
                    "mat",
                    "Mat",
                    embedding,
                    "model-a",
                    &format!("2026-01-0{}T00:00:00Z", index + 1),
                ),
            )
            .unwrap();
        }

        let profile = rebuild_active_profile(&conn, "mat", "model-a")
            .unwrap()
            .unwrap();
        assert_eq!(profile.sample_count, 3);
        assert_embedding_close(&profile.embedding, &[0.98333335, -0.003333333, 0.0]);
    }

    #[test]
    fn voice_samples_migrate_legacy_profiles_is_idempotent() {
        let (conn, _tmp) = test_db();
        for (slug, name, embedding, model_id, timestamp) in [
            (
                "mat",
                "Mat",
                vec![1.0, 0.0],
                "model-a",
                "2026-01-01T00:00:00Z",
            ),
            (
                "alex",
                "Alex",
                vec![0.0, 1.0],
                "model-b",
                "2026-01-02T00:00:00Z",
            ),
        ] {
            conn.execute(
                "INSERT INTO voice_profiles (
                    person_slug, name, embedding, enrolled_at, updated_at,
                    sample_count, source, model_version
                 ) VALUES (?1, ?2, ?3, ?4, ?4, 1, 'legacy', ?5)",
                params![
                    slug,
                    name,
                    embedding_to_bytes(&embedding),
                    timestamp,
                    model_id
                ],
            )
            .unwrap();
        }

        assert_eq!(migrate_legacy_profiles(&conn).unwrap(), 2);
        assert_eq!(migrate_legacy_profiles(&conn).unwrap(), 0);
        let sample_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM voice_samples WHERE trust_class = 'manual'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sample_count, 2);
        assert!(active_profile(&conn, "mat", "model-a").unwrap().is_some());
        assert!(active_profile(&conn, "alex", "model-b").unwrap().is_some());
        let displayed = list_profiles_for_display(&conn).unwrap();
        assert_eq!(displayed.len(), 2);
        assert!(displayed.iter().any(|profile| profile.person_slug == "mat"));
        assert!(displayed
            .iter()
            .any(|profile| profile.person_slug == "alex"));
    }

    #[test]
    fn voice_samples_migration_replaces_changed_legacy_centroid() {
        let (conn, _tmp) = test_db();
        conn.execute(
            "INSERT INTO voice_profiles (
                person_slug, name, embedding, enrolled_at, updated_at,
                sample_count, source, model_version
             ) VALUES ('mat', 'Mat', ?1, ?2, ?2, 1, 'legacy', 'model-a')",
            params![embedding_to_bytes(&[1.0, 0.0]), "2026-01-01T00:00:00Z"],
        )
        .unwrap();

        assert_eq!(migrate_legacy_profiles(&conn).unwrap(), 1);
        assert_embedding_close(
            &active_profile(&conn, "mat", "model-a")
                .unwrap()
                .unwrap()
                .embedding,
            &[1.0, 0.0],
        );

        conn.execute(
            "UPDATE voice_profiles
             SET embedding = ?1, updated_at = ?2, sample_count = 2
             WHERE person_slug = 'mat'",
            params![embedding_to_bytes(&[0.8, 0.2]), "2026-01-02T00:00:00Z"],
        )
        .unwrap();

        assert_eq!(migrate_legacy_profiles(&conn).unwrap(), 1);
        assert_eq!(migrate_legacy_profiles(&conn).unwrap(), 0);
        let profile = active_profile(&conn, "mat", "model-a").unwrap().unwrap();
        assert_eq!(profile.sample_count, 1);
        assert_embedding_close(&profile.embedding, &[0.8, 0.2]);
        let (active, revoked): (i64, i64) = conn
            .query_row(
                "SELECT
                    SUM(CASE WHEN revoked_at IS NULL THEN 1 ELSE 0 END),
                    SUM(CASE WHEN revoked_at IS NOT NULL THEN 1 ELSE 0 END)
                 FROM voice_samples WHERE person_slug = 'mat'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((active, revoked), (1, 1));
    }

    #[test]
    fn voice_samples_migrate_malformed_legacy_blob_as_unknown() {
        let (conn, _tmp) = test_db();
        conn.execute(
            "INSERT INTO voice_profiles (
                person_slug, name, embedding, enrolled_at, updated_at,
                sample_count, source, model_version
             ) VALUES ('mat', 'Mat', ?1, ?2, ?2, 1, 'legacy', 'model-a')",
            params![vec![1_u8, 2, 3], "2026-01-01T00:00:00Z"],
        )
        .unwrap();

        assert_eq!(migrate_legacy_profiles(&conn).unwrap(), 1);
        let model_id: String = conn
            .query_row(
                "SELECT model_id FROM voice_samples WHERE person_slug = 'mat'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(model_id, "unknown");
        assert!(active_profile(&conn, "mat", "unknown").unwrap().is_none());
        assert!(list_active_profiles(&conn, "unknown").unwrap().is_empty());
    }

    #[test]
    fn voice_samples_trust_class_round_trips() {
        for trust_class in [
            TrustClass::Manual,
            TrustClass::ManuallyConfirmed,
            TrustClass::SourceCandidate,
            TrustClass::VoicematchCandidate,
        ] {
            assert_eq!(
                TrustClass::from_str(trust_class.as_str()).unwrap(),
                trust_class
            );
        }
        assert!(TrustClass::from_str("untrusted").is_err());
    }

    #[test]
    fn cosine_identical() {
        assert!((cosine_similarity(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
    }
    #[test]
    fn cosine_orthogonal() {
        assert!(cosine_similarity(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
    }
    #[test]
    fn cosine_empty() {
        assert_eq!(cosine_similarity(&[], &[]), 0.0);
    }

    #[test]
    fn embedding_roundtrip() {
        let orig = vec![0.1, 0.2, -0.3, 1.0];
        assert_eq!(bytes_to_embedding(&embedding_to_bytes(&orig)), orig);
    }

    const TEST_MODEL_VERSION: &str = "test_model_v1";

    #[test]
    fn save_and_list() {
        let (conn, _tmp) = test_db();
        save_profile(
            &conn,
            "mat",
            "Mat",
            &vec![0.1f32; 512],
            "self-enrollment",
            TEST_MODEL_VERSION,
        )
        .unwrap();
        let profiles = list_profiles(&conn).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].person_slug, "mat");
        assert_eq!(profiles[0].sample_count, 1);
    }

    #[test]
    fn upsert_increments_count() {
        let (conn, _tmp) = test_db();
        save_profile(
            &conn,
            "mat",
            "Mat",
            &[0.1f32; 4],
            "self-enrollment",
            TEST_MODEL_VERSION,
        )
        .unwrap();
        save_profile(
            &conn,
            "mat",
            "Mat",
            &[0.2f32; 4],
            "self-enrollment",
            TEST_MODEL_VERSION,
        )
        .unwrap();
        assert_eq!(list_profiles(&conn).unwrap()[0].sample_count, 2);
    }

    #[test]
    fn blended_averages() {
        let (conn, _tmp) = test_db();
        save_profile(
            &conn,
            "mat",
            "Mat",
            &[1.0f32; 4],
            "self-enrollment",
            TEST_MODEL_VERSION,
        )
        .unwrap();
        save_profile_blended(
            &conn,
            "mat",
            "Mat",
            &[3.0f32; 4],
            "self-enrollment",
            TEST_MODEL_VERSION,
        )
        .unwrap();
        let p = load_profile_with_embedding(&conn, "mat").unwrap().unwrap();
        assert!((p.embedding[0] - 2.0).abs() < 1e-6);
    }

    #[test]
    fn delete_works() {
        let (conn, _tmp) = test_db();
        save_profile(
            &conn,
            "mat",
            "Mat",
            &[0.1f32; 4],
            "self-enrollment",
            TEST_MODEL_VERSION,
        )
        .unwrap();
        assert!(delete_profile(&conn, "mat").unwrap());
        assert!(list_profiles(&conn).unwrap().is_empty());
    }

    #[test]
    fn delete_profile_revokes_migrated_samples_and_removes_active_profile() {
        let (conn, _tmp) = test_db();
        save_profile(
            &conn,
            "mat",
            "Mat",
            &[0.1f32; 4],
            "self-enrollment",
            TEST_MODEL_VERSION,
        )
        .unwrap();
        assert_eq!(migrate_legacy_profiles(&conn).unwrap(), 1);
        assert!(active_profile(&conn, "mat", TEST_MODEL_VERSION)
            .unwrap()
            .is_some());

        assert!(delete_profile(&conn, "mat").unwrap());
        assert!(list_profiles(&conn).unwrap().is_empty());
        assert!(active_profile(&conn, "mat", TEST_MODEL_VERSION)
            .unwrap()
            .is_none());
        let (active, revoked): (i64, i64) = conn
            .query_row(
                "SELECT
                    SUM(CASE WHEN revoked_at IS NULL THEN 1 ELSE 0 END),
                    SUM(CASE WHEN revoked_at IS NOT NULL THEN 1 ELSE 0 END)
                 FROM voice_samples WHERE person_slug = 'mat'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((active, revoked), (0, 1));
    }

    #[test]
    fn match_finds_best() {
        let profiles = vec![
            VoiceProfileWithEmbedding {
                person_slug: "mat".into(),
                name: "Mat".into(),
                embedding: vec![1.0, 0.0, 0.0],
                sample_count: 1,
            },
            VoiceProfileWithEmbedding {
                person_slug: "alex".into(),
                name: "Alex".into(),
                embedding: vec![0.0, 1.0, 0.0],
                sample_count: 1,
            },
        ];
        assert_eq!(
            match_embedding(&[0.9, 0.1, 0.0], &profiles, 0.5),
            Some("Mat".into())
        );
        assert_eq!(
            match_embedding(&[0.0, 1.0, 0.0], &profiles, 0.5),
            Some("Alex".into())
        );
    }

    #[test]
    fn match_none_below_threshold() {
        let profiles = vec![VoiceProfileWithEmbedding {
            person_slug: "mat".into(),
            name: "Mat".into(),
            embedding: vec![1.0, 0.0],
            sample_count: 1,
        }];
        assert_eq!(match_embedding(&[0.0, 1.0], &profiles, 0.5), None);
    }

    #[test]
    fn slugify_basic() {
        assert_eq!(person_slug("Mat Silverstein"), "mat-silverstein");
    }

    #[test]
    fn voice_embed_solo_consistent_injected_windows_pass_quality_gate() {
        let result = aggregate_solo_embeddings(
            &[
                vec![1.0, 0.02, 0.0],
                vec![0.99, 0.04, 0.01],
                vec![0.98, 0.03, 0.02],
            ],
            "model-a",
            8.0,
            24.0,
            0.0,
        )
        .unwrap();
        assert_eq!(result.model_id, "model-a");
        assert_eq!(result.dim, 3);
        assert_eq!(result.segment_count, 3);
        assert!(result.quality.window_consistency > 0.99);
        assert!((cosine_similarity(&result.embedding, &result.embedding) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn voice_embed_solo_multimodal_injected_windows_are_rejected() {
        let error = aggregate_solo_embeddings(
            &[vec![1.0, 0.0], vec![0.0, 1.0], vec![0.7, 0.7]],
            "model-a",
            8.0,
            24.0,
            0.0,
        )
        .unwrap_err();
        assert!(matches!(error, VoiceError::LowQuality { .. }));
        assert!(error.to_string().contains("inconsistent"));
    }

    #[test]
    fn voice_embed_solo_short_speech_is_rejected_before_model_use() {
        let error =
            aggregate_solo_embeddings(&[vec![1.0, 0.0], vec![1.0, 0.0]], "model-a", 2.0, 24.0, 0.0)
                .unwrap_err();
        assert!(matches!(error, VoiceError::LowQuality { .. }));
        assert!(error.to_string().contains("at least 5s"));
    }

    #[test]
    fn voice_embed_solo_probe_accepts_short_test_clip_while_enrollment_stays_strict() {
        let windows = [vec![1.0, 0.02, 0.0], vec![0.99, 0.03, 0.01]];

        // A 4.6 s active-speech take inside a 7 s voice test passes the read-only probe gate.
        let probe_ok = aggregate_solo_embeddings_with_min_speech(
            &windows,
            "model-a",
            4.6,
            20.0,
            0.0,
            SOLO_TEST_MIN_SPEECH_SECONDS,
        )
        .expect("4.6 s active speech should pass read-only test verification");
        assert_eq!(probe_ok.speech_seconds, 4.6);

        // Enrollment still enforces the strict 5 s bar on the exact same clip.
        let enroll_err = aggregate_solo_embeddings(&windows, "model-a", 4.6, 20.0, 0.0)
            .expect_err("enrollment must keep the 5 s speech bar");
        assert!(enroll_err.to_string().contains("at least 5s"));

        // Probes below 2.5 s active speech are still rejected with a clean 2.5s message.
        let probe_err = aggregate_solo_embeddings_with_min_speech(
            &windows,
            "model-a",
            2.0,
            20.0,
            0.0,
            SOLO_TEST_MIN_SPEECH_SECONDS,
        )
        .expect_err("probe under 2.5 s must be rejected");
        assert!(probe_err.to_string().contains("at least 2.5s"));
    }

    #[test]
    fn solo_audio_quality_continuous_short_speech_does_not_inflate_noise_floor() {
        let sr = SOLO_SAMPLE_RATE as usize;
        // 7 s clip with 0.45 s of quiet room pauses (0.001) + 6.55 s of speech
        // alternating between softer syllables (0.015) and louder vowels (0.08).
        // With the old 10th-percentile noise floor (0.7 s), noise_rms landed inside
        // the softer syllables (0.015), setting speech_floor = 0.045 and dropping
        // half the spoken clip. At p5 (0.35 s), noise_rms stays at room noise.
        let mut samples = Vec::with_capacity(sr * 7);
        for i in 0..(sr * 7) {
            let t = i as f64 / sr as f64;
            let phase = i as f32 * 220.0 * std::f32::consts::TAU / SOLO_SAMPLE_RATE as f32;
            let amp = if t < 0.25 || (3.40..3.60).contains(&t) {
                0.001
            } else if ((t * 5.0) as usize).is_multiple_of(2) {
                0.015
            } else {
                0.08
            };
            samples.push(phase.sin() * amp);
        }
        let (speech_seconds, snr, _clipping, _peak_rms) = solo_audio_quality(&samples);
        assert!(
            speech_seconds >= 6.0,
            "expected >= 6.0 s detected speech on continuous 7 s clip, got {speech_seconds:.2} s"
        );
        assert!(
            snr >= SOLO_MIN_SNR_DB,
            "expected clean SNR, got {snr:.1} dB"
        );
    }

    #[test]
    fn solo_audio_quality_still_detects_steady_background_noise_at_p5() {
        let sr = SOLO_SAMPLE_RATE as usize;
        // 7 s clip with steady 0.04 fan noise and 0.06 speech (~3.5 dB SNR).
        let mut samples = Vec::with_capacity(sr * 7);
        for i in 0..(sr * 7) {
            let t = i as f64 / sr as f64;
            let phase = i as f32 * 220.0 * std::f32::consts::TAU / SOLO_SAMPLE_RATE as f32;
            let amp = if !(1.0..6.0).contains(&t) { 0.04 } else { 0.06 };
            samples.push(phase.sin() * amp);
        }
        let (_speech_seconds, snr, _clipping, _peak_rms) = solo_audio_quality(&samples);
        assert!(
            snr < SOLO_MIN_SNR_DB,
            "steady loud background noise must still fail SNR gate, got {snr:.1} dB"
        );
    }

    #[test]
    fn voice_audio_quality_rejects_silence_with_microphone_remediation() {
        let samples = vec![0.0; SOLO_SAMPLE_RATE as usize * 8];
        let (speech_seconds, snr, clipping, peak_rms) = solo_audio_quality(&samples);
        assert_eq!(speech_seconds, 0.0);
        assert_eq!(snr, 0.0);
        assert_eq!(clipping, 0.0);

        let error = ensure_usable_microphone_signal(peak_rms).unwrap_err();
        assert!(matches!(error, VoiceError::LowQuality { .. }));
        assert!(error.to_string().contains("peak level 0/100"));
        assert!(error.to_string().contains("Audio enhancements"));
    }

    #[test]
    fn voice_audio_quality_rejects_flat_noise_that_looks_like_speech() {
        let samples = vec![0.0035; SOLO_SAMPLE_RATE as usize * 8];
        let (speech_seconds, snr, _clipping, peak_rms) = solo_audio_quality(&samples);
        assert!(speech_seconds >= SOLO_MIN_SPEECH_SECONDS);
        assert!(snr >= SOLO_MIN_SNR_DB);

        let error = ensure_usable_microphone_signal(peak_rms).unwrap_err();
        assert!(error.to_string().contains("no usable signal"));
    }

    #[test]
    fn voice_audio_quality_accepts_very_low_gain_speech_signal() {
        let sample_count = SOLO_SAMPLE_RATE as usize * 7;
        let samples = (0..sample_count)
            .map(|index| {
                if index < SOLO_SAMPLE_RATE as usize {
                    0.0
                } else {
                    let phase =
                        index as f32 * 440.0 * std::f32::consts::TAU / SOLO_SAMPLE_RATE as f32;
                    phase.sin() * 0.006
                }
            })
            .collect::<Vec<_>>();
        let (speech_seconds, _snr, _clipping, peak_rms) = solo_audio_quality(&samples);
        assert!(speech_seconds >= SOLO_MIN_SPEECH_SECONDS);
        assert!(peak_rms < 0.005, "fixture must remain a low-gain signal");
        ensure_usable_microphone_signal(peak_rms).unwrap();
    }

    #[test]
    fn solo_embedding_windows_skips_silence_dominated_edge_windows() {
        let sr = SOLO_SAMPLE_RATE as usize;
        // 2.6s quiet lead + 9.0s steady speech + 2.4s quiet tail = 14.0s
        let mut samples = vec![0.0004_f32; sr * 14];
        let speech_start = (sr as f64 * 2.6) as usize;
        let speech_end = (sr as f64 * 11.6) as usize;
        for (i, sample) in samples[speech_start..speech_end].iter_mut().enumerate() {
            let phase = i as f32 * 220.0 * std::f32::consts::TAU / SOLO_SAMPLE_RATE as f32;
            *sample = phase.sin() * 0.05;
        }
        // Without the speech-fraction gate, window 0 (0.0..3.0s, only 0.4s speech = 13%)
        // would pass rms >= 0.003 and get gain-boosted 20x. With the gate, it is dropped.
        let windows = solo_embedding_windows(&samples);
        assert!(
            windows.len() >= 5 && windows.len() <= 7,
            "expected 5-7 speech-rich windows (dropping edge silence), got {}",
            windows.len()
        );
    }

    #[test]
    fn aggregate_solo_embeddings_community1_accepts_solo_spread_and_rejects_mixed_speakers() {
        let model_c1 = "pyannote_community-1_wespeaker_resnet34_v1";
        let model_cam = "wespeaker_en_voxceleb_CAM++_v0.3";

        // Realistic Community-1 solo speaker windows: pairwise cosines span 0.50..0.90, median ~0.70.
        let solo_windows = vec![
            vec![1.0, 0.0, 0.0],
            vec![0.85, 0.52, 0.0],
            vec![0.80, 0.30, 0.52],
            vec![0.88, -0.35, 0.32],
        ];
        // Community-1 accepts (min ~0.55 >= 0.40, median ~0.78 >= 0.60)
        let ok = aggregate_solo_embeddings(&solo_windows, model_c1, 8.0, 18.0, 0.0)
            .expect("community-1 should accept clean solo-speaker spread");
        assert!(ok.quality.window_consistency >= SOLO_COMMUNITY1_MEDIAN_WINDOW_CONSISTENCY);

        // Legacy v0.3 CAM++ still enforces its strict 0.70 minimum on the same spread
        let legacy_err = aggregate_solo_embeddings(&solo_windows, model_cam, 8.0, 18.0, 0.0)
            .expect_err("legacy v0.3 CAM++ must keep its 0.70 pairwise-min bar");
        assert!(matches!(legacy_err, VoiceError::LowQuality { .. }));

        // Clean v0.4 CAM++ (ORT PadFusion disabled) accepts natural solo spread
        // (min >= 0.45, median >= 0.65) while still rejecting mixed speakers.
        let model_cam_v04 = "wespeaker_en_voxceleb_CAM++_v0.4";
        let ok_cam_v04 = aggregate_solo_embeddings(&solo_windows, model_cam_v04, 8.0, 18.0, 0.0)
            .expect("v0.4 CAM++ should accept clean solo-speaker spread");
        assert!(ok_cam_v04.quality.window_consistency >= SOLO_CAM_V04_MEDIAN_WINDOW_CONSISTENCY);

        // Two-speaker contamination (orthogonal/low-cosine windows) is still rejected
        let mixed_speakers = vec![
            vec![1.0, 0.0, 0.0],
            vec![0.95, 0.31, 0.0],
            vec![0.10, 0.99, 0.0],
            vec![0.05, 0.99, 0.0],
        ];
        let mixed_err = aggregate_solo_embeddings(&mixed_speakers, model_c1, 8.0, 18.0, 0.0)
            .expect_err("community-1 must reject multi-speaker contamination");
        assert!(matches!(mixed_err, VoiceError::LowQuality { .. }));
        assert!(mixed_err.to_string().contains("inconsistent"));
        let mixed_cam_v04 =
            aggregate_solo_embeddings(&mixed_speakers, model_cam_v04, 8.0, 18.0, 0.0)
                .expect_err("v0.4 CAM++ must reject multi-speaker contamination");
        assert!(matches!(mixed_cam_v04, VoiceError::LowQuality { .. }));
    }

    #[test]
    fn voice_match_evidence_uses_only_compatible_models() {
        let profiles = vec![
            ActiveProfile {
                person_slug: "mat".into(),
                model_id: "model-a".into(),
                name: "Mat".into(),
                embedding: vec![1.0, 0.0],
                embedding_dim: 2,
                sample_count: 1,
            },
            ActiveProfile {
                person_slug: "alex".into(),
                model_id: "model-b".into(),
                name: "Alex".into(),
                embedding: vec![1.0, 0.0],
                embedding_dim: 2,
                sample_count: 1,
            },
        ];
        let evidence = match_active_profiles(&[0.99, 0.01], "model-a", &profiles, 0.65);
        assert!(evidence.accepted);
        assert_eq!(evidence.winner_slug.as_deref(), Some("mat"));
        assert!(evidence.runner_up_similarity.is_none());
    }

    #[test]
    fn voice_remove_revokes_samples_and_clears_active_profile() {
        let (conn, _tmp) = test_db();
        insert_voice_sample(
            &conn,
            &voice_sample_input("mat", "Mat", &[1.0, 0.0], "model-a", "2026-01-01T00:00:00Z"),
        )
        .unwrap();
        assert_eq!(revoke_voice_person(&conn, "mat").unwrap(), 1);
        assert!(active_profile(&conn, "mat", "model-a").unwrap().is_none());
        let revoked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM voice_samples WHERE revoked_at IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revoked, 1);
        assert!(list_profiles_for_display(&conn).unwrap().is_empty());
    }

    #[test]
    fn voice_privacy_sweep_removes_profiles_samples_cache_sidecars_and_wal() {
        let root = tempfile::TempDir::new().unwrap();
        let db = root.path().join("state/voices.db");
        let meetings = root.path().join("meetings");
        let nested = meetings.join("archive");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        let meeting = meetings.join("present.md");
        std::fs::write(&meeting, "# present").unwrap();
        let sidecar = meeting_embeddings_sidecar_path(&meeting);
        std::fs::write(&sidecar, b"{}").unwrap();
        let orphan = nested.join(".missing.embeddings");
        std::fs::write(&orphan, b"{}").unwrap();

        let conn = open_db_at(&db).unwrap();
        insert_voice_sample(
            &conn,
            &voice_sample_input("mat", "Mat", &[1.0, 0.0], "model-a", "2026-01-01T00:00:00Z"),
        )
        .unwrap();
        save_profile(&conn, "legacy", "Legacy", &[1.0, 0.0], "test", "model-a").unwrap();
        drop(conn);
        std::fs::write(sqlite_aux_path(&db, "-wal"), b"stale wal").unwrap();
        std::fs::write(sqlite_aux_path(&db, "-shm"), b"stale shm").unwrap();

        let report = delete_all_voice_data_at(&db, std::slice::from_ref(&meetings)).unwrap();
        assert_eq!(report.profiles_deleted, 1);
        assert_eq!(report.samples_deleted, 1);
        assert_eq!(report.active_profiles_deleted, 1);
        assert_eq!(report.sidecars_deleted, 2);
        assert!(!sidecar.exists());
        assert!(!orphan.exists());
        assert!(!sqlite_aux_path(&db, "-wal").exists());
        assert!(!sqlite_aux_path(&db, "-shm").exists());

        let conn = open_db_at(&db).unwrap();
        assert!(list_profiles(&conn).unwrap().is_empty());
        assert!(list_voice_enrollments(&conn).unwrap().is_empty());
    }

    #[cfg(feature = "diarize")]
    #[test]
    fn voice_embed_solo_silent_wav_fails_before_model_loading() {
        let root = tempfile::TempDir::new().unwrap();
        let wav = root.path().join("silent.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: SOLO_SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav, spec).unwrap();
        for _ in 0..SOLO_SAMPLE_RATE * 8 {
            writer.write_sample(0_i16).unwrap();
        }
        writer.finalize().unwrap();

        let error = embed_solo_clip(&wav, &Config::default()).unwrap_err();
        assert!(matches!(error, VoiceError::LowQuality { .. }));
        assert!(error.to_string().contains("no usable signal"));
    }

    #[cfg(feature = "diarize")]
    #[test]
    #[ignore = "requires the local CAM++ ONNX model; exercised manually on macOS"]
    fn voice_embed_solo_real_wav_model_integration() {
        let root = tempfile::TempDir::new().unwrap();
        let wav = root.path().join("speaker.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: SOLO_SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav, spec).unwrap();
        for index in 0..SOLO_SAMPLE_RATE * 8 {
            let sample = ((index as f32 * 0.11).sin() * 8_000.0) as i16;
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
        embed_solo_clip(&wav, &Config::default()).unwrap();
    }

    #[test]
    fn meeting_embeddings_roundtrip() {
        let dir = tempfile::TempDir::new().unwrap();
        let meeting = dir.path().join("2026-03-25-standup.md");
        std::fs::write(&meeting, "---\ntitle: test\n---\ntranscript").unwrap();

        let mut embeddings = std::collections::HashMap::new();
        embeddings.insert("SPEAKER_1".to_string(), vec![0.1f32, 0.2, 0.3]);
        embeddings.insert("SPEAKER_2".to_string(), vec![0.4f32, 0.5, 0.6]);

        save_meeting_embeddings(&meeting, &embeddings);

        let loaded = load_meeting_embeddings(&meeting).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded["SPEAKER_1"], vec![0.1f32, 0.2, 0.3]);
        assert_eq!(loaded["SPEAKER_2"], vec![0.4f32, 0.5, 0.6]);
    }

    #[test]
    fn meeting_embeddings_missing_returns_none() {
        let dir = tempfile::TempDir::new().unwrap();
        let meeting = dir.path().join("nonexistent.md");
        assert!(load_meeting_embeddings(&meeting).is_none());
    }

    #[test]
    fn sidecar_path_is_hidden_file() {
        let p = meeting_embeddings_sidecar_path(std::path::Path::new(
            "/tmp/meetings/2026-03-25-standup.md",
        ));
        assert_eq!(
            p.file_name().unwrap().to_str().unwrap(),
            ".2026-03-25-standup.embeddings"
        );
    }

    #[test]
    fn meeting_embeddings_v2_roundtrip_and_confirmed_learning() {
        let dir = tempfile::TempDir::new().unwrap();
        let meeting = dir.path().join("2026-12-07-sync.md");
        std::fs::write(&meeting, "---\ntitle: sync\n---\ntranscript").unwrap();

        let mut embeddings = std::collections::HashMap::new();
        embeddings.insert("SPEAKER_1".to_string(), vec![0.25f32; 256]);
        save_meeting_embeddings_for_model(
            &meeting,
            "pyannote_community-1_wespeaker_resnet34_v1",
            &embeddings,
        );

        let sidecar = load_meeting_embeddings_sidecar(&meeting).unwrap();
        assert_eq!(sidecar.version, 2);
        assert_eq!(
            sidecar.model_id.as_deref(),
            Some("pyannote_community-1_wespeaker_resnet34_v1")
        );

        let mut cfg = Config::default();
        cfg.diarization.model = crate::diarize::DIARIZATION_MODEL_COMMUNITY_1.into();
        assert_eq!(
            learnable_speakers_for_meeting(&meeting, &cfg),
            vec!["SPEAKER_1".to_string()]
        );

        let (conn, _db_tmp) = test_db();
        let enrolled = enroll_confirmed_speaker_from_meeting(
            &conn,
            &cfg,
            &meeting,
            "SPEAKER_1",
            "Alex Rivera",
        )
        .unwrap();
        assert_eq!(enrolled.person_slug, "alex-rivera");
        assert_eq!(
            enrolled.model_id,
            "pyannote_community-1_wespeaker_resnet34_v1"
        );
        assert_eq!(enrolled.sample_count, 1);

        let profiles =
            list_active_profiles(&conn, "pyannote_community-1_wespeaker_resnet34_v1").unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "Alex Rivera");
    }

    #[test]
    fn confirmed_learning_rejects_v1_model_dim_mismatch_and_placeholders() {
        let dir = tempfile::TempDir::new().unwrap();
        let meeting = dir.path().join("2026-12-07-legacy.md");
        std::fs::write(&meeting, "---\ntitle: legacy\n---\ntranscript").unwrap();

        // Write a legacy v1 512-dim CAM++ sidecar
        let mut embeddings = std::collections::HashMap::new();
        embeddings.insert("SPEAKER_1".to_string(), vec![0.1f32; 512]);
        save_meeting_embeddings(&meeting, &embeddings);

        let (conn, _db_tmp) = test_db();

        // Switching config to Community-1 (256-d) must refuse mixing a 512-d v1 sidecar
        let mut community_cfg = Config::default();
        community_cfg.diarization.model = crate::diarize::DIARIZATION_MODEL_COMMUNITY_1.into();
        assert!(learnable_speakers_for_meeting(&meeting, &community_cfg).is_empty());
        assert!(enroll_confirmed_speaker_from_meeting(
            &conn,
            &community_cfg,
            &meeting,
            "SPEAKER_1",
            "Alex Rivera",
        )
        .is_err());

        // On legacy CAM++ v0.4, unversioned 512-d v1 sidecars must ALSO be refused
        // so pre-v0.4 ORT-corrupted embeddings can never be promoted into v0.4.
        let legacy_cfg = Config::default();
        assert!(learnable_speakers_for_meeting(&meeting, &legacy_cfg).is_empty());
        assert!(enroll_confirmed_speaker_from_meeting(
            &conn,
            &legacy_cfg,
            &meeting,
            "SPEAKER_1",
            "Alex Rivera",
        )
        .is_err());

        // Explicit v0.3 versioned sidecars are also rejected under active v0.4.
        let mut v03_map = std::collections::HashMap::new();
        v03_map.insert("SPEAKER_1".to_string(), vec![0.1f32; 512]);
        save_meeting_embeddings_for_model(&meeting, "wespeaker_en_voxceleb_CAM++_v0.3", &v03_map);
        assert!(learnable_speakers_for_meeting(&meeting, &legacy_cfg).is_empty());

        // Explicit v0.4 versioned sidecars are learnable, while placeholder names stay rejected.
        save_meeting_embeddings_for_model(&meeting, "wespeaker_en_voxceleb_CAM++_v0.4", &v03_map);
        assert_eq!(
            learnable_speakers_for_meeting(&meeting, &legacy_cfg),
            vec!["SPEAKER_1".to_string()]
        );
        assert!(enroll_confirmed_speaker_from_meeting(
            &conn,
            &legacy_cfg,
            &meeting,
            "SPEAKER_1",
            "SPEAKER_1",
        )
        .is_err());
    }

    #[test]
    fn save_profile_blended_replaces_instead_of_averaging_across_model_versions() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_db_at(&dir.path().join("voices.db")).unwrap();

        let old_v03 = vec![1.0f32, 0.0, 0.0, 0.0];
        save_profile(
            &conn,
            "mat",
            "Mat",
            &old_v03,
            "enroll",
            "wespeaker_en_voxceleb_CAM++_v0.3",
        )
        .unwrap();
        save_profile_blended(
            &conn,
            "mat",
            "Mat",
            &old_v03,
            "enroll",
            "wespeaker_en_voxceleb_CAM++_v0.3",
        )
        .unwrap();
        let before = load_profile_with_embedding(&conn, "mat").unwrap().unwrap();
        assert_eq!(before.sample_count, 2);

        // Re-enrolling under v0.4 must NOT blend with the corrupted v0.3 vector
        // and must reset sample_count to 1.
        let new_v04 = vec![0.0f32, 1.0, 0.0, 0.0];
        save_profile_blended(
            &conn,
            "mat",
            "Mat",
            &new_v04,
            "enroll",
            "wespeaker_en_voxceleb_CAM++_v0.4",
        )
        .unwrap();
        let (after, after_model) = load_profile_with_embedding_and_model(&conn, "mat")
            .unwrap()
            .unwrap();
        assert_eq!(after_model, "wespeaker_en_voxceleb_CAM++_v0.4");
        assert_eq!(after.sample_count, 1);
        assert_eq!(after.embedding, new_v04);
    }

    #[test]
    fn aggregate_solo_embeddings_uses_true_median_for_even_pair_counts() {
        // 4 windows -> 6 pairwise cosines:
        // (0,1)=0.740, (0,2)=0.500, (0,3)=0.570, (1,2)=0.952, (1,3)=0.664, (2,3)=0.597
        // Sorted: [0.500, 0.570, 0.597, 0.664, 0.740, 0.952]
        // min=0.500 >= 0.45 and upper-middle [3]=0.664 >= 0.65,
        // while true median = (0.597 + 0.664) / 2 = 0.6305 < 0.65 -> must reject.
        let boundary_windows = vec![
            vec![1.0, 0.0, 0.0],
            vec![0.74, 0.6726, 0.0],
            vec![0.50, 0.8660, 0.0],
            vec![0.57, 0.36, 0.7386],
        ];
        let err = aggregate_solo_embeddings(
            &boundary_windows,
            "wespeaker_en_voxceleb_CAM++_v0.4",
            8.0,
            18.0,
            0.0,
        )
        .expect_err("even pair count with true median 0.6305 must be rejected under 0.65 gate");
        assert!(matches!(err, VoiceError::LowQuality { .. }));
    }

    fn make_active_profile(slug: &str, name: &str, model_id: &str, emb: &[f32]) -> ActiveProfile {
        ActiveProfile {
            person_slug: slug.to_string(),
            name: name.to_string(),
            model_id: model_id.to_string(),
            embedding: emb.to_vec(),
            embedding_dim: emb.len(),
            sample_count: 1,
        }
    }

    #[test]
    fn live_utterance_window_rejects_short_and_silent_clips_and_bounds_long_clips() {
        // Short utterance (< 1.5 s) stays anonymous.
        let short = vec![0.1f32; LIVE_SPEAKER_MIN_SAMPLES - 1];
        assert!(prepare_live_utterance_window(&short).is_none());

        // Silent utterance stays anonymous.
        let silent = vec![0.0001f32; LIVE_SPEAKER_MIN_SAMPLES + 100];
        assert!(prepare_live_utterance_window(&silent).is_none());

        // Non-finite audio stays anonymous.
        let mut bad = vec![0.1f32; LIVE_SPEAKER_MIN_SAMPLES];
        bad[10] = f32::NAN;
        assert!(prepare_live_utterance_window(&bad).is_none());

        // Valid 2s clip is RMS-normalized cleanly.
        let good = vec![0.05f32; 32_000];
        let win = prepare_live_utterance_window(&good).unwrap();
        assert_eq!(win.len(), 32_000);

        // Long 15s clip is bounded to LIVE_SPEAKER_MAX_SAMPLES (10s).
        let long = vec![0.05f32; 240_000];
        let bounded = prepare_live_utterance_window(&long).unwrap();
        assert_eq!(bounded.len(), LIVE_SPEAKER_MAX_SAMPLES);
    }

    #[test]
    fn live_speaker_matching_accepts_clear_unique_winner_and_abstains_on_ambiguity() {
        let profiles = vec![
            make_active_profile("mat", "Mat", "wespeaker-resnet34-lm", &[1.0, 0.0, 0.0]),
            make_active_profile("sarah", "Sarah", "wespeaker-resnet34-lm", &[0.0, 1.0, 0.0]),
        ];

        // Clear match to Mat (sim ~ 0.98, runner-up ~ 0.10, margin ~ 0.88).
        assert_eq!(
            match_live_utterance_embedding(
                &[0.98, 0.10, 0.17],
                "wespeaker-resnet34-lm",
                &profiles,
                0.72
            )
            .as_deref(),
            Some("Mat")
        );

        // Below threshold -> abstains.
        assert!(match_live_utterance_embedding(
            &[0.50, 0.0, 0.866],
            "wespeaker-resnet34-lm",
            &profiles,
            0.72
        )
        .is_none());

        // Both profiles clear threshold -> abstains (not unique winner).
        let close_profiles = vec![
            make_active_profile("mat", "Mat", "wespeaker-resnet34-lm", &[0.9, 0.4359, 0.0]),
            make_active_profile(
                "alex",
                "Alex",
                "wespeaker-resnet34-lm",
                &[0.85, 0.5268, 0.0],
            ),
        ];
        assert!(match_live_utterance_embedding(
            &[0.92, 0.3919, 0.0],
            "wespeaker-resnet34-lm",
            &close_profiles,
            0.72
        )
        .is_none());

        // Narrow margin (< 0.08) even when only one clears threshold -> abstains.
        let narrow_profiles = vec![
            make_active_profile("mat", "Mat", "wespeaker-resnet34-lm", &[1.0, 0.0, 0.0]),
            make_active_profile("alex", "Alex", "wespeaker-resnet34-lm", &[0.70, 0.714, 0.0]),
        ];
        // Probe [0.75, 0.25, 0.61]: sim(mat) = 0.75 (>= 0.72), sim(alex) = 0.75*0.70 + 0.25*0.714 = 0.7035 (< 0.72), margin = 0.0465 (< 0.08) -> must abstain!
        assert!(match_live_utterance_embedding(
            &[0.75, 0.25, 0.61],
            "wespeaker-resnet34-lm",
            &narrow_profiles,
            0.72
        )
        .is_none());

        // Model mismatch or NaN -> abstains.
        assert!(
            match_live_utterance_embedding(&[1.0, 0.0, 0.0], "other-model", &profiles, 0.72)
                .is_none()
        );
        assert!(match_live_utterance_embedding(
            &[f32::NAN, 0.0, 0.0],
            "wespeaker-resnet34-lm",
            &profiles,
            0.72
        )
        .is_none());
    }

    #[test]
    fn live_utterance_windows_enforce_multi_window_homogeneity() {
        // Short audible utterance (3s) -> 1 window.
        let short_audio: Vec<f32> = (0..48_000).map(|i| (i as f32 * 0.02).sin() * 0.1).collect();
        let short_wins = prepare_live_utterance_windows(&short_audio).unwrap();
        assert_eq!(short_wins.len(), 1);

        // Long audible utterance (12s) -> overlapping 5s windows covering every second (0..5, 2.5..7.5, 5..10, 7..12).
        let long_audio: Vec<f32> = (0..192_000)
            .map(|i| (i as f32 * 0.02).sin() * 0.1)
            .collect();
        let long_wins = prepare_live_utterance_windows(&long_audio).unwrap();
        assert_eq!(long_wins.len(), 4);

        // Utterance longer than full-coverage budget (>12.5s) abstains cleanly rather than leaving unchecked gaps.
        let too_long: Vec<f32> = (0..240_000)
            .map(|i| (i as f32 * 0.02).sin() * 0.1)
            .collect();
        assert!(prepare_live_utterance_windows(&too_long).is_none());

        // Unanimous agreement compares stable person_slug (two distinct profiles sharing a display name still disagree!).
        let same_name_profiles = vec![
            make_active_profile("alex-1", "Alex", "wespeaker-resnet34-lm", &[1.0, 0.0, 0.0]),
            make_active_profile("alex-2", "Alex", "wespeaker-resnet34-lm", &[0.0, 1.0, 0.0]),
        ];
        assert!(match_live_utterance_embeddings_unanimous(
            &[vec![0.98, 0.05, 0.0], vec![0.05, 0.98, 0.0]],
            "wespeaker-resnet34-lm",
            &same_name_profiles,
            0.72
        )
        .is_none());

        // Unanimous agreement labels the speaker; disagreement across windows abstains!
        let profiles = vec![
            make_active_profile("alice", "Alice", "wespeaker-resnet34-lm", &[1.0, 0.0, 0.0]),
            make_active_profile("bob", "Bob", "wespeaker-resnet34-lm", &[0.0, 1.0, 0.0]),
        ];
        assert_eq!(
            match_live_utterance_embeddings_unanimous(
                &[vec![0.98, 0.05, 0.0], vec![0.96, 0.08, 0.0]],
                "wespeaker-resnet34-lm",
                &profiles,
                0.72
            ),
            Some("Alice".to_string())
        );
        // Alice starts, Bob finishes -> MUST abstain instead of labeling Bob's words as Alice!
        assert!(match_live_utterance_embeddings_unanimous(
            &[vec![0.98, 0.05, 0.0], vec![0.05, 0.98, 0.0]],
            "wespeaker-resnet34-lm",
            &profiles,
            0.72
        )
        .is_none());
    }

    #[test]
    fn active_profiles_fingerprint_changes_on_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("voices.db");
        let conn = open_db_at(&db_path).unwrap();
        let fp_empty = active_profiles_fingerprint(&conn, "community-1-resnet34").unwrap();
        assert!(fp_empty.is_empty());

        insert_voice_sample(
            &conn,
            &voice_sample_input(
                "alice",
                "Alice",
                &[1.0, 0.0, 0.0],
                "community-1-resnet34",
                "2026-12-10T10:00:00Z",
            ),
        )
        .unwrap();
        let fp_enrolled = active_profiles_fingerprint(&conn, "community-1-resnet34").unwrap();
        assert!(fp_enrolled.contains("alice:"));
        assert_ne!(fp_enrolled, fp_empty);

        revoke_voice_person(&conn, "alice").unwrap();
        let fp_revoked = active_profiles_fingerprint(&conn, "community-1-resnet34").unwrap();
        assert!(fp_revoked.is_empty());
        assert_ne!(fp_revoked, fp_enrolled);
    }
}
