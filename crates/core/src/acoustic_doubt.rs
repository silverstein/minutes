//! Acoustic Doubt detection + surgical `minutes clip` audio grounding (Bet 2).
//!
//! Keeps transcription 98% free and local while surfacing the ~2% of moments
//! where local ASR or diarization is acoustically uncertain **and** the spoken
//! words carry high stakes (proper names, numbers/money, negations, decisions,
//! or commitments).
//!
//! Each [`DoubtSpan`] carries a surgical padded [`ClipRange`] (typically 3–8 s)
//! and an exact `minutes clip` command—or an already-sliced WAV path when
//! `--cut` is requested—so a human can listen in one click or an external
//! frontier harness can send *only* the doubted slices to an audio/omni model.
//!
//! Privacy invariant: target resolution delegates to [`crate::clip::resolve_source_in`],
//! so restricted meetings (`capture: none`, `sensitivity: restricted`, or files
//! under `~/.minutes/restricted/`) fail closed before a single audio sample or
//! transcript line is read.

use crate::clip::{self, ClipError, ClipRange};
use crate::config::Config;
use crate::diarize::DiarizationResult;
use crate::markdown::split_frontmatter;
use crate::transcribe::{SegmentAcousticConfidence, TranscribeResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Padding (ms) added before and after a doubted span when building its
/// surgical verification clip.
pub const DEFAULT_CLIP_PADDING_MS: u64 = 1_500;
/// Minimum surgical clip duration (ms) when audio length permits.
pub const DEFAULT_MIN_CLIP_MS: u64 = 3_000;
/// Maximum surgical clip duration (ms) so long segments still yield focused
/// 4–8 s verification slices rather than whole-minute exports.
pub const DEFAULT_MAX_CLIP_MS: u64 = 8_000;
/// Default cap on returned doubted spans per meeting/recording.
pub const DEFAULT_MAX_SPANS: usize = 8;
/// Token probability threshold below which a word is considered acoustically
/// doubted (calibrated on real Whisper output).
const LOW_WORD_PROB_THRESHOLD: f32 = 0.52;
/// Severe standalone token probability threshold (flagged even without a
/// detected high-stakes keyword).
const SEVERE_WORD_PROB_THRESHOLD: f32 = 0.38;
/// Minimum overlap duration (seconds) a second diarized speaker must have with
/// an ASR segment before counting as genuine crosstalk rather than boundary graze.
const MIN_OVERLAP_SECOND_SPEAKER_SECS: f64 = 0.25;
/// Borderline Whisper `no_speech_probability` range (`0.35..=0.80`).
const BORDERLINE_NO_SPEECH_THRESHOLD: f32 = 0.35;
const SEVERE_NO_SPEECH_THRESHOLD: f32 = 0.55;
/// Local RMS drop (dB below meeting median speech RMS) considered low-SNR / mumbled.
const LOW_SNR_DROP_DB_THRESHOLD: f32 = 8.0;
const SEVERE_SNR_DROP_DB_THRESHOLD: f32 = 14.0;
/// Fraction of samples at full-scale clipping (`|x| >= 0.99`) considered distortion.
const CLIPPED_SAMPLE_RATIO_THRESHOLD: f32 = 0.005;
/// Bin size (ms) for streaming WAV acoustic profiling.
const WAV_PROFILE_BIN_MS: u64 = 250;
/// Floor (dBFS) above which a 250 ms bin counts as active speech when computing
/// the meeting's median speech loudness.
const ACTIVE_SPEECH_FLOOR_DBFS: f32 = -45.0;
/// Cap on inferred line duration (ms) when estimating segment end from the next
/// timestamped line in a saved meeting Markdown file.
const MAX_INFERRED_LINE_MS: u64 = 15_000;
/// Default duration (ms) for the final line in a saved transcript when no audio
/// duration is known.
const DEFAULT_TAIL_LINE_MS: u64 = 5_000;

/// Options controlling acoustic doubt analysis and optional surgical clipping.
#[derive(Debug, Clone)]
pub struct DoubtOptions {
    /// Maximum number of top-ranked doubted spans to include.
    pub max_spans: usize,
    /// When `false` (default), require either a high-stakes signal paired with
    /// an acoustic/overlap signal, or a severe standalone acoustic failure.
    /// When `true`, emit every acoustically doubted span.
    pub all_acoustic: bool,
    /// When `true` and WAV audio is available, cut each doubted span's surgical
    /// WAV clip atomically via `minutes_core::clip`.
    pub cut_clips: bool,
    /// Optional output directory for cut clips (`--out` when `--cut` is used).
    pub out_dir: Option<PathBuf>,
    /// Padding added around each doubted span when forming its clip window.
    pub clip_padding_ms: u64,
    /// Maximum surgical clip length in ms.
    pub max_clip_ms: u64,
}

impl Default for DoubtOptions {
    fn default() -> Self {
        Self {
            max_spans: DEFAULT_MAX_SPANS,
            all_acoustic: false,
            cut_clips: false,
            out_dir: None,
            clip_padding_ms: DEFAULT_CLIP_PADDING_MS,
            max_clip_ms: DEFAULT_MAX_CLIP_MS,
        }
    }
}

/// High-stakes content categories where an ASR error causes outsized harm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StakesKind {
    ProperName,
    NumberOrMoney,
    Negation,
    CommitmentOrDecision,
}

/// Specific acoustic or diarization uncertainty evidence on a span.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DoubtReason {
    LowTokenConfidence {
        min_prob: f32,
        low_words: Vec<String>,
    },
    HighNoSpeechProb {
        no_speech_prob: f32,
    },
    LowLocalSnr {
        rms_dbfs: f32,
        median_dbfs: f32,
        drop_db: f32,
    },
    AudioClipping {
        clipped_ratio: f32,
    },
    SpeakerOverlap {
        speakers: Vec<String>,
    },
    ExplicitUncertainty {
        markers: Vec<String>,
    },
}

/// One ranked, verifiable doubted span with its surgical `minutes clip` window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DoubtSpan {
    /// Deterministic rank identifier (`doubt-01`, `doubt-02`, ...).
    pub id: String,
    /// Utterance/span start in milliseconds from recording start.
    pub start_ms: u64,
    /// Utterance/span end in milliseconds from recording start.
    pub end_ms: u64,
    /// Surgical padded verification window `[start_ms, end_ms)`.
    pub clip_range: ClipRange,
    /// Human/CLI-ready range string (`MM:SS-MM:SS` or `HH:MM:SS-HH:MM:SS`).
    pub clip_range_str: String,
    /// Exact runnable command to cut this surgical clip.
    pub clip_command: String,
    /// Optional path to the cut WAV slice when `--cut` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipped_wav: Option<PathBuf>,
    /// Speaker label on the span, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    /// Transcript text for this span.
    pub text: String,
    /// High-stakes or low-confidence tokens inside this span worth verifying.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suspect_terms: Vec<String>,
    /// High-stakes categories present in this span.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stakes: Vec<StakesKind>,
    /// Acoustic/diarization doubt reasons explaining why this span was flagged.
    pub reasons: Vec<DoubtReason>,
    /// Normalized priority score in `0.0..=1.0` (higher = verify first).
    pub score: f32,
}

/// Complete acoustic doubt report for a recording or saved meeting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DoubtReport {
    /// Target slug, meeting path, or WAV path analyzed.
    pub target: String,
    /// Saved meeting Markdown path, when analyzed from a meeting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meeting: Option<PathBuf>,
    /// Retained WAV path, when present on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_path: Option<PathBuf>,
    /// Whether raw WAV audio is available for acoustic SNR profiling and clipping.
    pub audio_available: bool,
    /// Expected WAV path when retained audio was pruned or removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_audio_path: Option<PathBuf>,
    /// Total audio duration in milliseconds, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_duration_ms: Option<u64>,
    /// Total transcript segments/lines scanned.
    pub total_segments_scanned: usize,
    /// Total doubted spans found before applying `max_spans`.
    pub total_doubted_found: usize,
    /// Estimated fraction (%) of total audio covered by the returned surgical clips.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_clip_ratio_pct: Option<f32>,
    /// Set when no transcript segments were analyzed. An empty `spans` is then
    /// not an all-clear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_analyzed: Option<String>,
    /// Top-ranked doubted spans (at most `options.max_spans`).
    pub spans: Vec<DoubtSpan>,
}

/// Per-segment input normalized across live `TranscribeResult` and saved meeting Markdown.
#[derive(Debug, Clone)]
struct CandidateSpan {
    start_ms: u64,
    end_ms: u64,
    focus_ms: Option<u64>,
    speaker: Option<String>,
    text: String,
    confidence: Option<SegmentAcousticConfidence>,
    overlap_speakers: Vec<String>,
}

/// Streaming 250 ms bin acoustic energy + clipping profile of a WAV file.
#[derive(Debug, Clone)]
pub struct WavAcousticProfile {
    pub duration_ms: u64,
    pub median_speech_dbfs: Option<f32>,
    bins: Vec<WavBin>,
}

#[derive(Debug, Clone, Copy)]
struct WavBin {
    rms_dbfs: f32,
    clipped_ratio: f32,
}

#[derive(Debug, Clone, Copy)]
struct IntervalAcousticMetrics {
    rms_dbfs: f32,
    median_dbfs: f32,
    drop_db: f32,
    clipped_ratio: f32,
}

impl WavAcousticProfile {
    /// Scan a WAV file in bounded streaming chunks without loading the whole
    /// recording into RAM.
    pub fn scan(wav_path: &Path) -> Result<Self, ClipError> {
        let mut reader = hound::WavReader::open(wav_path).map_err(|e| ClipError::Wav {
            path: wav_path.to_path_buf(),
            message: e.to_string(),
        })?;
        let spec = reader.spec();
        if spec.sample_rate == 0 || spec.channels == 0 {
            return Err(ClipError::Wav {
                path: wav_path.to_path_buf(),
                message: "invalid WAV header (zero sample rate or channel count)".into(),
            });
        }
        let channels = usize::from(spec.channels);
        let frames_per_bin =
            ((u64::from(spec.sample_rate) * WAV_PROFILE_BIN_MS) / 1000).max(1) as usize;
        let samples_per_bin = frames_per_bin.saturating_mul(channels);

        let mut bins = Vec::new();
        let mut total_samples: u64 = 0;
        let mut sum_sq = 0.0f64;
        let mut clipped = 0usize;
        let mut count = 0usize;

        let mut push_sample = |s: f32| {
            let v = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            sum_sq += f64::from(v) * f64::from(v);
            if v.abs() >= 0.99 {
                clipped += 1;
            }
            count += 1;
            total_samples += 1;
            if count >= samples_per_bin {
                bins.push(finish_bin(sum_sq, clipped, count));
                sum_sq = 0.0;
                clipped = 0;
                count = 0;
            }
        };

        match spec.sample_format {
            hound::SampleFormat::Float => {
                for sample in reader.samples::<f32>() {
                    let s = sample.map_err(|e| ClipError::Wav {
                        path: wav_path.to_path_buf(),
                        message: e.to_string(),
                    })?;
                    push_sample(s);
                }
            }
            hound::SampleFormat::Int => {
                let scale = match spec.bits_per_sample {
                    1..=31 => ((1i64 << (spec.bits_per_sample - 1)) as f32).max(1.0),
                    32 => i32::MAX as f32,
                    other => {
                        return Err(ClipError::Wav {
                            path: wav_path.to_path_buf(),
                            message: format!("unsupported integer bit depth: {other}"),
                        })
                    }
                };
                for sample in reader.samples::<i32>() {
                    let s = sample.map_err(|e| ClipError::Wav {
                        path: wav_path.to_path_buf(),
                        message: e.to_string(),
                    })?;
                    push_sample(s as f32 / scale);
                }
            }
        }
        if count > 0 {
            bins.push(finish_bin(sum_sq, clipped, count));
        }

        let total_frames = total_samples / channels as u64;
        let duration_ms = total_frames
            .saturating_mul(1000)
            .checked_div(u64::from(spec.sample_rate))
            .unwrap_or(0);

        let mut active_dbs: Vec<f32> = bins
            .iter()
            .map(|b| b.rms_dbfs)
            .filter(|&db| db.is_finite() && db > ACTIVE_SPEECH_FLOOR_DBFS)
            .collect();
        active_dbs.sort_by(|a, b| a.total_cmp(b));
        let median_speech_dbfs = if active_dbs.len() >= 4 {
            Some(active_dbs[active_dbs.len() / 2])
        } else {
            None
        };

        Ok(Self {
            duration_ms,
            median_speech_dbfs,
            bins,
        })
    }

    fn interval_metrics(&self, start_ms: u64, end_ms: u64) -> Option<IntervalAcousticMetrics> {
        let median_dbfs = self.median_speech_dbfs?;
        if self.bins.is_empty() || end_ms <= start_ms {
            return None;
        }
        let first = (start_ms / WAV_PROFILE_BIN_MS) as usize;
        let last = end_ms.div_ceil(WAV_PROFILE_BIN_MS) as usize;
        let first = first.min(self.bins.len().saturating_sub(1));
        let last = last.clamp(first + 1, self.bins.len());
        let slice = &self.bins[first..last];
        if slice.is_empty() {
            return None;
        }
        // Use the 75th-percentile bin RMS inside the line so intra-line pauses
        // don't falsely look like quiet speech.
        let mut dbs: Vec<f32> = slice.iter().map(|b| b.rms_dbfs).collect();
        dbs.sort_by(|a, b| a.total_cmp(b));
        let p75_idx = (dbs.len().saturating_mul(3) / 4).min(dbs.len() - 1);
        let rms_dbfs = dbs[p75_idx];
        let clipped_ratio = slice.iter().map(|b| b.clipped_ratio).fold(0.0f32, f32::max);
        let drop_db = (median_dbfs - rms_dbfs).max(0.0);
        Some(IntervalAcousticMetrics {
            rms_dbfs,
            median_dbfs,
            drop_db,
            clipped_ratio,
        })
    }
}

fn finish_bin(sum_sq: f64, clipped: usize, count: usize) -> WavBin {
    let rms = (sum_sq / count.max(1) as f64).sqrt();
    let rms_dbfs = if rms <= 1e-6 {
        -120.0
    } else {
        (20.0 * rms.log10()) as f32
    };
    WavBin {
        rms_dbfs,
        clipped_ratio: clipped as f32 / count.max(1) as f32,
    }
}

/// Analyze an in-memory [`TranscribeResult`] (for example from `minutes transcribe --doubt`),
/// combining Whisper token probabilities, `no_speech_prob`, optional diarization
/// speaker overlaps, and optional WAV acoustic SNR profiling.
pub fn analyze_transcribe_result(
    target_label: &str,
    result: &TranscribeResult,
    diarization: Option<&DiarizationResult>,
    wav_path: Option<&Path>,
    options: &DoubtOptions,
) -> DoubtReport {
    let profile = wav_path.and_then(|p| WavAcousticProfile::scan(p).ok());
    let audio_duration_ms = profile.as_ref().map(|p| p.duration_ms).or_else(|| {
        (result.stats.audio_duration_secs > 0.0)
            .then_some((result.stats.audio_duration_secs * 1000.0).round() as u64)
    });

    let mut candidates = Vec::with_capacity(result.segments.len());
    for (idx, seg) in result.segments.iter().enumerate() {
        let start_ms = (seg.start.max(0.0) * 1000.0).round() as u64;
        let end_ms = ((seg.end.max(seg.start) * 1000.0).round() as u64).max(start_ms + 200);
        let confidence = result.acoustic_confidence.get(idx).cloned();

        // Anchor surgical clip around the first low-confidence word if we have word timings.
        let focus_ms = confidence.as_ref().and_then(|conf| {
            let first_low = conf.low_confidence_words.first()?.0.to_ascii_lowercase();
            seg.words
                .iter()
                .find(|w| w.text.to_ascii_lowercase() == first_low)
                .map(|w| (((w.start + w.end) * 0.5).max(0.0) * 1000.0).round() as u64)
        });

        let (speaker, overlap_speakers) = diarization
            .map(|dr| diarization_speakers_for_interval(seg.start, seg.end, dr))
            .unwrap_or((None, Vec::new()));

        candidates.push(CandidateSpan {
            start_ms,
            end_ms,
            focus_ms,
            speaker,
            text: seg.text.clone(),
            confidence,
            overlap_speakers,
        });
    }

    build_report(
        target_label,
        None,
        wav_path.map(Path::to_path_buf),
        wav_path.is_some(),
        None,
        audio_duration_ms,
        &candidates,
        profile.as_ref(),
        options,
    )
}

/// Analyze a saved meeting (slug or `.md` path) or local WAV file for high-stakes
/// acoustic doubts, reusing [`crate::clip::resolve_source_in`] so restricted
/// meetings always fail closed.
pub fn analyze_target(
    target: &str,
    config: &Config,
    options: &DoubtOptions,
) -> Result<DoubtReport, ClipError> {
    analyze_target_in(
        target,
        config,
        &Config::minutes_dir().join("restricted"),
        options,
    )
}

/// [`analyze_target`] with an explicit restricted directory (for unit tests).
pub fn analyze_target_in(
    target: &str,
    config: &Config,
    restricted_dir: &Path,
    options: &DoubtOptions,
) -> Result<DoubtReport, ClipError> {
    let (meeting_path, audio_path, missing_audio_path) =
        match clip::resolve_source_in(target, config, restricted_dir) {
            Ok(source) => (source.meeting, Some(source.audio), None),
            Err(ClipError::MissingAudio { meeting, expected }) => {
                // `resolve_source_in` already verified the meeting is unrestricted
                // before returning MissingAudio.
                (Some(meeting), None, Some(expected))
            }
            Err(other) => return Err(other),
        };

    let profile = match audio_path.as_deref() {
        Some(wav) => Some(WavAcousticProfile::scan(wav)?),
        None => None,
    };
    let audio_duration_ms = profile.as_ref().map(|p| p.duration_ms);

    let candidates = if let Some(meeting) = meeting_path.as_deref() {
        let content = fs::read_to_string(meeting).map_err(|source| ClipError::Io {
            path: meeting.to_path_buf(),
            source,
        })?;
        parse_meeting_transcript_candidates(&content, audio_duration_ms)
    } else {
        Vec::new()
    };

    let mut report = build_report(
        target,
        meeting_path,
        audio_path.clone(),
        audio_path.is_some(),
        missing_audio_path,
        audio_duration_ms,
        &candidates,
        profile.as_ref(),
        options,
    );

    if let Some(note) = report.not_analyzed.as_mut() {
        note.push_str(if report.meeting.is_some() {
            " This meeting file has no timestamped transcript lines."
        } else {
            " A bare audio file has no transcript. Give a saved meeting instead, or run \
             `minutes transcribe <file> --doubt`."
        });
    }

    if options.cut_clips {
        if audio_path.is_none() {
            if let (Some(meeting), Some(expected)) =
                (report.meeting.clone(), report.missing_audio_path.clone())
            {
                return Err(ClipError::MissingAudio { meeting, expected });
            }
        }
        if let Some(out_dir) = options.out_dir.as_deref() {
            fs::create_dir_all(out_dir).map_err(|source| ClipError::Io {
                path: out_dir.to_path_buf(),
                source,
            })?;
        }
        let stem = report
            .meeting
            .as_deref()
            .or(report.audio_path.as_deref())
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("clip");
        let clip_target = report
            .audio_path
            .as_deref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| target.to_string());
        for span in &mut report.spans {
            let explicit_out = options
                .out_dir
                .as_deref()
                .map(|dir| dir.join(format!("{stem}-{}.wav", span.id)));
            let cut = clip::clip(
                &clip_target,
                span.clip_range,
                explicit_out.as_deref(),
                config,
            )?;
            span.clipped_wav = Some(cut.output);
        }
    }

    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn build_report(
    target_label: &str,
    meeting: Option<PathBuf>,
    audio_path: Option<PathBuf>,
    audio_available: bool,
    missing_audio_path: Option<PathBuf>,
    audio_duration_ms: Option<u64>,
    candidates: &[CandidateSpan],
    profile: Option<&WavAcousticProfile>,
    options: &DoubtOptions,
) -> DoubtReport {
    let mut scored: Vec<DoubtSpan> = Vec::new();

    for cand in candidates {
        let trimmed = cand.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (stakes, mut suspect_terms) = detect_high_stakes(trimmed);
        let mut reasons: Vec<DoubtReason> = Vec::new();
        let mut severity = 0.0f32;
        let mut severe_standalone = false;

        if let Some(conf) = &cand.confidence {
            let filtered_low: Vec<(String, f32)> = conf
                .low_confidence_words
                .iter()
                .filter(|(w, p)| {
                    *p < LOW_WORD_PROB_THRESHOLD && (*p < 0.30 || !is_low_signal_stopword(w))
                })
                .cloned()
                .collect();
            if let Some(min_prob) = filtered_low.iter().map(|(_, p)| *p).reduce(f32::min) {
                let low_words: Vec<String> = filtered_low.iter().map(|(w, _)| w.clone()).collect();
                for w in &low_words {
                    push_unique(&mut suspect_terms, w);
                }
                severity += ((LOW_WORD_PROB_THRESHOLD - min_prob) / LOW_WORD_PROB_THRESHOLD)
                    .clamp(0.18, 0.55);
                if min_prob < SEVERE_WORD_PROB_THRESHOLD {
                    severe_standalone = true;
                }
                reasons.push(DoubtReason::LowTokenConfidence {
                    min_prob: round2(min_prob),
                    low_words,
                });
            }
            if let Some(nsp) = conf.no_speech_prob {
                if nsp >= BORDERLINE_NO_SPEECH_THRESHOLD {
                    severity += ((nsp - BORDERLINE_NO_SPEECH_THRESHOLD) / 0.45).clamp(0.12, 0.35);
                    if nsp >= SEVERE_NO_SPEECH_THRESHOLD {
                        severe_standalone = true;
                    }
                    reasons.push(DoubtReason::HighNoSpeechProb {
                        no_speech_prob: round2(nsp),
                    });
                }
            }
        }

        if let Some(prof) = profile {
            if let Some(m) = prof.interval_metrics(cand.start_ms, cand.end_ms) {
                if m.drop_db >= LOW_SNR_DROP_DB_THRESHOLD {
                    severity += ((m.drop_db - LOW_SNR_DROP_DB_THRESHOLD) / 14.0).clamp(0.15, 0.40);
                    if m.drop_db >= SEVERE_SNR_DROP_DB_THRESHOLD {
                        severe_standalone = true;
                    }
                    reasons.push(DoubtReason::LowLocalSnr {
                        rms_dbfs: round1(m.rms_dbfs),
                        median_dbfs: round1(m.median_dbfs),
                        drop_db: round1(m.drop_db),
                    });
                }
                if m.clipped_ratio >= CLIPPED_SAMPLE_RATIO_THRESHOLD {
                    severity += 0.25;
                    reasons.push(DoubtReason::AudioClipping {
                        clipped_ratio: round3(m.clipped_ratio),
                    });
                }
            }
        }

        let is_unknown_speaker = cand
            .speaker
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("UNKNOWN"));
        if cand.overlap_speakers.len() >= 2 || is_unknown_speaker {
            let speakers = if !cand.overlap_speakers.is_empty() {
                cand.overlap_speakers.clone()
            } else {
                vec!["UNKNOWN".to_string()]
            };
            severity += 0.30;
            if is_unknown_speaker {
                severe_standalone = true;
            }
            reasons.push(DoubtReason::SpeakerOverlap { speakers });
        }

        let explicit_markers = detect_explicit_uncertainty_markers(trimmed);
        if !explicit_markers.is_empty() {
            severity += 0.45;
            severe_standalone = true;
            reasons.push(DoubtReason::ExplicitUncertainty {
                markers: explicit_markers,
            });
        }

        if reasons.is_empty() {
            continue;
        }

        // Default surgical gating: require either (acoustic doubt + high-stakes)
        // or a severe standalone acoustic failure.
        let keep = options.all_acoustic || !stakes.is_empty() || severe_standalone;
        if !keep {
            continue;
        }

        let stakes_bonus = (stakes.len() as f32 * 0.14).min(0.42);
        let score = (severity + stakes_bonus).clamp(0.05, 1.0);
        let clip_range = surgical_clip_range(
            cand.start_ms,
            cand.end_ms,
            cand.focus_ms,
            audio_duration_ms,
            options.clip_padding_ms,
            options.max_clip_ms,
        );
        let clip_range_str = format_cli_range(clip_range);
        let clip_command = format!(
            "minutes clip {} {} --json",
            shell_quote_arg(target_label),
            clip_range_str
        );

        scored.push(DoubtSpan {
            id: String::new(),
            start_ms: cand.start_ms,
            end_ms: cand.end_ms,
            clip_range,
            clip_range_str,
            clip_command,
            clipped_wav: None,
            speaker: cand.speaker.clone(),
            text: trimmed.to_string(),
            suspect_terms,
            stakes,
            reasons,
            score: round2(score),
        });
    }

    let total_doubted_found = scored.len();
    scored.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.start_ms.cmp(&b.start_ms))
    });
    if options.max_spans > 0 && scored.len() > options.max_spans {
        scored.truncate(options.max_spans);
    }
    // Re-sort selected top-N chronologically for natural human/agent review,
    // and assign deterministic IDs.
    scored.sort_by_key(|s| s.start_ms);
    for (idx, span) in scored.iter_mut().enumerate() {
        span.id = format!("doubt-{:02}", idx + 1);
    }

    let estimated_clip_ratio_pct = audio_duration_ms.and_then(|dur| {
        if dur == 0 {
            return None;
        }
        let clipped_ms = merged_clip_duration_ms(&scored);
        Some(round2(
            ((clipped_ms as f64 / dur as f64) * 100.0).min(100.0) as f32,
        ))
    });

    let not_analyzed = candidates
        .is_empty()
        .then(|| "No transcript segments were analyzed, so this is not an all-clear.".to_string());

    DoubtReport {
        target: target_label.to_string(),
        meeting,
        audio_path,
        audio_available,
        missing_audio_path,
        audio_duration_ms,
        total_segments_scanned: candidates.len(),
        total_doubted_found,
        estimated_clip_ratio_pct,
        not_analyzed,
        spans: scored,
    }
}

/// Compute a surgical `[start_ms, end_ms)` verification clip window padded by
/// `padding_ms`, at least [`DEFAULT_MIN_CLIP_MS`], capped at `max_clip_ms`, and
/// clamped to `audio_duration_ms` when known.
pub fn surgical_clip_range(
    start_ms: u64,
    end_ms: u64,
    focus_ms: Option<u64>,
    audio_duration_ms: Option<u64>,
    padding_ms: u64,
    max_clip_ms: u64,
) -> ClipRange {
    let max_len = max_clip_ms.max(DEFAULT_MIN_CLIP_MS);
    let mut lo = start_ms.saturating_sub(padding_ms);
    let mut hi = end_ms.max(start_ms + 200).saturating_add(padding_ms);

    if hi.saturating_sub(lo) < DEFAULT_MIN_CLIP_MS {
        let mid = focus_ms
            .unwrap_or_else(|| start_ms.saturating_add(end_ms.saturating_sub(start_ms) / 2));
        lo = mid.saturating_sub(DEFAULT_MIN_CLIP_MS / 2);
        hi = lo.saturating_add(DEFAULT_MIN_CLIP_MS);
    }

    if hi.saturating_sub(lo) > max_len {
        let anchor = focus_ms.unwrap_or_else(|| {
            start_ms.saturating_add((end_ms.saturating_sub(start_ms)).min(max_len) / 2)
        });
        lo = anchor.saturating_sub(max_len / 2);
        hi = lo.saturating_add(max_len);
    }

    if let Some(dur) = audio_duration_ms {
        if dur > 0 {
            if hi > dur {
                hi = dur;
                lo = hi.saturating_sub(max_len).min(lo);
            }
            if lo >= hi {
                lo = hi.saturating_sub(DEFAULT_MIN_CLIP_MS.min(dur));
            }
        }
    }

    ClipRange {
        start_ms: lo,
        end_ms: hi.max(lo + 1),
    }
}

/// Format a [`ClipRange`] as a compact CLI range string (`MM:SS-MM:SS` or
/// `HH:MM:SS-HH:MM:SS`).
pub fn format_cli_range(range: ClipRange) -> String {
    format!(
        "{}-{}",
        format_compact_ts(range.start_ms),
        format_compact_ts(range.end_ms)
    )
}

fn format_compact_ts(ms: u64) -> String {
    let secs = (ms + 500) / 1000;
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn shell_quote_arg(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn merged_clip_duration_ms(spans: &[DoubtSpan]) -> u64 {
    if spans.is_empty() {
        return 0;
    }
    let mut intervals: Vec<(u64, u64)> = spans
        .iter()
        .map(|s| (s.clip_range.start_ms, s.clip_range.end_ms))
        .collect();
    intervals.sort_by_key(|&(s, _)| s);
    let mut total = 0u64;
    let mut cur_s = intervals[0].0;
    let mut cur_e = intervals[0].1;
    for (s, e) in intervals.into_iter().skip(1) {
        if s <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            total = total.saturating_add(cur_e.saturating_sub(cur_s));
            cur_s = s;
            cur_e = e;
        }
    }
    total.saturating_add(cur_e.saturating_sub(cur_s))
}

fn is_low_signal_stopword(word: &str) -> bool {
    let cleaned = trim_word_punct(word).to_ascii_lowercase();
    LOW_SIGNAL_STOPWORDS.contains(&cleaned.as_str())
}

fn diarization_speakers_for_interval(
    start: f64,
    end: f64,
    dr: &DiarizationResult,
) -> (Option<String>, Vec<String>) {
    let mut by_speaker: std::collections::BTreeMap<String, f64> = std::collections::BTreeMap::new();
    for seg in &dr.segments {
        if seg.start.is_finite() && seg.end.is_finite() && seg.start < seg.end {
            let ov = seg.end.min(end) - seg.start.max(start);
            if ov > 0.0 {
                *by_speaker.entry(seg.speaker.clone()).or_insert(0.0) += ov;
            }
        }
    }
    let mut ranked: Vec<(String, f64)> = by_speaker.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    if ranked.is_empty() {
        return (None, Vec::new());
    }
    // Keep speakers with real presence (dominant speaker + any overlapping
    // speaker >= MIN_OVERLAP_SECOND_SPEAKER_SECS so tiny turn-boundary grazes
    // do not look like crosstalk).
    let mut significant = vec![ranked[0].0.clone()];
    for (spk, ov) in ranked.iter().skip(1) {
        if *ov >= MIN_OVERLAP_SECOND_SPEAKER_SECS {
            significant.push(spk.clone());
        }
    }
    let label = if significant.len() == 1 {
        Some(significant[0].clone())
    } else {
        Some("UNKNOWN".to_string())
    };
    (label, significant)
}

/// Parse timestamped transcript lines from a saved Minutes meeting Markdown file.
fn parse_meeting_transcript_candidates(
    markdown: &str,
    audio_duration_ms: Option<u64>,
) -> Vec<CandidateSpan> {
    let (_, body) = split_frontmatter(markdown);
    let transcript_body = if let Some(pos) = body.find("## Transcript") {
        let after = &body[pos + "## Transcript".len()..];
        // Stop at the next level-2 heading if any follows `## Transcript`.
        if let Some(next_h2) = after.find("\n## ") {
            &after[..next_h2]
        } else {
            after
        }
    } else {
        body
    };

    let mut raw_lines: Vec<(u64, Option<String>, String)> = Vec::new();
    for line in transcript_body.lines() {
        let trimmed = line.trim();
        if let Some((start_ms, speaker, text)) = parse_transcript_line(trimmed) {
            if !text.is_empty() {
                raw_lines.push((start_ms, speaker, text));
            }
        }
    }

    let mut out = Vec::with_capacity(raw_lines.len());
    for (idx, (start_ms, speaker, text)) in raw_lines.iter().enumerate() {
        let next_start = raw_lines.get(idx + 1).map(|(ms, _, _)| *ms);
        let inferred_end = match next_start {
            Some(next) if next > *start_ms => {
                next.min(start_ms.saturating_add(MAX_INFERRED_LINE_MS))
            }
            _ => audio_duration_ms
                .map(|dur| dur.min(start_ms.saturating_add(MAX_INFERRED_LINE_MS)))
                .unwrap_or_else(|| start_ms.saturating_add(DEFAULT_TAIL_LINE_MS)),
        };
        let end_ms = inferred_end.max(start_ms.saturating_add(500));
        out.push(CandidateSpan {
            start_ms: *start_ms,
            end_ms,
            focus_ms: None,
            speaker: speaker.clone(),
            text: text.clone(),
            confidence: None,
            overlap_speakers: Vec::new(),
        });
    }
    out
}

/// Parse `[SPEAKER_1 0:12] text`, `[Mat 1:02:03] text`, or `[0:12] text`.
fn parse_transcript_line(line: &str) -> Option<(u64, Option<String>, String)> {
    let rest = line.strip_prefix('[')?;
    let close = rest.find(']')?;
    let header = rest[..close].trim();
    let text = rest[close + 1..].trim().to_string();
    if header.is_empty() || text.is_empty() {
        return None;
    }

    // Either `[0:12]` or `[SPEAKER LABEL 0:12]`.
    if let Ok(ms) = parse_colon_timestamp(header) {
        return Some((ms, None, text));
    }
    let (speaker_part, ts_part) = header.rsplit_once(' ')?;
    let ms = parse_colon_timestamp(ts_part).ok()?;
    let speaker = speaker_part.trim();
    let speaker = (!speaker.is_empty()).then(|| speaker.to_string());
    Some((ms, speaker, text))
}

fn parse_colon_timestamp(raw: &str) -> Result<u64, ClipError> {
    if !raw.contains(':') {
        return Err(ClipError::InvalidRange("missing colon".into()));
    }
    clip::parse_timestamp(raw)
}

/// Detect high-stakes content categories and suspect tokens inside a transcript
/// snippet (deterministic, zero-LLM).
pub fn detect_high_stakes(text: &str) -> (Vec<StakesKind>, Vec<String>) {
    let mut kinds = BTreeSet::new();
    let mut terms: Vec<String> = Vec::new();
    let raw_words: Vec<&str> = text.split_whitespace().collect();

    let mut at_sentence_start = true;
    for (idx, raw) in raw_words.iter().enumerate() {
        let cleaned = trim_word_punct(raw);
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();

        // 1. Numbers, currency, percentages, quarters, times
        if is_number_or_money_token(cleaned, &lower) {
            kinds.insert(StakesKind::NumberOrMoney);
            push_unique(&mut terms, cleaned);
        }

        // 2. Negations & reversals
        if NEGATION_WORDS.contains(&lower.as_str()) {
            kinds.insert(StakesKind::Negation);
            push_unique(&mut terms, cleaned);
        }

        // 3. Commitments, decisions, commercial terms
        if COMMITMENT_WORDS.contains(&lower.as_str()) {
            kinds.insert(StakesKind::CommitmentOrDecision);
            push_unique(&mut terms, cleaned);
        }

        // 4. Proper names / capitalized entities
        if is_capitalized_entity(cleaned) {
            let next_is_cap = raw_words
                .get(idx + 1)
                .map(|w| trim_word_punct(w))
                .is_some_and(|w| !w.is_empty() && is_capitalized_entity(w));
            let is_common_sentence_word = COMMON_CAPITALIZED_NON_ENTITIES.contains(&lower.as_str());
            if (next_is_cap || !at_sentence_start) && !is_common_sentence_word {
                kinds.insert(StakesKind::ProperName);
                push_unique(&mut terms, cleaned);
            }
        }

        at_sentence_start = raw.ends_with('.') || raw.ends_with('?') || raw.ends_with('!');
    }

    (kinds.into_iter().collect(), terms)
}

fn detect_explicit_uncertainty_markers(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut found = Vec::new();
    for marker in ["[inaudible]", "[unclear]", "[crosstalk]", "[?]"] {
        if lower.contains(marker) {
            found.push(marker.to_string());
        }
    }
    found
}

fn trim_word_punct(w: &str) -> &str {
    w.trim_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '$' | '%' | '\'' | '-'))
}

fn is_number_or_money_token(cleaned: &str, lower: &str) -> bool {
    if cleaned.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    NUMBER_WORDS.contains(&lower)
}

fn is_capitalized_entity(cleaned: &str) -> bool {
    let mut chars = cleaned.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_uppercase() {
        return false;
    }
    // Single-letter "I" or "A" is not a proper name.
    if cleaned.len() == 1 {
        return false;
    }
    chars.any(|c| c.is_alphabetic())
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(item))
    {
        list.push(item.to_string());
    }
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f32) -> f32 {
    (v * 1000.0).round() / 1000.0
}

const NEGATION_WORDS: &[&str] = &[
    "not",
    "never",
    "no",
    "don't",
    "won't",
    "can't",
    "cannot",
    "didn't",
    "doesn't",
    "isn't",
    "aren't",
    "wasn't",
    "weren't",
    "shouldn't",
    "wouldn't",
    "couldn't",
    "without",
    "cancel",
    "canceled",
    "cancelled",
    "abort",
    "reject",
    "rejected",
    "block",
    "blocked",
    "delay",
    "delayed",
    "pause",
];

const COMMITMENT_WORDS: &[&str] = &[
    "agree",
    "agreed",
    "decide",
    "decided",
    "decision",
    "commit",
    "committed",
    "promise",
    "promised",
    "ship",
    "launch",
    "sign",
    "signed",
    "approve",
    "approved",
    "deadline",
    "budget",
    "cap",
    "owns",
    "owner",
    "deliver",
    "rollback",
    "cutover",
    "contract",
    "invoice",
    "pricing",
    "price",
    "rate",
    "equity",
    "milestone",
    "schedule",
    "confirm",
    "confirmed",
];

const NUMBER_WORDS: &[&str] = &[
    "hundred", "thousand", "million", "billion", "percent", "dollars", "dollar", "euros", "pounds",
    "quarter",
];

const LOW_SIGNAL_STOPWORDS: &[&str] = &[
    "a", "an", "the", "and", "or", "but", "of", "to", "in", "on", "at", "for", "with", "this",
    "that", "it", "is", "as", "by", "he", "she", "we", "they", "you", "i",
];

const COMMON_CAPITALIZED_NON_ENTITIES: &[&str] = &[
    "i'm",
    "i'll",
    "i've",
    "i'd",
    "ok",
    "okay",
    "yes",
    "yeah",
    "well",
    "thanks",
    "thank",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "today",
    "tomorrow",
    "yesterday",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diarize::SpeakerSegment;
    use crate::transcribe::{FilterStats, TranscriptSegment};
    use crate::word_timing::WordTiming;
    use tempfile::tempdir;

    #[test]
    fn a_bare_audio_file_is_reported_as_not_analyzed_instead_of_clear() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("call.wav");
        write_test_wav(&wav, &[(1.0, 0.3)]);
        let config = Config {
            output_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let report = analyze_target_in(
            wav.to_str().unwrap(),
            &config,
            &dir.path().join("restricted"),
            &DoubtOptions::default(),
        )
        .unwrap();
        assert_eq!(report.total_segments_scanned, 0);
        let note = report
            .not_analyzed
            .expect("must not look like an all-clear");
        assert!(note.contains("not an all-clear"), "{note}");
        assert!(note.contains("minutes transcribe"), "{note}");

        let meeting = dir.path().join("2026-12-10-sync.md");
        std::fs::write(
            &meeting,
            "---\ntitle: Sync\ntype: meeting\ndate: 2026-12-10T10:00:00-08:00\nduration: 1m\n---\n\n\
             ## Transcript\n\n[SPEAKER_0 0:15] We will ship it before Friday.\n",
        )
        .unwrap();
        let report = analyze_target_in(
            meeting.to_str().unwrap(),
            &config,
            &dir.path().join("restricted"),
            &DoubtOptions::default(),
        )
        .unwrap();
        assert!(report.total_segments_scanned > 0);
        assert_eq!(report.not_analyzed, None);
    }

    fn write_test_wav(path: &Path, segments_amp: &[(f32, f32)]) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for &(secs, amp) in segments_amp {
            let n = (secs * 16_000.0) as usize;
            for i in 0..n {
                let s = (amp * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16_000.0).sin())
                    .clamp(-1.0, 1.0);
                writer.write_sample((s * 32767.0) as i16).unwrap();
            }
        }
        writer.finalize().unwrap();
    }

    #[test]
    fn high_stakes_detector_classifies_names_numbers_negations_and_commitments() {
        let (stakes, terms) = detect_high_stakes(
            "Send the contract to Sarah Chen at Meridian Labs for $42,000 and do not delay launch.",
        );
        assert!(stakes.contains(&StakesKind::ProperName));
        assert!(stakes.contains(&StakesKind::NumberOrMoney));
        assert!(stakes.contains(&StakesKind::Negation));
        assert!(stakes.contains(&StakesKind::CommitmentOrDecision));
        assert!(terms.iter().any(|t| t == "Sarah"));
        assert!(terms.iter().any(|t| t == "$42,000"));
        assert!(terms.iter().any(|t| t == "not"));
        assert!(terms.iter().any(|t| t == "contract"));
    }

    #[test]
    fn surgical_clip_range_pads_and_caps_around_focus_word() {
        let r = surgical_clip_range(10_000, 32_000, Some(22_000), Some(60_000), 1_500, 8_000);
        assert_eq!(r.duration_ms(), 8_000);
        assert_eq!(r.start_ms, 18_000);
        assert_eq!(r.end_ms, 26_000);
        assert_eq!(format_cli_range(r), "00:18-00:26");
    }

    #[test]
    fn analyze_transcribe_result_flags_low_confidence_high_stakes_and_skips_clean_banter() {
        let result = TranscribeResult {
            text: "[0:00] Hey how was your weekend.\n[0:05] Confirm the $42,000 budget cap with Meridian Labs.\n".into(),
            stats: FilterStats {
                audio_duration_secs: 120.0,
                ..Default::default()
            },
            segments: vec![
                TranscriptSegment {
                    start: 0.0,
                    end: 3.0,
                    text: "Hey how was your weekend.".into(),
                    words: Vec::new(),
                },
                TranscriptSegment {
                    start: 5.0,
                    end: 9.0,
                    text: "Confirm the $42,000 budget cap with Meridian Labs.".into(),
                    words: vec![
                        WordTiming {
                            start: 5.0,
                            end: 5.6,
                            text: "Confirm".into(),
                        },
                        WordTiming {
                            start: 7.4,
                            end: 8.2,
                            text: "Meridian".into(),
                        },
                    ],
                },
            ],
            acoustic_confidence: vec![
                // Mild low prob on non-high-stakes banter -> ignored under default surgical gate.
                SegmentAcousticConfidence {
                    no_speech_prob: Some(0.05),
                    min_word_prob: Some(0.58),
                    low_confidence_words: vec![("weekend".into(), 0.58)],
                },
                // Low prob on proper noun + money + commitment -> flagged!
                SegmentAcousticConfidence {
                    no_speech_prob: Some(0.12),
                    min_word_prob: Some(0.47),
                    low_confidence_words: vec![("Meridian".into(), 0.47)],
                },
            ],
            detected_language: Some("en".into()),
        };

        let diar = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    start: 5.0,
                    end: 8.5,
                    speaker: "SPEAKER_1".into(),
                },
                SpeakerSegment {
                    start: 7.2,
                    end: 9.0,
                    speaker: "SPEAKER_2".into(),
                },
            ],
            num_speakers: 2,
            system_dominant_ratio: 0.0,
            voice_dominant_ratio: 0.0,
            degraded_capture: None,
            from_stems: false,
            source_aware: false,
            speaker_embeddings: Default::default(),
            speaker_embedding_segments: Default::default(),
        };

        let report = analyze_transcribe_result(
            "call.wav",
            &result,
            Some(&diar),
            None,
            &DoubtOptions::default(),
        );
        assert_eq!(report.total_segments_scanned, 2);
        assert_eq!(report.spans.len(), 1);
        let span = &report.spans[0];
        assert_eq!(span.id, "doubt-01");
        assert!(span.stakes.contains(&StakesKind::ProperName));
        assert!(span.stakes.contains(&StakesKind::NumberOrMoney));
        assert!(span
            .reasons
            .iter()
            .any(|r| matches!(r, DoubtReason::LowTokenConfidence { .. })));
        assert!(span
            .reasons
            .iter()
            .any(|r| matches!(r, DoubtReason::SpeakerOverlap { .. })));
        assert!(span.clip_command.starts_with("minutes clip call.wav "));
        assert!(report.estimated_clip_ratio_pct.unwrap() < 10.0);
    }

    #[test]
    fn analyze_target_detects_low_snr_mumble_and_cuts_surgical_wav_clip() {
        let dir = tempdir().unwrap();
        let restricted = dir.path().join("restricted");
        fs::create_dir_all(&restricted).unwrap();

        let md_path = dir.path().join("q4-review.md");
        let wav_path = dir.path().join("q4-review.wav");
        // 0..4s loud speech (amp 0.35), 4..8s quiet mumbled speech (amp 0.04, ~19 dB drop), 8..16s loud speech (amp 0.35)
        write_test_wav(&wav_path, &[(4.0, 0.35), (4.0, 0.04), (8.0, 0.35)]);
        fs::write(
            &md_path,
            "---\ntitle: Q4 Review\ntype: meeting\nsensitivity: normal\n---\n\n\
             ## Transcript\n\n\
             [SPEAKER_1 0:00] Welcome everyone to the weekly sync.\n\
             [SPEAKER_2 0:04] Do not approve the Meridian Labs contract above $42,000.\n\
             [SPEAKER_1 0:08] Sounds great, let's check back next week.\n",
        )
        .unwrap();

        let out_dir = dir.path().join("clips");
        let opts = DoubtOptions {
            cut_clips: true,
            out_dir: Some(out_dir),
            ..Default::default()
        };

        let report = analyze_target_in(
            md_path.to_str().unwrap(),
            &Config::default(),
            &restricted,
            &opts,
        )
        .unwrap();
        assert!(report.audio_available);
        assert_eq!(report.spans.len(), 1);
        let span = &report.spans[0];
        assert_eq!(span.start_ms, 4_000);
        assert!(span
            .reasons
            .iter()
            .any(|r| matches!(r, DoubtReason::LowLocalSnr { .. })));
        let cut_wav = span
            .clipped_wav
            .as_ref()
            .expect("clip should have been cut");
        assert!(cut_wav.is_file());
    }

    #[test]
    fn analyze_target_refuses_restricted_meeting_fail_closed() {
        let dir = tempdir().unwrap();
        let restricted = dir.path().join("restricted");
        fs::create_dir_all(&restricted).unwrap();

        let md_path = dir.path().join("board-private.md");
        let wav_path = dir.path().join("board-private.wav");
        write_test_wav(&wav_path, &[(4.0, 0.3)]);
        fs::write(
            &md_path,
            "---\ntitle: Board\nsensitivity: restricted\n---\n\n\
             ## Transcript\n\n\
             [UNKNOWN 0:00] Secret acquisition price is $10 million.\n",
        )
        .unwrap();

        let err = analyze_target_in(
            md_path.to_str().unwrap(),
            &Config::default(),
            &restricted,
            &DoubtOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(err, ClipError::Restricted { .. }));
    }

    #[test]
    fn analyze_target_degrades_honestly_when_raw_audio_was_pruned() {
        let dir = tempdir().unwrap();
        let restricted = dir.path().join("restricted");
        fs::create_dir_all(&restricted).unwrap();

        let md_path = dir.path().join("pruned-call.md");
        fs::write(
            &md_path,
            "---\ntitle: Pruned Call\nsensitivity: normal\n---\n\n\
             ## Transcript\n\n\
             [UNKNOWN 0:12] Agreed to sign the Meridian Labs contract by Friday.\n",
        )
        .unwrap();

        let report = analyze_target_in(
            md_path.to_str().unwrap(),
            &Config::default(),
            &restricted,
            &DoubtOptions::default(),
        )
        .unwrap();
        assert!(!report.audio_available);
        assert!(report.missing_audio_path.is_some());
        assert_eq!(report.spans.len(), 1);
        assert!(report.spans[0]
            .reasons
            .iter()
            .any(|r| matches!(r, DoubtReason::SpeakerOverlap { .. })));
    }
}
