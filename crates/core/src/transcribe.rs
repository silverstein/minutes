mod openai_compatible;
pub(crate) use openai_compatible::{authorize_queued_upload, remote_destination};

pub use openai_compatible::{
    remote_transcription_host, remote_transcription_notice, remote_transcription_status,
};

use crate::config::Config;
use crate::error::TranscribeError;
#[cfg(test)]
use crate::transcription_coordinator::{
    collapse_noise_markers, dedup_interleaved, dedup_segments, strip_foreign_script,
    trim_trailing_noise,
};
use crate::transcription_coordinator::{run_transcript_cleanup_pipeline, TranscriptCleanupStage};
#[cfg(feature = "parakeet")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "parakeet")]
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::Path;
#[cfg(any(feature = "parakeet", feature = "whisper"))]
use std::path::PathBuf;
#[cfg(feature = "parakeet")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "parakeet")]
use std::sync::{Mutex, OnceLock};
#[cfg(feature = "parakeet")]
use std::time::Instant;
use zeroize::{Zeroize, Zeroizing};

#[cfg(all(feature = "parakeet", not(feature = "whisper")))]
compile_error!("the parakeet feature requires whisper because Whisper is its runtime fallback");

// Re-export from whisper-guard for public API compatibility
pub use whisper_guard::audio::{normalize_audio, resample, strip_silence};
#[cfg(feature = "whisper")]
pub use whisper_guard::params::{
    default_whisper_params, set_abort_callback, streaming_whisper_params,
};
pub use whisper_guard::segments::{clean_transcript, CleanStats};

/// Structured engine provenance carried across `FilterStats`, checkpoints,
/// dual-source merges, and processing warnings (RFC 0010 Section 5.4).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EngineProvenance {
    pub requested_engine: String,
    pub actual_engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_used: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    /// Populated when `actual_engine == "mixed"` so per-span / per-track
    /// engine records (model digest, backend, plugin version, fallback reason)
    /// are never collapsed or discarded (Astra P1 #13).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<EngineProvenance>,
}

fn flatten_provenance_components(p: EngineProvenance, out: &mut Vec<EngineProvenance>) {
    if p.actual_engine == "mixed" && !p.components.is_empty() {
        for c in p.components {
            flatten_provenance_components(c, out);
        }
    } else if !out.contains(&p) {
        out.push(p);
    }
}

/// Merge two optional provenance records. If both describe the same engine
/// identity, returns that record; otherwise returns an explicit `"mixed"`
/// summary retaining every distinct underlying component record (Astra P1 #13).
pub(crate) fn merge_engine_provenance(
    a: Option<EngineProvenance>,
    b: Option<EngineProvenance>,
) -> Option<EngineProvenance> {
    match (a, b) {
        (Some(pa), Some(pb)) => {
            if pa == pb {
                return Some(pa);
            }
            let requested = if !pa.requested_engine.is_empty() {
                pa.requested_engine.clone()
            } else {
                pb.requested_engine.clone()
            };
            let mut components = Vec::new();
            flatten_provenance_components(pa, &mut components);
            flatten_provenance_components(pb, &mut components);
            if components.len() == 1 {
                return components.into_iter().next();
            }
            let fallback_reason = components.iter().find_map(|c| c.fallback_reason.clone());
            Some(EngineProvenance {
                requested_engine: requested,
                actual_engine: "mixed".to_string(),
                model_id: None,
                model_sha256: None,
                backend_used: None,
                plugin_version: None,
                fallback_reason,
                components,
            })
        }
        (Some(p), None) | (None, Some(p)) => Some(p),
        (None, None) => None,
    }
}

/// Diagnostics from the transcription filtering pipeline.
/// Tracks how many segments survived each anti-hallucination layer,
/// so blank transcripts can be diagnosed.
#[derive(Debug, Clone, Default)]
pub struct FilterStats {
    /// Total audio duration in seconds (after loading)
    pub audio_duration_secs: f64,
    /// Samples after silence stripping (0 = all silence)
    pub samples_after_silence_strip: usize,
    /// Raw segments from the transcription engine before any filtering
    pub raw_segments: usize,
    /// Segments skipped by whisper's no_speech_prob > 0.8
    pub skipped_no_speech: usize,
    /// Segments with non-empty text after no_speech filter
    pub after_no_speech_filter: usize,
    /// After consecutive dedup
    pub after_dedup: usize,
    /// After interleaved dedup
    pub after_interleaved: usize,
    /// After foreign-script filter
    pub after_script_filter: usize,
    /// After noise marker collapse
    pub after_noise_markers: usize,
    /// After trailing noise trim
    pub after_trailing_trim: usize,
    /// Segments rescued from the no_speech filter (would have been blank otherwise)
    pub rescued_no_speech: usize,
    /// Final word count
    pub final_words: usize,
    /// Microphone lines removed as high-confidence echoes of system speech.
    pub cross_source_echo_suppressed: usize,
    /// Whisper decoded audio after Sherpa could not complete dispatch.
    pub sherpa_fell_back_to_whisper: bool,
    /// Whisper decoded audio after `engine = "transcribe"` could not complete
    /// dispatch (RFC 0010).
    pub transcribe_fell_back_to_whisper: bool,
    /// Whisper decoded audio after `engine = "tinyasr"` could not complete
    /// dispatch (RFC 0012).
    pub tinyasr_fell_back_to_whisper: bool,
    /// Structured provenance recording requested vs. actual engine, model
    /// digest, backend, and fallback reason when applicable.
    pub engine_provenance: Option<EngineProvenance>,
    /// Silero ran over the whole input and found no speech, so whisper was
    /// not run (#1417).
    pub silero_found_no_speech: bool,
    /// Whisper segments dropped because they only read the decode-hint
    /// prompt back (#1430).
    pub prompt_echo_dropped: usize,
}

impl FilterStats {
    /// Human-readable summary of what each layer removed.
    pub fn diagnosis(&self) -> String {
        let mut parts = Vec::new();
        parts.push(format!("audio: {:.1}s", self.audio_duration_secs));
        if self.cross_source_echo_suppressed > 0 {
            parts.push(format!(
                "cross_source_echo_suppressed: {}",
                self.cross_source_echo_suppressed
            ));
        }
        if self.prompt_echo_dropped > 0 {
            parts.push(format!(
                "decode-hint prompt echoes dropped: {}",
                self.prompt_echo_dropped
            ));
        }
        if self.transcribe_fell_back_to_whisper {
            let reason = self
                .engine_provenance
                .as_ref()
                .and_then(|p| p.fallback_reason.as_deref())
                .unwrap_or("transcribe worker fallback");
            parts.push(format!("transcribe_fell_back_to_whisper: {reason}"));
        }
        if self.tinyasr_fell_back_to_whisper {
            let reason = self
                .engine_provenance
                .as_ref()
                .and_then(|p| p.fallback_reason.as_deref())
                .unwrap_or("tinyasr worker fallback");
            parts.push(format!("tinyasr_fell_back_to_whisper: {reason}"));
        }
        if self.silero_found_no_speech {
            parts.push("Silero VAD heard no speech, so whisper did not run".into());
            return parts.join(", ");
        }
        if self.samples_after_silence_strip == 0 {
            parts.push("silence strip removed ALL audio".into());
            return parts.join(", ");
        }
        parts.push(format!("engine produced {} segments", self.raw_segments));
        if self.raw_segments == 0 {
            return parts.join(", ");
        }
        if self.rescued_no_speech > 0 {
            parts.push(format!(
                "no_speech rescue: {} segments saved (would have been blank)",
                self.rescued_no_speech
            ));
        } else if self.skipped_no_speech > 0 {
            parts.push(format!(
                "no_speech filter: -{} → {}",
                self.skipped_no_speech, self.after_no_speech_filter
            ));
        }
        if self.after_dedup < self.after_no_speech_filter {
            parts.push(format!(
                "dedup: -{} → {}",
                self.after_no_speech_filter - self.after_dedup,
                self.after_dedup
            ));
        }
        if self.after_interleaved < self.after_dedup {
            parts.push(format!(
                "interleaved: -{} → {}",
                self.after_dedup - self.after_interleaved,
                self.after_interleaved
            ));
        }
        if self.after_script_filter < self.after_interleaved {
            parts.push(format!(
                "script filter: -{} → {}",
                self.after_interleaved - self.after_script_filter,
                self.after_script_filter
            ));
        }
        if self.after_noise_markers < self.after_script_filter {
            parts.push(format!(
                "noise markers: -{} → {}",
                self.after_script_filter - self.after_noise_markers,
                self.after_noise_markers
            ));
        }
        if self.after_trailing_trim < self.after_noise_markers {
            parts.push(format!(
                "trailing trim: -{} → {}",
                self.after_noise_markers - self.after_trailing_trim,
                self.after_trailing_trim
            ));
        }
        parts.push(format!("final: {} words", self.final_words));
        parts.join(", ")
    }
}

/// A single timestamped segment from the transcription pipeline.
///
/// `start` and `end` are in seconds with sub-second (centisecond) precision
/// for the whisper engine. The sherpa engine provides start only; end is
/// inferred from the next segment's start (or total audio duration for the
/// final segment).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TranscriptSegment {
    /// Segment start time in seconds.
    pub start: f64,
    /// Segment end time in seconds.
    pub end: f64,
    /// Segment text, without any `[m:ss]` timestamp prefix.
    pub text: String,
    /// Word spans on the same clock as `start`/`end`, when the engine gave
    /// trustworthy ones (#1413). Empty means unknown, never "no words".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<crate::word_timing::WordTiming>,
}

/// Acoustic confidence summary for one transcribed segment, parallel to
/// [`TranscribeResult::segments`]. Populated by engines that expose token-level
/// probabilities or no-speech scores (Whisper).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SegmentAcousticConfidence {
    /// Segment-level no-speech probability in `0.0..=1.0`, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_speech_prob: Option<f32>,
    /// Minimum finite word probability across tokens in this segment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_word_prob: Option<f32>,
    /// Alphanumeric words whose minimum token probability fell below
    /// [`ACOUSTIC_DOUBT_TOKEN_PROB_THRESHOLD`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub low_confidence_words: Vec<(String, f32)>,
}

/// Default token-probability threshold below which a word is recorded in
/// [`SegmentAcousticConfidence::low_confidence_words`]. Calibrated on real
/// Whisper output so routine 0.55-0.65 function-word variance stays quiet while
/// genuine mishearings (<0.52) are captured.
pub const ACOUSTIC_DOUBT_TOKEN_PROB_THRESHOLD: f32 = 0.52;

/// Result from the transcription pipeline, including filter diagnostics.
#[derive(Debug, Clone)]
pub struct TranscribeResult {
    pub text: String,
    pub stats: FilterStats,
    /// Per-segment timing and clean text on the source clock, including
    /// word-level timings when the engine supplied them (#1413). Populated by
    /// both single-shot and chunked whisper/sherpa meeting paths.
    pub segments: Vec<TranscriptSegment>,
    /// Optional per-segment acoustic confidence signals, 1:1 aligned with
    /// `segments` when populated (empty when the engine did not report them).
    pub acoustic_confidence: Vec<SegmentAcousticConfidence>,
    /// Language code detected by the ASR engine (e.g. `"en"`, `"es"`).
    /// `None` when the engine did not report a recognized language.
    pub detected_language: Option<String>,
}

#[cfg(test)]
fn prepare_whisper_samples(
    samples: Vec<f32>,
    integrated_vad: bool,
    hints: &DecodeHints,
) -> Vec<f32> {
    prepare_whisper_samples_with_map(samples, integrated_vad, hints).0
}

/// [`prepare_whisper_samples`], and the map of the kept samples when silence
/// was stripped. Stripped audio has a shorter clock than `samples`.
#[cfg(any(feature = "whisper", test))]
fn prepare_whisper_samples_with_map(
    samples: Vec<f32>,
    integrated_vad: bool,
    hints: &DecodeHints,
) -> (Vec<f32>, Option<Vec<whisper_guard::audio::KeptRun>>) {
    if integrated_vad || hints.preserve_source_timeline {
        (samples, None)
    } else {
        let (stripped, runs) = whisper_guard::audio::strip_silence_with_map(&samples, 16000);
        (stripped, Some(runs))
    }
}

/// The text of a `[m:ss] text` line, or of any line that starts with a
/// bracketed label.
fn labelled_text(line: &str) -> Option<&str> {
    let (_, text) = line.trim().strip_prefix('[')?.split_once(']')?;
    Some(text.trim())
}

/// Format a timestamped transcript line (`[m:ss] text`) from seconds on the
/// source clock, matching [`crate::diarize`]'s timestamp indexing.
fn format_timestamped_line(secs: f64, text: &str) -> String {
    let whole = secs.max(0.0).floor() as u64;
    format!("[{}:{:02}] {}", whole / 60, whole % 60, text.trim())
}

/// The whole seconds of the `[m:ss]` label of a line.
#[cfg(any(feature = "whisper", test))]
fn label_secs(line: &str) -> Option<u64> {
    let (label, _) = line.trim().strip_prefix('[')?.split_once(']')?;
    let (mins, secs) = label.split_once(':')?;
    Some(mins.parse::<u64>().ok()? * 60 + secs.parse::<u64>().ok()?)
}

/// Each line of `result.text` with the index of its segment, if it has one.
///
/// Cleanup removes lines, changes lines and adds annotation lines.
/// `result.segments` holds the lines that cleanup left as they were, in
/// order. So a line is the next segment when it has the text of that segment.
/// A changed line or an annotation has no segment and does not use one up:
/// the lines after it keep their exact times.
fn line_segments(result: &TranscribeResult) -> Vec<(&str, Option<usize>)> {
    let mut next = 0usize;
    result
        .text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let segment = result
                .segments
                .get(next)
                .filter(|segment| labelled_text(line) == Some(segment.text.as_str()))
                .map(|_| next);
            if segment.is_some() {
                next += 1;
            }
            (line, segment)
        })
        .collect()
}

/// The clock of the times that a Whisper call returns.
#[cfg(any(feature = "whisper", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallClock {
    /// The clock of the audio after energy stripping. A whole file has always
    /// used it.
    Stripped,
    /// The clock of the audio that the call got.
    Input,
}

/// The clock of a decode group call. The group decoder maps each line back to
/// the source through the clock of the audio it gave the call, so energy
/// stripping must not change it.
#[cfg(any(feature = "whisper", test))]
const DECODE_GROUP_CLOCK: CallClock = CallClock::Input;

/// Put the times of `result` on `clock`. `stripped` is the map from energy
/// stripping, when it ran.
#[cfg(any(feature = "whisper", test))]
fn put_on_call_clock(
    result: &mut TranscribeResult,
    stripped: Option<&[whisper_guard::audio::KeptRun]>,
    clock: CallClock,
) {
    if let (CallClock::Input, Some(runs)) = (clock, stripped) {
        restore_stripped_clock(result, runs);
    }
}

/// Put the times of `result` back on the clock of the audio before silence
/// was stripped. `runs` is the map from
/// [`whisper_guard::audio::strip_silence_with_map`].
#[cfg(any(feature = "whisper", test))]
fn restore_stripped_clock(result: &mut TranscribeResult, runs: &[whisper_guard::audio::KeptRun]) {
    let input_secs =
        |secs: f64| whisper_guard::audio::input_position(runs, secs * 16_000.0) / 16_000.0;
    let label = |secs: f64, text: &str| {
        let secs = secs.max(0.0).floor() as u64;
        format!("[{}:{:02}] {}", secs / 60, secs % 60, text)
    };
    let lines: Vec<String> = line_segments(result)
        .into_iter()
        .map(|(line, segment)| match segment {
            Some(index) => {
                let segment = &result.segments[index];
                label(input_secs(segment.start), &segment.text)
            }
            // A changed line has only its label. An annotation has no time.
            None => match (label_secs(line), labelled_text(line)) {
                (Some(secs), Some(text)) => label(input_secs(secs as f64), text),
                _ => line.to_owned(),
            },
        })
        .collect();
    for segment in &mut result.segments {
        segment.start = input_secs(segment.start);
        segment.end = input_secs(segment.end);
        // Each word on its own: a segment can span a stripped pause, and a
        // word after it must land after the restored pause.
        for word in &mut segment.words {
            word.start = input_secs(word.start);
            word.end = input_secs(word.end);
        }
    }
    if !lines.is_empty() {
        result.text = format!("{}\n", lines.join("\n"));
    }
}

#[cfg(any(feature = "whisper", test))]
fn source_clock_prefix_samples(samples: &[f32], hints: &DecodeHints) -> usize {
    if hints.preserve_source_timeline {
        // Trim only exact digital silence, never a quiet phoneme or noise.
        // Whisper can place the opening segment at zero even with several
        // seconds of zero padding. Restore this known offset after recognition.
        samples
            .iter()
            .position(|sample| *sample != 0.0)
            .unwrap_or(samples.len())
    } else {
        0
    }
}

#[cfg(any(feature = "whisper", test))]
fn restore_source_clock(result: &mut TranscribeResult, offset: f64) {
    if offset == 0.0 {
        return;
    }
    for segment in &mut result.segments {
        segment.start += offset;
        segment.end += offset;
        for word in &mut segment.words {
            word.start += offset;
            word.end += offset;
        }
    }
    let lines: Vec<_> = result.text.lines().collect();
    // Prefer exact timings over adding an offset to an already rounded label.
    let exact = lines.len() == result.segments.len()
        && lines.iter().zip(&result.segments).all(|(line, segment)| {
            line.split_once(']')
                .is_some_and(|(_, text)| text.trim() == segment.text)
        });
    let adjusted = if exact {
        result
            .segments
            .iter()
            .map(|segment| {
                let secs = segment.start.floor() as u64;
                format!("[{}:{:02}] {}", secs / 60, secs % 60, segment.text)
            })
            .collect::<Vec<_>>()
    } else {
        offset_timestamped_lines(lines.into_iter(), offset, 0)
    };
    result.text = format!("{}\n", adjusted.join("\n"));
}

/// Meeting-local lexical hints that can safely inform batch decoding.
///
/// These are intentionally narrower than the global graph-derived phrase set:
/// the goal is to bias decoding toward names and terms that are plausible in
/// this specific recording, without dragging in the user's full history.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecodeHints {
    priority_phrases: Vec<String>,
    contextual_phrases: Vec<String>,
    // A descriptor-backed process input has no filename extension. Keep the
    // already-authorized original format alongside lexical hints so decoder
    // selection never has to reopen a mutable pathname merely to infer it.
    audio_format_extension: Option<String>,
    // Independent capture sources must share their original clock. Removing
    // quiet intervals from just one source would make timestamp merging wrong.
    preserve_source_timeline: bool,
    // Validated from capture-time job metadata or a normal-only corpus snapshot.
    remote_policy: Option<std::sync::Arc<openai_compatible::AudioPolicy>>,
    // What the audio is. Decides which preprocessing may touch it.
    purpose: crate::audio_enhance::AudioPurpose,
    // Set when audio entered through `AuthorizedProcessAudioInput` so Linux
    // child-process workers refuse private audio even outside an active
    // sensitive session (Astra P0 #1).
    restricted_audio_authority: bool,
}

impl DecodeHints {
    pub(crate) fn with_remote_policy(
        mut self,
        original: &Path,
        config: &Config,
    ) -> Result<Self, TranscribeError> {
        if effective_batch_engine(config) == "openai-compatible" {
            self.remote_policy = Some(std::sync::Arc::new(openai_compatible::authorize_audio(
                original, config,
            )?));
        }
        Ok(self)
    }

    pub fn from_candidates(priority: &[String], contextual: &[String]) -> Self {
        let mut seen = std::collections::HashSet::new();
        let mut priority_phrases = Vec::new();
        let mut contextual_phrases = Vec::new();

        for candidate in priority {
            if let Some(normalized) = normalize_decode_hint_candidate(candidate, true) {
                let key = normalized.to_ascii_lowercase();
                if seen.insert(key) {
                    priority_phrases.push(normalized);
                }
            }
            if priority_phrases.len() >= 8 {
                break;
            }
        }

        for candidate in contextual {
            if let Some(normalized) = normalize_decode_hint_candidate(candidate, false) {
                let key = normalized.to_ascii_lowercase();
                if seen.insert(key) {
                    contextual_phrases.push(normalized);
                }
            }
            if contextual_phrases.len() >= 6 {
                break;
            }
        }

        Self {
            priority_phrases,
            contextual_phrases,
            audio_format_extension: None,
            preserve_source_timeline: false,
            remote_policy: None,
            purpose: Default::default(),
            restricted_audio_authority: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.priority_phrases.is_empty() && self.contextual_phrases.is_empty()
    }

    pub fn with_additional_candidates(&self, priority: &[String], contextual: &[String]) -> Self {
        let mut merged_priority = self.priority_phrases.clone();
        merged_priority.extend(priority.iter().cloned());

        let mut merged_contextual = self.contextual_phrases.clone();
        merged_contextual.extend(contextual.iter().cloned());

        let mut merged = Self::from_candidates(&merged_priority, &merged_contextual);
        merged.audio_format_extension = self.audio_format_extension.clone();
        merged.preserve_source_timeline = self.preserve_source_timeline;
        merged.remote_policy = self.remote_policy.clone();
        merged.purpose = self.purpose;
        merged.restricted_audio_authority = self.restricted_audio_authority;
        merged
    }

    pub(crate) fn with_restricted_audio_authority(mut self, restricted: bool) -> Self {
        self.restricted_audio_authority = restricted;
        self
    }

    #[cfg_attr(
        not(any(feature = "engine-transcribe", feature = "engine-tinyasr")),
        allow(dead_code)
    )]
    pub(crate) fn restricted_audio_authority(&self) -> bool {
        self.restricted_audio_authority
    }

    pub(crate) fn with_audio_format_extension(mut self, extension: &str) -> Self {
        self.audio_format_extension = Some(extension.to_string());
        self
    }

    pub(crate) fn with_source_timeline(mut self) -> Self {
        self.preserve_source_timeline = true;
        self
    }

    pub(crate) fn with_purpose(mut self, purpose: crate::audio_enhance::AudioPurpose) -> Self {
        self.purpose = purpose;
        self
    }

    #[cfg_attr(
        all(
            not(any(
                feature = "whisper",
                feature = "engine-sherpa",
                feature = "engine-tinyasr"
            )),
            not(test)
        ),
        allow(dead_code)
    )]
    pub(crate) fn purpose(&self) -> crate::audio_enhance::AudioPurpose {
        self.purpose
    }

    pub(crate) fn audio_format_extension(&self) -> Option<&str> {
        self.audio_format_extension.as_deref()
    }

    /// The hints that change decoding. The format extension only selects a
    /// decoder, so a checkpoint fingerprint leaves it out.
    pub(crate) fn without_audio_format_extension(&self) -> Self {
        let mut hints = self.clone();
        hints.audio_format_extension = None;
        hints
    }

    pub(crate) fn debug_priority_phrases(&self) -> Vec<String> {
        self.priority_phrases.clone()
    }

    pub(crate) fn debug_contextual_phrases(&self) -> Vec<String> {
        self.contextual_phrases.clone()
    }

    #[cfg_attr(not(feature = "engine-tinyasr"), allow(dead_code))]
    fn combined_phrases(&self, limit: usize) -> Vec<String> {
        self.priority_phrases
            .iter()
            .chain(self.contextual_phrases.iter())
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn whisper_initial_prompt(&self) -> Option<String> {
        let phrases = self.combined_phrases(12);
        if phrases.is_empty() {
            return None;
        }
        Some(format!(
            "{DECODE_HINT_LEAD} {}. {DECODE_HINT_INSTRUCTION}",
            phrases.join(", ")
        ))
    }

    /// These hints without the names and terms, so Whisper gets no prompt.
    /// The clock and format fields stay.
    #[cfg_attr(not(feature = "whisper"), allow(dead_code))]
    pub(crate) fn without_prompt(&self) -> Self {
        Self {
            priority_phrases: Vec::new(),
            contextual_phrases: Vec::new(),
            ..self.clone()
        }
    }

    #[cfg(feature = "parakeet")]
    fn parakeet_local_boost_phrases(&self) -> Vec<String> {
        self.priority_phrases
            .iter()
            .take(8)
            .filter(|&phrase| {
                let has_digit = phrase.chars().any(|c| c.is_ascii_digit());
                let token_count = phrase.split_whitespace().count();
                has_digit || token_count > 1
            })
            .cloned()
            .collect()
    }
}

/// The fixed opening of the Whisper decode-hint prompt.
const DECODE_HINT_LEAD: &str = "Names and terms that may appear in this audio:";
/// The fixed closing sentence of the Whisper decode-hint prompt.
const DECODE_HINT_INSTRUCTION: &str = "Preserve spelling exactly when heard.";

#[cfg_attr(not(feature = "whisper"), allow(dead_code))]
fn echo_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

#[cfg_attr(not(feature = "whisper"), allow(dead_code))]
fn contains_run(words: &[String], run: &[String]) -> bool {
    !run.is_empty() && words.windows(run.len()).any(|window| window == run)
}

/// Whether a Whisper segment only reads the decode-hint `prompt` back
/// (#1430), such as `Alex Chen, X1. Preserve spelling exactly when heard.`
///
/// Every word of the segment must come from runs of the prompt's own words,
/// in prompt order within each run, and the segment must contain the whole
/// fixed lead or the whole fixed instruction. Speech never says those, so a
/// line that only names a hinted person or term is kept.
#[cfg_attr(not(feature = "whisper"), allow(dead_code))]
pub(crate) fn is_decode_prompt_echo(text: &str, prompt: &str) -> bool {
    let words = echo_words(text);
    let prompt_words = echo_words(prompt);
    if words.is_empty() {
        return false;
    }
    let anchored = contains_run(&words, &echo_words(DECODE_HINT_INSTRUCTION))
        || contains_run(&words, &echo_words(DECODE_HINT_LEAD));
    if !anchored {
        return false;
    }
    // Cover the segment with the longest prompt runs, left to right. A
    // repeated sentence is two runs.
    let mut at = 0;
    while at < words.len() {
        let longest = (0..prompt_words.len())
            .map(|start| {
                prompt_words[start..]
                    .iter()
                    .zip(&words[at..])
                    .take_while(|(prompt, said)| prompt == said)
                    .count()
            })
            .max()
            .unwrap_or(0);
        if longest == 0 {
            return false;
        }
        at += longest;
    }
    true
}

fn normalize_decode_hint_candidate(
    candidate: &str,
    allow_short_single_token: bool,
) -> Option<String> {
    let trimmed = candidate
        .trim()
        .trim_matches(|c: char| c == '"' || c == '\'')
        .trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "unknown"
            | "unknown speaker"
            | "speaker 0"
            | "speaker 1"
            | "speaker 2"
            | "speaker 3"
            | "unassigned"
    ) {
        return None;
    }
    if let Some((local, domain)) = trimmed.split_once('@') {
        if !local.is_empty() && domain.contains('.') {
            return None;
        }
    }

    let word_count = trimmed.split_whitespace().count();
    let has_signal = trimmed
        .chars()
        .any(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    if word_count == 1 {
        let len = trimmed.chars().count();
        if len < 3 && !trimmed.chars().any(|c| c.is_ascii_digit()) {
            return None;
        }
        if !allow_short_single_token && len < 5 && !trimmed.chars().any(|c| c.is_ascii_digit()) {
            return None;
        }
        if !has_signal && trimmed.chars().all(|c| c.is_ascii_lowercase()) {
            return None;
        }
    }

    Some(trimmed.to_string())
}

// ──────────────────────────────────────────────────────────────
// Transcription pipeline:
//
//   Input audio (.wav, .m4a, .mp3, .ogg)
//        │
//        ├─ .wav ──────────────────────────────────▶ engine
//        │
//        └─ .m4a/.mp3/.ogg ─▶ bounded ffmpeg decode ─▶ engine
//                                (to 16kHz mono PCM)
//
// Engines:
//   - auto (default): sherpa Parakeet v3 on ready Apple Silicon builds, else whisper
//   - whisper: whisper.cpp via whisper-rs, Apple Accelerate on M-series
//   - sherpa: in-process Parakeet v3 via the isolated sherpa plugin
//   - parakeet (retained): dormant parakeet.cpp subprocess preference
//
// Engine is selected via config.transcription.engine.
// Model must be downloaded first via `minutes setup`.
// ──────────────────────────────────────────────────────────────

/// Transcribe an audio file to text.
///
/// Dispatches to the engine configured in `config.transcription.engine`:
/// - `"auto"` (default): sherpa on ready Apple Silicon builds, else whisper
/// - `"whisper"`: whisper.cpp via whisper-rs
/// - `"sherpa"`: in-process Parakeet v3 via the isolated sherpa plugin
/// - `"parakeet"`: parakeet.cpp via subprocess
/// - `"apple-speech"`: currently live-transcript-only; batch/default paths
///   fall back to whisper until the experiment graduates
///
/// Handles ambient format conversion (m4a/mp3/ogg → PCM) via ffmpeg.
/// Both engines produce identical output format: `[M:SS] text` lines.
pub fn transcribe(audio_path: &Path, config: &Config) -> Result<TranscribeResult, TranscribeError> {
    transcribe_with_hints(audio_path, config, &DecodeHints::default())
}

pub fn transcribe_with_hints(
    audio_path: &Path,
    config: &Config,
    hints: &DecodeHints,
) -> Result<TranscribeResult, TranscribeError> {
    ensure_ambient_audio_path(audio_path)?;
    transcribe_dispatch(audio_path, config, hints)
}

pub(crate) fn ensure_ambient_audio_path(audio_path: &Path) -> Result<(), TranscribeError> {
    if crate::pipeline::is_reserved_private_audio_path(audio_path) {
        return Err(TranscribeError::UnsupportedFormat(
            "private audio tokens require the typed authorized entry point".into(),
        ));
    }
    Ok(())
}

pub(crate) fn transcribe_authorized_with_hints(
    input: &crate::pipeline::AuthorizedProcessAudioInput,
    content_type: crate::markdown::ContentType,
    config: &Config,
    hints: &DecodeHints,
) -> Result<TranscribeResult, TranscribeError> {
    input.verify_pipeline_binding().map_err(|error| {
        TranscribeError::UnsupportedFormat(format!("authorized audio failed revalidation: {error}"))
    })?;
    if input.format_extension() != "wav" {
        return Err(TranscribeError::UnsupportedFormat(
            "authorized private processing currently supports bounded WAV input only".into(),
        ));
    }
    let authorized_hints = hints.clone().with_restricted_audio_authority(true);
    match content_type {
        crate::markdown::ContentType::Meeting => {
            transcribe_meeting_with_hints_inner(input.processing_path(), config, &authorized_hints)
        }
        _ => transcribe_dispatch(input.processing_path(), config, &authorized_hints),
    }
}

/// One whole-file call through the batch dispatcher.
pub(crate) fn transcribe_dispatch(
    audio_path: &Path,
    config: &Config,
    hints: &DecodeHints,
) -> Result<TranscribeResult, TranscribeError> {
    BatchTranscriptionSession::new(config).transcribe(audio_path, hints)
}

#[cfg(feature = "engine-transcribe")]
struct ActiveTranscribeWorker {
    worker: crate::transcribe_worker::SupervisedTranscribeWorker,
    model_id: u64,
    catalog: &'static crate::transcribe_engine::CatalogModel,
    backend_used: String,
    plugin_version: String,
}

#[cfg(feature = "engine-tinyasr")]
struct ActiveTinyAsrWorker {
    worker: crate::tinyasr_worker::SupervisedTinyAsrWorker,
    pack: &'static crate::tinyasr_engine::TinyAsrPack,
}

/// Owns model state for one batch operation, never across meetings or configs.
/// Each plugin decode still creates a fresh stream; only model weights are reused.
struct BatchTranscriptionSession<'a> {
    config: &'a Config,
    front_end: crate::audio_enhance::AudioFrontEnd,
    #[cfg(feature = "whisper")]
    whisper: Option<whisper_rs::WhisperContext>,
    #[cfg(feature = "engine-sherpa")]
    sherpa: Option<crate::sherpa_plugin::PluginRecognizer>,
    #[cfg(feature = "engine-transcribe")]
    transcribe: Option<ActiveTranscribeWorker>,
    #[cfg(feature = "engine-transcribe")]
    transcribe_latched_failed: Option<String>,
    #[cfg(feature = "engine-tinyasr")]
    tinyasr: Option<ActiveTinyAsrWorker>,
    #[cfg(feature = "engine-tinyasr")]
    tinyasr_latched_failed: Option<String>,
}

impl<'a> BatchTranscriptionSession<'a> {
    fn new(config: &'a Config) -> Self {
        Self {
            config,
            front_end: Default::default(),
            #[cfg(feature = "whisper")]
            whisper: None,
            #[cfg(feature = "engine-sherpa")]
            sherpa: None,
            #[cfg(feature = "engine-transcribe")]
            transcribe: None,
            #[cfg(feature = "engine-transcribe")]
            transcribe_latched_failed: None,
            #[cfg(feature = "engine-tinyasr")]
            tinyasr: None,
            #[cfg(feature = "engine-tinyasr")]
            tinyasr_latched_failed: None,
        }
    }

    fn transcribe_whisper_reused(
        &mut self,
        audio_path: &Path,
        hints: &DecodeHints,
    ) -> Result<TranscribeResult, TranscribeError> {
        #[cfg(feature = "whisper")]
        {
            let samples = load_audio_samples_with_format(
                audio_path,
                hints.audio_format_extension(),
                self.config,
            )?;
            if self.whisper.is_none() {
                self.whisper = Some(load_whisper_context(self.config)?);
            }
            let ctx = self.whisper.as_ref().expect("whisper context loaded above");
            transcribe_whisper_samples(
                ctx,
                &samples,
                audio_path,
                self.config,
                hints,
                &mut self.front_end,
            )
        }
        #[cfg(not(feature = "whisper"))]
        {
            transcribe_whisper_dispatch(audio_path, self.config, hints, &mut self.front_end)
        }
    }

    fn transcribe(
        &mut self,
        audio_path: &Path,
        hints: &DecodeHints,
    ) -> Result<TranscribeResult, TranscribeError> {
        let config = self.config;
        let requested_engine = config.transcription.engine.as_str();
        let effective_engine = effective_batch_engine(config);
        if requested_engine != effective_engine && !requested_engine.eq_ignore_ascii_case("auto") {
            tracing::warn!(
                requested_engine,
                effective_engine,
                "requested batch transcription engine is unavailable; using fallback"
            );
        }
        match effective_engine {
            "openai-compatible" => openai_compatible::transcribe(audio_path, config, hints),
            "whisper" => {
                let mut result = self.transcribe_whisper_reused(audio_path, hints)?;
                if requested_engine.eq_ignore_ascii_case("transcribe") {
                    result.stats.transcribe_fell_back_to_whisper = true;
                    result.stats.engine_provenance = Some(EngineProvenance {
                        requested_engine: requested_engine.to_string(),
                        actual_engine: "whisper".to_string(),
                        model_id: Some(config.transcription.model.clone()),
                        model_sha256: None,
                        backend_used: None,
                        plugin_version: None,
                        fallback_reason: Some(transcribe_unavailable_reason(config).to_string()),
                        components: Vec::new(),
                    });
                } else if requested_engine.eq_ignore_ascii_case("tinyasr") {
                    result.stats.tinyasr_fell_back_to_whisper = true;
                    result.stats.engine_provenance = Some(EngineProvenance {
                        requested_engine: requested_engine.to_string(),
                        actual_engine: "whisper".to_string(),
                        model_id: Some(config.transcription.model.clone()),
                        model_sha256: None,
                        backend_used: None,
                        plugin_version: None,
                        fallback_reason: Some(tinyasr_unavailable_reason(config).to_string()),
                        components: Vec::new(),
                    });
                }
                Ok(result)
            }
            "parakeet" => {
                transcribe_parakeet_dispatch(audio_path, config, hints, &mut self.front_end)
            }
            "sherpa" => {
                // Whisper auto-fallback: sherpa is opt-in and needs its model. If the
                // engine isn't compiled in, or the model isn't installed, never break
                // the recording -- fall back to whisper (the bundled default). The
                // `sherpa_engine` path helpers are always compiled, so this check
                // works in any build.
                let model_dir = crate::sherpa_engine::model_dir(config);
                if !sherpa_selectable(config) {
                    tracing::warn!(
                        model_dir = %model_dir.display(),
                        compiled = cfg!(feature = "engine-sherpa"),
                        reason = sherpa_unavailable_reason(config),
                        "engine = \"sherpa\" selected but unavailable; falling back to whisper"
                    );
                } else {
                    // A corrupt model or a decode error can still fail after preflight.
                    match self.transcribe_sherpa(audio_path, hints) {
                        Ok(result) => return Ok(result),
                        Err(error) => {
                            #[cfg(feature = "engine-sherpa")]
                            {
                                self.sherpa = None;
                            }
                            tracing::warn!(
                                model_dir = %model_dir.display(),
                                %error,
                                "sherpa transcription failed after loading; falling back to whisper"
                            );
                        }
                    }
                }
                let mut result = self.transcribe_whisper_reused(audio_path, hints)?;
                result.stats.sherpa_fell_back_to_whisper = true;
                Ok(result)
            }
            "transcribe" => {
                let fallback_reason: String;
                #[cfg(feature = "engine-transcribe")]
                if let Some(ref latched) = self.transcribe_latched_failed {
                    fallback_reason = latched.clone();
                } else if !transcribe_selectable(config) {
                    let reason = transcribe_unavailable_reason(config);
                    tracing::warn!(
                        compiled = cfg!(feature = "engine-transcribe"),
                        reason,
                        "engine = \"transcribe\" selected but unavailable; falling back to whisper"
                    );
                    fallback_reason = reason.to_string();
                } else {
                    match self.transcribe_with_plugin(audio_path, hints) {
                        Ok(result) => return Ok(result),
                        Err(TranscribeError::EmptyAudio) => {
                            return Err(TranscribeError::EmptyAudio)
                        }
                        Err(TranscribeError::EmptyTranscript(n)) => {
                            return Err(TranscribeError::EmptyTranscript(n));
                        }
                        Err(TranscribeError::Cancelled(reason)) => {
                            // Never silently fall back to Whisper on explicit cancellation (Astra P1 #6/#8).
                            return Err(TranscribeError::Cancelled(reason));
                        }
                        Err(error) => {
                            if let Some(active) = self.transcribe.take() {
                                active.worker.shutdown();
                            }
                            let reason = error.to_string();
                            tracing::warn!(
                                %error,
                                "transcribe.cpp supervised worker failed; latching fallback to whisper for remainder of batch"
                            );
                            // Latch terminal worker failure so subsequent chunks
                            // do not incur repeated load/decode timeouts (Astra P1 #10).
                            self.transcribe_latched_failed = Some(reason.clone());
                            fallback_reason = reason;
                        }
                    }
                }
                #[cfg(not(feature = "engine-transcribe"))]
                {
                    fallback_reason = transcribe_unavailable_reason(config).to_string();
                }

                let mut result =
                    self.transcribe_whisper_reused(audio_path, hints)
                        .map_err(|whisper_err| {
                            TranscribeError::TranscriptionFailed(format!(
                                "transcribe failed ({fallback_reason}); Whisper fallback also failed ({whisper_err})"
                            ))
                        })?;
                result.stats.transcribe_fell_back_to_whisper = true;
                result.stats.engine_provenance = Some(EngineProvenance {
                    requested_engine: requested_engine.to_string(),
                    actual_engine: "whisper".to_string(),
                    model_id: Some(config.transcription.model.clone()),
                    model_sha256: None,
                    backend_used: None,
                    plugin_version: None,
                    fallback_reason: Some(fallback_reason),
                    components: Vec::new(),
                });
                Ok(result)
            }
            "tinyasr" => {
                let fallback_reason: String;
                #[cfg(feature = "engine-tinyasr")]
                if let Some(ref latched) = self.tinyasr_latched_failed {
                    fallback_reason = latched.clone();
                } else if !tinyasr_selectable(config) {
                    let reason = tinyasr_unavailable_reason(config);
                    tracing::warn!(
                        compiled = cfg!(feature = "engine-tinyasr"),
                        reason,
                        "engine = \"tinyasr\" selected but unavailable; falling back to whisper"
                    );
                    fallback_reason = reason.to_string();
                } else {
                    match self.transcribe_with_tinyasr(audio_path, hints) {
                        Ok(result) => return Ok(result),
                        Err(TranscribeError::EmptyAudio) => {
                            return Err(TranscribeError::EmptyAudio)
                        }
                        Err(TranscribeError::EmptyTranscript(n)) => {
                            return Err(TranscribeError::EmptyTranscript(n));
                        }
                        Err(TranscribeError::Cancelled(reason)) => {
                            return Err(TranscribeError::Cancelled(reason));
                        }
                        Err(error) => {
                            if let Some(active) = self.tinyasr.take() {
                                active.worker.shutdown();
                            }
                            let reason = error.to_string();
                            tracing::warn!(
                                %error,
                                "tinyasr supervised worker failed; latching fallback to whisper for remainder of batch"
                            );
                            self.tinyasr_latched_failed = Some(reason.clone());
                            fallback_reason = reason;
                        }
                    }
                }
                #[cfg(not(feature = "engine-tinyasr"))]
                {
                    fallback_reason = tinyasr_unavailable_reason(config).to_string();
                }

                let mut result =
                    self.transcribe_whisper_reused(audio_path, hints)
                        .map_err(|whisper_err| {
                            TranscribeError::TranscriptionFailed(format!(
                                "tinyasr failed ({fallback_reason}); Whisper fallback also failed ({whisper_err})"
                            ))
                        })?;
                result.stats.tinyasr_fell_back_to_whisper = true;
                result.stats.engine_provenance = Some(EngineProvenance {
                    requested_engine: requested_engine.to_string(),
                    actual_engine: "whisper".to_string(),
                    model_id: Some(config.transcription.model.clone()),
                    model_sha256: None,
                    backend_used: None,
                    plugin_version: None,
                    fallback_reason: Some(fallback_reason),
                    components: Vec::new(),
                });
                Ok(result)
            }
            "apple-speech" => {
                tracing::warn!(
                "apple-speech is experimental and live-transcript-only today — falling back to whisper for batch/default transcription"
            );
                transcribe_whisper_dispatch(audio_path, config, hints, &mut self.front_end)
            }
            other => {
                tracing::warn!(
                    engine = other,
                    "unknown transcription engine — falling back to whisper"
                );
                transcribe_whisper_dispatch(audio_path, config, hints, &mut self.front_end)
            }
        }
    }
}

/// Resolve retained or unavailable engine selections before either dispatch or
/// meeting chunk planning. Keeping this decision in one place prevents a stale
/// `engine = "parakeet"` setting from selecting Parakeet-specific chunking and
/// only falling back after model or transport work has begun.
pub(crate) fn effective_batch_engine(config: &Config) -> &str {
    let requested = config.transcription.engine.as_str();
    if requested.eq_ignore_ascii_case("auto") {
        return auto_transcription_engine_resolution(config).engine;
    }
    if (requested.eq_ignore_ascii_case("parakeet")
        && !crate::pipeline::parakeet_capability(cfg!(feature = "parakeet")).selectable)
        || requested.eq_ignore_ascii_case("apple-speech")
        // Sherpa was missing from this list, so a sherpa-to-whisper
        // substitution stayed invisible in the desktop artifact: the detector
        // in pipeline.rs compares the requested engine against this function,
        // and sherpa always answered "sherpa" no matter what actually ran.
        || (requested.eq_ignore_ascii_case("sherpa") && !sherpa_selectable(config))
        || (requested.eq_ignore_ascii_case("transcribe") && !transcribe_selectable(config))
        || (requested.eq_ignore_ascii_case("tinyasr") && !tinyasr_selectable(config))
    {
        "whisper"
    } else if requested.eq_ignore_ascii_case("openai-compatible") {
        "openai-compatible"
    } else {
        requested
    }
}

/// Return the transcription engine that batch/default transcription will
/// actually use after resolving unavailable or unsupported configured engines.
pub fn effective_transcription_engine(config: &Config) -> &str {
    effective_batch_engine(config)
}

/// The effective engine and stable, user-facing reason reported by health and
/// desktop settings. Auto resolution only checks build/platform flags, plugin
/// presence, and model files; it never loads a plugin or model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptionEngineResolution<'a> {
    pub engine: &'a str,
    pub reason: &'static str,
}

pub(crate) fn resolve_auto_transcription_engine(
    sherpa_compiled: bool,
    apple_silicon: bool,
    plugin_present: bool,
    model_present: bool,
) -> TranscriptionEngineResolution<'static> {
    if !sherpa_compiled {
        TranscriptionEngineResolution {
            engine: "whisper",
            reason: "whisper: sherpa not compiled",
        }
    } else if !apple_silicon {
        TranscriptionEngineResolution {
            engine: "whisper",
            reason: "whisper: sherpa auto-selection requires Apple Silicon",
        }
    } else if !plugin_present {
        TranscriptionEngineResolution {
            engine: "whisper",
            reason: "whisper: sherpa plugin not found beside the binary — install the macOS sherpa archive or the desktop app",
        }
    } else if !model_present {
        TranscriptionEngineResolution {
            engine: "whisper",
            reason: "whisper: parakeet model missing — run minutes setup",
        }
    } else {
        TranscriptionEngineResolution {
            engine: "sherpa",
            reason: "sherpa: model present",
        }
    }
}

/// Resolve what `engine = "auto"` would choose for this config, regardless of
/// the currently configured explicit engine. This is also used to label the
/// desktop's Auto option accurately.
pub fn auto_transcription_engine_resolution(
    config: &Config,
) -> TranscriptionEngineResolution<'static> {
    resolve_auto_transcription_engine(
        cfg!(feature = "engine-sherpa"),
        cfg!(all(target_os = "macos", target_arch = "aarch64")),
        sherpa_plugin_present(config),
        crate::sherpa_engine::model_files_present(&crate::sherpa_engine::model_dir(config)),
    )
}

/// Whether the desktop app should offer to install Parakeet v3: this build and
/// Mac can run it, the stock model is the only thing missing, the configured
/// engine would use it (`auto`, `sherpa`, or a saved `whisper` that installing
/// moves to `auto`), and Parakeet v3 covers the transcription language.
pub fn parakeet_install_offered(config: &Config) -> bool {
    parakeet_install_offered_for(
        &config.transcription.engine,
        cfg!(feature = "engine-sherpa") && cfg!(all(target_os = "macos", target_arch = "aarch64")),
        sherpa_plugin_present(config),
        crate::sherpa_engine::model_dir(config) == crate::sherpa_engine::default_model_dir(config),
        crate::sherpa_engine::model_files_present(&crate::sherpa_engine::model_dir(config)),
        crate::sherpa_engine::parakeet_v3_fits_language(
            config.transcription.language.as_deref(),
            &config.ui.language,
        ),
    )
}

fn parakeet_install_offered_for(
    engine: &str,
    runnable_here: bool,
    plugin_present: bool,
    default_model_dir: bool,
    model_present: bool,
    language_fits: bool,
) -> bool {
    ["auto", "whisper", "sherpa"]
        .iter()
        .any(|candidate| engine.eq_ignore_ascii_case(candidate))
        && runnable_here
        && plugin_present
        && default_model_dir
        && !model_present
        && language_fits
}

pub fn transcription_engine_resolution(config: &Config) -> TranscriptionEngineResolution<'_> {
    let requested = config.transcription.engine.as_str();
    if requested.eq_ignore_ascii_case("auto") {
        return auto_transcription_engine_resolution(config);
    }

    let engine = effective_batch_engine(config);
    let reason = if engine == "openai-compatible" {
        "remote batch transcription: explicitly configured; no fallback"
    } else if requested.eq_ignore_ascii_case("whisper") {
        "whisper: configured"
    } else if requested.eq_ignore_ascii_case("sherpa") && engine == "sherpa" {
        "sherpa: configured and available"
    } else if requested.eq_ignore_ascii_case("sherpa") && !cfg!(feature = "engine-sherpa") {
        "whisper: configured sherpa not compiled"
    } else if requested.eq_ignore_ascii_case("sherpa") && !sherpa_plugin_present(config) {
        "whisper: configured sherpa plugin missing"
    } else if requested.eq_ignore_ascii_case("sherpa")
        && !crate::sherpa_engine::model_files_present(&crate::sherpa_engine::model_dir(config))
    {
        "whisper: configured sherpa model missing"
    } else if requested.eq_ignore_ascii_case("sherpa") {
        "whisper: configured sherpa plugin could not be loaded"
    } else if requested.eq_ignore_ascii_case("transcribe") && engine == "transcribe" {
        "transcribe: configured and available"
    } else if requested.eq_ignore_ascii_case("transcribe") {
        transcribe_unavailable_reason(config)
    } else if requested.eq_ignore_ascii_case("tinyasr") && engine == "tinyasr" {
        "tinyasr: configured and available"
    } else if requested.eq_ignore_ascii_case("tinyasr") {
        tinyasr_unavailable_reason(config)
    } else if engine == "whisper" {
        "whisper: configured engine unavailable"
    } else {
        "configured engine selected"
    };
    TranscriptionEngineResolution { engine, reason }
}

#[cfg(feature = "parakeet")]
const PARAKEET_LONG_AUDIO_CHUNK_THRESHOLD_SECS: f64 = 60.0;
#[cfg(feature = "parakeet")]
const PARAKEET_LONG_AUDIO_CHUNK_SECS: usize = 45;
#[cfg(feature = "parakeet")]
const PARAKEET_NATIVE_VAD_CHUNK_THRESHOLD_SECS: f64 = 240.0;
#[cfg(feature = "parakeet")]
const PARAKEET_NATIVE_VAD_CHUNK_SECS: usize = 180;
#[cfg(feature = "parakeet")]
const PARAKEET_NATIVE_VAD_THRESHOLD: f32 = 0.5;

#[cfg(feature = "parakeet")]
fn fixed_length_chunks(total_samples: usize, max_chunk_samples: usize) -> Vec<(usize, usize)> {
    if total_samples == 0 || max_chunk_samples == 0 {
        return Vec::new();
    }

    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < total_samples {
        let end = (start + max_chunk_samples).min(total_samples);
        chunks.push((start, end));
        start = end;
    }
    chunks
}

#[cfg(feature = "parakeet")]
fn parakeet_chunk_ranges(
    total_samples: usize,
    audio_duration_secs: f64,
    has_native_vad: bool,
) -> Option<Vec<(usize, usize)>> {
    // Native Parakeet VAD lets us keep moderately long files intact, but the
    // offline models still become unreliable beyond roughly 4-5 minutes.
    let (threshold_secs, chunk_secs) = if has_native_vad {
        (
            PARAKEET_NATIVE_VAD_CHUNK_THRESHOLD_SECS,
            PARAKEET_NATIVE_VAD_CHUNK_SECS,
        )
    } else {
        (
            PARAKEET_LONG_AUDIO_CHUNK_THRESHOLD_SECS,
            PARAKEET_LONG_AUDIO_CHUNK_SECS,
        )
    };

    if audio_duration_secs <= threshold_secs {
        return None;
    }

    Some(fixed_length_chunks(total_samples, 16000 * chunk_secs))
}

#[cfg(feature = "parakeet")]
fn transcribe_chunk_ranges(
    samples: &[f32],
    chunk_ranges: &[(usize, usize)],
    audio_duration_secs: f64,
    config: &Config,
    hints: &DecodeHints,
) -> Result<Option<TranscribeResult>, TranscribeError> {
    let mut chunks = transcribe_chunk_lines(samples, chunk_ranges, 0, config, hints)?;
    chunks.stats.audio_duration_secs = audio_duration_secs;
    Ok(finish_chunk_lines(chunks))
}

/// Shift segment and word timings forward by `offset_secs` onto the source clock.
pub(crate) fn offset_segments(
    mut segments: Vec<TranscriptSegment>,
    offset_secs: f64,
) -> Vec<TranscriptSegment> {
    if offset_secs == 0.0 {
        return segments;
    }
    for segment in &mut segments {
        segment.start += offset_secs;
        segment.end += offset_secs;
        for word in &mut segment.words {
            word.start += offset_secs;
            word.end += offset_secs;
        }
    }
    segments
}

/// Shift a chunk's timestamped lines and segments onto the source clock.
///
/// Lines that match a segment in `chunk_result.segments` are formatted from
/// `segment.start + offset_secs` rather than adding `offset_secs` to the
/// already-floored `[m:ss]` prefix. Without that, a fractional chunk offset
/// (e.g. a VAD boundary at 10.7s) plus a fractional segment start (1.6s)
/// would render `[0:11]` while the segment sits at `12.3s` (`0:12`), causing
/// word-level speaker attribution to miss the segment lookup.
fn offset_chunk_result(
    chunk_result: TranscribeResult,
    offset_secs: f64,
    chunk_index: usize,
) -> (Vec<String>, Vec<TranscriptSegment>) {
    let mut lines = Vec::new();
    for (line, segment_idx) in line_segments(&chunk_result) {
        if let Some(idx) = segment_idx {
            let segment = &chunk_result.segments[idx];
            lines.push(format_timestamped_line(
                segment.start + offset_secs,
                &segment.text,
            ));
        } else {
            lines.extend(offset_timestamped_lines(
                std::iter::once(line),
                offset_secs,
                chunk_index,
            ));
        }
    }
    let segments = offset_segments(chunk_result.segments, offset_secs);
    (lines, segments)
}

/// Keep only the segments whose `[m:ss] text` line survived the cross-chunk
/// transcript cleanup pipeline, in document order.
fn correlate_chunk_segments(
    cleanup_lines: &[String],
    segments: Vec<TranscriptSegment>,
) -> Vec<TranscriptSegment> {
    if segments.is_empty() || cleanup_lines.is_empty() {
        return Vec::new();
    }
    let segment_lines: Vec<String> = segments
        .iter()
        .map(|seg| format_timestamped_line(seg.start, &seg.text))
        .collect();
    let mut slots: Vec<Option<TranscriptSegment>> = segments.into_iter().map(Some).collect();
    let mut si = 0usize;
    let mut kept = Vec::new();
    for cleaned in cleanup_lines {
        let Some(found) = segment_lines[si..].iter().position(|line| line == cleaned) else {
            continue;
        };
        if let Some(seg) = slots[si + found].take() {
            kept.push(seg);
        }
        si += found + 1;
    }
    kept
}

/// Timestamped lines from VAD chunks, before the transcript cleanup pipeline.
/// Line and segment times are on the source clock: `clock_offset` is the source
/// sample at which `samples` starts. Cleanup looks across chunk boundaries, so
/// it runs once over the whole recording in [`finish_chunk_lines`].
pub(crate) struct ChunkLines {
    pub(crate) lines: Vec<String>,
    pub(crate) segments: Vec<TranscriptSegment>,
    pub(crate) stats: FilterStats,
}

impl ChunkLines {
    pub(crate) fn add_stats(&mut self, other: &FilterStats) {
        self.stats.samples_after_silence_strip += other.samples_after_silence_strip;
        self.stats.raw_segments += other.raw_segments;
        self.stats.skipped_no_speech += other.skipped_no_speech;
        self.stats.after_no_speech_filter += other.after_no_speech_filter;
        self.stats.rescued_no_speech += other.rescued_no_speech;
        self.stats.prompt_echo_dropped += other.prompt_echo_dropped;
        self.stats.sherpa_fell_back_to_whisper |= other.sherpa_fell_back_to_whisper;
        self.stats.transcribe_fell_back_to_whisper |= other.transcribe_fell_back_to_whisper;
        self.stats.tinyasr_fell_back_to_whisper |= other.tinyasr_fell_back_to_whisper;
        self.stats.engine_provenance = merge_engine_provenance(
            self.stats.engine_provenance.take(),
            other.engine_provenance.clone(),
        );
    }
}

/// [`transcribe_chunk_lines_reporting`] without the report.
#[cfg(feature = "parakeet")]
fn transcribe_chunk_lines(
    samples: &[f32],
    chunk_ranges: &[(usize, usize)],
    clock_offset: usize,
    config: &Config,
    hints: &DecodeHints,
) -> Result<ChunkLines, TranscribeError> {
    transcribe_chunk_lines_reporting(
        samples,
        chunk_ranges,
        clock_offset,
        config,
        hints,
        &mut |_, _| {},
    )
}

/// Per-chunk config for meeting chunk rotation: whole-recording `min_words`
/// must not reject short individual turns (e.g. a 1-word "Yeah." chunk when
/// `min_words = 3`), which would either silently drop the turn or trigger a
/// spurious Sherpa->Whisper fallback on every brief reply. Whole-recording
/// `min_words` is enforced once over the assembled transcript instead.
fn per_chunk_transcription_config(config: &Config) -> Config {
    let mut chunk_config = config.clone();
    chunk_config.transcription.min_words = chunk_config.transcription.min_words.min(1);
    chunk_config
}

pub(crate) fn meets_meeting_min_words(result: &TranscribeResult, config: &Config) -> bool {
    result.stats.final_words >= config.transcription.min_words
}

/// Whether in-process Sherpa has its own Silero neural VAD available.
///
/// When Silero VAD is present, `sherpa_engine` already segments full
/// recordings with neural speech detection (`threshold = 0.2`), 200 ms
/// padding, and 30 s low-energy splits inside one reused recognizer.
/// Pre-slicing audio through `detect_meeting_vad_chunks`'s 4x RMS energy gate
/// drops quiet/far-field speakers and chops word onsets before Silero ever
/// hears the audio.
pub(crate) fn sherpa_uses_native_vad(config: &Config) -> bool {
    effective_batch_engine(config) == "sherpa" && crate::sherpa_engine::silero_vad_available(config)
}

/// One call per chunk through the batch dispatcher, for engines other than
/// in-process Whisper. Whisper decodes groups of chunks: see
/// [`MeetingGroupDecoder`]. After each chunk, also a chunk with no speech,
/// `finished(index, lines)` gets that chunk's lines. `index` is the chunk's
/// place in `chunk_ranges`.
fn transcribe_chunk_lines_reporting(
    samples: &[f32],
    chunk_ranges: &[(usize, usize)],
    clock_offset: usize,
    config: &Config,
    hints: &DecodeHints,
    finished: &mut dyn FnMut(usize, &ChunkLines),
) -> Result<ChunkLines, TranscribeError> {
    let chunk_config = per_chunk_transcription_config(config);
    let mut session = BatchTranscriptionSession::new(&chunk_config);
    let mut out = ChunkLines {
        lines: Vec::new(),
        segments: Vec::new(),
        stats: FilterStats::default(),
    };

    for (chunk_index, &(start_sample, end_sample)) in chunk_ranges.iter().enumerate() {
        let lines = transcribe_one_chunk(
            &mut session,
            samples,
            chunk_index,
            (start_sample, end_sample),
            clock_offset,
            hints,
        )?;
        finished(chunk_index, &lines);
        out.add_stats(&lines.stats);
        out.lines.extend(lines.lines);
        out.segments.extend(lines.segments);
    }

    Ok(out)
}

/// The lines of one chunk through the batch dispatcher. No lines for an
/// empty chunk or a chunk without speech.
fn transcribe_one_chunk(
    session: &mut BatchTranscriptionSession<'_>,
    samples: &[f32],
    chunk_index: usize,
    (start_sample, end_sample): (usize, usize),
    clock_offset: usize,
    hints: &DecodeHints,
) -> Result<ChunkLines, TranscribeError> {
    let mut out = ChunkLines {
        lines: Vec::new(),
        segments: Vec::new(),
        stats: FilterStats::default(),
    };
    let chunk_samples = &samples[start_sample..end_sample];
    if chunk_samples.is_empty() {
        return Ok(out);
    }

    let mut tmp_wav = crate::pipeline::PrivateAudioTempFile::new("minutes-meeting-chunk-", ".wav")
        .map_err(TranscribeError::Io)?;
    write_wav_16k_mono_to_writer(tmp_wav.prepare_for_write()?, chunk_samples)?;
    tmp_wav.finish_write().map_err(TranscribeError::Io)?;
    let processing_path = tmp_wav.processing_path();
    let chunk_hints = hints.clone().with_audio_format_extension("wav");

    let chunk_result = match session.transcribe(&processing_path, &chunk_hints) {
        Ok(result) => result,
        Err(TranscribeError::EmptyAudio) | Err(TranscribeError::EmptyTranscript(_)) => {
            tracing::debug!(
                chunk_index,
                start_sample,
                end_sample,
                "skipping empty VAD chunk"
            );
            return Ok(out);
        }
        Err(error) => return Err(error),
    };
    let chunk_offset_secs = (clock_offset + start_sample) as f64 / 16000.0;
    out.stats = chunk_result.stats.clone();
    let (lines, segments) = offset_chunk_result(chunk_result, chunk_offset_secs, chunk_index);
    out.lines = lines;
    out.segments = segments;
    Ok(out)
}

/// Run the transcript cleanup pipeline over all chunk lines. `None` when no
/// chunk produced text, so the caller can fall back to the whole file.
pub(crate) fn finish_chunk_lines(chunks: ChunkLines) -> Option<TranscribeResult> {
    let ChunkLines {
        lines: all_lines,
        segments,
        stats: mut aggregate,
    } = chunks;
    if all_lines.is_empty() {
        return None;
    }

    let cleanup = run_transcript_cleanup_pipeline(all_lines);
    aggregate.after_dedup = cleanup.after(TranscriptCleanupStage::DedupSegments);
    aggregate.after_interleaved = cleanup.after(TranscriptCleanupStage::DedupInterleaved);
    aggregate.after_script_filter = cleanup.after(TranscriptCleanupStage::StripForeignScript);
    aggregate.after_noise_markers = cleanup.after(TranscriptCleanupStage::CollapseNoiseMarkers);
    aggregate.after_trailing_trim = cleanup.after(TranscriptCleanupStage::TrimTrailingNoise);

    let segments = correlate_chunk_segments(&cleanup.lines, segments);

    let text = if cleanup.lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", cleanup.lines.join("\n"))
    };
    aggregate.final_words = text.split_whitespace().count();

    Some(TranscribeResult {
        text,
        stats: aggregate,
        segments,
        acoustic_confidence: Vec::new(),
        detected_language: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "whisper"), allow(dead_code))]
enum ChunkTranscriptionStrategy {
    SharedWhisperContext,
    DispatchPerChunk,
}

#[cfg_attr(not(feature = "whisper"), allow(dead_code))]
fn chunk_transcription_strategy(config: &Config) -> ChunkTranscriptionStrategy {
    if cfg!(feature = "whisper") && effective_batch_engine(config) == "whisper" {
        ChunkTranscriptionStrategy::SharedWhisperContext
    } else {
        ChunkTranscriptionStrategy::DispatchPerChunk
    }
}

pub(crate) fn should_bypass_meeting_chunk_rotation(
    config: &Config,
    private_audio_available: bool,
) -> bool {
    let effective = effective_batch_engine(config);
    // Remote uploads use their own byte limit and source clock, never VAD spans.
    if effective == "openai-compatible" {
        return true;
    }
    // When Silero VAD is installed, let `transcribe` consume Silero-planned
    // meeting chunks (preserving quiet speakers and silence short-circuit)
    // instead of bypassing VAD completely (Astra P1 #9).
    #[cfg(feature = "whisper")]
    if (effective == "transcribe" || effective == "tinyasr")
        && resolve_vad_model_path(config).is_some()
    {
        return false;
    }
    !private_audio_available
        && chunk_transcription_strategy(config) == ChunkTranscriptionStrategy::DispatchPerChunk
}

/// The VAD group target for meeting transcription with `config`: Whisper
/// packs chunks into groups, `transcribe` packs Silero chunks up to 55 s
/// (safely inside the 60 s plugin ceiling), and other engines keep one call
/// per chunk (0).
pub(crate) fn meeting_group_target(config: &Config) -> usize {
    if matches!(effective_batch_engine(config), "transcribe" | "tinyasr") {
        return 16_000 * 55;
    }
    match chunk_transcription_strategy(config) {
        ChunkTranscriptionStrategy::SharedWhisperContext => {
            crate::decode_groups::whisper_group_target_samples()
        }
        ChunkTranscriptionStrategy::DispatchPerChunk => 0,
    }
}

/// Minimum audio length (8 s) and word count (10 words) required before
/// locking Whisper's auto-detected language across subsequent meeting decode
/// groups and short retries. Matches whole-file `whisper.cpp` (which detects
/// language once on the opening window) and prevents 1-30 s meeting chunks
/// from drifting into wrong languages (e.g. Welsh on accented English).
#[cfg_attr(not(any(feature = "whisper", test)), allow(dead_code))]
const MEETING_LANG_LOCK_MIN_SAMPLES: usize = 8 * 16_000;
#[cfg_attr(not(any(feature = "whisper", test)), allow(dead_code))]
const MEETING_LANG_LOCK_MIN_WORDS: usize = 10;

#[cfg_attr(not(any(feature = "whisper", test)), allow(dead_code))]
fn detected_meeting_language_to_lock(
    audio_samples: usize,
    result: &TranscribeResult,
) -> Option<String> {
    if audio_samples < MEETING_LANG_LOCK_MIN_SAMPLES
        || result.stats.final_words < MEETING_LANG_LOCK_MIN_WORDS
    {
        return None;
    }
    let lang = result
        .detected_language
        .as_deref()
        .map(str::trim)
        .filter(|lang| !lang.is_empty())?;
    let has_loop = result
        .text
        .lines()
        .any(|line| whisper_guard::segments::find_repetition_loop(line).is_some());
    if has_loop {
        return None;
    }
    Some(lang.to_string())
}

/// One Whisper call through the batch path, with its per-call settings and
/// cleanup. Times are relative to the start of `audio`.
#[cfg(feature = "whisper")]
struct WhisperCall<'a> {
    ctx: &'a whisper_rs::WhisperContext,
    config: &'a Config,
    hints: &'a DecodeHints,
    detected_language: Option<String>,
    front_end: &'a mut crate::audio_enhance::AudioFrontEnd,
}

#[cfg(feature = "whisper")]
impl crate::decode_groups::AudioDecoder for WhisperCall<'_> {
    fn decode(
        &mut self,
        audio: &[f32],
    ) -> Result<Option<crate::decode_groups::DecodedAudio>, TranscribeError> {
        self.decode_with(audio, self.hints, false)
    }

    /// A chunk decoded again alone gets no prompt: short lone chunks are
    /// where Whisper read the prompt back as speech (#1430).
    fn decode_retry(
        &mut self,
        audio: &[f32],
    ) -> Result<Option<crate::decode_groups::DecodedAudio>, TranscribeError> {
        let hints = self.hints.without_prompt();
        self.decode_with(audio, &hints, true)
    }
}

#[cfg(feature = "whisper")]
impl WhisperCall<'_> {
    fn decode_with(
        &mut self,
        audio: &[f32],
        hints: &DecodeHints,
        is_retry: bool,
    ) -> Result<Option<crate::decode_groups::DecodedAudio>, TranscribeError> {
        let language_override = if self.config.transcription.language.is_some() {
            None
        } else {
            self.detected_language.as_deref()
        };
        match transcribe_whisper_samples_on_clock(
            self.ctx,
            audio,
            Path::new("<decode-group>"),
            self.config,
            hints,
            DECODE_GROUP_CLOCK,
            language_override,
            self.front_end,
        ) {
            Ok(result) => {
                if self.config.transcription.language.is_none()
                    && self.detected_language.is_none()
                    && !is_retry
                {
                    if let Some(lang) = detected_meeting_language_to_lock(audio.len(), &result) {
                        tracing::info!(
                            language = %lang,
                            words = result.stats.final_words,
                            "locked Whisper meeting language from decode group"
                        );
                        self.detected_language = Some(lang);
                    }
                }
                Ok(Some(crate::decode_groups::DecodedAudio {
                    segments: timed_lines(&result),
                    stats: result.stats,
                }))
            }
            Err(TranscribeError::EmptyAudio) | Err(TranscribeError::EmptyTranscript(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// The lines of one call with their times. A line that is a segment has the
/// exact times of that segment ([`line_segments`]). A line that cleanup
/// changed has only its `[m:ss]` label: it starts somewhere in that second.
/// Lines without a time label, such as cleanup annotations, are dropped, as
/// they were in the per-chunk path.
#[cfg(any(feature = "whisper", test))]
fn timed_lines(result: &TranscribeResult) -> Vec<crate::decode_groups::TimedText> {
    use crate::decode_groups::TimedText;
    line_segments(result)
        .into_iter()
        .filter_map(|(line, segment)| match segment {
            Some(index) => {
                let segment = &result.segments[index];
                Some(TimedText {
                    start: segment.start,
                    end: segment.end,
                    text: segment.text.clone(),
                    words: segment.words.clone(),
                })
            }
            None => {
                let start = label_secs(line)? as f64;
                Some(TimedText {
                    start,
                    end: start + 1.0,
                    text: labelled_text(line)?.to_owned(),
                    words: Vec::new(),
                })
            }
        })
        .collect()
}

/// The meeting decoder shared by the whole-file pass, checkpoint spans and
/// gap fills, so that all three decode a group the same way. Whisper decodes
/// each group in one call with the loop guard, and loads its model once per
/// decoder. Other engines decode one chunk per call. Config is frozen by the
/// caller.
#[derive(Default)]
pub(crate) struct MeetingGroupDecoder {
    #[cfg(feature = "whisper")]
    whisper: Option<whisper_rs::WhisperContext>,
    #[cfg(feature = "whisper")]
    front_end: crate::audio_enhance::AudioFrontEnd,
}

impl MeetingGroupDecoder {
    /// Whether this decoder holds a loaded model.
    pub(crate) fn model_loaded(&self) -> bool {
        #[cfg(feature = "whisper")]
        return self.whisper.is_some();
        #[cfg(not(feature = "whisper"))]
        false
    }

    /// Lines for `groups` of `samples`, on the source clock. `offset` is the
    /// source sample at which `samples` starts.
    pub(crate) fn transcribe(
        &mut self,
        samples: &[f32],
        groups: &[crate::decode_groups::DecodeGroup],
        offset: usize,
        config: &Config,
        hints: &DecodeHints,
    ) -> Result<ChunkLines, TranscribeError> {
        self.transcribe_reporting(samples, groups, offset, config, hints, &mut |_, _| {})
    }

    /// [`transcribe`](Self::transcribe), and `finished(index, lines)` after
    /// each group, before the next group starts. `index` is the group's place
    /// in `groups`.
    pub(crate) fn transcribe_reporting(
        &mut self,
        samples: &[f32],
        groups: &[crate::decode_groups::DecodeGroup],
        offset: usize,
        config: &Config,
        hints: &DecodeHints,
        finished: &mut dyn FnMut(usize, &ChunkLines),
    ) -> Result<ChunkLines, TranscribeError> {
        #[cfg(feature = "whisper")]
        if chunk_transcription_strategy(config) == ChunkTranscriptionStrategy::SharedWhisperContext
        {
            if self.whisper.is_none() {
                self.whisper = Some(load_whisper_context(config)?);
            }
            let mut call = WhisperCall {
                ctx: self.whisper.as_ref().expect("context loaded above"),
                config,
                hints,
                detected_language: None,
                front_end: &mut self.front_end,
            };
            return crate::decode_groups::decode_groups_reporting(
                &mut call, samples, groups, offset, finished,
            );
        }
        // One call per chunk, in one batch session. A group is finished
        // when its last chunk is.
        let mut chunks = Vec::new();
        let mut last_chunk_of = Vec::new();
        for (index, group) in groups.iter().enumerate() {
            chunks.extend(group.chunks.iter().copied());
            last_chunk_of.push((chunks.len() - 1, index));
        }
        let mut group_lines = ChunkLines {
            lines: Vec::new(),
            segments: Vec::new(),
            stats: FilterStats::default(),
        };
        let mut ends = last_chunk_of.into_iter().peekable();
        transcribe_chunk_lines_reporting(
            samples,
            &chunks,
            offset,
            config,
            hints,
            &mut |chunk, lines| {
                group_lines.add_stats(&lines.stats);
                group_lines.lines.extend(lines.lines.iter().cloned());
                group_lines.segments.extend(lines.segments.iter().cloned());
                if let Some(&(last, group)) = ends.peek() {
                    if last == chunk {
                        ends.next();
                        finished(group, &group_lines);
                        group_lines = ChunkLines {
                            lines: Vec::new(),
                            segments: Vec::new(),
                            stats: FilterStats::default(),
                        };
                    }
                }
            },
        )
    }
}

/// Meeting-specialized transcription path that can split long recordings at
/// natural pauses before dispatching to the active ASR backend.
pub fn transcribe_meeting(
    audio_path: &Path,
    config: &Config,
) -> Result<TranscribeResult, TranscribeError> {
    transcribe_meeting_with_hints(audio_path, config, &DecodeHints::default())
}

pub fn transcribe_meeting_with_hints(
    audio_path: &Path,
    config: &Config,
    hints: &DecodeHints,
) -> Result<TranscribeResult, TranscribeError> {
    ensure_ambient_audio_path(audio_path)?;
    transcribe_meeting_with_hints_inner(audio_path, config, hints)
}

fn transcribe_meeting_with_hints_inner(
    audio_path: &Path,
    config: &Config,
    hints: &DecodeHints,
) -> Result<TranscribeResult, TranscribeError> {
    if effective_batch_engine(config) == "openai-compatible" {
        return transcribe_dispatch(audio_path, config, hints);
    }
    let samples =
        load_audio_samples_with_format(audio_path, hints.audio_format_extension(), config)?;
    transcribe_meeting_samples(audio_path, &samples, config, hints)
}

/// With fewer VAD chunks, the meeting path transcribes the whole file in one
/// call.
pub(crate) const MIN_MEETING_CHUNKS: usize = 2;

/// The meeting path after decode. `samples` are `audio_path`'s canonical
/// 16 kHz mono samples; the whole-file fallbacks still read `audio_path`.
pub(crate) fn transcribe_meeting_samples(
    audio_path: &Path,
    samples: &[f32],
    config: &Config,
    hints: &DecodeHints,
) -> Result<TranscribeResult, TranscribeError> {
    // Remote chunking preserves the complete source clock and exact segments.
    // Never run VAD rotation or its whole-file fallback on uploaded audio.
    if effective_batch_engine(config) == "openai-compatible" {
        return openai_compatible::transcribe(audio_path, config, hints);
    }

    if sherpa_uses_native_vad(config) {
        let audio_duration_secs = samples.len() as f64 / 16000.0;
        tracing::info!(
            engine = %config.transcription.engine,
            audio_secs = format!("{:.1}", audio_duration_secs),
            "sherpa meeting transcription using native Silero VAD segmentation"
        );
        return transcribe_dispatch(audio_path, config, hints);
    }

    let (plan, vad_source) = plan_meeting_decode_chunks(samples, config);
    transcribe_meeting_samples_with_plan(audio_path, samples, config, hints, plan, vad_source)
}

/// Same as [`transcribe_meeting_samples`], reusing a pre-computed decode plan
/// (avoids running Silero VAD twice when called as fallback from checkpointing).
pub(crate) fn transcribe_meeting_samples_with_plan(
    audio_path: &Path,
    samples: &[f32],
    config: &Config,
    hints: &DecodeHints,
    plan: crate::decode_groups::DecodePlan,
    vad_source: &'static str,
) -> Result<TranscribeResult, TranscribeError> {
    let audio_duration_secs = samples.len() as f64 / 16000.0;
    if sherpa_uses_native_vad(config) {
        return transcribe_dispatch(audio_path, config, hints);
    }

    if plan.chunk_count() < MIN_MEETING_CHUNKS {
        return transcribe_dispatch(audio_path, config, hints);
    }

    // Per-chunk subprocess dispatch needs an exact anonymous-audio capability.
    // Windows deliberately has no named-plaintext substitute. In-process
    // engines such as Sherpa can safely consume the already-authorized source
    // as one recording, so bypass rotation instead of failing before decode.
    if should_bypass_meeting_chunk_rotation(
        config,
        crate::pipeline::private_audio_processing_available(),
    ) {
        tracing::info!(
            engine = %config.transcription.engine,
            "secure private-audio chunk rotation is unavailable; transcribing the original recording"
        );
        return transcribe_dispatch(audio_path, config, hints);
    }

    tracing::info!(
        chunks = plan.chunk_count(),
        groups = plan.groups().len(),
        vad = vad_source,
        audio_secs = format!("{:.1}", audio_duration_secs),
        "meeting transcription using VAD-driven chunk rotation"
    );

    let mut lines =
        MeetingGroupDecoder::default().transcribe(samples, plan.groups(), 0, config, hints)?;
    lines.stats.audio_duration_secs = audio_duration_secs;
    if let Some(result) = finish_chunk_lines(lines) {
        if meets_meeting_min_words(&result, config) {
            return Ok(result);
        }
    }

    transcribe_dispatch(audio_path, config, hints)
}

/// Whisper transcription path (existing behavior).
fn transcribe_whisper_dispatch(
    audio_path: &Path,
    config: &Config,
    hints: &DecodeHints,
    front_end: &mut crate::audio_enhance::AudioFrontEnd,
) -> Result<TranscribeResult, TranscribeError> {
    // Step 1: Load audio as 16kHz mono f32 PCM samples
    let samples =
        load_audio_samples_with_format(audio_path, hints.audio_format_extension(), config)?;

    // Step 3: Transcribe
    #[cfg(feature = "whisper")]
    {
        let ctx = load_whisper_context(config)?;
        transcribe_whisper_samples(&ctx, &samples, audio_path, config, hints, front_end)
    }

    #[cfg(not(feature = "whisper"))]
    {
        // `parakeet` implies `whisper`, so a retained Parakeet preference can
        // never reach the featureless placeholder path. Keep the longstanding
        // no-engine diagnostic for deliberately featureless development builds.
        let stats = FilterStats {
            audio_duration_secs: samples.len() as f64 / 16000.0,
            ..Default::default()
        };
        let _ = config;
        let _ = hints;
        let _ = front_end;
        let duration_secs = samples.len() as f64 / 16000.0;
        let text = format!(
            "[Transcription placeholder — whisper feature not enabled]\n\
             Audio file: {}\n\
             Duration: {:.1}s ({} samples at 16kHz)\n\
             \n\
             Build with `cargo build --features whisper` and download a model\n\
             via `minutes setup` to enable real transcription.",
            crate::pipeline::private_audio_diagnostic_label(audio_path),
            duration_secs,
            samples.len(),
        );
        Ok(TranscribeResult {
            text,
            stats,
            segments: vec![],
            acoustic_confidence: Vec::new(),
            detected_language: None,
        })
    }
}

/// Parakeet transcription path (subprocess-based).
fn transcribe_parakeet_dispatch(
    audio_path: &Path,
    config: &Config,
    hints: &DecodeHints,
    front_end: &mut crate::audio_enhance::AudioFrontEnd,
) -> Result<TranscribeResult, TranscribeError> {
    #[cfg(feature = "parakeet")]
    {
        if !crate::pipeline::private_audio_processing_supported() {
            tracing::warn!(
                "Parakeet cannot receive secure private audio on this platform; falling back to Whisper"
            );
            return transcribe_whisper_dispatch(audio_path, config, hints, front_end);
        }
        if !crate::pipeline::parakeet_private_audio_transport_supported() {
            tracing::warn!(
                "Parakeet's pathname-only CLI cannot receive secure private audio on this platform; falling back to Whisper"
            );
            return transcribe_whisper_dispatch(audio_path, config, hints, front_end);
        }
        if !crate::pipeline::private_audio_processing_available() {
            tracing::warn!(
                "Parakeet cannot create secure private audio at runtime; falling back to Whisper"
            );
            return transcribe_whisper_dispatch(audio_path, config, hints, front_end);
        }
        if !crate::parakeet::valid_model(&config.transcription.parakeet_model) {
            return Err(TranscribeError::ParakeetFailed(format!(
                "unknown parakeet model '{}'. Valid: {}",
                config.transcription.parakeet_model,
                crate::config::VALID_PARAKEET_MODELS.join(", ")
            )));
        }
        let samples =
            load_audio_samples_with_format(audio_path, hints.audio_format_extension(), config)?;
        let audio_duration_secs = samples.len() as f64 / 16000.0;
        let native_vad_path = resolve_parakeet_native_vad_path(config);
        let chunk_ranges = crate::pipeline::parakeet_private_audio_transport_supported()
            .then(|| {
                parakeet_chunk_ranges(
                    samples.len(),
                    audio_duration_secs,
                    native_vad_path.is_some(),
                )
            })
            .flatten();
        if let Some(chunk_ranges) = chunk_ranges {
            let chunk_secs = if native_vad_path.is_some() {
                PARAKEET_NATIVE_VAD_CHUNK_SECS
            } else {
                PARAKEET_LONG_AUDIO_CHUNK_SECS
            };
            tracing::info!(
                chunks = chunk_ranges.len(),
                audio_secs = format!("{:.1}", audio_duration_secs),
                chunk_secs,
                native_vad = native_vad_path.is_some(),
                "chunking long parakeet transcription to avoid monolithic decode"
            );
            if let Some(result) = transcribe_chunk_ranges(
                &samples,
                &chunk_ranges,
                audio_duration_secs,
                config,
                hints,
            )? {
                return Ok(result);
            }
            return Err(TranscribeError::EmptyTranscript(
                config.transcription.min_words,
            ));
        }
        transcribe_with_parakeet(audio_path, config, hints)
    }

    #[cfg(not(feature = "parakeet"))]
    {
        tracing::warn!("Parakeet is not compiled into this build; falling back to Whisper");
        transcribe_whisper_dispatch(audio_path, config, hints, front_end)
    }
}

/// Whether `engine = "transcribe"` is compiled in, its trusted plugin artifact
/// exists, its configured backend is valid on this platform, its curated GGUF
/// catalog model fits the configured language, and the model is installed on
/// disk. Never loads a plugin or spawns a worker.
pub fn transcribe_selectable(config: &Config) -> bool {
    if !cfg!(feature = "engine-transcribe") || !transcribe_plugin_present() {
        return false;
    }
    if crate::transcribe_engine::backend_supported_on_this_platform(
        &config.transcription.transcribe_backend,
    )
    .is_err()
    {
        return false;
    }
    let Some(model) = crate::transcribe_engine::configured_catalog_model(config) else {
        return false;
    };
    if !crate::transcribe_engine::model_fits_language(
        model,
        config.transcription.language.as_deref(),
    ) {
        return false;
    }
    crate::transcribe_engine::model_installed_fast(config, model)
}

#[cfg(feature = "engine-transcribe")]
pub fn transcribe_plugin_present() -> bool {
    crate::transcribe_plugin::plugin_available()
}

#[cfg(not(feature = "engine-transcribe"))]
pub fn transcribe_plugin_present() -> bool {
    false
}

/// Whether the desktop Settings UI should offer the one-click GGUF model
/// installer for `engine = "transcribe"`.
pub fn transcribe_install_offered(config: &Config) -> bool {
    if !cfg!(feature = "engine-transcribe") || !transcribe_plugin_present() {
        return false;
    }
    let Some(model) = crate::transcribe_engine::configured_catalog_model(config) else {
        return false;
    };
    !crate::transcribe_engine::model_installed_fast(config, model)
}

/// Stable user-facing reason why `engine = "transcribe"` is unavailable.
pub fn transcribe_unavailable_reason(config: &Config) -> &'static str {
    if !cfg!(feature = "engine-transcribe") {
        "whisper: configured transcribe engine not compiled"
    } else if !transcribe_plugin_present() {
        "whisper: configured transcribe plugin missing"
    } else if crate::transcribe_engine::backend_supported_on_this_platform(
        &config.transcription.transcribe_backend,
    )
    .is_err()
    {
        "whisper: configured transcribe backend unsupported on this platform"
    } else if crate::transcribe_engine::configured_catalog_model(config).is_none() {
        "whisper: configured transcribe model not in verified catalog"
    } else if let Some(model) = crate::transcribe_engine::configured_catalog_model(config) {
        if !crate::transcribe_engine::model_fits_language(
            model,
            config.transcription.language.as_deref(),
        ) {
            "whisper: configured language unsupported by transcribe catalog model"
        } else if !crate::transcribe_engine::model_installed_fast(config, model) {
            "whisper: configured transcribe model missing: run `minutes setup --transcribe`"
        } else {
            "whisper: configured transcribe worker failed"
        }
    } else {
        "whisper: configured transcribe engine unavailable"
    }
}

/// Whether `engine = "tinyasr"` is compiled in, its supervised worker binary
/// exists, its configured pack is in the catalog, fits the configured language,
/// and is completely installed on disk. Never spawns a worker.
pub fn tinyasr_selectable(config: &Config) -> bool {
    if !cfg!(feature = "engine-tinyasr") || !tinyasr_worker_present() {
        return false;
    }
    let Some(pack) = crate::tinyasr_engine::configured_pack(config) else {
        return false;
    };
    if !crate::tinyasr_engine::pack_fits_language(pack, config.transcription.language.as_deref()) {
        return false;
    }
    crate::tinyasr_engine::pack_installed_fast(config, pack)
}

/// Whether a trusted `minutes-tinyasr-worker` executable is present on disk.
pub fn tinyasr_worker_present() -> bool {
    crate::tinyasr_engine::worker_available()
}

/// Stable user-facing reason why `engine = "tinyasr"` is unavailable.
pub fn tinyasr_unavailable_reason(config: &Config) -> &'static str {
    if !cfg!(feature = "engine-tinyasr") {
        "whisper: configured tinyasr engine not compiled"
    } else if !tinyasr_worker_present() {
        "whisper: configured tinyasr worker binary missing"
    } else if crate::tinyasr_engine::configured_pack(config).is_none() {
        "whisper: configured tinyasr pack not in verified catalog"
    } else if let Some(pack) = crate::tinyasr_engine::configured_pack(config) {
        if !crate::tinyasr_engine::pack_fits_language(
            pack,
            config.transcription.language.as_deref(),
        ) {
            "whisper: configured language unsupported by tinyasr pack"
        } else if !crate::tinyasr_engine::pack_installed_fast(config, pack) {
            "whisper: configured tinyasr pack missing: run `minutes setup --tinyasr`"
        } else {
            "whisper: configured tinyasr worker failed"
        }
    } else {
        "whisper: configured tinyasr engine unavailable"
    }
}

/// Whether sherpa can actually run: compiled in, model installed, plugin
/// loadable.
///
/// Since #685 the engine lives in a dlopened plugin, so being compiled in no
/// longer implies being runnable. This is the single predicate behind both the
/// dispatch and `effective_batch_engine`, so planning, the transcript, and the
/// artifact warning cannot disagree about which engine ran.
pub fn sherpa_selectable(config: &Config) -> bool {
    cfg!(feature = "engine-sherpa")
        && crate::sherpa_engine::model_files_present(&crate::sherpa_engine::model_dir(config))
        && sherpa_plugin_unavailable_reason(config).is_none()
}

#[cfg(feature = "engine-sherpa")]
pub(crate) fn sherpa_plugin_present(config: &Config) -> bool {
    crate::sherpa_plugin::plugin_available_with_config(config)
}

#[cfg(not(feature = "engine-sherpa"))]
pub(crate) fn sherpa_plugin_present(_config: &Config) -> bool {
    false
}

/// Why sherpa is unavailable, phrased for the processing artifact.
pub(crate) fn sherpa_unavailable_reason(config: &Config) -> &'static str {
    if !cfg!(feature = "engine-sherpa") {
        "this build was compiled without the sherpa engine"
    } else if !sherpa_plugin_present(config) {
        "the sherpa plugin is not installed"
    } else if !crate::sherpa_engine::model_files_present(&crate::sherpa_engine::model_dir(config)) {
        "the sherpa model is not installed"
    } else {
        "the sherpa plugin could not be loaded"
    }
}

/// Why the sherpa plugin cannot be used, or `None` when it loads.
///
/// Always `None` without the engine feature, where the caller's `cfg!` check
/// already decided the question.
#[cfg(feature = "engine-sherpa")]
fn sherpa_plugin_unavailable_reason(config: &Config) -> Option<String> {
    crate::sherpa_plugin::unavailable_reason(config)
}

#[cfg(not(feature = "engine-sherpa"))]
fn sherpa_plugin_unavailable_reason(_config: &Config) -> Option<String> {
    None
}

impl BatchTranscriptionSession<'_> {
    /// Dispatch for the opt-in sherpa-onnx engine (parakeet-tdt-0.6b-v3, multilingual).
    /// In-process via `sherpa_engine`; off by default behind `engine-sherpa`.
    fn transcribe_sherpa(
        &mut self,
        audio_path: &Path,
        hints: &DecodeHints,
    ) -> Result<TranscribeResult, TranscribeError> {
        let config = self.config;
        #[cfg(feature = "engine-sherpa")]
        {
            // Decode-hint biasing for sherpa is a future follow-up.
            let samples =
                load_audio_samples_with_format(audio_path, hints.audio_format_extension(), config)?;
            if samples.is_empty() {
                return Err(TranscribeError::EmptyAudio);
            }
            let samples = preprocess_samples_for_transcription(
                &samples,
                config,
                hints.purpose(),
                &mut self.front_end,
            );
            let audio_duration_secs = samples.len() as f64 / 16_000.0;

            // Windowed segments carry a start time, so we emit `[m:ss] text` lines
            // (the same shape the parakeet path produces) -- this makes the sherpa
            // transcript diarization-compatible and renders in the timestamped
            // transcript format, rather than one untimed blob.
            //
            // sherpa exposes start_ms only; end is inferred from the next segment's
            // start (or audio_duration_secs for the final segment).
            if self.sherpa.is_none() {
                self.sherpa = Some(
                    crate::sherpa_engine::build_recognizer(config)
                        .map_err(TranscribeError::TranscriptionFailed)?,
                );
            }
            let raw_segs = crate::sherpa_engine::transcribe_timed_segments_with_recognizer(
                &samples,
                config,
                self.sherpa.as_mut().expect("recognizer initialized above"),
            )
            .map_err(TranscribeError::TranscriptionFailed)?;
            // Build parallel (line, start_secs, end_secs, text, words) data
            let n_raw = raw_segs.len();
            let sherpa_seg_data: Vec<SherpaSegData> = raw_segs
                .iter()
                .enumerate()
                .map(|(i, seg)| {
                    let start_secs = seg.start_ms as f64 / 1000.0;
                    let end_secs = if i + 1 < n_raw {
                        raw_segs[i + 1].start_ms as f64 / 1000.0
                    } else {
                        audio_duration_secs
                    };
                    let secs_int = seg.start_ms / 1000;
                    let line = format!("[{}:{:02}] {}", secs_int / 60, secs_int % 60, seg.text);
                    (
                        line,
                        start_secs,
                        end_secs,
                        seg.text.clone(),
                        seg.words.clone(),
                    )
                })
                .collect();
            let lines: Vec<String> = sherpa_seg_data.iter().map(|(l, ..)| l.clone()).collect();
            let raw_segments = lines.len();

            // Run the shared whisper-guard cleanup (dedups any window-boundary
            // repeats); its output lines are the transcript.
            let cleanup = run_transcript_cleanup_pipeline(lines.clone());
            let transcript = cleanup.lines.join("\n");
            let transcript = if transcript.is_empty() {
                transcript
            } else {
                format!("{transcript}\n")
            };
            let word_count = transcript.split_whitespace().count();
            if word_count < config.transcription.min_words {
                return Err(TranscribeError::EmptyTranscript(
                    config.transcription.min_words,
                ));
            }
            let stats = FilterStats {
                audio_duration_secs,
                // Sherpa receives the complete decoded source; it does not
                // run the Whisper silence-strip stage. Zero would falsely
                // diagnose successful recognition as all audio removed.
                samples_after_silence_strip: samples.len(),
                raw_segments,
                after_no_speech_filter: raw_segments,
                after_dedup: cleanup.after(TranscriptCleanupStage::DedupSegments),
                after_interleaved: cleanup.after(TranscriptCleanupStage::DedupInterleaved),
                after_script_filter: cleanup.after(TranscriptCleanupStage::StripForeignScript),
                after_noise_markers: cleanup.after(TranscriptCleanupStage::CollapseNoiseMarkers),
                after_trailing_trim: cleanup.after(TranscriptCleanupStage::TrimTrailingNoise),
                final_words: word_count,
                ..Default::default()
            };
            // Correlate surviving lines back to their timing data
            let transcript_segments =
                correlate_sherpa_segments(&cleanup.lines, &lines, &sherpa_seg_data);
            Ok(TranscribeResult {
                text: transcript,
                stats,
                segments: transcript_segments,
                acoustic_confidence: Vec::new(),
                detected_language: None, // sherpa does not report detected language
            })
        }

        #[cfg(not(feature = "engine-sherpa"))]
        {
            let _ = (audio_path, config, hints);
            Err(TranscribeError::EngineNotAvailable("engine-sherpa".into()))
        }
    }

    #[cfg(feature = "engine-transcribe")]
    fn transcribe_with_plugin(
        &mut self,
        audio_path: &Path,
        hints: &DecodeHints,
    ) -> Result<TranscribeResult, TranscribeError> {
        let config = self.config;
        {
            const CHUNK_SAMPLES: usize = 16_000 * 55; // safely below 60 s plugin ceiling
            const WORKER_LOAD_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);
            const WORKER_CHUNK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

            let catalog =
                crate::transcribe_engine::configured_catalog_model(config).ok_or_else(|| {
                    TranscribeError::TranscriptionFailed(
                        "configured transcribe_model is not in the verified catalog".into(),
                    )
                })?;
            let backend = crate::transcribe_engine::backend_supported_on_this_platform(
                &config.transcription.transcribe_backend,
            )
            .map_err(TranscribeError::TranscriptionFailed)?;
            if !crate::transcribe_engine::model_fits_language(
                catalog,
                config.transcription.language.as_deref(),
            ) {
                return Err(TranscribeError::TranscriptionFailed(format!(
                    "configured language '{}' is not supported by {}",
                    config.transcription.language.as_deref().unwrap_or("auto"),
                    catalog.id
                )));
            }

            let restricted_audio =
                crate::sensitive::is_active() || hints.restricted_audio_authority();
            let trust_boundary = if restricted_audio {
                crate::transcribe_worker::AudioTrustBoundary::PrivateRestricted
            } else {
                crate::transcribe_worker::AudioTrustBoundary::Standard
            };
            #[cfg(target_os = "linux")]
            if trust_boundary == crate::transcribe_worker::AudioTrustBoundary::PrivateRestricted {
                return Err(TranscribeError::TranscriptionFailed(
                    "authorized private audio cannot cross a Linux child-process boundary".into(),
                ));
            }

            let samples =
                load_audio_samples_with_format(audio_path, hints.audio_format_extension(), config)?;
            if samples.is_empty() {
                return Err(TranscribeError::EmptyAudio);
            }
            let samples = preprocess_samples_for_transcription(
                &samples,
                config,
                hints.purpose(),
                &mut self.front_end,
            );
            let audio_duration_secs = samples.len() as f64 / 16_000.0;

            if self.transcribe.is_none() {
                let spawn_cfg =
                    crate::transcribe_worker::spawn_config_for_boundary(backend, trust_boundary)
                        .map_err(|e| TranscribeError::TranscriptionFailed(e.to_string()))?;
                let mut worker =
                    crate::transcribe_worker::SupervisedTranscribeWorker::spawn(&spawn_cfg)
                        .map_err(|e| TranscribeError::TranscriptionFailed(e.to_string()))?;
                let probe = worker
                    .probe(WORKER_LOAD_DEADLINE)
                    .map_err(|e| TranscribeError::TranscriptionFailed(e.to_string()))?;
                let weights_path = crate::transcribe_engine::model_weights_path(config, catalog);
                let model_id = worker
                    .load_model(
                        crate::transcribe_plugin::PluginModelLoadRequest {
                            model_path: weights_path.to_string_lossy().into_owned(),
                            model_id: catalog.id.to_string(),
                            model_sha256: catalog.weights.sha256.to_string(),
                            backend: backend.to_string(),
                            no_mmap: false,
                        },
                        WORKER_LOAD_DEADLINE,
                    )
                    .map_err(|e| TranscribeError::TranscriptionFailed(e.to_string()))?;
                self.transcribe = Some(ActiveTranscribeWorker {
                    worker,
                    model_id,
                    catalog,
                    backend_used: backend.to_string(),
                    plugin_version: probe.plugin_version,
                });
            }

            let active = self.transcribe.as_mut().expect("worker initialized above");
            let mut seg_data: Vec<SherpaSegData> = Vec::new();
            let mut detected_language: Option<String> = None;

            let threads = config
                .transcription
                .whisper_threads
                .map(|t| t.clamp(1, 32) as i32);

            let mut offset = 0usize;
            while offset < samples.len() {
                let end = (offset + CHUNK_SAMPLES).min(samples.len());
                let chunk = &samples[offset..end];
                let chunk_offset_secs = offset as f64 / 16_000.0;

                let envelope = active
                    .worker
                    .run_pcm(
                        active.model_id,
                        chunk,
                        crate::transcribe_plugin::PluginRunOptions {
                            language: config.transcription.language.clone(),
                            threads,
                            timestamps: Some("word".into()),
                            vocabulary: Vec::new(),
                        },
                        WORKER_CHUNK_DEADLINE,
                    )
                    .map_err(|e| match e {
                        crate::transcribe_worker::TranscribeWorkerError::Cancelled(msg) => {
                            TranscribeError::Cancelled(msg)
                        }
                        other => TranscribeError::TranscriptionFailed(other.to_string()),
                    })?;

                active.backend_used = envelope.backend_used.clone();
                if detected_language.is_none() {
                    detected_language = envelope.detected_language.clone();
                }

                for seg in envelope.segments {
                    let clean_text = seg.text.trim();
                    if clean_text.is_empty() {
                        continue;
                    }
                    let start_secs = chunk_offset_secs + seg.start_secs;
                    let end_secs = chunk_offset_secs + seg.end_secs;
                    let secs_int = start_secs.max(0.0).floor() as u64;
                    let line = format!("[{}:{:02}] {}", secs_int / 60, secs_int % 60, clean_text);
                    let words: Vec<crate::word_timing::WordTiming> = seg
                        .words
                        .into_iter()
                        .filter(|w| !w.text.trim().is_empty())
                        .map(|w| crate::word_timing::WordTiming {
                            text: w.text,
                            start: chunk_offset_secs + w.start_secs,
                            end: chunk_offset_secs + w.end_secs,
                        })
                        .collect();
                    seg_data.push((line, start_secs, end_secs, clean_text.to_string(), words));
                }

                offset = end;
            }

            let lines: Vec<String> = seg_data.iter().map(|(l, ..)| l.clone()).collect();
            let raw_segments = lines.len();
            let cleanup = run_transcript_cleanup_pipeline(lines.clone());
            let transcript = cleanup.lines.join("\n");
            let transcript = if transcript.is_empty() {
                transcript
            } else {
                format!("{transcript}\n")
            };
            let word_count = transcript.split_whitespace().count();
            if word_count < config.transcription.min_words {
                return Err(TranscribeError::EmptyTranscript(
                    config.transcription.min_words,
                ));
            }

            let stats = FilterStats {
                audio_duration_secs,
                samples_after_silence_strip: samples.len(),
                raw_segments,
                after_no_speech_filter: raw_segments,
                after_dedup: cleanup.after(TranscriptCleanupStage::DedupSegments),
                after_interleaved: cleanup.after(TranscriptCleanupStage::DedupInterleaved),
                after_script_filter: cleanup.after(TranscriptCleanupStage::StripForeignScript),
                after_noise_markers: cleanup.after(TranscriptCleanupStage::CollapseNoiseMarkers),
                after_trailing_trim: cleanup.after(TranscriptCleanupStage::TrimTrailingNoise),
                final_words: word_count,
                engine_provenance: Some(EngineProvenance {
                    requested_engine: config.transcription.engine.clone(),
                    actual_engine: "transcribe".to_string(),
                    model_id: Some(active.catalog.id.to_string()),
                    model_sha256: Some(active.catalog.weights.sha256.to_string()),
                    backend_used: Some(active.backend_used.clone()),
                    plugin_version: Some(active.plugin_version.clone()),
                    fallback_reason: None,
                    components: Vec::new(),
                }),
                ..Default::default()
            };
            let transcript_segments = correlate_sherpa_segments(&cleanup.lines, &lines, &seg_data);
            Ok(TranscribeResult {
                text: transcript,
                stats,
                segments: transcript_segments,
                acoustic_confidence: Vec::new(),
                detected_language,
            })
        }
    }

    #[cfg(feature = "engine-tinyasr")]
    fn transcribe_with_tinyasr(
        &mut self,
        audio_path: &Path,
        hints: &DecodeHints,
    ) -> Result<TranscribeResult, TranscribeError> {
        const CHUNK_SAMPLES: usize = 16_000 * 60;
        const WORKER_CHUNK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

        let config = self.config;
        let pack = crate::tinyasr_engine::configured_pack(config).ok_or_else(|| {
            TranscribeError::TranscriptionFailed(
                "configured tinyasr_pack is not in the verified catalog".into(),
            )
        })?;
        if !crate::tinyasr_engine::pack_fits_language(
            pack,
            config.transcription.language.as_deref(),
        ) {
            return Err(TranscribeError::TranscriptionFailed(format!(
                "configured language '{}' is not supported by tinyasr pack '{}'",
                config.transcription.language.as_deref().unwrap_or("auto"),
                pack.id
            )));
        }

        let restricted_audio = crate::sensitive::is_active() || hints.restricted_audio_authority();
        #[cfg(target_os = "linux")]
        if restricted_audio {
            return Err(TranscribeError::TranscriptionFailed(
                "authorized private audio cannot cross a Linux child-process boundary".into(),
            ));
        }
        let _ = restricted_audio;

        let samples =
            load_audio_samples_with_format(audio_path, hints.audio_format_extension(), config)?;
        if samples.is_empty() {
            return Err(TranscribeError::EmptyAudio);
        }
        let samples = preprocess_samples_for_transcription(
            &samples,
            config,
            hints.purpose(),
            &mut self.front_end,
        );
        let audio_duration_secs = samples.len() as f64 / 16_000.0;

        if self.tinyasr.is_none() {
            let worker_bin = crate::tinyasr_engine::resolve_worker_binary().ok_or_else(|| {
                TranscribeError::TranscriptionFailed(
                    "trusted minutes-tinyasr-worker executable not found".into(),
                )
            })?;
            let worker = crate::tinyasr_worker::SupervisedTinyAsrWorker::spawn(&worker_bin)
                .map_err(|e| TranscribeError::TranscriptionFailed(e.to_string()))?;
            self.tinyasr = Some(ActiveTinyAsrWorker { worker, pack });
        }

        let active = self.tinyasr.as_mut().expect("tinyasr worker initialized");
        let model_path = crate::tinyasr_engine::pack_weights_path(config, active.pack);
        let vad_path = crate::tinyasr_engine::shared_vad_path(config);
        let lid_path = crate::tinyasr_engine::shared_lid_path(config);
        let pack_languages: Vec<String> = active
            .pack
            .languages
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let hotwords = hints.combined_phrases(24);
        let threads = config
            .transcription
            .whisper_threads
            .map(|t| t.clamp(1, 16) as usize);

        let params = crate::tinyasr_worker::TinyAsrTranscribeParams {
            model_path,
            vad_path,
            lid_path: lid_path.is_file().then_some(lid_path),
            pack_languages,
            language: config.transcription.language.clone(),
            hotwords,
            threads,
        };

        let mut seg_data: Vec<SherpaSegData> = Vec::new();
        let mut detected_language: Option<String> = None;
        let mut all_no_speech = true;

        let mut offset = 0usize;
        while offset < samples.len() {
            let end = (offset + CHUNK_SAMPLES).min(samples.len());
            let chunk = &samples[offset..end];
            let chunk_offset_secs = offset as f64 / 16_000.0;

            let resp = active
                .worker
                .transcribe_pcm(chunk, &params, WORKER_CHUNK_DEADLINE)
                .map_err(|e| TranscribeError::TranscriptionFailed(e.to_string()))?;

            if !resp.no_speech_by_lid {
                all_no_speech = false;
            }
            if detected_language.is_none() {
                detected_language = resp.detected_language.clone();
            }

            for seg in crate::tinyasr_engine::group_words_into_segments(&resp.words) {
                let clean_text = seg.text.trim();
                if clean_text.is_empty() {
                    continue;
                }
                let start_secs = chunk_offset_secs + seg.start_secs;
                let end_secs = chunk_offset_secs + seg.end_secs;
                let secs_int = start_secs.max(0.0).floor() as u64;
                let line = format!("[{}:{:02}] {}", secs_int / 60, secs_int % 60, clean_text);
                let words: Vec<crate::word_timing::WordTiming> = seg
                    .words
                    .into_iter()
                    .filter(|w| !w.text.trim().is_empty())
                    .map(|w| crate::word_timing::WordTiming {
                        text: w.text,
                        start: chunk_offset_secs + w.start as f64,
                        end: chunk_offset_secs + w.end as f64,
                    })
                    .collect();
                seg_data.push((line, start_secs, end_secs, clean_text.to_string(), words));
            }

            offset = end;
        }

        let lines: Vec<String> = seg_data.iter().map(|(l, ..)| l.clone()).collect();
        let raw_segments = lines.len();
        let cleanup = run_transcript_cleanup_pipeline(lines.clone());
        let transcript = cleanup.lines.join("\n");
        let transcript = if transcript.is_empty() {
            transcript
        } else {
            format!("{transcript}\n")
        };
        let word_count = transcript.split_whitespace().count();
        if word_count < config.transcription.min_words {
            return Err(TranscribeError::EmptyTranscript(
                config.transcription.min_words,
            ));
        }

        let stats = FilterStats {
            audio_duration_secs,
            samples_after_silence_strip: samples.len(),
            raw_segments,
            after_no_speech_filter: raw_segments,
            after_dedup: cleanup.after(TranscriptCleanupStage::DedupSegments),
            after_interleaved: cleanup.after(TranscriptCleanupStage::DedupInterleaved),
            after_script_filter: cleanup.after(TranscriptCleanupStage::StripForeignScript),
            after_noise_markers: cleanup.after(TranscriptCleanupStage::CollapseNoiseMarkers),
            after_trailing_trim: cleanup.after(TranscriptCleanupStage::TrimTrailingNoise),
            final_words: word_count,
            silero_found_no_speech: all_no_speech,
            engine_provenance: Some(EngineProvenance {
                requested_engine: config.transcription.engine.clone(),
                actual_engine: "tinyasr".to_string(),
                model_id: Some(active.pack.id.to_string()),
                model_sha256: Some(active.pack.gz_sha256.to_string()),
                backend_used: Some("cpu".to_string()),
                plugin_version: Some(active.worker.worker_version.clone()),
                fallback_reason: None,
                components: Vec::new(),
            }),
            ..Default::default()
        };
        let transcript_segments = correlate_sherpa_segments(&cleanup.lines, &lines, &seg_data);
        Ok(TranscribeResult {
            text: transcript,
            stats,
            segments: transcript_segments,
            acoustic_confidence: Vec::new(),
            detected_language,
        })
    }
}

/// One sherpa, transcribe.cpp, or TinyASR segment before cleanup: `(line, start_secs, end_secs, text, words)`.
#[cfg(any(
    feature = "engine-sherpa",
    feature = "engine-transcribe",
    feature = "engine-tinyasr",
    test
))]
type SherpaSegData = (
    String,
    f64,
    f64,
    String,
    Vec<crate::word_timing::WordTiming>,
);

/// Correlate cleanup-surviving lines back to sherpa segment timing data.
///
/// `all_seg_data` is parallel to `all_lines`. The lines of `cleanup_lines`
/// that cleanup left as they were are a subsequence of `all_lines`, and each
/// gets a [`TranscriptSegment`] with the real start/end times (and word timings
/// when available). Cleanup also adds annotation lines and changes lines. Such
/// a line matches no raw line. It gets no segment, and the search for the next
/// line continues from the same place, so the lines after it keep their timing.
#[cfg(any(
    feature = "engine-sherpa",
    feature = "engine-transcribe",
    feature = "engine-tinyasr",
    test
))]
fn correlate_sherpa_segments(
    cleanup_lines: &[String],
    all_lines: &[String],
    all_seg_data: &[SherpaSegData],
) -> Vec<TranscriptSegment> {
    let mut si = 0usize;
    let mut result = Vec::new();
    for cleaned in cleanup_lines {
        let Some(found) = all_lines[si..].iter().position(|line| line == cleaned) else {
            continue;
        };
        let (_, start, end, text, words) = &all_seg_data[si + found];
        result.push(TranscriptSegment {
            start: *start,
            end: *end,
            text: text.clone(),
            words: words.clone(),
        });
        si += found + 1;
    }
    result
}

/// One whisper segment before cleanup: `(start_secs, end_secs, clean_text,
/// words, acoustic_confidence)`.
#[cfg(any(feature = "whisper", test))]
type WhisperSegData = (
    f64,
    f64,
    String,
    Vec<crate::word_timing::WordTiming>,
    SegmentAcousticConfidence,
);

/// Silero's speech threshold for a second pass when the default (0.5) hears
/// nothing, so a quiet voice is not lost. Whisper still decodes only what
/// this pass calls speech, never the whole file.
#[cfg(feature = "whisper")]
const SILERO_LOW_THRESHOLD: f32 = 0.25;

/// Run Silero over `samples` with whisper.cpp's default VAD parameters, and
/// again at [`SILERO_LOW_THRESHOLD`] if that hears nothing. Returns Silero's
/// speech stretches in centiseconds (`Ok(vec![])` when neither threshold hears
/// speech; `Err` when the VAD could not run).
#[cfg(feature = "whisper")]
fn silero_speech_ranges(vad_path: &Path, samples: &[f32]) -> Result<Vec<(i64, i64)>, String> {
    let path = vad_path
        .to_str()
        .ok_or_else(|| "VAD model path is not UTF-8".to_string())?;
    let mut vad =
        whisper_rs::WhisperVadContext::new(path, whisper_rs::WhisperVadContextParams::default())
            .map_err(|error| format!("load VAD model: {error}"))?;
    let mut ranges: Vec<(i64, i64)> = Vec::new();
    for threshold in [None, Some(SILERO_LOW_THRESHOLD)] {
        let mut params = whisper_rs::WhisperVadParams::default();
        if let Some(threshold) = threshold {
            params.set_threshold(threshold);
        }
        let speech = vad
            .segments_from_samples(params, samples)
            .map_err(|error| format!("detect speech: {error}"))?;
        ranges = speech
            .map(|segment| (segment.start as i64, segment.end as i64))
            .collect();
        if !ranges.is_empty() {
            if threshold.is_some() {
                tracing::info!(
                    stretches = ranges.len(),
                    "Silero heard speech only at its low threshold"
                );
            }
            break;
        }
    }
    Ok(ranges)
}

/// Run Silero over `samples` with whisper.cpp's default VAD parameters, and
/// again at [`SILERO_LOW_THRESHOLD`] if that hears nothing, and return the
/// speech-only audio with the way back to the input clock (#1417).
/// `Ok(None)` means no speech at either threshold; `Err` means the VAD could
/// not run.
#[cfg(feature = "whisper")]
fn silero_speech_gate(
    vad_path: &Path,
    samples: &[f32],
) -> Result<Option<crate::speech_gate::SpeechGate>, String> {
    let ranges = silero_speech_ranges(vad_path, samples)?;
    Ok(crate::speech_gate::gate(samples, &ranges))
}

/// Audio kept on each side of a Silero meeting stretch so soft onsets and
/// trailing consonants are not clipped (matches `speech_gate::RUN_PAD_SAMPLES`).
const SILERO_MEETING_PAD_SAMPLES: usize = 16_000 / 5;

/// Soft ceiling for merging adjacent Silero stretches across short pauses
/// (< [`VAD_CLOSE_PAUSE_SAMPLES`]). Keeping merged chunks within Whisper's
/// 30 s mel window lets natural Silero pauses become decode-group boundaries
/// instead of hard-splitting mid-utterance at 45 s.
const SILERO_MEETING_MERGE_MAX_SAMPLES: usize = crate::decode_groups::WHISPER_GROUP_TARGET_SAMPLES;

/// Convert Silero centisecond speech stretches into non-overlapping, bounded
/// meeting chunks (`[start, end)` in 16 kHz samples) for [`crate::decode_groups::DecodePlan`].
///
/// Compared with [`detect_meeting_vad_chunks`] (4x RMS energy threshold),
/// Silero preserves quiet speakers while keeping Whisper's decode-group
/// rotation so long meetings avoid multi-minute KV-cache repetition spirals.
#[cfg_attr(not(any(feature = "whisper", test)), allow(dead_code))]
pub(crate) fn pack_silero_ranges_into_meeting_chunks(
    ranges_cs: &[(i64, i64)],
    total_samples: usize,
) -> Vec<(usize, usize)> {
    if total_samples == 0 || ranges_cs.is_empty() {
        return Vec::new();
    }

    let to_sample = |cs: i64| -> usize {
        if cs <= 0 {
            0
        } else {
            (cs as u128)
                .saturating_mul(16_000)
                .checked_div(100)
                .unwrap_or(0)
                .min(total_samples as u128) as usize
        }
    };

    let mut raw: Vec<(usize, usize)> = ranges_cs
        .iter()
        .map(|&(start_cs, end_cs)| (to_sample(start_cs), to_sample(end_cs)))
        .filter(|&(start, end)| end > start)
        .collect();
    if raw.is_empty() {
        return Vec::new();
    }
    raw.sort_unstable();

    let mut disjoint: Vec<(usize, usize)> = Vec::with_capacity(raw.len());
    for (start, end) in raw {
        match disjoint.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => disjoint.push((start, end)),
        }
    }

    let mut grouped: Vec<(usize, usize)> = Vec::with_capacity(disjoint.len());
    let mut cur_start = disjoint[0].0.saturating_sub(SILERO_MEETING_PAD_SAMPLES);
    let mut cur_raw_end = disjoint[0].1;

    for &(next_raw_start, next_raw_end) in &disjoint[1..] {
        let gap = next_raw_start.saturating_sub(cur_raw_end);
        let merged_pad_end = (next_raw_end + SILERO_MEETING_PAD_SAMPLES).min(total_samples);
        if gap < VAD_CLOSE_PAUSE_SAMPLES
            && merged_pad_end.saturating_sub(cur_start) <= SILERO_MEETING_MERGE_MAX_SAMPLES
        {
            cur_raw_end = next_raw_end;
            continue;
        }

        let cur_pad_end = (cur_raw_end + SILERO_MEETING_PAD_SAMPLES).min(total_samples);
        let next_pad_start = next_raw_start.saturating_sub(SILERO_MEETING_PAD_SAMPLES);
        let (closed_end, next_start) = if cur_pad_end > next_pad_start {
            let mid = cur_raw_end + gap / 2;
            (mid, mid)
        } else {
            (cur_pad_end, next_pad_start)
        };
        if closed_end > cur_start {
            grouped.push((cur_start, closed_end));
        }
        cur_start = next_start;
        cur_raw_end = next_raw_end;
    }

    let final_end = (cur_raw_end + SILERO_MEETING_PAD_SAMPLES).min(total_samples);
    if final_end > cur_start {
        grouped.push((cur_start, final_end));
    }

    let mut chunks = Vec::with_capacity(grouped.len());
    for (start, end) in grouped {
        let mut pos = start;
        while end.saturating_sub(pos) > VAD_MAX_CHUNK_SAMPLES {
            let split_end = pos + VAD_MAX_CHUNK_SAMPLES;
            chunks.push((pos, split_end));
            pos = split_end;
        }
        if end > pos {
            chunks.push((pos, end));
        }
    }

    chunks
}

#[cfg(feature = "whisper")]
fn detect_silero_meeting_chunks(
    vad_path: &Path,
    samples: &[f32],
) -> Result<Vec<(usize, usize)>, String> {
    let ranges = silero_speech_ranges(vad_path, samples)?;
    Ok(pack_silero_ranges_into_meeting_chunks(
        &ranges,
        samples.len(),
    ))
}

/// Build the meeting decode plan. When Whisper is the active batch engine and
/// a Silero VAD model is installed, use Silero to find speech chunks so quiet
/// speakers are not dropped by the 4x RMS energy gate while preserving
/// Whisper's per-group KV-cache rotation.
pub(crate) fn plan_meeting_decode_chunks(
    samples: &[f32],
    config: &Config,
) -> (crate::decode_groups::DecodePlan, &'static str) {
    let target = meeting_group_target(config);

    #[cfg(feature = "whisper")]
    if chunk_transcription_strategy(config) == ChunkTranscriptionStrategy::SharedWhisperContext
        || matches!(effective_batch_engine(config), "transcribe" | "tinyasr")
    {
        if let Some(vad_path) = resolve_vad_model_path(config) {
            match detect_silero_meeting_chunks(&vad_path, samples) {
                Ok(chunks) => {
                    return (
                        crate::decode_groups::DecodePlan::from_complete_chunks(
                            &chunks,
                            samples.len(),
                            target,
                        ),
                        "silero",
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        vad_model = %vad_path.display(),
                        error = %error,
                        "Silero VAD failed while planning meeting chunks — falling back to energy VAD"
                    );
                }
            }
        }
    }

    (
        crate::decode_groups::DecodePlan::for_source(samples, target),
        "energy",
    )
}

/// Reads word timings out of a finished whisper pass (#1413).
///
/// Token times are on the same clock as segment times (see
/// [`crate::word_timing`]). Every segment is checked: whisper sets a
/// segment's last token to end at the segment's end, so the two must agree
/// exactly. One miss means token times are on another clock, and
/// [`Self::finish`] drops every word of the call. Words never change the
/// transcript; only attribution reads them.
#[cfg(feature = "whisper")]
#[derive(Default)]
struct WhisperWordClock {
    segments: usize,
    with_words: usize,
    text_mismatches: usize,
    clock_mismatches: usize,
}

#[cfg(feature = "whisper")]
impl WhisperWordClock {
    /// The words of one segment on the decoded clock, or none when they
    /// cannot be trusted. `start_cs`/`end_cs` are whisper's segment times;
    /// `text` is the trimmed segment text.
    fn segment_words_and_confidence(
        &mut self,
        segment: &whisper_rs::WhisperSegment<'_>,
        token_eot: whisper_rs::WhisperTokenId,
        start_cs: i64,
        end_cs: i64,
        text: &str,
        no_speech_prob: f32,
    ) -> (
        Vec<crate::word_timing::WordTiming>,
        SegmentAcousticConfidence,
    ) {
        use crate::word_timing::{
            segment_word_confidence, words_from_tokens, words_match_text, RawToken, ScoredToken,
            WordTiming,
        };
        self.segments += 1;
        let mut tokens = Vec::new();
        let mut scored_tokens = Vec::new();
        let mut last_t1 = None;
        for index in 0..segment.n_tokens() {
            let Some(token) = segment.get_token(index) else {
                continue;
            };
            let data = token.token_data();
            last_t1 = Some(data.t1);
            if data.id >= token_eot {
                continue;
            }
            let Ok(bytes) = token.to_bytes() else {
                continue;
            };
            scored_tokens.push(ScoredToken {
                bytes: bytes.to_vec(),
                prob: data.p,
            });
            tokens.push(RawToken {
                bytes: bytes.to_vec(),
                t0: data.t0,
                t1: data.t1,
            });
        }
        let (min_word_prob, low_confidence_words) =
            segment_word_confidence(&scored_tokens, ACOUSTIC_DOUBT_TOKEN_PROB_THRESHOLD);
        let confidence = SegmentAcousticConfidence {
            no_speech_prob: no_speech_prob.is_finite().then_some(no_speech_prob),
            min_word_prob,
            low_confidence_words,
        };
        let Some(last_t1) = last_t1 else {
            return (Vec::new(), confidence);
        };
        if last_t1 != end_cs {
            self.clock_mismatches += 1;
            return (Vec::new(), confidence);
        }
        let words: Vec<WordTiming> = words_from_tokens(&tokens)
            .into_iter()
            .map(|(t0, t1, text)| {
                let start = t0.clamp(start_cs, end_cs);
                let end = t1.clamp(start, end_cs);
                WordTiming {
                    start: start as f64 / 100.0,
                    end: end as f64 / 100.0,
                    text,
                }
            })
            .collect();
        if !words_match_text(&words, text) {
            self.text_mismatches += 1;
            return (Vec::new(), confidence);
        }
        self.with_words += 1;
        (words, confidence)
    }

    /// Drop every word when any segment failed the clock check, and log
    /// coverage either way.
    fn finish(&self, kept: &mut [WhisperSegData], rescued: &mut [WhisperSegData]) {
        if self.clock_mismatches > 0 {
            for segment in kept.iter_mut().chain(rescued.iter_mut()) {
                segment.3.clear();
            }
            tracing::warn!(
                segments = self.segments,
                clock_mismatches = self.clock_mismatches,
                "word timings dropped: token times are not on the segment clock"
            );
            return;
        }
        tracing::info!(
            segments = self.segments,
            with_words = self.with_words,
            text_mismatches = self.text_mismatches,
            "word timings collected"
        );
    }
}

/// Correlate cleanup-surviving whisper lines back to raw segment timing data.
///
/// `seg_data` is parallel to `all_lines`: `(start_secs, end_secs, clean_text)`.
/// The lines of `cleanup_lines` that cleanup left as they were are a
/// subsequence of `all_lines`. Cleanup also adds annotation lines and changes
/// lines. Such a line matches no raw line. It gets no segment, and the search
/// for the next line continues from the same place, so the lines after it
/// keep their timing.
#[cfg(any(feature = "whisper", test))]
fn correlate_whisper_segments(
    cleanup_lines: &[String],
    all_lines: &[String],
    seg_data: &[WhisperSegData],
) -> (Vec<TranscriptSegment>, Vec<SegmentAcousticConfidence>) {
    let mut si = 0usize;
    let mut result = Vec::new();
    let mut confidences = Vec::new();
    for cleaned in cleanup_lines {
        let Some(found) = all_lines[si..].iter().position(|line| line == cleaned) else {
            continue;
        };
        let (start, end, text, words, conf) = &seg_data[si + found];
        result.push(TranscriptSegment {
            start: *start,
            end: *end,
            text: text.clone(),
            words: words.clone(),
        });
        confidences.push(conf.clone());
        si += found + 1;
    }
    (result, confidences)
}

/// Build `WhisperContextParameters` with GPU explicitly enabled when a GPU
/// backend was compiled in. All call sites should use this instead of
/// `WhisperContextParameters::default()`.
#[cfg(feature = "whisper")]
pub(crate) fn whisper_context_params() -> whisper_rs::WhisperContextParameters<'static> {
    let mut params = whisper_rs::WhisperContextParameters::default();

    let gpu_compiled = cfg!(any(
        feature = "coreml",
        feature = "cuda",
        feature = "hipblas",
        feature = "metal",
        feature = "vulkan",
    ));
    params.use_gpu = gpu_compiled;

    let backend = if cfg!(feature = "metal") {
        "metal"
    } else if cfg!(feature = "cuda") {
        "cuda"
    } else if cfg!(feature = "coreml") {
        "coreml"
    } else if cfg!(feature = "hipblas") {
        "hipblas"
    } else if cfg!(feature = "vulkan") {
        "vulkan"
    } else {
        "cpu"
    };
    tracing::debug!(
        use_gpu = gpu_compiled,
        backend = backend,
        "whisper context params"
    );

    params
}

#[cfg(feature = "whisper")]
fn load_whisper_context(config: &Config) -> Result<whisper_rs::WhisperContext, TranscribeError> {
    let model_path = resolve_model_path(config)?;
    crate::process_trace::update_model_path(&model_path);
    crate::process_trace::stage("whisper.model_load.start");
    tracing::info!(model = %model_path.display(), "loading whisper model");

    let ctx = whisper_rs::WhisperContext::new_with_params(
        model_path
            .to_str()
            .ok_or_else(|| TranscribeError::ModelLoadError("invalid model path encoding".into()))?,
        whisper_context_params(),
    )
    .map_err(|e| TranscribeError::ModelLoadError(format!("{}", e)))?;
    crate::process_trace::stage("whisper.model_load.done");
    Ok(ctx)
}

/// Run optional neural front-end stages on 16 kHz mono audio before ASR:
/// 1. Voiceprint-gated Target Speaker Extraction (`MossFormer2-SS-16K`) when
///    `transcription.target_speaker_extraction` is enabled (bypasses clean solo
///    speech and fails open if model or voiceprint is unavailable). Only for
///    dictation and the user's own voice stem: anywhere else it would drop what
///    other people said.
/// 2. Noise reduction when `transcription.noise_reduction` is enabled:
///    - `"deepfilternet3"` or `"auto"` prefers DeepFilterNet3 (48 kHz ONNX)
///      when installed.
///    - `"rnnoise"` or `"auto"` fallback uses `nnnoiseless` when compiled with
///      the `denoise` feature.
///    - `"off"` leaves samples untouched.
#[cfg_attr(
    not(any(feature = "whisper", feature = "engine-sherpa")),
    allow(dead_code)
)]
pub(crate) fn preprocess_samples_for_transcription(
    samples: &[f32],
    config: &Config,
    purpose: crate::audio_enhance::AudioPurpose,
    front_end: &mut crate::audio_enhance::AudioFrontEnd,
) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }

    let working = match crate::audio_enhance::try_extract_enrolled_target(samples, config, purpose)
    {
        Some(res) => res.samples,
        None => samples.to_vec(),
    };

    if !config.transcription.noise_reduction {
        return working;
    }

    let engine = config.transcription.denoise_engine.trim();
    if engine.eq_ignore_ascii_case("off") {
        return working;
    }

    if let Some(enhanced) = front_end.try_enhance(&working, config) {
        return enhanced;
    }

    // Legacy nnnoiseless fallback for `"auto"` or explicit `"rnnoise"`.
    #[cfg(feature = "denoise")]
    if !engine.eq_ignore_ascii_case("deepfilternet3") {
        return denoise_audio(&working, 16000);
    }

    working
}

#[cfg(feature = "whisper")]
fn transcribe_whisper_samples(
    ctx: &whisper_rs::WhisperContext,
    samples: &[f32],
    audio_path: &Path,
    config: &Config,
    hints: &DecodeHints,
    front_end: &mut crate::audio_enhance::AudioFrontEnd,
) -> Result<TranscribeResult, TranscribeError> {
    transcribe_whisper_samples_on_clock(
        ctx,
        samples,
        audio_path,
        config,
        hints,
        CallClock::Stripped,
        None,
        front_end,
    )
}

/// [`transcribe_whisper_samples`], with the times of the result on `clock`.
#[cfg(feature = "whisper")]
#[allow(clippy::too_many_arguments)]
fn transcribe_whisper_samples_on_clock(
    ctx: &whisper_rs::WhisperContext,
    samples: &[f32],
    audio_path: &Path,
    config: &Config,
    hints: &DecodeHints,
    clock: CallClock,
    language_override: Option<&str>,
    front_end: &mut crate::audio_enhance::AudioFrontEnd,
) -> Result<TranscribeResult, TranscribeError> {
    let mut stats = FilterStats {
        audio_duration_secs: samples.len() as f64 / 16000.0,
        ..Default::default()
    };

    if samples.is_empty() {
        return Err(TranscribeError::EmptyAudio);
    }

    let samples = preprocess_samples_for_transcription(samples, config, hints.purpose(), front_end);

    // With a Silero model, a whole-file call is gated to speech by Minutes
    // (`silero_speech_gate`, #1417); a decode group is already speech the
    // meeting VAD picked. Without one, energy-based silence stripping keeps
    // whisper out of long silence (issue #21).
    let use_integrated_vad = resolve_vad_model_path(config).is_some();

    let prefix_samples = source_clock_prefix_samples(&samples, hints);
    let samples = samples[prefix_samples..].to_vec();
    let (samples, mut stripped) =
        prepare_whisper_samples_with_map(samples, use_integrated_vad, hints);
    stats.samples_after_silence_strip = samples.len();

    if samples.is_empty() {
        tracing::warn!(
            audio_duration_secs = stats.audio_duration_secs,
            "silence stripping removed all audio — entire recording was below energy threshold"
        );
        return Err(TranscribeError::EmptyAudio);
    }

    // Retain Whisper's minimum decode window for a brief response following
    // digital silence. Padding changes neither content nor the source offset.
    let mut samples = samples;
    if hints.preserve_source_timeline && samples.len() < 16_000 {
        samples.resize(16_000, 0.0);
    }
    // Silero gates whole-file calls only (#1417). A meeting decode group is
    // already speech picked by the meeting VAD, and a source-timeline call
    // keeps every sample where it is.
    let gate_speech = clock == CallClock::Stripped && !hints.preserve_source_timeline;
    let mut result = transcribe_with_whisper(
        ctx,
        &samples,
        audio_path,
        config,
        stats,
        !gate_speech,
        hints,
        language_override,
    )?;

    // Auto-retry without Silero if whisper blanked on long gated audio: the
    // gate may have cut speech whisper needed. When Silero heard no speech
    // even at its low threshold there is nothing to retry: decoding the whole
    // file would only let whisper invent text from the noise (#1417).
    if result.stats.final_words == 0
        && use_integrated_vad
        && !result.stats.silero_found_no_speech
        && result.stats.audio_duration_secs > 60.0
    {
        tracing::warn!(
            audio_secs = format!("{:.0}", result.stats.audio_duration_secs),
            raw_segments = result.stats.raw_segments,
            "blank transcript from long audio with VAD — retrying without VAD"
        );
        let (retry_samples, retry_stripped) =
            prepare_whisper_samples_with_map(samples.clone(), false, hints);
        if !retry_samples.is_empty() {
            let retry_stats = FilterStats {
                audio_duration_secs: result.stats.audio_duration_secs,
                samples_after_silence_strip: retry_samples.len(),
                ..Default::default()
            };
            result = transcribe_with_whisper(
                ctx,
                &retry_samples,
                audio_path,
                config,
                retry_stats,
                true,
                hints,
                language_override,
            )?;
            stripped = retry_stripped;
            // A gated call answers on the input clock; its retry must too,
            // whatever clock the caller asked for.
            if gate_speech {
                if let Some(runs) = stripped.take() {
                    restore_stripped_clock(&mut result, &runs);
                }
            }
        }
    }

    put_on_call_clock(&mut result, stripped.as_deref(), clock);

    restore_source_clock(&mut result, prefix_samples as f64 / 16_000.0);
    Ok(result)
}

/// Real transcription using whisper.cpp via whisper-rs.
///
/// When `force_disable_vad` is true, Silero VAD is not passed to whisper even if
/// the model exists. Used for retry after VAD-enabled transcription produced a blank.
/// Whisper made no decoding progress for this long: the pass is hung, not
/// slow. One 30 s decode window on a CPU-only machine running large-v3
/// finishes in a few minutes, so 20 minutes leaves a wide margin while still
/// bounding a genuine hang.
#[cfg(feature = "whisper")]
const WHISPER_PROGRESS_STALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(20 * 60);

/// Stall detector for a batch whisper pass.
///
/// The progress callback stamps the elapsed time on every completed decode
/// window; the abort callback aborts once that stamp is older than
/// [`WHISPER_PROGRESS_STALL_LIMIT`]. Both callbacks read shared atomics, so
/// the watchdog itself lives on the caller's stack for the duration of
/// `WhisperState::full` (required by `set_abort_callback`).
#[cfg(feature = "whisper")]
struct WhisperWatchdog {
    started: std::time::Instant,
    last_progress_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    warned: std::sync::atomic::AtomicBool,
}

/// The half of the watchdog handed to whisper's progress callback, which
/// whisper-rs requires to be `'static`.
#[cfg(feature = "whisper")]
struct WhisperProgressMarker {
    started: std::time::Instant,
    last_progress_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

#[cfg(feature = "whisper")]
impl WhisperProgressMarker {
    fn mark(&self) {
        self.last_progress_ms.store(
            self.started.elapsed().as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

#[cfg(feature = "whisper")]
impl WhisperWatchdog {
    fn start() -> Self {
        Self {
            started: std::time::Instant::now(),
            last_progress_ms: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            warned: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn progress_marker(&self) -> WhisperProgressMarker {
        WhisperProgressMarker {
            started: self.started,
            last_progress_ms: std::sync::Arc::clone(&self.last_progress_ms),
        }
    }

    fn elapsed(&self) -> std::time::Duration {
        self.started.elapsed()
    }

    fn since_progress(&self) -> std::time::Duration {
        let last = std::time::Duration::from_millis(
            self.last_progress_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        self.elapsed().saturating_sub(last)
    }

    /// Polled by ggml from whisper's compute threads; `true` aborts the pass.
    fn should_abort(&self) -> bool {
        let stalled = whisper_pass_stalled(self.since_progress(), WHISPER_PROGRESS_STALL_LIMIT);
        if stalled && !self.warned.swap(true, std::sync::atomic::Ordering::Relaxed) {
            let running_secs = self.elapsed().as_secs();
            tracing::warn!(
                stall_limit_secs = WHISPER_PROGRESS_STALL_LIMIT.as_secs(),
                running_secs,
                "whisper made no decoding progress; aborting the pass"
            );
            // The desktop app has no tracing subscriber; persist the abort.
            crate::logging::append_log(&serde_json::json!({
                "ts": chrono::Local::now().to_rfc3339(),
                "level": "warn",
                "step": "whisper_batch_stalled",
                "file": "",
                "message": "whisper made no decoding progress; aborting the transcription pass",
                "extra": {
                    "stall_limit_secs": WHISPER_PROGRESS_STALL_LIMIT.as_secs(),
                    "running_secs": running_secs,
                },
            }))
            .ok();
        }
        stalled
    }
}

/// Pure decision so the stall policy is testable without a model.
#[cfg(feature = "whisper")]
fn whisper_pass_stalled(since_progress: std::time::Duration, limit: std::time::Duration) -> bool {
    since_progress >= limit
}

#[cfg(feature = "whisper")]
#[allow(clippy::too_many_arguments)]
fn transcribe_with_whisper(
    ctx: &whisper_rs::WhisperContext,
    samples: &[f32],
    _audio_path: &Path,
    config: &Config,
    mut stats: FilterStats,
    force_disable_vad: bool,
    hints: &DecodeHints,
    language_override: Option<&str>,
) -> Result<TranscribeResult, TranscribeError> {
    tracing::info!(
        samples = samples.len(),
        duration_secs = samples.len() as f64 / 16000.0,
        vad_disabled = force_disable_vad,
        "starting whisper transcription"
    );

    let mut state = ctx
        .create_state()
        .map_err(|e| TranscribeError::TranscriptionFailed(format!("create state: {}", e)))?;

    // Resolve VAD model path and convert to string for FullParams lifetime.
    // Skip VAD on retry — it may have been too aggressive on this audio.
    crate::process_trace::stage("whisper.vad_setup.start");
    let vad_path = if force_disable_vad {
        None
    } else {
        resolve_vad_model_path(config)
    };
    crate::process_trace::update_vad_enabled(vad_path.is_some());
    crate::process_trace::stage("whisper.vad_setup.done");
    // whisper-rs `full` never applies `params.vad` (#1417), so Minutes gates
    // speech itself and never asks whisper to.
    let gate = match vad_path.as_deref() {
        Some(path) => match silero_speech_gate(path, samples) {
            Ok(Some(gate)) => {
                tracing::info!(
                    input_secs = format!("{:.1}", samples.len() as f64 / 16_000.0),
                    speech_secs = format!("{:.1}", gate.speech_secs()),
                    decoded_secs = format!("{:.1}", gate.samples.len() as f64 / 16_000.0),
                    "Silero VAD gating whisper to speech"
                );
                Some(gate)
            }
            Ok(None) => {
                // whisper.cpp's own VAD returns no segments in this case.
                tracing::info!(
                    input_secs = format!("{:.1}", samples.len() as f64 / 16_000.0),
                    "Silero VAD found no speech; whisper not run"
                );
                stats.silero_found_no_speech = true;
                return Ok(TranscribeResult {
                    text: String::new(),
                    stats,
                    segments: Vec::new(),
                    acoustic_confidence: Vec::new(),
                    detected_language: None,
                });
            }
            Err(error) => {
                tracing::warn!(%error, "Silero VAD unavailable; transcribing without speech gating");
                None
            }
        },
        None => None,
    };
    let decode_samples: &[f32] = gate
        .as_ref()
        .map_or(samples, |gate| gate.samples.as_slice());
    let mut params = default_whisper_params(None);
    params.set_n_threads(whisper_guard::params::resolve_num_cpus(
        config.transcription.whisper_threads,
    ));
    params.set_language(
        config
            .transcription
            .language
            .as_deref()
            .or(language_override),
    );
    params.set_token_timestamps(true);
    let initial_prompt = hints.whisper_initial_prompt();
    if let Some(initial_prompt) = initial_prompt.as_deref() {
        tracing::debug!(
            phrases = hints.combined_phrases(12).len(),
            "applying whisper decode hints"
        );
        params.set_initial_prompt(initial_prompt);
    }

    // Watchdog: abort only when whisper stops making progress, never merely
    // because the machine is slow. The previous deadline (5 min + 3x audio,
    // capped at 1 h) was installed through whisper-rs's unsound
    // `set_abort_callback_safe` and never fired (see `set_abort_callback`);
    // wiring it correctly would have started aborting long recordings on
    // CPU-only devices with large models, which is slow, not hung. A pass
    // that reports no decoding progress for `WHISPER_PROGRESS_STALL_LIMIT`
    // is hung.
    let audio_duration_secs = samples.len() as f64 / 16000.0;
    let watchdog = WhisperWatchdog::start();
    let progress_marker = watchdog.progress_marker();
    params.set_progress_callback_safe(move |_progress: i32| progress_marker.mark());
    let abort_when_stalled = || watchdog.should_abort();
    set_abort_callback(&mut params, &abort_when_stalled);

    crate::process_trace::stage_with_extra(
        "whisper.full.start",
        serde_json::json!({"stall_limit_secs": WHISPER_PROGRESS_STALL_LIMIT.as_secs()}),
    );
    state.full(params, decode_samples).map_err(|e| {
        let msg = format!("{}", e);
        if msg.contains("abort") {
            TranscribeError::TranscriptionFailed(format!(
                "transcription stalled: whisper made no decoding progress for {}s \
                     (audio was {:.0}s, pass ran for {:.0}s). \
                     Try a smaller model or ensure Silero VAD is installed: minutes setup",
                WHISPER_PROGRESS_STALL_LIMIT.as_secs(),
                audio_duration_secs,
                watchdog.elapsed().as_secs_f64()
            ))
        } else {
            TranscribeError::TranscriptionFailed(msg)
        }
    })?;
    crate::process_trace::stage("whisper.full.done");

    let num_segments = state.full_n_segments();
    stats.raw_segments = num_segments as usize;

    let mut word_clock = WhisperWordClock::default();
    let token_eot = ctx.token_eot();

    // Collect segments, filtering by no_speech probability.
    // We keep two lists: filtered (normal path) and rescued (all segments with text).
    // If the filter would produce 0 lines, we rescue the unfiltered segments instead
    // of producing a blank transcript — a noisy transcript beats nothing for long recordings.
    //
    // Each list has a parallel segment-data vec (start_secs, end_secs, clean_text) so
    // that after whisper-guard cleanup we can correlate surviving lines back to their
    // real centisecond-precision timestamps without re-parsing the [m:ss] prefix.
    let mut lines: Vec<String> = Vec::new();
    let mut seg_data: Vec<WhisperSegData> = Vec::new(); // parallel to lines
    let mut rescued_lines: Vec<String> = Vec::new();
    let mut rescued_seg_data: Vec<WhisperSegData> = Vec::new(); // parallel to rescued_lines
    let mut skipped_no_speech = 0u32;
    for i in 0..num_segments {
        let segment = match state.get_segment(i) {
            Some(seg) => seg,
            None => continue,
        };

        // Whisper times are on the decoded clock: the gated speech when
        // Silero ran, else the input.
        let decoded_start = segment.start_timestamp();
        let decoded_end = segment.end_timestamp();
        let (start_secs, end_secs) = match gate.as_ref() {
            Some(gate) => {
                gate.place_segment(decoded_start as f64 / 100.0, decoded_end as f64 / 100.0)
            }
            None => (decoded_start as f64 / 100.0, decoded_end as f64 / 100.0),
        };
        let start_ts = (start_secs * 100.0).round() as i64;
        let text = segment
            .to_str_lossy()
            .map_err(|e| TranscribeError::TranscriptionFailed(format!("get text: {}", e)))?;

        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        // Whisper can read its prompt back as speech, most often on short or
        // quiet audio (#1430). Such a line is never rescued.
        if initial_prompt
            .as_deref()
            .is_some_and(|prompt| is_decode_prompt_echo(text, prompt))
        {
            stats.prompt_echo_dropped += 1;
            continue;
        }

        let mins = start_ts / 6000;
        let secs = (start_ts % 6000) / 100;
        let line = format!("[{}:{:02}] {}", mins, secs, text);

        // Layer 3: Capture segment no_speech probability and word token probabilities
        let no_speech_prob = segment.no_speech_probability();
        let (mut words, confidence) = word_clock.segment_words_and_confidence(
            &segment,
            token_eot,
            decoded_start,
            decoded_end,
            text,
            no_speech_prob,
        );
        if let Some(gate) = gate.as_ref() {
            for word in &mut words {
                (word.start, word.end) =
                    gate.place_word(word.start, word.end, (start_secs, end_secs));
            }
        }
        let seg_tuple = (start_secs, end_secs, text.to_string(), words, confidence);

        if no_speech_prob > 0.8 {
            skipped_no_speech += 1;
            tracing::debug!(
                segment = i,
                no_speech_prob = format!("{:.2}", no_speech_prob),
                "flagged segment — high no_speech probability"
            );
            rescued_lines.push(line);
            rescued_seg_data.push(seg_tuple);
            continue;
        }

        rescued_lines.push(line.clone());
        rescued_seg_data.push(seg_tuple.clone());
        lines.push(line);
        seg_data.push(seg_tuple);
    }

    word_clock.finish(&mut seg_data, &mut rescued_seg_data);
    if stats.prompt_echo_dropped > 0 {
        tracing::warn!(
            dropped = stats.prompt_echo_dropped,
            "dropped whisper segments that only repeated the decode-hint prompt"
        );
    }

    // Rescue: if ALL segments were filtered out but some had text, keep them.
    // This prevents blank transcripts from long recordings where the no_speech
    // detector was wrong (common with non-English audio or unusual acoustics).
    if lines.is_empty() && !rescued_lines.is_empty() {
        let rescued_count = rescued_lines.len();
        tracing::warn!(
            rescued = rescued_count,
            skipped_no_speech = skipped_no_speech,
            audio_secs = format!("{:.0}", stats.audio_duration_secs),
            "no_speech filter would blank the transcript — rescuing all segments"
        );
        lines = rescued_lines;
        seg_data = rescued_seg_data;
        stats.rescued_no_speech = rescued_count;
        // Don't count these as skipped since we rescued them
        skipped_no_speech = 0;
    }

    stats.skipped_no_speech = skipped_no_speech as usize;
    stats.after_no_speech_filter = lines.len();

    if skipped_no_speech > 0 {
        tracing::info!(
            skipped = skipped_no_speech,
            remaining = lines.len(),
            "filtered segments with high no_speech probability"
        );
    }

    // Capture detected language before cleanup consumes the state.
    // full_lang_id_from_state() returns -1 when no language was set or detected.
    let detected_language = {
        let lang_id = state.full_lang_id_from_state();
        if lang_id >= 0 {
            whisper_rs::get_lang_str(lang_id).map(str::to_owned)
        } else {
            None
        }
    };

    let cleanup = run_transcript_cleanup_pipeline(lines.clone());
    stats.after_dedup = cleanup.after(TranscriptCleanupStage::DedupSegments);
    stats.after_interleaved = cleanup.after(TranscriptCleanupStage::DedupInterleaved);
    stats.after_script_filter = cleanup.after(TranscriptCleanupStage::StripForeignScript);
    stats.after_noise_markers = cleanup.after(TranscriptCleanupStage::CollapseNoiseMarkers);
    stats.after_trailing_trim = cleanup.after(TranscriptCleanupStage::TrimTrailingNoise);

    // Correlate surviving lines back to their real timestamps + acoustic confidence
    let (segments, acoustic_confidence) =
        correlate_whisper_segments(&cleanup.lines, &lines, &seg_data);

    let surviving_lines = cleanup.lines;
    let transcript = surviving_lines.join("\n");
    let transcript = if transcript.is_empty() {
        transcript
    } else {
        format!("{}\n", transcript)
    };

    let word_count = transcript.split_whitespace().count();
    stats.final_words = word_count;

    tracing::info!(
        segments = num_segments,
        words = word_count,
        diagnosis = stats.diagnosis(),
        "transcription complete"
    );

    if word_count == 0 && num_segments > 0 {
        tracing::warn!(
            diagnosis = stats.diagnosis(),
            "all segments filtered out — transcript is blank"
        );
    }

    Ok(TranscribeResult {
        text: transcript,
        stats,
        segments,
        acoustic_confidence,
        detected_language,
    })
}

/// Load audio from any supported format as 16kHz mono f32 samples.
///
/// Non-WAV formats (m4a, mp3, ogg, etc.) use ffmpeg. Symphonia 0.5.5
/// demuxers allocate attacker-controlled container table counts while probing,
/// before a decoder budget can run, so there is deliberately no in-process
/// compressed-container fallback.
pub(crate) fn load_audio_samples_with_format(
    path: &Path,
    format_extension: Option<&str>,
    config: &Config,
) -> Result<Vec<f32>, TranscribeError> {
    let ext = format_extension
        .map(str::to_string)
        .or_else(|| {
            path.extension()
                .and_then(|e| e.to_str())
                .map(str::to_string)
        })
        .unwrap_or_default()
        .to_lowercase();

    // Resolve opaque private authority once. The typed authorization boundary
    // admits bounded WAV only; private bytes are never offered to an ordinary
    // exec child.
    let private_source = crate::pipeline::authorized_audio_stdin(path)?;
    let samples = match (ext.as_str(), private_source) {
        ("wav", source) => {
            crate::process_trace::stage_with_extra(
                "decode.start",
                serde_json::json!({"decoder": "wav"}),
            );
            let samples = match source {
                Some(reader) => load_wav_stream(reader)?,
                None => load_wav(path)?,
            };
            crate::process_trace::update_audio(samples.len());
            crate::process_trace::stage_with_extra(
                "decode.done",
                serde_json::json!({"decoder": "wav"}),
            );
            samples
        }
        (other, Some(_)) if other != "wav" => {
            return Err(TranscribeError::UnsupportedFormat(
                "authorized private processing currently supports bounded WAV input only".into(),
            ));
        }
        (other, None) if !other.is_empty() => {
            // Prefer ffmpeg — its resampler and AAC decoder produce samples that
            // whisper transcribes correctly across all languages. Symphonia's AAC
            // decoder produces subtly different samples that trigger hallucination
            // loops on non-English audio (confirmed in issue #21).
            // Record which decoder actually ran, not which one was preferred.
            // Attributing a bounded-worker decode to ffmpeg would misdirect
            // issue-#21-class quality reports in support traces.
            let planned = if crate::ffmpeg::resolve_launchable_ffmpeg().is_ok() {
                "ffmpeg"
            } else {
                "bounded-worker"
            };
            crate::process_trace::stage_with_extra(
                "decode.start",
                serde_json::json!({"decoder": planned}),
            );
            let samples = decode_with_ffmpeg(path, config)?;
            crate::process_trace::update_audio(samples.len());
            crate::process_trace::stage_with_extra(
                "decode.done",
                serde_json::json!({"decoder": planned}),
            );
            samples
        }
        (other, _) => return Err(TranscribeError::UnsupportedFormat(other.to_string())),
    };
    Ok(samples)
}

/// Load WAV file as f32 samples, converting to 16kHz mono if needed.
fn load_wav(path: &Path) -> Result<Vec<f32>, TranscribeError> {
    if let Some(file) = crate::pipeline::authorized_audio_stdin(path)? {
        return load_wav_stream(file);
    }
    let reader = hound::WavReader::open(path).map_err(|e| {
        if e.to_string().contains("Not a WAVE file") || e.to_string().contains("unexpected EOF") {
            TranscribeError::UnsupportedFormat("corrupt or invalid WAV file".into())
        } else {
            TranscribeError::Io(std::io::Error::other(e.to_string()))
        }
    })?;

    load_wav_reader(reader)
}

fn load_wav_stream<R: Read>(file: R) -> Result<Vec<f32>, TranscribeError> {
    let reader = hound::WavReader::new(file).map_err(|e| {
        if e.to_string().contains("Not a WAVE file") || e.to_string().contains("unexpected EOF") {
            TranscribeError::UnsupportedFormat("corrupt or invalid WAV file".into())
        } else {
            TranscribeError::Io(std::io::Error::other(e.to_string()))
        }
    })?;
    load_wav_reader(reader)
}

fn load_wav_reader<R: Read>(reader: hound::WavReader<R>) -> Result<Vec<f32>, TranscribeError> {
    let spec = reader.spec();
    let sample_rate = spec.sample_rate;
    let channels = spec.channels as usize;
    let budget = crate::audio_budget::AudioWorkBudget::new();
    budget.validate_stream(sample_rate, channels)?;

    let bits = spec.bits_per_sample;
    if bits == 0 || bits > 32 {
        return Err(TranscribeError::UnsupportedFormat(
            "WAV bit depth exceeds the resource budget".into(),
        ));
    }
    let max_val = (1_i64 << (bits - 1)) as f32; // e.g. 16-bit → 32768.0
    let mut resampler = crate::audio_budget::StreamingMonoResampler::new(
        sample_rate,
        crate::audio_budget::CANONICAL_SAMPLE_RATE,
        budget,
        crate::audio_budget::MAX_CANONICAL_SAMPLES,
    )?;
    let mut channel_index = 0_usize;
    let mut frame_sum = 0.0_f64;
    {
        let mut accept_sample = |sample: f32| -> Result<(), TranscribeError> {
            if !sample.is_finite() {
                frame_sum.zeroize();
                return Err(TranscribeError::UnsupportedFormat(
                    "WAV contains a non-finite floating-point sample".into(),
                ));
            }
            frame_sum += f64::from(sample);
            channel_index += 1;
            if channel_index == channels {
                let mono = frame_sum / channels as f64;
                if !mono.is_finite() || mono.abs() > f64::from(f32::MAX) {
                    frame_sum.zeroize();
                    return Err(TranscribeError::UnsupportedFormat(
                        "WAV channel downmix exceeds the finite floating-point range".into(),
                    ));
                }
                let mono = mono as f32;
                if !mono.is_finite() {
                    frame_sum.zeroize();
                    return Err(TranscribeError::UnsupportedFormat(
                        "WAV channel downmix is not finite".into(),
                    ));
                }
                resampler.push_mono_sample(mono)?;
                channel_index = 0;
                frame_sum = 0.0;
            }
            Ok(())
        };
        match spec.sample_format {
            hound::SampleFormat::Int => {
                for sample in reader.into_samples::<i32>() {
                    let sample = sample.map_err(|error| {
                        TranscribeError::Io(std::io::Error::other(format!(
                            "authenticated WAV sample read failed: {error}"
                        )))
                    })?;
                    accept_sample(sample as f32 / max_val)?;
                }
            }
            hound::SampleFormat::Float => {
                for sample in reader.into_samples::<f32>() {
                    let sample = sample.map_err(|error| {
                        TranscribeError::Io(std::io::Error::other(format!(
                            "authenticated WAV sample read failed: {error}"
                        )))
                    })?;
                    accept_sample(sample)?;
                }
            }
        }
    }
    if channel_index != 0 {
        return Err(TranscribeError::UnsupportedFormat(
            "WAV ended inside an interleaved frame".into(),
        ));
    }
    if resampler.source_frames() == 0 {
        return Err(TranscribeError::EmptyAudio);
    }

    let mut resampled = resampler.finish()?;
    crate::audio_budget::normalize_in_place(&mut resampled);
    Ok(resampled)
}

/// Decode audio with ffmpeg (preferred for non-WAV formats).
///
struct SensitiveDecodedSamples(Vec<f32>);

impl SensitiveDecodedSamples {
    fn into_inner(mut self) -> Vec<f32> {
        std::mem::take(&mut self.0)
    }
}

impl Drop for SensitiveDecodedSamples {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Read the bounded decode worker's PCM back as samples, for consumers outside
/// this module that need canonical audio rather than a transcript.
pub(crate) fn load_pcm_s16le_for_diarization(
    pcm: &mut crate::pipeline::PrivateAudioTempFile,
) -> Result<Vec<f32>, String> {
    let reader = pcm
        .try_clone_reader()
        .map_err(|error| format!("decoded audio could not be reopened: {error}"))?;
    let mut samples = load_pcm_s16le_stream_with_limit(
        reader,
        crate::audio_budget::MAX_CANONICAL_SAMPLES,
        crate::audio_budget::AudioWorkBudget::new(),
    )
    .map_err(|error| format!("decoded audio could not be read: {error}"))?;
    crate::audio_budget::normalize_in_place(&mut samples);
    Ok(samples)
}

fn load_pcm_s16le_stream_with_limit<R: Read>(
    mut reader: R,
    max_samples: usize,
    budget: crate::audio_budget::AudioWorkBudget,
) -> Result<Vec<f32>, TranscribeError> {
    let mut decoded = SensitiveDecodedSamples(Vec::new());
    let mut buffer = Zeroizing::new([0_u8; 64 * 1024]);
    let mut pending_low_byte = None;

    loop {
        let read = reader.read(&mut buffer[..])?;
        if read == 0 {
            break;
        }
        budget.check_deadline()?;

        let mut offset = 0;
        if let Some(low) = pending_low_byte.take() {
            push_pcm_s16le_sample(
                &mut decoded.0,
                i16::from_le_bytes([low, buffer[0]]),
                max_samples,
            )?;
            offset = 1;
        }

        let samples_end = offset + ((read - offset) / 2) * 2;
        for bytes in buffer[offset..samples_end].chunks_exact(2) {
            push_pcm_s16le_sample(
                &mut decoded.0,
                i16::from_le_bytes([bytes[0], bytes[1]]),
                max_samples,
            )?;
        }
        if samples_end < read {
            pending_low_byte = Some(buffer[samples_end]);
        }
    }

    if pending_low_byte.is_some() {
        return Err(TranscribeError::UnsupportedFormat(
            "ffmpeg returned a truncated s16le PCM sample".into(),
        ));
    }
    if decoded.0.is_empty() {
        return Err(TranscribeError::EmptyAudio);
    }
    Ok(decoded.into_inner())
}

fn push_pcm_s16le_sample(
    samples: &mut Vec<f32>,
    sample: i16,
    max_samples: usize,
) -> Result<(), TranscribeError> {
    if samples.len() >= max_samples {
        return Err(crate::audio_budget::resource_error(
            "decoded audio exceeds the resource budget",
        )
        .into());
    }
    if samples.len() == samples.capacity() {
        let remaining = max_samples.saturating_sub(samples.len());
        samples
            .try_reserve(remaining.min(16_384))
            .map_err(|_| crate::audio_budget::resource_error("decoded audio allocation failed"))?;
    }
    samples.push(sample as f32 / 32_768.0);
    Ok(())
}

/// Shells out to `ffmpeg` to convert any supported audio to 16kHz mono s16le PCM.
/// This matches exactly what whisper-cli does and produces samples that
/// whisper transcribes correctly across all languages.
///
/// Returns an error only when ffmpeg cannot decode the input *and* the bounded
/// decode worker is disabled or also fails. There is still deliberately no
/// *in-process* compressed-container fallback: Symphonia 0.5.5 can allocate
/// attacker-declared tables before resource limits run. The fallback below runs
/// Symphonia only inside a child whose address-space ceiling is installed before
/// the decoder reads a byte.
///
/// The fallback covers a broken ffmpeg as well as a missing one, matching
/// upstream. A resolvable-but-unusable ffmpeg is a common real state, for
/// instance after an upgrade leaves a dangling dylib, and gating the fallback on
/// resolution alone left those users with a hard failure.
fn decode_with_ffmpeg(path: &Path, config: &Config) -> Result<Vec<f32>, TranscribeError> {
    // resolve_launchable_ffmpeg proves the binary actually starts, matching what
    // the watcher and desktop preflights ask. resolve_ffmpeg alone accepted
    // images that fail at decode time, so the two surfaces disagreed.
    let unavailable = match crate::ffmpeg::resolve_launchable_ffmpeg() {
        Ok(ffmpeg) => {
            match decode_with_ffmpeg_binary(
                path,
                &ffmpeg,
                crate::audio_budget::MAX_CANONICAL_SAMPLES,
                crate::audio_budget::AUDIO_DECODE_DEADLINE,
            ) {
                Ok(samples) => return Ok(samples),
                Err(error) => {
                    if !crate::audio_decode_worker::bounded_decode_fallback_enabled(config) {
                        return Err(error);
                    }
                    tracing::warn!(
                        source = %crate::pipeline::private_audio_diagnostic_label(path),
                        "ffmpeg resolved but failed to decode this import; retrying in the \
                         bounded decode worker: {error}"
                    );
                    // Keep ffmpeg's diagnosis when the retry also fails.
                    // Reporting only the fallback's error would discard the
                    // reason the preferred decoder rejected the file, which is
                    // usually the more actionable of the two.
                    return decode_with_bounded_worker(path).map_err(|fallback| {
                        TranscribeError::UnsupportedFormat(format!("{error}; {fallback}"))
                    });
                }
            }
        }
        Err(error) => error,
    };
    if !crate::audio_decode_worker::bounded_decode_fallback_enabled(config) {
        return Err(TranscribeError::CompressedDecoderUnavailable(format!(
            "ffmpeg is required for compressed audio but is not available: {unavailable}"
        )));
    }
    tracing::warn!(
        source = %crate::pipeline::private_audio_diagnostic_label(path),
        "ffmpeg is unavailable; decoding this compressed import in the bounded worker. \
         Install ffmpeg for the higher-fidelity decode (issue #21)"
    );
    decode_with_bounded_worker(path)
}

/// Exercise the real compressed-decode entry point from another module's
/// tests, so the fallback is covered end to end rather than only at the
/// worker's internal boundary.
#[cfg(test)]
pub(crate) fn decode_compressed_for_test(
    path: &Path,
    config: &Config,
) -> Result<Vec<f32>, TranscribeError> {
    decode_with_ffmpeg(path, config)
}

/// Decode a compressed import in the bounded Symphonia worker.
///
/// Mirrors [`decode_with_ffmpeg_binary`]'s contract exactly: the child emits
/// 16 kHz mono `s16le` PCM into a private file that never has a pathname the
/// child can reach, and the same reader converts it.
fn decode_with_bounded_worker(path: &Path) -> Result<Vec<f32>, TranscribeError> {
    let mut tmp_pcm = crate::pipeline::PrivateAudioTempFile::new("minutes-decode-", ".s16le")
        .map_err(TranscribeError::Io)?;
    let authorized_input = crate::pipeline::authorized_audio_stdin(path).map_err(|error| {
        TranscribeError::TranscriptionFailed(format!("authorized audio input unavailable: {error}"))
    })?;
    if authorized_input.is_some() {
        return Err(TranscribeError::TranscriptionFailed(
            "private audio requires an in-process decoder".into(),
        ));
    }
    crate::audio_decode_worker::decode_to_private_pcm(
        path,
        &mut tmp_pcm,
        crate::audio_budget::AudioWorkBudget::max_pcm_s16le_bytes(),
        crate::audio_budget::AUDIO_DECODE_DEADLINE,
    )
    .map_err(TranscribeError::CompressedDecoderUnavailable)?;
    tracing::info!(
        source = %crate::pipeline::private_audio_diagnostic_label(path),
        "decoded audio with the bounded decode worker (16kHz mono s16le PCM)"
    );
    let budget = crate::audio_budget::AudioWorkBudget::new();
    let mut samples = load_pcm_s16le_stream_with_limit(
        tmp_pcm.try_clone_reader().map_err(TranscribeError::Io)?,
        crate::audio_budget::MAX_CANONICAL_SAMPLES,
        budget,
    )?;
    crate::audio_budget::normalize_in_place(&mut samples);
    Ok(samples)
}

fn ffmpeg_decode_command(ffmpeg: &Path, path: &Path) -> crate::bounded_child::BoundedCommand {
    let mut command = crate::bounded_child::BoundedCommand::new(ffmpeg);
    command
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-nostdin")
        .arg("-i")
        .arg(path)
        .arg("-ar")
        .arg("16000")
        .arg("-ac")
        .arg("1")
        .arg("-c:a")
        .arg("pcm_s16le")
        .arg("-f")
        .arg("s16le")
        .arg("pipe:1");
    command
}

fn decode_with_ffmpeg_binary(
    path: &Path,
    ffmpeg: &Path,
    max_samples: usize,
    wall_clock: std::time::Duration,
) -> Result<Vec<f32>, TranscribeError> {
    let mut tmp_pcm = crate::pipeline::PrivateAudioTempFile::new("minutes-ffmpeg-", ".s16le")
        .map_err(TranscribeError::Io)?;

    let authorized_input = crate::pipeline::authorized_audio_stdin(path).map_err(|e| {
        TranscribeError::TranscriptionFailed(format!("authorized audio input unavailable: {e}"))
    })?;
    if authorized_input.is_some() {
        return Err(TranscribeError::TranscriptionFailed(
            "private audio requires an in-process decoder".into(),
        ));
    }
    let max_output_bytes = if max_samples == crate::audio_budget::MAX_CANONICAL_SAMPLES {
        crate::audio_budget::AudioWorkBudget::max_pcm_s16le_bytes()
    } else {
        u64::try_from(max_samples)
            .ok()
            .and_then(|samples| samples.checked_mul(std::mem::size_of::<i16>() as u64))
            .ok_or_else(|| crate::audio_budget::resource_error("decoded audio size overflowed"))?
    };
    let mut command = ffmpeg_decode_command(ffmpeg, path);
    let output = crate::pipeline::output_with_authorized_audio_stdin_to_private_file_with_budget(
        &mut command,
        None,
        &mut tmp_pcm,
        max_output_bytes,
        wall_clock,
    )
    .map_err(|error| {
        if crate::bounded_child::is_spawn_failure(&error) {
            TranscribeError::CompressedDecoderUnavailable(format!(
                "ffmpeg was resolved but could not be started: {error}"
            ))
        } else {
            TranscribeError::Io(error)
        }
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(TranscribeError::UnsupportedFormat(format!(
            "ffmpeg rejected or could not decode the input audio: {}",
            stderr.lines().last().unwrap_or("unknown error")
        )));
    }
    tracing::info!(
        source = %crate::pipeline::private_audio_diagnostic_label(path),
        "decoded audio with ffmpeg (16kHz mono s16le PCM)"
    );

    let budget = crate::audio_budget::AudioWorkBudget::new();
    let mut samples = load_pcm_s16le_stream_with_limit(
        tmp_pcm.try_clone_reader().map_err(TranscribeError::Io)?,
        max_samples,
        budget,
    )?;
    crate::audio_budget::normalize_in_place(&mut samples);
    Ok(samples)
}

// resample() and normalize_audio() are provided by whisper_guard::audio
// and re-exported at the top of this file.

/// The meeting VAD chunker's analysis window, 100 ms.
pub(crate) const VAD_WINDOW_SAMPLES: usize = 1_600;
/// The silence after a chunk at which the chunker closes it and resets.
pub(crate) const VAD_CLOSE_PAUSE_SAMPLES: usize = 8 * VAD_WINDOW_SAMPLES;
/// The chunker keeps a chunk open this long after its last loud window, so a
/// chunk that it closes at a pause ends with this much quiet audio.
pub(crate) const VAD_HANGOVER_SAMPLES: usize = 5 * VAD_WINDOW_SAMPLES;
/// The chunker splits speech without such a pause at this length.
pub(crate) const VAD_MAX_CHUNK_SAMPLES: usize = 45 * 16_000;

pub(crate) fn detect_meeting_vad_chunks(samples: &[f32]) -> Vec<(usize, usize)> {
    const SAMPLE_RATE: usize = 16_000;
    const WINDOW_SAMPLES: usize = VAD_WINDOW_SAMPLES; // 100ms
    const ROTATE_SILENCE_MS: u64 = (VAD_CLOSE_PAUSE_SAMPLES / (SAMPLE_RATE / 1000)) as u64;
    const MIN_CHUNK_SAMPLES: usize = SAMPLE_RATE; // 1s
    const MAX_CHUNK_SAMPLES: usize = VAD_MAX_CHUNK_SAMPLES;
    const NOISE_FLOOR_MIN: f32 = 0.0001;
    const NOISE_FLOOR_MAX: f32 = 0.02;
    const NOISE_MULTIPLIER: f32 = 4.0;
    const HANGOVER_CHUNKS: u32 = (VAD_HANGOVER_SAMPLES / VAD_WINDOW_SAMPLES) as u32;
    const ADAPT_RATE: f32 = 0.02;

    if samples.is_empty() {
        return Vec::new();
    }

    let mut noise_floor = 0.001f32;
    let mut speaking = false;
    let mut hangover_remaining = 0u32;
    let mut silence_ms = 0u64;
    let mut chunks = Vec::new();
    let mut chunk_start: Option<usize> = None;
    let mut last_voice_end = 0usize;

    for (window_index, window) in samples.chunks(WINDOW_SAMPLES).enumerate() {
        let window_start = window_index * WINDOW_SAMPLES;
        let window_end = (window_start + window.len()).min(samples.len());
        let rms = (window
            .iter()
            .map(|sample| (*sample as f64) * (*sample as f64))
            .sum::<f64>()
            / window.len().max(1) as f64)
            .sqrt() as f32;

        let threshold = noise_floor * NOISE_MULTIPLIER;
        if rms > threshold {
            speaking = true;
            hangover_remaining = HANGOVER_CHUNKS;
            silence_ms = 0;
        } else if hangover_remaining > 0 {
            hangover_remaining -= 1;
            silence_ms = 0;
        } else {
            speaking = false;
            silence_ms += 100;
            if rms > noise_floor {
                noise_floor += (rms - noise_floor) * ADAPT_RATE;
            } else {
                noise_floor += (rms - noise_floor) * (ADAPT_RATE * 3.0);
            }
            noise_floor = noise_floor.clamp(NOISE_FLOOR_MIN, NOISE_FLOOR_MAX);
        }

        if speaking {
            if chunk_start.is_none() {
                chunk_start = Some(window_start);
            }
            last_voice_end = window_end;
        }

        if let Some(start) = chunk_start {
            let chunk_len = last_voice_end.saturating_sub(start);
            if chunk_len >= MAX_CHUNK_SAMPLES {
                chunks.push((start, last_voice_end.max(window_end)));
                chunk_start = None;
                last_voice_end = 0;
                noise_floor = 0.001;
                speaking = false;
                hangover_remaining = 0;
                silence_ms = 0;
                continue;
            }

            if !speaking && silence_ms >= ROTATE_SILENCE_MS && chunk_len >= MIN_CHUNK_SAMPLES {
                chunks.push((start, last_voice_end));
                chunk_start = None;
                last_voice_end = 0;
                noise_floor = 0.001;
                speaking = false;
                hangover_remaining = 0;
                silence_ms = 0;
            }
        }
    }

    if let Some(start) = chunk_start {
        let end = if last_voice_end > start {
            last_voice_end
        } else {
            samples.len()
        };
        if end > start {
            chunks.push((start, end));
        }
    }

    chunks
}

fn offset_timestamped_lines<'a>(
    lines: impl Iterator<Item = &'a str>,
    offset_secs: f64,
    _chunk_index: usize,
) -> Vec<String> {
    lines
        .filter_map(|line| {
            let line = line.trim();
            let rest = line.strip_prefix('[')?;
            let close = rest.find(']')?;
            let timestamp = &rest[..close];
            let text = rest[close + 1..].trim();
            let (mins, secs) = timestamp.split_once(':')?;
            let total_secs = mins.parse::<u64>().ok()? * 60 + secs.parse::<u64>().ok()?;
            let adjusted = total_secs as f64 + offset_secs;
            let adjusted_mins = (adjusted / 60.0).floor() as u64;
            let adjusted_secs = (adjusted % 60.0).floor() as u64;
            Some(format!("[{}:{:02}] {}", adjusted_mins, adjusted_secs, text))
        })
        .collect()
}

// ── Noise reduction ──────────────────────────────────────────

/// Apply RNNoise-based noise reduction to audio samples.
///
/// nnnoiseless requires 48kHz f32 audio in 480-sample frames with values
/// in i16 range (-32768 to 32767). This function handles resampling to/from
/// 48kHz and the scaling automatically.
///
/// Primes the DenoiseState with a silence frame to avoid first-frame
/// fade-in artifacts.
#[cfg(feature = "denoise")]
fn denoise_audio(samples: &[f32], sample_rate: u32) -> Vec<f32> {
    use nnnoiseless::{DenoiseState, FRAME_SIZE};

    if samples.is_empty() {
        return samples.to_vec();
    }

    // Resample to 48kHz if needed (nnnoiseless requires exactly 48kHz)
    let (samples_48k, original_rate) = if sample_rate != 48000 {
        (resample(samples, sample_rate, 48000), Some(sample_rate))
    } else {
        (samples.to_vec(), None)
    };

    // Scale to i16 range as nnnoiseless expects
    let scaled: Vec<f32> = samples_48k.iter().map(|s| s * 32767.0).collect();

    let mut state = DenoiseState::new();
    let mut output = Vec::with_capacity(scaled.len());
    let mut frame_out = [0.0f32; FRAME_SIZE];

    // Prime with a silence frame to avoid first-frame fade-in artifact
    let silence = [0.0f32; FRAME_SIZE];
    state.process_frame(&mut frame_out, &silence);

    for chunk in scaled.chunks(FRAME_SIZE) {
        if chunk.len() == FRAME_SIZE {
            state.process_frame(&mut frame_out, chunk);
            output.extend_from_slice(&frame_out);
        } else {
            // Pad last frame with zeros
            let mut padded = [0.0f32; FRAME_SIZE];
            padded[..chunk.len()].copy_from_slice(chunk);
            state.process_frame(&mut frame_out, &padded);
            output.extend_from_slice(&frame_out[..chunk.len()]);
        }
    }

    // Scale back to -1.0..1.0 range
    let denoised: Vec<f32> = output.iter().map(|s| s / 32767.0).collect();

    // Resample back to original rate if we upsampled
    let denoised = if let Some(orig) = original_rate {
        resample(&denoised, 48000, orig)
    } else {
        denoised
    };

    let original_rms: f32 =
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
    let denoised_rms: f32 =
        (denoised.iter().map(|s| s * s).sum::<f32>() / denoised.len() as f32).sqrt();

    tracing::info!(
        original_rms = format!("{:.4}", original_rms),
        denoised_rms = format!("{:.4}", denoised_rms),
        reduction_db = format!(
            "{:.1}",
            20.0 * (denoised_rms / original_rms.max(0.0001)).log10()
        ),
        "noise reduction applied"
    );

    denoised
}

/// Conservative lower bound on the on-disk size of each whisper.cpp ggml
/// model from `huggingface.co/ggerganov/whisper.cpp`. Used to detect
/// truncated downloads (issue #229: an interrupted download left a
/// `ggml-medium.bin` at 221 MB instead of ~1.5 GB; `minutes setup` happily
/// reported it as "already downloaded" and whisper-rs aborted parsing the
/// truncated GGML header on the next transcription).
///
/// Numbers are set at roughly 90% of the canonical artifact size so a
/// legitimate file passes comfortably and only a partial download fails
/// the check. Out of scope here: per-model SHA256 manifests, which would
/// catch corruption as well as truncation.
///
/// Returns `None` for unknown / custom model names; callers should treat
/// that as "no check available" and skip size validation.
pub fn expected_whisper_model_size_bytes(model_name: &str) -> Option<u64> {
    // Real Content-Length values from the canonical URL the CLI downloads
    // (`huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-{name}.bin`)
    // as of 2026-05-11:
    //   tiny      ~74.1 MB
    //   base     ~141.1 MB
    //   small    ~465.0 MB
    //   medium  ~1462.7 MB
    //   large-v3 ~2951.7 MB
    // Thresholds sit roughly 5% below those numbers so a real file passes
    // and only a meaningfully truncated file is rejected.
    //
    // Quantized variants (`ggml-medium-q5_0.bin` and friends) have
    // different sizes and intentionally aren't in this table; the parser
    // in `validate_whisper_model_size` strips only the canonical
    // `ggml-{name}.bin` shape, so quantized files resolve to a name like
    // `medium-q5_0` that hits the `None` arm and skips validation.
    match model_name {
        "tiny" | "tiny.en" => Some(70 * 1024 * 1024),
        "base" | "base.en" => Some(135 * 1024 * 1024),
        "small" | "small.en" => Some(440 * 1024 * 1024),
        "medium" | "medium.en" => Some(1_400 * 1024 * 1024),
        "large-v1" | "large-v2" | "large-v3" | "large" => Some(2_800 * 1024 * 1024),
        _ => None,
    }
}

/// If the resolved path looks like a known `ggml-{name}.bin` artifact,
/// check its on-disk size against `expected_whisper_model_size_bytes` and
/// return `Err(ModelTruncated { .. })` if it falls short. Otherwise
/// returns `Ok(path)` unchanged.
///
/// We only validate when the filename matches the canonical pattern so a
/// user-supplied custom model path (e.g. a fine-tune in a non-standard
/// location) is never falsely rejected.
#[cfg(feature = "whisper")]
fn validate_whisper_model_size(path: PathBuf) -> Result<PathBuf, TranscribeError> {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(path);
    };
    let model_name = match file_name
        .strip_prefix("ggml-")
        .and_then(|rest| rest.strip_suffix(".bin"))
    {
        Some(name) => name,
        None => return Ok(path),
    };
    let Some(expected_min) = expected_whisper_model_size_bytes(model_name) else {
        return Ok(path);
    };
    let metadata = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(_) => return Ok(path),
    };
    let actual = metadata.len();
    if actual >= expected_min {
        return Ok(path);
    }
    Err(TranscribeError::ModelTruncated {
        path: path.display().to_string(),
        model_name: model_name.to_string(),
        actual_mb: actual as f64 / (1024.0 * 1024.0),
        expected_min_mb: expected_min as f64 / (1024.0 * 1024.0),
    })
}

/// Resolve the whisper model file path for dictation (uses dictation.model config).
#[cfg(feature = "whisper")]
pub fn resolve_model_path_for_dictation(config: &Config) -> Result<PathBuf, TranscribeError> {
    let model_name = &config.dictation.model;
    let model_dir = &config.transcription.model_path;

    let candidates = [
        model_dir.join(format!("ggml-{}.bin", model_name)),
        model_dir.join(format!("whisper-{}.bin", model_name)),
        model_dir.join(format!("{}.bin", model_name)),
    ];

    for candidate in &candidates {
        if candidate.exists() {
            return validate_whisper_model_size(candidate.clone());
        }
    }

    let direct = PathBuf::from(model_name);
    if direct.exists() {
        return validate_whisper_model_size(direct);
    }

    Err(TranscribeError::ModelNotFound(format!(
        "Expected model file \"ggml-{}.bin\" in {}.\n\nTo fix this, run:\n\n    minutes setup --model {}\n",
        model_name,
        model_dir.display(),
        model_name,
    )))
}

/// Whether the configured Whisper fallback model file exists on disk.
/// Always compiled (including `--no-default-features` builds without `whisper`).
pub fn whisper_model_installed(config: &Config) -> bool {
    #[cfg(feature = "whisper")]
    {
        resolve_model_path_by_name(&config.transcription.model, config).is_ok()
    }
    #[cfg(not(feature = "whisper"))]
    {
        let model_name = &config.transcription.model;
        let model_dir = &config.transcription.model_path;
        let candidates = [
            model_dir.join(format!("ggml-{}.bin", model_name)),
            model_dir.join(format!("whisper-{}.bin", model_name)),
            model_dir.join(format!("{}.bin", model_name)),
            std::path::PathBuf::from(model_name),
        ];
        candidates.into_iter().any(|p| p.is_file())
    }
}

/// Resolve a whisper model file path by explicit model name.
/// Falls back to the dictation model if the given name doesn't resolve.
#[cfg(feature = "whisper")]
pub fn resolve_model_path_by_name(
    model_name: &str,
    config: &Config,
) -> Result<PathBuf, TranscribeError> {
    let model_dir = &config.transcription.model_path;

    let candidates = [
        model_dir.join(format!("ggml-{}.bin", model_name)),
        model_dir.join(format!("whisper-{}.bin", model_name)),
        model_dir.join(format!("{}.bin", model_name)),
    ];

    for candidate in &candidates {
        if candidate.exists() {
            return validate_whisper_model_size(candidate.clone());
        }
    }

    let direct = PathBuf::from(model_name);
    if direct.exists() {
        return validate_whisper_model_size(direct);
    }

    // Fall back to dictation model with a warning
    let model_dir_display = model_dir.display().to_string();
    let requested = model_name.to_string();
    let dictation_model = &config.dictation.model;
    tracing::warn!(
        requested = %requested,
        fallback = %dictation_model,
        "live transcript model not found, falling back to dictation model"
    );
    resolve_model_path_for_dictation(config).map_err(|_| {
        TranscribeError::ModelNotFound(format!(
            "Expected model file \"ggml-{}.bin\" in {}.\n\nTo fix this, run:\n\n    minutes setup --model {}\n",
            requested, model_dir_display, requested,
        ))
    })
}

/// Resolve the whisper model file path.
#[cfg(feature = "whisper")]
fn resolve_model_path(config: &Config) -> Result<PathBuf, TranscribeError> {
    let model_name = &config.transcription.model;
    let model_dir = &config.transcription.model_path;

    // Try common naming patterns
    let candidates = [
        model_dir.join(format!("ggml-{}.bin", model_name)),
        model_dir.join(format!("whisper-{}.bin", model_name)),
        model_dir.join(format!("{}.bin", model_name)),
    ];

    for candidate in &candidates {
        if candidate.exists() {
            return validate_whisper_model_size(candidate.clone());
        }
    }

    // If model_name is an absolute path, try it directly
    let direct = PathBuf::from(model_name);
    if direct.exists() {
        return validate_whisper_model_size(direct);
    }

    Err(TranscribeError::ModelNotFound(format!(
        "Expected model file \"ggml-{}.bin\" in {}.\n\nTo fix this, run:\n\n    minutes setup --model {}\n",
        model_name,
        model_dir.display(),
        model_name,
    )))
}

/// Resolve the Silero VAD model path. Returns None if VAD is disabled or model not found.
#[cfg(feature = "whisper")]
pub(crate) fn resolve_vad_model_path(config: &Config) -> Option<PathBuf> {
    let vad_model = &config.transcription.vad_model;
    if vad_model.is_empty() {
        return None;
    }

    let model_dir = &config.transcription.model_path;
    let mut candidates = vec![
        model_dir.join(format!("ggml-{}.bin", vad_model)),
        model_dir.join(format!("{}.bin", vad_model)),
    ];
    // Fallback: accept old "ggml-silero-vad.bin" name for backward compatibility,
    // but only when the config is using a silero-variant name (the default).
    if vad_model.starts_with("silero") {
        candidates.push(model_dir.join("ggml-silero-vad.bin"));
    }

    for candidate in &candidates {
        if candidate.exists() {
            return Some(candidate.clone());
        }
    }

    // Try as absolute path
    let direct = PathBuf::from(vad_model);
    if direct.exists() {
        return Some(direct);
    }

    tracing::debug!(
        vad_model = vad_model,
        "VAD model not found — falling back to energy-based silence stripping"
    );
    None
}

/// Resolve the Silero ONNX path used by the streaming `OrtSileroVad`
/// engine. Returns None if the file is missing — caller falls back to
/// whisper-Silero with an explicit warn-level log so the user knows
/// they opted into ort-silero but didn't get it.
///
/// The file name mirrors `vad_model` (the ggml form) but with `.onnx`
/// extension, so a single `vad_model = "silero-v6.2.0"` config drives
/// both engines' resolution.
#[cfg(all(feature = "whisper", feature = "vad-ort"))]
pub(crate) fn resolve_silero_onnx_path(config: &Config) -> Option<PathBuf> {
    let vad_model = &config.transcription.vad_model;
    if vad_model.is_empty() {
        return None;
    }
    let model_dir = &config.transcription.model_path;
    let candidates = [
        model_dir.join(format!("{}.onnx", vad_model)),
        model_dir.join("silero-vad-v6.2.0.onnx"),
        model_dir.join("silero_vad.onnx"),
    ];
    for candidate in &candidates {
        if candidate.exists() {
            return Some(candidate.clone());
        }
    }
    None
}

// default_whisper_params, streaming_whisper_params, and num_cpus
// are re-exported from whisper_guard::params via `pub use` at the top of this file.

// ──────────────────────────────────────────────────────────────
// Parakeet engine (subprocess-based)
//
// Shells out to parakeet.cpp CLI, parses text output with
// line-level timestamps, formats as [M:SS] lines to match
// whisper output exactly. Pipeline/diarization/summarization
// all work unchanged.
// ──────────────────────────────────────────────────────────────

/// Transcribe using parakeet.cpp as a subprocess.
#[cfg(feature = "parakeet")]
fn transcribe_with_parakeet(
    audio_path: &Path,
    config: &Config,
    hints: &DecodeHints,
) -> Result<TranscribeResult, TranscribeError> {
    let mut stats = FilterStats::default();

    // Validate model name before doing any work
    if !crate::parakeet::valid_model(&config.transcription.parakeet_model) {
        return Err(TranscribeError::ParakeetFailed(format!(
            "unknown parakeet model '{}'. Valid: {}",
            config.transcription.parakeet_model,
            crate::config::VALID_PARAKEET_MODELS.join(", ")
        )));
    }

    // Step 1: Load audio and convert to 16kHz mono (reuse existing pipeline)
    let samples =
        load_audio_samples_with_format(audio_path, hints.audio_format_extension(), config)?;
    stats.audio_duration_secs = samples.len() as f64 / 16000.0;
    if samples.is_empty() {
        return Err(TranscribeError::EmptyAudio);
    }

    // Noise reduction is not yet supported for parakeet — warn if configured
    if config.transcription.noise_reduction {
        tracing::debug!(
            "noise_reduction is enabled but not applied for parakeet engine \
             (nnnoiseless only supports the whisper path)"
        );
    }

    let native_vad_path = resolve_parakeet_native_vad_path(config);
    let samples = if native_vad_path.is_some() {
        tracing::debug!("native parakeet VAD available — skipping energy-based silence stripping");
        samples
    } else {
        strip_silence(&samples, 16000)
    };
    stats.samples_after_silence_strip = samples.len();
    if samples.is_empty() {
        return Err(TranscribeError::EmptyAudio);
    }

    // Step 2: supported secure Parakeet targets normalize into an anonymous
    // WAV and grant only the selected child an inherited descriptor. macOS is
    // routed to Whisper before this function because its pathname-only
    // Parakeet CLI cannot receive sealed audio.
    let mut tmp_wav = crate::pipeline::PrivateAudioTempFile::new("minutes-parakeet-", ".wav")
        .map_err(TranscribeError::Io)?;
    write_wav_16k_mono_to_writer(tmp_wav.prepare_for_write()?, &samples)?;
    tmp_wav.finish_write().map_err(TranscribeError::Io)?;
    let child_audio = tmp_wav.child_lease().map_err(TranscribeError::Io)?;
    let child_audio_path = child_audio.path();

    // Step 3: Resolve model and vocab paths
    let model_path = resolve_parakeet_model_path(config)?;
    let vocab_path = resolve_parakeet_vocab_path(config)?;
    let sidecar_audio_duration_secs = samples.len() as f64 / 16000.0;
    let resolved_binary = crate::parakeet::resolve_parakeet_binary(
        &config.transcription.parakeet_binary,
        crate::parakeet::ResolveParakeetBinaryMode::WarnAndFallback,
    )
    .map_err(|error| TranscribeError::ParakeetFailed(error.to_string()))?;
    let resolved_binary_str = resolved_binary.to_str().ok_or_else(|| {
        TranscribeError::ParakeetFailed("resolved parakeet binary path is not valid UTF-8".into())
    })?;

    #[cfg(unix)]
    if !crate::parakeet_sidecar::private_audio_transport_available() {
        if config.transcription.parakeet_sidecar_enabled == Some(true) {
            tracing::warn!(
                "parakeet-sidecar: configured warm server cannot receive the anonymous private-audio capability; using the supervised direct subprocess"
            );
        } else {
            tracing::debug!(
                "parakeet-sidecar: bypassing warm server for anonymous private audio capability"
            );
        }
    }

    #[cfg(not(unix))]
    if crate::parakeet_sidecar::sidecar_enabled_effective(config) {
        match crate::parakeet_sidecar::transcribe_via_global_sidecar(
            config,
            &model_path,
            &vocab_path,
            native_vad_path.as_deref(),
            child_audio_path,
            sidecar_audio_duration_secs,
            hints,
        ) {
            Ok(result) => {
                tracing::info!(
                    "parakeet-sidecar: using warm server path elapsed_ms={} first_request={} fp16={}",
                    result.elapsed_ms,
                    result.first_request_on_process,
                    result.effective_fp16
                );
                return transcribe_result_from_parakeet_parsed(
                    result.transcript,
                    stats,
                    result.first_request_on_process,
                    result.elapsed_ms,
                    config,
                );
            }
            Err(error) => {
                tracing::warn!(
                    "parakeet-sidecar: falling back to subprocess path: {}",
                    error
                );
            }
        }
    }

    // Step 4: Run parakeet subprocess
    // CLI syntax: parakeet <model.safetensors> <audio.wav> --vocab <tokenizer.vocab>
    // [--model type] [--timestamps] [--gpu]
    tracing::info!(
        binary = %resolved_binary.display(),
        model = %model_path.display(),
        vocab = %vocab_path.display(),
        audio = %crate::pipeline::private_audio_diagnostic_label(audio_path),
        "starting parakeet transcription"
    );

    let invocation_started = Instant::now();
    let host_process_key = format!(
        "{}::{}",
        resolved_binary.display(),
        config.transcription.parakeet_model.as_str()
    );
    let host_process_first_use = {
        let mut seen = parakeet_seen_models()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        seen.insert(host_process_key)
    };

    let use_gpu = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    let use_fp16 = use_gpu && config.transcription.parakeet_fp16;
    // A helper process would inherit the descriptor correctly, but it then
    // performs its own path-based timeout probe before spawning Parakeet. On
    // macOS `/dev/fd` duplicates share the open-file offset, so that probe can
    // advance the anonymous WAV past RIFF. Keep Unix private audio on the
    // directly supervised path where pre-exec resets the exact descriptor.
    let helper_allowed = !cfg!(unix)
        && hints.is_empty()
        && std::env::var_os("MINUTES_PARAKEET_FORCE_DIRECT").is_none()
        && std::env::var_os("MINUTES_PARAKEET_HELPER_ACTIVE").is_none();
    let parsed = if helper_allowed {
        if let Some(helper_path) = resolve_minutes_parakeet_helper() {
            let mut helper_command = crate::bounded_child::BoundedCommand::new(helper_path);
            helper_command
                .arg("parakeet-helper")
                .args(["--binary", resolved_binary_str])
                .args([
                    "--model-path",
                    model_path.to_str().ok_or_else(|| {
                        TranscribeError::ParakeetFailed("model path is not valid UTF-8".into())
                    })?,
                ])
                .args([
                    "--audio-path",
                    child_audio_path.to_str().ok_or_else(|| {
                        TranscribeError::ParakeetFailed("temp WAV path is not valid UTF-8".into())
                    })?,
                ])
                .args([
                    "--vocab-path",
                    vocab_path.to_str().ok_or_else(|| {
                        TranscribeError::ParakeetFailed("vocab path is not valid UTF-8".into())
                    })?,
                ])
                .args(["--model-id", &config.transcription.parakeet_model])
                .args(if use_gpu { vec!["--gpu"] } else { Vec::new() })
                .args(if use_fp16 { vec!["--fp16"] } else { Vec::new() })
                .env("MINUTES_PARAKEET_HELPER_ACTIVE", "1");
            if let Some(vad_path) = native_vad_path.as_ref().and_then(|path| path.to_str()) {
                helper_command.args(["--vad-path", vad_path]).args([
                    "--vad-threshold",
                    &PARAKEET_NATIVE_VAD_THRESHOLD.to_string(),
                ]);
            }
            child_audio
                .configure_command(&mut helper_command)
                .map_err(TranscribeError::Io)?;
            let helper_output = match output_with_timeout(
                helper_command,
                parakeet_timeout_for_audio_secs(sidecar_audio_duration_secs),
            ) {
                Ok((output, false)) => Ok(output),
                Ok((_output, true)) => Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "parakeet helper exceeded its wall-clock budget",
                )),
                Err(error) => Err(error),
            };

            match helper_output {
                Ok(output) if output.status.success() => serde_json::from_slice(&output.stdout)
                    .map_err(|error| {
                        TranscribeError::ParakeetFailed(format!(
                            "failed to parse helper JSON output: {}",
                            error
                        ))
                    })?,
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    log_parakeet_helper_failure_once(&output.status, &stderr);
                    match run_parakeet_cli_structured_with_private_audio(
                        resolved_binary_str,
                        &model_path,
                        child_audio_path,
                        &vocab_path,
                        &config.transcription.parakeet_model,
                        use_gpu,
                        native_vad_path.as_deref(),
                        PARAKEET_NATIVE_VAD_THRESHOLD,
                        config,
                        hints,
                        Some(&child_audio),
                        Some(sidecar_audio_duration_secs),
                    ) {
                        Ok(parsed) => parsed,
                        Err(error @ TranscribeError::EmptyAudio)
                        | Err(error @ TranscribeError::EmptyTranscript(_)) => {
                            return Err(error);
                        }
                        Err(_) => {
                            return Err(TranscribeError::ParakeetFailed(
                                stderr
                                    .lines()
                                    .last()
                                    .unwrap_or("unknown helper error")
                                    .to_string(),
                            ));
                        }
                    }
                }
                Err(spawn_error) => {
                    log_parakeet_helper_spawn_failure_once(&spawn_error);
                    run_parakeet_cli_structured_with_private_audio(
                        resolved_binary_str,
                        &model_path,
                        child_audio_path,
                        &vocab_path,
                        &config.transcription.parakeet_model,
                        use_gpu,
                        native_vad_path.as_deref(),
                        PARAKEET_NATIVE_VAD_THRESHOLD,
                        config,
                        hints,
                        Some(&child_audio),
                        Some(sidecar_audio_duration_secs),
                    )?
                }
            }
        } else {
            run_parakeet_cli_structured_with_private_audio(
                resolved_binary_str,
                &model_path,
                child_audio_path,
                &vocab_path,
                &config.transcription.parakeet_model,
                use_gpu,
                native_vad_path.as_deref(),
                PARAKEET_NATIVE_VAD_THRESHOLD,
                config,
                hints,
                Some(&child_audio),
                Some(sidecar_audio_duration_secs),
            )?
        }
    } else {
        run_parakeet_cli_structured_with_private_audio(
            resolved_binary_str,
            &model_path,
            child_audio_path,
            &vocab_path,
            &config.transcription.parakeet_model,
            use_gpu,
            native_vad_path.as_deref(),
            PARAKEET_NATIVE_VAD_THRESHOLD,
            config,
            hints,
            Some(&child_audio),
            Some(sidecar_audio_duration_secs),
        )?
    };
    let elapsed_ms = invocation_started.elapsed().as_millis() as u64;
    transcribe_result_from_parakeet_parsed(
        parsed,
        stats,
        host_process_first_use,
        elapsed_ms,
        config,
    )
}

/// Parse parakeet.cpp text output into `[M:SS] text` lines matching whisper format.
///
/// parakeet.cpp with `--timestamps` outputs lines like:
///   `[0.00 - 2.50] Hello world`
///   `[2.80 - 5.10] How are you`
///
/// Applies the full anti-hallucination pipeline: dedup_segments, dedup_interleaved,
/// and trim_trailing_noise — matching the whisper path exactly.
#[cfg(feature = "parakeet")]
#[derive(Debug)]
struct ParakeetFilterStats {
    raw_segments: usize,
    after_dedup: usize,
    after_interleaved: usize,
    after_script_filter: usize,
    after_noise_markers: usize,
    after_trailing_trim: usize,
}

#[cfg(feature = "parakeet")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParakeetCliSegment {
    pub start_secs: f64,
    pub end_secs: f64,
    pub confidence: Option<f32>,
    pub text: String,
}

#[cfg(feature = "parakeet")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParakeetCliTranscript {
    pub raw_output: String,
    pub segments: Vec<ParakeetCliSegment>,
    pub transcript: String,
}

#[cfg(feature = "parakeet")]
fn transcribe_result_from_parakeet_parsed(
    parsed: ParakeetCliTranscript,
    mut stats: FilterStats,
    host_process_first_use: bool,
    elapsed_ms: u64,
    config: &Config,
) -> Result<TranscribeResult, TranscribeError> {
    let transcript = parsed.transcript.clone();
    let pstats = {
        let raw_segments = parsed.segments.len();
        let lines: Vec<String> = parsed
            .segments
            .iter()
            .map(|segment| {
                let mins = (segment.start_secs / 60.0) as u64;
                let secs = (segment.start_secs % 60.0) as u64;
                format!("[{}:{:02}] {}", mins, secs, segment.text)
            })
            .collect();
        let cleanup = run_transcript_cleanup_pipeline(lines);
        ParakeetFilterStats {
            raw_segments,
            after_dedup: cleanup.after(TranscriptCleanupStage::DedupSegments),
            after_interleaved: cleanup.after(TranscriptCleanupStage::DedupInterleaved),
            after_script_filter: cleanup.after(TranscriptCleanupStage::StripForeignScript),
            after_noise_markers: cleanup.after(TranscriptCleanupStage::CollapseNoiseMarkers),
            after_trailing_trim: cleanup.after(TranscriptCleanupStage::TrimTrailingNoise),
        }
    };

    stats.raw_segments = pstats.raw_segments;
    stats.after_no_speech_filter = pstats.raw_segments;
    stats.after_dedup = pstats.after_dedup;
    stats.after_interleaved = pstats.after_interleaved;
    stats.after_script_filter = pstats.after_script_filter;
    stats.after_noise_markers = pstats.after_noise_markers;
    stats.after_trailing_trim = pstats.after_trailing_trim;

    let word_count = transcript.split_whitespace().count();
    stats.final_words = word_count;
    tracing::info!(
        words = word_count,
        segments = parsed.segments.len(),
        host_process_first_use,
        elapsed_ms,
        diagnosis = stats.diagnosis(),
        "parakeet transcription complete"
    );
    if let (Some(first), Some(last)) = (parsed.segments.first(), parsed.segments.last()) {
        tracing::debug!(
            first_segment_start_secs = first.start_secs,
            first_segment_confidence = first.confidence.unwrap_or(-1.0),
            last_segment_end_secs = last.end_secs,
            last_segment_confidence = last.confidence.unwrap_or(-1.0),
            sample_text = %first.text,
            raw_output_len = parsed.raw_output.len(),
            "structured parakeet transcript parsed"
        );
    }

    if transcript.is_empty() {
        return Err(TranscribeError::EmptyTranscript(
            config.transcription.min_words,
        ));
    }

    Ok(TranscribeResult {
        text: transcript,
        stats,
        segments: vec![],
        acoustic_confidence: Vec::new(),
        detected_language: None,
    })
}

#[cfg(feature = "parakeet")]
fn parakeet_seen_models() -> &'static Mutex<HashSet<String>> {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(HashSet::new()))
}

#[cfg(feature = "parakeet")]
pub(crate) fn combined_parakeet_boost_phrases(config: &Config, hints: &DecodeHints) -> Vec<String> {
    let mut phrases = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for phrase in hints.parakeet_local_boost_phrases() {
        let key = phrase.to_ascii_lowercase();
        if seen.insert(key) {
            phrases.push(phrase);
        }
    }

    let limit = config.transcription.parakeet_boost_limit;
    if limit > 0 {
        #[cfg(test)]
        let global_phrases = crate::graph::parakeet_boost_phrases(config, limit);
        #[cfg(not(test))]
        let global_phrases = crate::graph_worker::run_policy_projection_worker(
            config,
            crate::graph::PolicyProjectionRequest::ParakeetBoostPhrases { limit },
        )
        .and_then(|response| match response {
            crate::graph::PolicyProjectionResponse::ParakeetBoostPhrases(phrases) => Ok(phrases),
            _ => Err("policy graph worker returned the wrong boost-phrase response".into()),
        })
        .map_err(|error| crate::graph::GraphError::Io(std::io::Error::other(error)));
        match global_phrases {
            Ok(global_phrases) => {
                for phrase in global_phrases {
                    let key = phrase.to_ascii_lowercase();
                    if seen.insert(key) {
                        phrases.push(phrase);
                    }
                }
            }
            Err(error) => {
                tracing::debug!(error = %error, "could not load parakeet boost phrases");
            }
        }
    }

    phrases
}

#[cfg(feature = "parakeet")]
fn append_parakeet_boost_args(
    command: &mut crate::bounded_child::BoundedCommand,
    config: &Config,
    hints: &DecodeHints,
) {
    let phrases = combined_parakeet_boost_phrases(config, hints);
    if phrases.is_empty() {
        return;
    }

    command.args([
        "--boost-score",
        &config.transcription.parakeet_boost_score.to_string(),
    ]);
    for phrase in &phrases {
        command.args(["--boost", phrase]);
    }
    tracing::debug!(phrases = phrases.len(), "applied parakeet boost phrases");
}

#[cfg(feature = "parakeet")]
fn parakeet_gpu_unavailable(stderr: &str) -> bool {
    stderr.contains("Metal GPU not available")
}

#[cfg(feature = "parakeet")]
#[allow(clippy::too_many_arguments)]
fn build_parakeet_command(
    binary: &str,
    model_str: &str,
    audio_args: &[&str],
    vocab_str: &str,
    model_id: &str,
    use_gpu: bool,
    use_fp16: bool,
    vad_path: Option<&str>,
    vad_threshold: f32,
    config: &Config,
    hints: &DecodeHints,
) -> crate::bounded_child::BoundedCommand {
    let mut command = crate::bounded_child::BoundedCommand::new(binary);
    command.arg(model_str);
    for audio_arg in audio_args {
        command.arg(audio_arg);
    }
    command
        .args(["--vocab", vocab_str])
        .args(["--model", model_id])
        .arg("--timestamps");
    if use_gpu {
        command.arg("--gpu");
        if use_fp16 {
            command.arg("--fp16");
        }
    }
    if let Some(vad_path) = vad_path {
        command
            .args(["--vad", vad_path])
            .args(["--vad-threshold", &vad_threshold.to_string()]);
    }
    append_parakeet_boost_args(&mut command, config, hints);
    command
}

/// Hard ceiling on a single parakeet subprocess invocation. Scaled to 3× the
/// audio duration so batch jobs on long recordings never trip it, with a floor
/// generous enough to absorb a cold model load. Without this, a wedged
/// subprocess blocks its caller forever — the live recording sidecar froze for
/// 27 minutes mid-meeting on exactly this path (2026-06-10).
#[cfg(feature = "parakeet")]
const PARAKEET_SUBPROCESS_TIMEOUT_FLOOR_SECS: u64 = 90;
#[cfg(feature = "parakeet")]
const PARAKEET_SUBPROCESS_TIMEOUT_CEIL_SECS: u64 = 1800;

#[cfg(feature = "parakeet")]
fn parakeet_subprocess_timeout(audio_args: &[&str]) -> std::time::Duration {
    let audio_secs = audio_args
        .iter()
        .filter_map(|arg| estimate_wav_secs(Path::new(arg)))
        .fold(0.0_f64, f64::max);
    if audio_secs == 0.0 {
        // Duration unknown (non-WAV input or unreadable header). Killing a
        // legitimate long job is worse than waiting longer to declare a wedge,
        // so fall to the ceiling, not the floor.
        return std::time::Duration::from_secs(PARAKEET_SUBPROCESS_TIMEOUT_CEIL_SECS);
    }
    parakeet_timeout_for_audio_secs(audio_secs)
}

#[cfg(feature = "parakeet")]
fn parakeet_timeout_for_audio_secs(audio_secs: f64) -> std::time::Duration {
    let scaled = (audio_secs * 3.0).ceil() as u64;
    std::time::Duration::from_secs(scaled.clamp(
        PARAKEET_SUBPROCESS_TIMEOUT_FLOOR_SECS,
        PARAKEET_SUBPROCESS_TIMEOUT_CEIL_SECS,
    ))
}

#[cfg(feature = "parakeet")]
fn estimate_wav_secs(path: &Path) -> Option<f64> {
    match crate::pipeline::authorized_audio_stdin(path) {
        Ok(Some(file)) => estimate_wav_reader_secs(hound::WavReader::new(file).ok()?),
        Ok(None) => estimate_wav_reader_secs(hound::WavReader::open(path).ok()?),
        Err(_) => None,
    }
}

#[cfg(feature = "parakeet")]
fn estimate_wav_reader_secs<R: Read>(reader: hound::WavReader<R>) -> Option<f64> {
    let spec = reader.spec();
    if spec.sample_rate == 0 {
        return None;
    }
    Some(reader.duration() as f64 / spec.sample_rate as f64)
}

/// Run a command to completion like `Command::output()`, but kill the child
/// if it exceeds `timeout`. Pipes are drained on dedicated threads so a child
/// that fills stdout/stderr can't deadlock against the wait loop. Returns the
/// output plus whether the child was killed by the timeout.
#[cfg(feature = "parakeet")]
fn output_with_timeout(
    mut command: crate::bounded_child::BoundedCommand,
    timeout: std::time::Duration,
) -> std::io::Result<(std::process::Output, bool)> {
    let run = crate::bounded_child::run(
        &mut command,
        None,
        crate::bounded_child::StdoutTarget::Capture {
            max_bytes: crate::bounded_child::DEFAULT_STDOUT_LIMIT,
        },
        crate::bounded_child::ChildBudget {
            wall_clock: timeout,
            stderr_tail: crate::bounded_child::DEFAULT_STDERR_TAIL,
        },
    )?;
    Ok((run.output, run.timed_out))
}

#[cfg(feature = "parakeet")]
#[allow(clippy::too_many_arguments)]
fn run_parakeet_command_with_cpu_fallback(
    binary: &str,
    model_str: &str,
    audio_args: &[&str],
    vocab_str: &str,
    model_id: &str,
    use_gpu: bool,
    use_fp16: bool,
    vad_path: Option<&str>,
    vad_threshold: f32,
    config: &Config,
    hints: &DecodeHints,
    private_audio: Option<&crate::pipeline::PrivateAudioChildLease>,
    known_audio_duration_secs: Option<f64>,
) -> Result<(std::process::Output, bool), TranscribeError> {
    let mut attempted_gpu = use_gpu;
    let timeout = known_audio_duration_secs
        .map(parakeet_timeout_for_audio_secs)
        .unwrap_or_else(|| parakeet_subprocess_timeout(audio_args));
    loop {
        let mut command = build_parakeet_command(
            binary,
            model_str,
            audio_args,
            vocab_str,
            model_id,
            attempted_gpu,
            use_fp16 && attempted_gpu,
            vad_path,
            vad_threshold,
            config,
            hints,
        );
        if let Some(private_audio) = private_audio {
            private_audio
                .configure_command(&mut command)
                .map_err(TranscribeError::Io)?;
        }
        let (output, timed_out) = output_with_timeout(command, timeout).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                TranscribeError::ParakeetNotFound
            } else {
                TranscribeError::ParakeetFailed(format!("spawn error: {}", e))
            }
        })?;

        if timed_out {
            tracing::error!(
                timeout_secs = timeout.as_secs(),
                gpu = attempted_gpu,
                "parakeet subprocess exceeded timeout and was killed"
            );
            // A wedged GPU run gets the same one-shot CPU retry a crashed GPU
            // run gets — a Metal hang shouldn't be a harder failure than a
            // Metal crash.
            if attempted_gpu {
                tracing::warn!("parakeet GPU run timed out; retrying once on CPU");
                attempted_gpu = false;
                continue;
            }
            return Err(TranscribeError::ParakeetFailed(format!(
                "parakeet subprocess exceeded {}s timeout and was killed",
                timeout.as_secs()
            )));
        }

        if output.status.success() {
            return Ok((output, attempted_gpu));
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        if attempted_gpu && parakeet_gpu_unavailable(&stderr) {
            tracing::warn!("parakeet GPU path unavailable at runtime; retrying on CPU");
            attempted_gpu = false;
            continue;
        }

        return Err(TranscribeError::ParakeetFailed(
            stderr.lines().last().unwrap_or("unknown error").to_string(),
        ));
    }
}

#[cfg(feature = "parakeet")]
fn resolve_minutes_parakeet_helper() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("MINUTES_PARAKEET_HELPER") {
        let path = PathBuf::from(explicit);
        if path.exists() {
            return Some(path);
        }
    }

    if let Ok(current) = std::env::current_exe() {
        if current
            .file_name()
            .and_then(|value| value.to_str())
            .map(|value| value == "minutes")
            .unwrap_or(false)
        {
            return Some(current);
        }
    }

    which::which("minutes").ok()
}

#[cfg(feature = "parakeet")]
#[derive(Debug, Clone)]
pub struct ParakeetWarmupStats {
    pub elapsed_ms: u64,
    pub model: String,
    pub used_gpu: bool,
}

// Word-to-sentence grouping is in crate::parakeet::group_word_segments

/// Atomically take a one-shot "this is the first call" signal from a
/// caller-owned gate. Returns `true` exactly once across the lifetime of
/// the gate; subsequent calls return `false`.
///
/// Used by the parakeet-helper failure logging below to emit warn on the
/// first failure of each kind per process and then go quiet so a long
/// recording does not flood the log. Each distinct failure mode passes
/// its own `static AtomicBool` so non-zero exit and spawn failure are
/// gated independently.
///
/// Extracted as a free function (rather than inlined) so the
/// loud-first-then-quiet semantics can be unit-tested with a non-static
/// gate. The static gate would otherwise leak state across tests in the
/// same process.
#[cfg(feature = "parakeet")]
fn loud_once(gate: &AtomicBool) -> bool {
    !gate.swap(true, Ordering::Relaxed)
}

/// Classify a helper non-zero exit as either an argv/clap contract mismatch
/// (the issue #163 failure mode) or an ordinary runtime outcome.
///
/// The distinction matters because the two demand opposite responses. A
/// contract mismatch — `transcribe.rs` builds a flag the `ParakeetHelper` clap
/// struct in `crates/cli/src/main.rs` doesn't accept — makes the helper reject
/// *every* invocation, so the fast host-process path is silently dead and a
/// maintainer must go re-sync the flags. clap signals this by exiting with code
/// 2 and printing a `usage:` / `unexpected argument` / `required arguments`
/// diagnostic. An ordinary runtime outcome — the helper parsed its args, ran,
/// and simply produced nothing usable (silence, or a clip below the word
/// minimum) — exits 1 with an `anyhow` `Error: ...` line and is usually benign.
/// Only the former should send anyone hunting for flag drift.
#[cfg(feature = "parakeet")]
fn helper_failure_is_argv_mismatch(status: &std::process::ExitStatus, stderr: &str) -> bool {
    if status.code() == Some(2) {
        return true;
    }
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unexpected argument")
        || lower.contains("following required arguments")
        || lower.contains("usage:")
}

/// Log the FIRST helper-subprocess non-zero exit per process at warn level
/// before falling back to direct invocation. Subsequent failures are
/// silenced (debug only) to avoid log spam during a recording.
///
/// The message is tailored to the failure class (see
/// [`helper_failure_is_argv_mismatch`]). An argv/clap contract mismatch is the
/// issue #163 regression — the fast host-process path is dead for every
/// utterance until the flags are re-synced — so that case points explicitly at
/// the two structs to reconcile. A plain "ran but produced no usable transcript"
/// exit is usually benign (silence / below word minimum) and must NOT masquerade
/// as an argv bug, or it sends maintainers chasing a phantom flag drift. Either
/// way the loud first occurrence forces the failure onto someone's screen
/// instead of into the void.
#[cfg(feature = "parakeet")]
fn log_parakeet_helper_failure_once(status: &std::process::ExitStatus, stderr: &str) {
    static GATE: AtomicBool = AtomicBool::new(false);
    let last_line = stderr.lines().last().unwrap_or("").trim();
    let argv_mismatch = helper_failure_is_argv_mismatch(status, stderr);
    if loud_once(&GATE) {
        if argv_mismatch {
            tracing::warn!(
                exit_status = ?status,
                stderr_tail = %last_line,
                "parakeet-helper rejected its arguments; falling back to direct \
                 subprocess. This is an argv/clap contract drift: every flag built \
                 in transcribe::transcribe_with_parakeet must be accepted by the \
                 ParakeetHelper clap struct in crates/cli/src/main.rs (issue #163). \
                 The fast host-process path stays dead until they are re-synced. \
                 Logged once per process; subsequent failures are debug-level."
            );
        } else {
            tracing::warn!(
                exit_status = ?status,
                stderr_tail = %last_line,
                "parakeet-helper ran but returned no usable transcript; falling \
                 back to direct subprocess. This is usually benign (silence or a \
                 clip below the word minimum), NOT an argv mismatch. Investigate \
                 only if it persists on audio with clear speech. Logged once per \
                 process; subsequent failures are debug-level."
            );
        }
    } else {
        tracing::debug!(
            exit_status = ?status,
            stderr_tail = %last_line,
            argv_mismatch,
            "parakeet-helper exited non-zero (suppressed; first occurrence already logged)"
        );
    }
}

/// Companion to [`log_parakeet_helper_failure_once`] for the case where the
/// helper subprocess could not be spawned at all (binary missing, permission
/// denied, etc.). Same loud-first-then-quiet semantics.
#[cfg(feature = "parakeet")]
fn log_parakeet_helper_spawn_failure_once(error: &std::io::Error) {
    static GATE: AtomicBool = AtomicBool::new(false);
    if loud_once(&GATE) {
        tracing::warn!(
            error = %error,
            "parakeet-helper spawn failed; falling back to direct subprocess. \
             This message is logged once per process; subsequent failures will \
             be debug-level."
        );
    } else {
        tracing::debug!(
            error = %error,
            "parakeet-helper spawn failed (suppressed; first occurrence already logged)"
        );
    }
}

#[cfg(feature = "parakeet")]
#[allow(clippy::too_many_arguments)]
pub fn run_parakeet_cli_structured(
    binary: &str,
    model_path: &Path,
    audio_path: &Path,
    vocab_path: &Path,
    model_id: &str,
    use_gpu: bool,
    vad_path: Option<&Path>,
    vad_threshold: f32,
    config: &Config,
    hints: &DecodeHints,
) -> Result<ParakeetCliTranscript, TranscribeError> {
    ensure_parakeet_cli_transport_available()?;
    run_parakeet_cli_structured_with_private_audio(
        binary,
        model_path,
        audio_path,
        vocab_path,
        model_id,
        use_gpu,
        vad_path,
        vad_threshold,
        config,
        hints,
        None,
        None,
    )
}

#[cfg(feature = "parakeet")]
#[allow(clippy::too_many_arguments)]
fn run_parakeet_cli_structured_with_private_audio(
    binary: &str,
    model_path: &Path,
    audio_path: &Path,
    vocab_path: &Path,
    model_id: &str,
    use_gpu: bool,
    vad_path: Option<&Path>,
    vad_threshold: f32,
    config: &Config,
    hints: &DecodeHints,
    private_audio: Option<&crate::pipeline::PrivateAudioChildLease>,
    known_audio_duration_secs: Option<f64>,
) -> Result<ParakeetCliTranscript, TranscribeError> {
    let model_str = model_path
        .to_str()
        .ok_or_else(|| TranscribeError::ParakeetFailed("model path is not valid UTF-8".into()))?;
    let wav_str = audio_path
        .to_str()
        .ok_or_else(|| TranscribeError::ParakeetFailed("audio path is not valid UTF-8".into()))?;
    let vocab_str = vocab_path
        .to_str()
        .ok_or_else(|| TranscribeError::ParakeetFailed("vocab path is not valid UTF-8".into()))?;

    let use_fp16 = use_gpu && config.transcription.parakeet_fp16;
    let (output, _used_gpu) = run_parakeet_command_with_cpu_fallback(
        binary,
        model_str,
        &[wav_str],
        vocab_str,
        model_id,
        use_gpu,
        use_fp16,
        vad_path.and_then(|path| path.to_str()),
        vad_threshold,
        config,
        hints,
        private_audio,
        known_audio_duration_secs,
    )?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let (parsed, _transcript, _stats) = parse_parakeet_output(&stdout, config)?;
    Ok(parsed)
}

#[cfg(feature = "parakeet")]
#[allow(clippy::too_many_arguments)]
pub fn run_parakeet_cli_structured_batch(
    binary: &str,
    model_path: &Path,
    audio_paths: &[PathBuf],
    vocab_path: &Path,
    model_id: &str,
    use_gpu: bool,
    vad_path: Option<&Path>,
    vad_threshold: f32,
    config: &Config,
    hints: &DecodeHints,
) -> Result<Vec<Result<ParakeetCliTranscript, TranscribeError>>, TranscribeError> {
    ensure_parakeet_cli_transport_available()?;
    if audio_paths.is_empty() {
        return Ok(Vec::new());
    }

    let model_str = model_path
        .to_str()
        .ok_or_else(|| TranscribeError::ParakeetFailed("model path is not valid UTF-8".into()))?;
    let vocab_str = vocab_path
        .to_str()
        .ok_or_else(|| TranscribeError::ParakeetFailed("vocab path is not valid UTF-8".into()))?;

    let use_fp16 = use_gpu && config.transcription.parakeet_fp16;
    let audio_args = audio_paths
        .iter()
        .map(|audio_path| {
            audio_path.to_str().ok_or_else(|| {
                TranscribeError::ParakeetFailed("audio path is not valid UTF-8".into())
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let (output, _used_gpu) = run_parakeet_command_with_cpu_fallback(
        binary,
        model_str,
        &audio_args,
        vocab_str,
        model_id,
        use_gpu,
        use_fp16,
        vad_path.and_then(|path| path.to_str()),
        vad_threshold,
        config,
        hints,
        None,
        None,
    )?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_parakeet_batch_output(&stdout, audio_paths.len(), config)
}

#[cfg(feature = "parakeet")]
fn ensure_parakeet_cli_transport_available() -> Result<(), TranscribeError> {
    let capability = crate::pipeline::parakeet_capability(true);
    if capability.selectable {
        Ok(())
    } else {
        Err(TranscribeError::EngineNotAvailable(format!(
            "parakeet {}",
            capability.unavailable_reason()
        )))
    }
}

#[cfg(feature = "parakeet")]
fn parse_parakeet_batch_output(
    raw_output: &str,
    expected_sections: usize,
    config: &Config,
) -> Result<Vec<Result<ParakeetCliTranscript, TranscribeError>>, TranscribeError> {
    let mut sections: Vec<(bool, Vec<String>)> = Vec::new();
    let mut current: Option<(bool, Vec<String>)> = None;

    for line in raw_output.lines() {
        let trimmed = line.trim_end();
        if trimmed.starts_with("--- [") && trimmed.contains("] ") && trimmed.contains("tokens") {
            if let Some(section) = current.take() {
                sections.push(section);
            }
            let zero_tokens = trimmed.contains("(0 tokens)");
            current = Some((zero_tokens, Vec::new()));
            continue;
        }

        if let Some((_, body)) = current.as_mut() {
            body.push(trimmed.to_string());
        }
    }

    if let Some(section) = current.take() {
        sections.push(section);
    }

    if sections.len() != expected_sections {
        return Err(TranscribeError::ParakeetFailed(format!(
            "expected {} batched parakeet sections, found {}",
            expected_sections,
            sections.len()
        )));
    }

    Ok(sections
        .into_iter()
        .map(|(zero_tokens, body)| {
            if zero_tokens {
                return Err(TranscribeError::EmptyTranscript(
                    config.transcription.min_words,
                ));
            }
            let section_output = body.join("\n");
            parse_parakeet_output(&section_output, config).map(|(parsed, _, _)| parsed)
        })
        .collect())
}

#[cfg(feature = "parakeet")]
fn parse_parakeet_output(
    raw_output: &str,
    config: &Config,
) -> Result<(ParakeetCliTranscript, String, ParakeetFilterStats), TranscribeError> {
    let raw = raw_output.trim();
    if raw.is_empty() {
        return Err(TranscribeError::EmptyTranscript(
            config.transcription.min_words,
        ));
    }

    let mut lines = Vec::new();
    let mut segments = Vec::new();
    let mut has_timestamps = false;

    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        // Try to parse "[start - end] text" format
        if let Some(rest) = line.strip_prefix('[') {
            if let Some(bracket_end) = rest.find(']') {
                let timestamp_part = &rest[..bracket_end];
                let mut text = rest[bracket_end + 1..].trim();
                // Strip optional confidence prefix: "(0.54) actual text"
                if text.starts_with('(') {
                    if let Some(paren_end) = text.find(')') {
                        text = text[paren_end + 1..].trim();
                    }
                }

                if let Some((start_str, _end_str)) = timestamp_part.split_once('-') {
                    // Strip trailing 's' suffix (parakeet.cpp outputs "2.80s")
                    let start_clean = start_str.trim().trim_end_matches('s');
                    let end_clean = _end_str.trim().trim_end_matches('s');
                    if let (Ok(start_secs), Ok(end_secs)) =
                        (start_clean.parse::<f64>(), end_clean.parse::<f64>())
                    {
                        let mins = (start_secs / 60.0) as u64;
                        let secs = (start_secs % 60.0) as u64;
                        if !text.is_empty() {
                            lines.push(format!("[{}:{:02}] {}", mins, secs, text));
                            let confidence = rest[bracket_end + 1..]
                                .trim()
                                .strip_prefix('(')
                                .and_then(|value| value.split_once(')'))
                                .and_then(|(value, _)| value.parse::<f32>().ok());
                            segments.push(ParakeetCliSegment {
                                start_secs,
                                end_secs,
                                confidence,
                                text: text.to_string(),
                            });
                            has_timestamps = true;
                        }
                        continue;
                    }
                }
            }
        }

        // Non-timestamp line — skip (don't fake [0:00] timestamps)
    }

    if segments.is_empty() {
        let zero_token_banner = raw
            .lines()
            .map(str::trim)
            .any(|line| line == "--- Transcription (0 tokens) ---");
        if zero_token_banner {
            return Err(TranscribeError::EmptyTranscript(
                config.transcription.min_words,
            ));
        }
        if !has_timestamps {
            // No parseable output at all — include a snippet in the error for debugging
            let preview: String = raw.chars().take(200).collect();
            return Err(TranscribeError::ParakeetFailed(format!(
                "could not parse parakeet output (no [start - end] timestamps found). \
                 First 200 chars: {}",
                preview
            )));
        }
    }

    parakeet_transcript_from_segments_with_stats(raw, segments, config)
}

#[cfg(feature = "parakeet")]
pub(crate) fn parakeet_transcript_from_segments(
    raw_output: &str,
    segments: Vec<ParakeetCliSegment>,
    config: &Config,
) -> Result<ParakeetCliTranscript, TranscribeError> {
    let (parsed, _, _) =
        parakeet_transcript_from_segments_with_stats(raw_output, segments, config)?;
    Ok(parsed)
}

#[cfg(feature = "parakeet")]
fn parakeet_transcript_from_segments_with_stats(
    raw_output: &str,
    segments: Vec<ParakeetCliSegment>,
    config: &Config,
) -> Result<(ParakeetCliTranscript, String, ParakeetFilterStats), TranscribeError> {
    let segments = crate::parakeet::group_word_segments(&segments);
    let lines: Vec<String> = segments
        .iter()
        .map(|segment| {
            let mins = (segment.start_secs / 60.0) as u64;
            let secs = (segment.start_secs % 60.0) as u64;
            format!("[{}:{:02}] {}", mins, secs, segment.text)
        })
        .collect();
    let raw_segments = lines.len();

    if lines.is_empty() {
        return Err(TranscribeError::EmptyTranscript(
            config.transcription.min_words,
        ));
    }

    let cleanup = run_transcript_cleanup_pipeline(lines);

    let pstats = ParakeetFilterStats {
        raw_segments,
        after_dedup: cleanup.after(TranscriptCleanupStage::DedupSegments),
        after_interleaved: cleanup.after(TranscriptCleanupStage::DedupInterleaved),
        after_script_filter: cleanup.after(TranscriptCleanupStage::StripForeignScript),
        after_noise_markers: cleanup.after(TranscriptCleanupStage::CollapseNoiseMarkers),
        after_trailing_trim: cleanup.after(TranscriptCleanupStage::TrimTrailingNoise),
    };

    let transcript = cleanup.lines.join("\n");
    if transcript.is_empty() {
        return Err(TranscribeError::EmptyTranscript(
            config.transcription.min_words,
        ));
    }

    let transcript_with_newline = format!("{}\n", transcript);
    Ok((
        ParakeetCliTranscript {
            raw_output: raw_output.to_string(),
            segments,
            transcript: transcript_with_newline.clone(),
        },
        transcript_with_newline,
        pstats,
    ))
}

/// Write f32 samples as a 16kHz mono 16-bit WAV file.
///
/// Used by Parakeet development helpers only after the shared
/// secure-transport gate passes.
#[cfg(feature = "parakeet")]
pub(crate) fn write_wav_16k_mono(path: &Path, samples: &[f32]) -> Result<(), TranscribeError> {
    let file = std::fs::File::create(path)?;
    write_wav_16k_mono_to_writer(file, samples)
}

pub(crate) fn write_wav_16k_mono_to_writer<W: Write>(
    writer: W,
    samples: &[f32],
) -> Result<(), TranscribeError> {
    let data_bytes = samples
        .len()
        .checked_mul(2)
        .and_then(|bytes| u32::try_from(bytes).ok())
        .ok_or_else(|| {
            TranscribeError::Io(std::io::Error::other(
                "16 kHz WAV exceeds the RIFF byte limit",
            ))
        })?;
    let riff_bytes = 36_u32
        .checked_add(data_bytes)
        .ok_or_else(|| TranscribeError::Io(std::io::Error::other("16 kHz WAV size overflowed")))?;
    let mut writer = writer;
    writer.write_all(b"RIFF")?;
    writer.write_all(&riff_bytes.to_le_bytes())?;
    writer.write_all(b"WAVEfmt ")?;
    writer.write_all(&16_u32.to_le_bytes())?;
    writer.write_all(&1_u16.to_le_bytes())?;
    writer.write_all(&1_u16.to_le_bytes())?;
    writer.write_all(&16_000_u32.to_le_bytes())?;
    writer.write_all(&32_000_u32.to_le_bytes())?;
    writer.write_all(&2_u16.to_le_bytes())?;
    writer.write_all(&16_u16.to_le_bytes())?;
    writer.write_all(b"data")?;
    writer.write_all(&data_bytes.to_le_bytes())?;
    for &s in samples {
        let sample = (s * 32767.0).clamp(-32768.0, 32767.0) as i16;
        writer.write_all(&sample.to_le_bytes())?;
    }
    writer.flush()?;
    Ok(())
}

#[cfg(all(feature = "parakeet", feature = "streaming"))]
pub(crate) fn stage_private_wav_16k_mono(
    prefix: &str,
    samples: &[f32],
) -> Result<crate::pipeline::PrivateAudioTempFile, TranscribeError> {
    let mut audio = crate::pipeline::PrivateAudioTempFile::new(prefix, ".wav")?;
    write_wav_16k_mono_to_writer(audio.prepare_for_write()?, samples)?;
    audio.finish_write()?;
    Ok(audio)
}

/// Resolve the parakeet model file path.
///
/// Looks for `.safetensors` files in `~/.minutes/models/parakeet/`.
#[cfg(feature = "parakeet")]
pub(crate) fn resolve_parakeet_model_path(config: &Config) -> Result<PathBuf, TranscribeError> {
    let model_name = &config.transcription.parakeet_model;
    let model_dir = crate::parakeet::installs_root(config);

    if let Some(candidate) = crate::parakeet::resolve_model_file(config, model_name) {
        return Ok(candidate);
    }

    // Try as absolute path
    let direct = PathBuf::from(model_name);
    if direct.exists() {
        return Ok(direct);
    }

    let mut message = format!(
        "Expected parakeet model \"{}\" in {}.\n\nTo fix this, run:\n\n    minutes setup --parakeet\n",
        model_name,
        model_dir.display(),
    );
    if model_name == "tdt-600m"
        && crate::parakeet::resolve_model_file(config, "tdt-ctc-110m").is_some()
    {
        message.push_str(
            "\nIt looks like you still have the older English-only `tdt-ctc-110m` model installed.\n\
             If you want to keep using it, add this to ~/.config/minutes/config.toml:\n\n\
                 parakeet_model = \"tdt-ctc-110m\"\n\
                 parakeet_vocab = \"tdt-ctc-110m.tokenizer.vocab\"\n",
        );
    }
    Err(TranscribeError::ModelNotFound(message))
}

/// Resolve the parakeet SentencePiece vocab file path.
///
/// Looks for the vocab file in `~/.minutes/models/parakeet/` alongside the model.
#[cfg(feature = "parakeet")]
pub(crate) fn resolve_parakeet_vocab_path(config: &Config) -> Result<PathBuf, TranscribeError> {
    let model_dir = crate::parakeet::installs_root(config);
    let vocab_name = &config.transcription.parakeet_vocab;
    if let Some(candidate) = crate::parakeet::resolve_tokenizer_file(
        config,
        &config.transcription.parakeet_model,
        vocab_name,
    ) {
        return Ok(candidate);
    }

    // Try as absolute path
    let direct = PathBuf::from(vocab_name);
    if direct.exists() {
        return Ok(direct);
    }

    Err(TranscribeError::ModelNotFound(format!(
        "Expected parakeet vocab file \"{}\" in {}. Generated during model conversion.",
        vocab_name,
        model_dir.display(),
    )))
}

#[cfg(feature = "parakeet")]
pub(crate) fn resolve_parakeet_native_vad_path(config: &Config) -> Option<PathBuf> {
    let mut candidates =
        vec![crate::parakeet::installs_root(config).join("silero_vad_v5.safetensors")];

    let configured_vad = PathBuf::from(&config.transcription.vad_model);
    if configured_vad
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.eq_ignore_ascii_case("safetensors"))
        .unwrap_or(false)
    {
        candidates.push(configured_vad);
    }

    candidates.into_iter().find(|candidate| candidate.exists())
}

#[cfg(feature = "parakeet")]
pub fn transcribe_parakeet_batch(
    audio_paths: &[PathBuf],
    config: &Config,
) -> Result<Vec<Result<TranscribeResult, TranscribeError>>, TranscribeError> {
    ensure_parakeet_cli_transport_available()?;
    if audio_paths.is_empty() {
        return Ok(Vec::new());
    }

    if !crate::pipeline::private_audio_processing_available() {
        return Err(TranscribeError::EngineNotAvailable(
            "parakeet-private-audio-runtime".into(),
        ));
    }

    if !crate::parakeet::valid_model(&config.transcription.parakeet_model) {
        return Err(TranscribeError::ParakeetFailed(format!(
            "unknown parakeet model '{}'. Valid: {}",
            config.transcription.parakeet_model,
            crate::config::VALID_PARAKEET_MODELS.join(", ")
        )));
    }

    let model_path = resolve_parakeet_model_path(config)?;
    let vocab_path = resolve_parakeet_vocab_path(config)?;
    let native_vad_path = resolve_parakeet_native_vad_path(config);
    let resolved_binary = crate::parakeet::resolve_parakeet_binary(
        &config.transcription.parakeet_binary,
        crate::parakeet::ResolveParakeetBinaryMode::WarnAndFallback,
    )
    .map_err(|error| TranscribeError::ParakeetFailed(error.to_string()))?;
    let resolved_binary_str = resolved_binary.to_str().ok_or_else(|| {
        TranscribeError::ParakeetFailed("resolved parakeet binary path is not valid UTF-8".into())
    })?;
    let use_gpu = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    let host_process_key = format!(
        "{}::{}",
        resolved_binary.display(),
        config.transcription.parakeet_model.as_str()
    );
    let host_process_first_use = {
        let mut seen = parakeet_seen_models()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        seen.insert(host_process_key)
    };

    let mut stats_per_file = Vec::with_capacity(audio_paths.len());
    for audio_path in audio_paths {
        let samples = load_audio_samples_with_format(audio_path, None, config)?;
        if samples.is_empty() {
            stats_per_file.push(Err(TranscribeError::EmptyAudio));
            continue;
        }

        let stats = FilterStats {
            audio_duration_secs: samples.len() as f64 / 16000.0,
            samples_after_silence_strip: samples.len(),
            ..Default::default()
        };
        stats_per_file.push(Ok(stats));
    }

    let invocation_started = Instant::now();
    let parsed_batch = run_parakeet_cli_structured_batch(
        resolved_binary_str,
        &model_path,
        audio_paths,
        &vocab_path,
        &config.transcription.parakeet_model,
        use_gpu,
        native_vad_path.as_deref(),
        PARAKEET_NATIVE_VAD_THRESHOLD,
        config,
        &DecodeHints::default(),
    )?;
    let elapsed_ms = invocation_started.elapsed().as_millis() as u64;

    Ok(parsed_batch
        .into_iter()
        .zip(stats_per_file)
        .map(|(parsed, stats)| match (parsed, stats) {
            (_, Err(error)) => Err(error),
            (Err(error), Ok(_)) => Err(error),
            (Ok(parsed), Ok(stats)) => transcribe_result_from_parakeet_parsed(
                parsed,
                stats,
                host_process_first_use,
                elapsed_ms,
                config,
            ),
        })
        .collect())
}

#[cfg(feature = "parakeet")]
pub fn warmup_parakeet(config: &Config) -> Result<ParakeetWarmupStats, TranscribeError> {
    ensure_parakeet_cli_transport_available()?;
    let model_path = resolve_parakeet_model_path(config)?;
    let vocab_path = resolve_parakeet_vocab_path(config)?;
    let resolved_binary = crate::parakeet::resolve_parakeet_binary(
        &config.transcription.parakeet_binary,
        crate::parakeet::ResolveParakeetBinaryMode::WarnAndFallback,
    )
    .map_err(|error| TranscribeError::ParakeetFailed(error.to_string()))?;
    let native_vad_path = resolve_parakeet_native_vad_path(config);

    let tmp_wav = tempfile::Builder::new()
        .prefix("minutes-parakeet-warmup-")
        .suffix(".wav")
        .tempfile()
        .map_err(TranscribeError::Io)?;
    let silence = vec![0.0f32; 16000];
    write_wav_16k_mono(tmp_wav.path(), &silence)?;

    let model_str = model_path
        .to_str()
        .ok_or_else(|| TranscribeError::ParakeetFailed("model path is not valid UTF-8".into()))?;
    let wav_str = tmp_wav.path().to_str().ok_or_else(|| {
        TranscribeError::ParakeetFailed("temp WAV path is not valid UTF-8".into())
    })?;
    let vocab_str = vocab_path
        .to_str()
        .ok_or_else(|| TranscribeError::ParakeetFailed("vocab path is not valid UTF-8".into()))?;

    let used_gpu = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    let used_fp16 = used_gpu && config.transcription.parakeet_fp16;
    let started = Instant::now();
    let resolved_binary_str = resolved_binary.to_str().ok_or_else(|| {
        TranscribeError::ParakeetFailed("resolved parakeet binary path is not valid UTF-8".into())
    })?;
    let (_output, used_gpu) = run_parakeet_command_with_cpu_fallback(
        resolved_binary_str,
        model_str,
        &[wav_str],
        vocab_str,
        &config.transcription.parakeet_model,
        used_gpu,
        used_fp16,
        native_vad_path.as_ref().and_then(|path| path.to_str()),
        PARAKEET_NATIVE_VAD_THRESHOLD,
        config,
        &DecodeHints::default(),
        None,
        None,
    )?;

    Ok(ParakeetWarmupStats {
        elapsed_ms: started.elapsed().as_millis() as u64,
        model: config.transcription.parakeet_model.clone(),
        used_gpu,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parakeet_install_is_offered_only_when_the_model_is_all_that_is_missing() {
        let offered = |engine, runnable, plugin, default_dir, model, language| {
            parakeet_install_offered_for(engine, runnable, plugin, default_dir, model, language)
        };
        assert!(offered("auto", true, true, true, false, true));
        assert!(offered("Whisper", true, true, true, false, true));
        assert!(offered("sherpa", true, true, true, false, true));
        // Already installed, or a deliberate non-Whisper engine.
        assert!(!offered("auto", true, true, true, true, true));
        assert!(!offered("apple-speech", true, true, true, false, true));
        assert!(!offered("parakeet", true, true, true, false, true));
        // This Mac or build cannot run it, or the plugin is missing.
        assert!(!offered("auto", false, true, true, false, true));
        assert!(!offered("auto", true, false, true, false, true));
        // A custom model directory, or a language Parakeet v3 lacks.
        assert!(!offered("auto", true, true, false, false, true));
        assert!(!offered("auto", true, true, true, false, false));
    }

    #[cfg(feature = "whisper")]
    #[test]
    fn whisper_pass_stalls_only_after_the_progress_limit() {
        use std::time::Duration;
        let limit = WHISPER_PROGRESS_STALL_LIMIT;
        assert!(!whisper_pass_stalled(Duration::ZERO, limit));
        assert!(!whisper_pass_stalled(limit - Duration::from_secs(1), limit));
        assert!(whisper_pass_stalled(limit, limit));
        assert!(whisper_pass_stalled(limit * 3, limit));
    }

    #[cfg(feature = "whisper")]
    #[test]
    fn watchdog_measures_from_the_last_progress_mark_not_the_start() {
        let watchdog = WhisperWatchdog::start();
        assert!(!watchdog.should_abort(), "a fresh pass is not stalled");

        // A progress mark moves the reference point forward: the stall clock
        // restarts at the mark rather than at the beginning of the pass.
        let marker = watchdog.progress_marker();
        std::thread::sleep(std::time::Duration::from_millis(20));
        marker.mark();
        assert!(watchdog.since_progress() < watchdog.elapsed());
        assert!(watchdog.since_progress() < std::time::Duration::from_millis(20));
        assert!(!watchdog.should_abort());
    }

    #[cfg(feature = "parakeet")]
    #[test]
    fn direct_parakeet_runner_rejects_unavailable_transport_before_spawn() {
        let config = Config::default();
        let error = run_parakeet_cli_structured(
            "definitely-not-a-parakeet-binary",
            Path::new("missing-model"),
            Path::new("missing-audio.wav"),
            Path::new("missing-vocab"),
            "tdt-ctc-110m",
            false,
            None,
            0.5,
            &config,
            &DecodeHints::default(),
        )
        .expect_err("the public pathname runner must fail at the transport gate");

        assert!(matches!(
            error,
            TranscribeError::EngineNotAvailable(reason)
                if reason.contains("cannot receive secure private audio")
        ));
    }

    #[cfg(feature = "parakeet")]
    #[test]
    fn direct_parakeet_batch_runner_rejects_even_empty_bypass_calls() {
        let error = run_parakeet_cli_structured_batch(
            "definitely-not-a-parakeet-binary",
            Path::new("missing-model"),
            &[],
            Path::new("missing-vocab"),
            "tdt-ctc-110m",
            false,
            None,
            0.5,
            &Config::default(),
            &DecodeHints::default(),
        )
        .expect_err("batch helpers must not bypass the transport gate");

        assert!(matches!(error, TranscribeError::EngineNotAvailable(_)));
    }

    #[test]
    fn wav_sample_decode_error_fails_the_entire_authenticated_read() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&40_u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&16_000_u32.to_le_bytes());
        wav.extend_from_slice(&32_000_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&4_u32.to_le_bytes());
        wav.extend_from_slice(&1_i16.to_le_bytes());

        let error = load_wav_stream(wav.as_slice())
            .expect_err("a truncated authenticated sample stream must fail closed");
        assert!(error
            .to_string()
            .contains("authenticated WAV sample read failed"));
    }

    #[test]
    fn raw_s16le_parser_decodes_signed_samples_exactly() {
        let mut pcm = Vec::new();
        for sample in [i16::MIN, -1, 0, 1, i16::MAX] {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        let decoded = load_pcm_s16le_stream_with_limit(
            pcm.as_slice(),
            5,
            crate::audio_budget::AudioWorkBudget::new(),
        )
        .unwrap();
        assert_eq!(decoded.len(), 5);
        assert_eq!(decoded[0], -1.0);
        assert_eq!(decoded[1], -1.0 / 32_768.0);
        assert_eq!(decoded[2], 0.0);
        assert_eq!(decoded[3], 1.0 / 32_768.0);
        assert_eq!(decoded[4], i16::MAX as f32 / 32_768.0);
    }

    #[test]
    fn raw_s16le_parser_rejects_truncation_and_sample_limit() {
        let truncated = load_pcm_s16le_stream_with_limit(
            [0_u8].as_slice(),
            1,
            crate::audio_budget::AudioWorkBudget::new(),
        )
        .unwrap_err();
        assert!(matches!(truncated, TranscribeError::UnsupportedFormat(_)));

        let over_limit = load_pcm_s16le_stream_with_limit(
            [0_u8; 4].as_slice(),
            1,
            crate::audio_budget::AudioWorkBudget::new(),
        )
        .unwrap_err();
        assert!(matches!(over_limit, TranscribeError::Io(ref error)
            if error.kind() == std::io::ErrorKind::OutOfMemory));
    }

    #[test]
    fn ffmpeg_decode_argv_has_no_duration_truncation_and_preserves_path_argument() {
        let input = Path::new("meeting input.m4a");
        let command = ffmpeg_decode_command(Path::new("ffmpeg"), input);
        let args = command.get_args().collect::<Vec<_>>();

        assert_eq!(
            args,
            vec![
                std::ffi::OsStr::new("-hide_banner"),
                std::ffi::OsStr::new("-loglevel"),
                std::ffi::OsStr::new("error"),
                std::ffi::OsStr::new("-nostdin"),
                std::ffi::OsStr::new("-i"),
                input.as_os_str(),
                std::ffi::OsStr::new("-ar"),
                std::ffi::OsStr::new("16000"),
                std::ffi::OsStr::new("-ac"),
                std::ffi::OsStr::new("1"),
                std::ffi::OsStr::new("-c:a"),
                std::ffi::OsStr::new("pcm_s16le"),
                std::ffi::OsStr::new("-f"),
                std::ffi::OsStr::new("s16le"),
                std::ffi::OsStr::new("pipe:1"),
            ]
        );
        assert!(!args.iter().any(|arg| *arg == "-t"));
    }

    #[cfg(unix)]
    #[test]
    fn ffmpeg_decode_argv_preserves_non_utf8_input_path() {
        use std::os::unix::ffi::OsStringExt;

        let input =
            std::path::PathBuf::from(std::ffi::OsString::from_vec(b"meeting-\xff.m4a".to_vec()));
        let command = ffmpeg_decode_command(Path::new("ffmpeg"), &input);
        let args = command.get_args().collect::<Vec<_>>();
        let input_index = args.iter().position(|arg| *arg == "-i").unwrap() + 1;
        assert_eq!(args[input_index], input.as_os_str());
    }

    #[cfg(unix)]
    fn write_test_decoder_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ffmpeg_decode_output_cap_rejects_overflow_without_truncating_success() {
        let temp = tempfile::tempdir().unwrap();
        let decoder = temp.path().join("oversize-decoder");
        write_test_decoder_script(&decoder, "printf '\\001\\000\\002\\000'");

        let error = decode_with_ffmpeg_binary(
            &temp.path().join("input.m4a"),
            &decoder,
            1,
            std::time::Duration::from_secs(2),
        )
        .expect_err("output beyond the exact PCM cap must fail, not truncate successfully");
        assert!(
            matches!(error, TranscribeError::Io(ref source)
                if source.to_string().contains("resource budget exceeded")),
            "unexpected over-cap error: {error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ffmpeg_decode_distinguishes_spawn_and_invalid_input_failures() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("invalid.m4a");
        let missing = temp.path().join("missing-ffmpeg");
        let spawn_error =
            decode_with_ffmpeg_binary(&input, &missing, 4, std::time::Duration::from_secs(2))
                .unwrap_err();
        assert!(
            matches!(spawn_error, TranscribeError::CompressedDecoderUnavailable(ref detail)
            if detail.contains("could not be started"))
        );

        #[cfg(target_os = "linux")]
        {
            let busy_executable = temp.path().join("busy-executable");
            std::fs::write(&busy_executable, b"#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&busy_executable, std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let _write_lease = std::fs::OpenOptions::new()
                .write(true)
                .open(&busy_executable)
                .unwrap();
            let busy_error = decode_with_ffmpeg_binary(
                &input,
                &busy_executable,
                4,
                std::time::Duration::from_secs(2),
            )
            .unwrap_err();
            assert!(
                matches!(busy_error, TranscribeError::CompressedDecoderUnavailable(ref detail)
                if detail.contains("could not be started"))
            );
        }

        let invalid_executable = temp.path().join("foreign-image.exe");
        std::fs::write(&invalid_executable, b"MZ\x90\0synthetic foreign image").unwrap();
        std::fs::set_permissions(&invalid_executable, std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let bad_image_error = decode_with_ffmpeg_binary(
            &input,
            &invalid_executable,
            4,
            std::time::Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(
            matches!(bad_image_error, TranscribeError::CompressedDecoderUnavailable(ref detail)
            if detail.contains("could not be started"))
        );

        let rejecting = temp.path().join("rejecting-decoder");
        write_test_decoder_script(
            &rejecting,
            "printf 'fixture is not valid audio\\n' >&2; exit 7",
        );
        let conversion_error =
            decode_with_ffmpeg_binary(&input, &rejecting, 4, std::time::Duration::from_secs(2))
                .unwrap_err();
        assert!(
            matches!(conversion_error, TranscribeError::UnsupportedFormat(ref detail)
            if detail.contains("fixture is not valid audio"))
        );
    }

    #[test]
    fn ffmpeg_m4a_decode_round_trip_uses_bounded_raw_pcm() {
        let Ok(ffmpeg) = crate::ffmpeg::resolve_ffmpeg() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.wav");
        let encoded = temp.path().join("synthetic.m4a");
        let samples = (0..16_000)
            .map(|index| ((index as f32 / 16_000.0) * std::f32::consts::TAU * 440.0).sin() * 0.25)
            .collect::<Vec<_>>();
        write_wav_16k_mono_to_writer(std::fs::File::create(&source).unwrap(), &samples).unwrap();

        let output = crate::engine_process::command(&ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(&source)
            .args(["-c:a", "aac"])
            .arg(&encoded)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "ffmpeg AAC fixture creation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let decoded = decode_with_ffmpeg(&encoded, &Config::default()).unwrap();
        assert!((15_000..=17_000).contains(&decoded.len()));
        assert!(decoded.iter().all(|sample| sample.is_finite()));
        assert!(decoded.iter().any(|sample| sample.abs() > 0.1));
    }

    /// Exit-code classification for the parakeet helper fallback. Building a
    /// real `ExitStatus` needs the Unix `from_raw` extension (raw wait status =
    /// `code << 8`), so these are unix + parakeet gated.
    #[cfg(all(unix, feature = "parakeet"))]
    mod parakeet_helper_failure_classification {
        use super::super::helper_failure_is_argv_mismatch;
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        fn exit(code: i32) -> ExitStatus {
            ExitStatus::from_raw(code << 8)
        }

        #[test]
        fn clap_usage_error_code_two_is_argv_mismatch() {
            let stderr = "error: unexpected argument '--fp16' found\n\nUsage: minutes parakeet-helper --binary <BINARY> ...";
            assert!(helper_failure_is_argv_mismatch(&exit(2), stderr));
        }

        #[test]
        fn missing_required_arg_is_argv_mismatch_even_if_code_is_one() {
            // Some clap configurations surface required-arg errors on exit 1.
            let stderr = "error: the following required arguments were not provided:\n  --model-id <MODEL_ID>";
            assert!(helper_failure_is_argv_mismatch(&exit(1), stderr));
        }

        #[test]
        fn no_text_runtime_error_is_not_argv_mismatch() {
            // The helper parsed args and ran; the clip just had no usable speech.
            let stderr = "Error: transcription produced no text (below 3 word minimum)";
            assert!(!helper_failure_is_argv_mismatch(&exit(1), stderr));
        }
    }

    #[test]
    #[cfg(feature = "whisper")]
    fn resolve_model_path_returns_error_for_missing() {
        let config = Config {
            transcription: crate::config::TranscriptionConfig {
                model: "nonexistent".into(),
                model_path: PathBuf::from("/tmp/no-such-dir"),
                min_words: 10,
                language: Some("en".into()),
                vad_model: String::new(),
                noise_reduction: false,
                ..crate::config::TranscriptionConfig::default()
            },
            ..Config::default()
        };
        let result = resolve_model_path(&config);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("minutes setup --model nonexistent"),
            "error should tell user how to fix it: {}",
            err
        );
        assert!(
            err.contains("ggml-nonexistent.bin"),
            "error should include expected model filename: {}",
            err
        );
        assert!(
            err.contains("/tmp/no-such-dir"),
            "error should include the model directory: {}",
            err
        );
    }

    #[test]
    fn expected_whisper_model_sizes_cover_canonical_names() {
        for name in ["tiny", "base", "small", "medium", "large-v3"] {
            assert!(
                expected_whisper_model_size_bytes(name).is_some(),
                "missing expected size for {}",
                name
            );
        }
        assert!(expected_whisper_model_size_bytes("nonexistent").is_none());
        // Sanity: medium must be greater than small (catches regressions
        // where someone confuses the rows of the size table).
        assert!(
            expected_whisper_model_size_bytes("medium").unwrap()
                > expected_whisper_model_size_bytes("small").unwrap()
        );
    }

    #[test]
    fn chunk_strategy_reuses_context_only_for_whisper_builds() {
        let mut config = Config::default();
        config.transcription.engine = "whisper".into();
        let expected = if cfg!(feature = "whisper") {
            ChunkTranscriptionStrategy::SharedWhisperContext
        } else {
            ChunkTranscriptionStrategy::DispatchPerChunk
        };
        assert_eq!(chunk_transcription_strategy(&config), expected);
    }

    #[test]
    fn retained_parakeet_uses_effective_whisper_chunk_strategy() {
        let mut config = Config::default();
        config.transcription.engine = "parakeet".into();
        assert_eq!(effective_batch_engine(&config), "whisper");
        let expected = if cfg!(feature = "whisper") {
            ChunkTranscriptionStrategy::SharedWhisperContext
        } else {
            ChunkTranscriptionStrategy::DispatchPerChunk
        };
        assert_eq!(chunk_transcription_strategy(&config), expected);
    }

    #[test]
    #[cfg(not(feature = "parakeet"))]
    fn effective_transcription_engine_reports_resolved_engine() {
        let mut config = Config::default();

        config.transcription.engine = "parakeet".into();
        assert_eq!(effective_transcription_engine(&config), "whisper");

        config.transcription.engine = "whisper".into();
        assert_eq!(effective_transcription_engine(&config), "whisper");

        config.transcription.engine = "WHISPER".into();
        assert_eq!(effective_transcription_engine(&config), "WHISPER");
    }

    #[test]
    fn retained_apple_speech_uses_effective_whisper_chunk_strategy() {
        let mut config = Config::default();
        config.transcription.engine = "apple-speech".into();
        assert_eq!(effective_batch_engine(&config), "whisper");
        let expected = if cfg!(feature = "whisper") {
            ChunkTranscriptionStrategy::SharedWhisperContext
        } else {
            ChunkTranscriptionStrategy::DispatchPerChunk
        };
        assert_eq!(chunk_transcription_strategy(&config), expected);
    }

    #[test]
    fn per_chunk_backends_bypass_rotation_without_a_private_audio_capability() {
        let mut config = Config::default();
        config.transcription.engine = "sherpa".into();

        assert!(should_bypass_meeting_chunk_rotation(&config, false));
        assert!(!should_bypass_meeting_chunk_rotation(&config, true));

        config.transcription.engine = "parakeet".into();
        assert_eq!(
            should_bypass_meeting_chunk_rotation(&config, false),
            !cfg!(feature = "whisper")
        );
    }

    #[test]
    fn runtime_unavailable_private_audio_bypasses_multi_chunk_dispatch() {
        let mut config = Config::default();
        config.transcription.engine = "sherpa".into();

        crate::pipeline::with_private_audio_processing_available_for_test(false, || {
            assert!(should_bypass_meeting_chunk_rotation(
                &config,
                crate::pipeline::private_audio_processing_available()
            ));
        });
    }

    #[cfg(windows)]
    #[test]
    fn windows_multi_chunk_sherpa_uses_sealed_private_rotation() {
        let mut config = Config::default();
        config.transcription.engine = "sherpa".into();
        let representative_vad_chunks = [(0usize, 16_000usize), (20_000, 36_000)];

        assert!(representative_vad_chunks.len() >= 2);
        assert!(crate::pipeline::private_audio_processing_supported());
        assert!(!should_bypass_meeting_chunk_rotation(
            &config,
            crate::pipeline::private_audio_processing_available()
        ));
    }

    #[test]
    #[cfg(feature = "whisper")]
    fn validate_whisper_model_size_rejects_truncated_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("ggml-medium.bin");
        // Reproduces issue #229: write a 221 MB file where ~1.5 GB is expected.
        // We use a smaller stand-in (10 MB) since the validator only cares about
        // the comparison against `expected_whisper_model_size_bytes("medium")`.
        let truncated_bytes = 10 * 1024 * 1024;
        std::fs::write(&path, vec![0u8; truncated_bytes]).unwrap();

        let result = validate_whisper_model_size(path.clone());
        let err = result.expect_err("a 10 MB ggml-medium.bin should be rejected");
        match err {
            TranscribeError::ModelTruncated {
                model_name,
                actual_mb,
                expected_min_mb,
                ..
            } => {
                assert_eq!(model_name, "medium");
                assert!(actual_mb < expected_min_mb);
            }
            other => panic!("expected ModelTruncated, got {:?}", other),
        }
    }

    #[test]
    #[cfg(feature = "whisper")]
    fn validate_whisper_model_size_accepts_full_size_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("ggml-tiny.bin");
        // A file at or above the tiny threshold should pass through.
        let bytes = expected_whisper_model_size_bytes("tiny").unwrap() as usize + 1024;
        std::fs::write(&path, vec![0u8; bytes]).unwrap();
        let validated =
            validate_whisper_model_size(path.clone()).expect("full-size tiny should pass");
        assert_eq!(validated, path);
    }

    #[test]
    #[cfg(feature = "whisper")]
    fn validate_whisper_model_size_ignores_unknown_filenames() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("custom-finetune.bin");
        std::fs::write(&path, vec![0u8; 1024]).unwrap();
        // No `ggml-` prefix means no expected size; the validator must not
        // reject otherwise legitimate user files in non-standard locations.
        let validated = validate_whisper_model_size(path.clone()).unwrap();
        assert_eq!(validated, path);
    }

    #[test]
    fn load_wav_rejects_empty_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("empty.wav");
        std::fs::write(&path, "").unwrap();
        let result = load_wav(&path);
        assert!(result.is_err());
    }

    #[test]
    fn load_wav_reads_valid_wav() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("test.wav");

        // Create a short WAV with hound
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        for i in 0..16000 {
            let sample =
                (10000.0 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin()) as i16;
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();

        let samples = load_wav(&path).unwrap();
        assert!(!samples.is_empty());
        // 1 second at 16kHz = 16000 samples
        assert_eq!(samples.len(), 16000);
    }

    #[test]
    fn load_wav_streams_high_rate_input_to_canonical_rate() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("high-rate.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        for index in 0..48_000 {
            let sample =
                (8_000.0 * (std::f32::consts::TAU * 440.0 * index as f32 / 48_000.0).sin()) as i16;
            writer.write_sample(sample).unwrap();
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();

        let samples = load_wav(&path).unwrap();
        assert_eq!(samples.len(), 16_000);
        assert!(samples.iter().all(|sample| sample.is_finite()));
    }

    #[test]
    fn load_wav_rejects_non_finite_float_samples_at_decode_boundary() {
        for sample in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut wav = std::io::Cursor::new(Vec::new());
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            {
                let mut writer = hound::WavWriter::new(&mut wav, spec).unwrap();
                writer.write_sample(0.25_f32).unwrap();
                writer.write_sample(sample).unwrap();
                writer.write_sample(0.5_f32).unwrap();
                writer.finalize().unwrap();
            }

            let error = load_wav_stream(wav.into_inner().as_slice()).unwrap_err();
            assert!(
                matches!(error, TranscribeError::UnsupportedFormat(ref detail)
                if detail.contains("non-finite"))
            );
        }
    }

    #[test]
    fn load_wav_downmixes_many_finite_float_channels_without_overflow() {
        let mut wav = std::io::Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels: 32,
            sample_rate: 16_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        {
            let mut writer = hound::WavWriter::new(&mut wav, spec).unwrap();
            for _ in 0..32 {
                writer.write_sample(f32::MAX).unwrap();
            }
            writer.finalize().unwrap();
        }

        let samples = load_wav_stream(wav.into_inner().as_slice()).unwrap();
        assert_eq!(samples.len(), 1);
        assert!(samples[0].is_finite());
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn private_non_wav_hint_is_rejected_before_compressed_container_probe() {
        let mut audio =
            crate::pipeline::PrivateAudioTempFile::new("minutes-private-compressed-", ".mp3")
                .unwrap();
        let source = (0..1_600)
            .map(|index| (index % 257) as f32 / 32768.0)
            .collect::<Vec<_>>();
        write_wav_16k_mono_to_writer(audio.prepare_for_write().unwrap(), &source).unwrap();
        audio.finish_write().unwrap();

        let error =
            load_audio_samples_with_format(audio.as_path(), Some("mp3"), &Config::default())
                .expect_err("private non-WAV routing must fail before container probing");
        assert!(error.to_string().contains("bounded WAV input only"));
    }

    #[test]
    #[cfg(not(feature = "whisper"))]
    fn traced_transcribe_path_writes_ordered_process_breadcrumbs() {
        let _lock = crate::test_home_env_lock();
        let old_minutes_home = std::env::var_os("MINUTES_HOME");
        let old_minutes_trace = std::env::var_os("MINUTES_TRACE");

        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("MINUTES_HOME", dir.path().join("minutes-home"));
        std::env::remove_var("MINUTES_TRACE");

        let audio_path = dir.path().join("probe.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&audio_path, spec).unwrap();
        for _ in 0..1600 {
            writer.write_sample(0_i16).unwrap();
        }
        writer.finalize().unwrap();

        let mut config = Config::default();
        config.transcription.language = Some("fr".into());
        let _trace_guard = crate::process_trace::start_process_trace(
            &audio_path,
            crate::markdown::ContentType::Memo,
            &config,
        );
        transcribe_with_hints(&audio_path, &config, &DecodeHints::default()).unwrap();
        crate::process_trace::stage("process.done");

        let trace_path = crate::process_trace::trace_file_path_for_tests().unwrap();
        let trace = std::fs::read_to_string(trace_path).unwrap();
        let events = trace
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let stages = events
            .iter()
            .map(|event| event["stage"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            stages,
            vec![
                "process.start",
                "decode.start",
                "decode.done",
                "process.done"
            ]
        );
        assert!(events.iter().all(|event| event["ts"].is_string()));
        assert_eq!(events[0]["input_path"], audio_path.display().to_string());
        assert_eq!(events[0]["language"], "fr");
        assert_eq!(events[0]["content_type"], "memo");
        assert_eq!(events[2]["audio_samples"], 1600);

        match old_minutes_home {
            Some(value) => std::env::set_var("MINUTES_HOME", value),
            None => std::env::remove_var("MINUTES_HOME"),
        }
        match old_minutes_trace {
            Some(value) => std::env::set_var("MINUTES_TRACE", value),
            None => std::env::remove_var("MINUTES_TRACE"),
        }
    }

    #[test]
    fn load_audio_routes_arbitrary_non_wav_extension_to_ffmpeg_boundary() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("test.xyz");
        std::fs::write(&path, "not audio").unwrap();
        let error = load_audio_samples_with_format(&path, None, &Config::default()).unwrap_err();
        assert!(
            matches!(
                &error,
                TranscribeError::UnsupportedFormat(detail) if detail.contains("ffmpeg")
            ) || matches!(&error, TranscribeError::CompressedDecoderUnavailable(_))
        );
    }

    #[test]
    #[cfg(unix)]
    fn authorized_descriptor_format_hint_selects_wav_decoder_without_a_path_extension() {
        use std::os::fd::AsRawFd;

        let dir = tempfile::TempDir::new().unwrap();
        let named_path = dir.path().join("synthetic.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&named_path, spec).unwrap();
        for _ in 0..160 {
            writer.write_sample(1000_i16).unwrap();
        }
        writer.finalize().unwrap();

        let retained = std::fs::File::open(&named_path).unwrap();
        let base = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        let descriptor_path = Path::new(base).join(retained.as_raw_fd().to_string());
        assert!(descriptor_path.extension().is_none());
        let samples =
            load_audio_samples_with_format(&descriptor_path, Some("wav"), &Config::default())
                .unwrap();
        assert_eq!(samples.len(), 160);
    }

    #[test]
    fn source_clock_removes_only_digital_zero_prefix_and_restores_precise_offsets() {
        let hints = DecodeHints::default().with_source_timeline();
        let samples = [0.0, -0.0, 0.000_000_001, 0.8, 0.0];
        assert_eq!(
            source_clock_prefix_samples(&samples, &hints),
            2,
            "even a very quiet nonzero sample must survive"
        );
        assert_eq!(
            source_clock_prefix_samples(&samples, &DecodeHints::default()),
            0
        );
        let mut result = TranscribeResult {
            text: "[0:00] yes\n".into(),
            stats: FilterStats::default(),
            segments: vec![TranscriptSegment {
                start: 0.75,
                end: 1.5,
                text: "yes".into(),
                words: Vec::new(),
            }],
            acoustic_confidence: Vec::new(),
            detected_language: None,
        };
        result.segments[0].words = vec![crate::word_timing::WordTiming {
            start: 0.8,
            end: 1.4,
            text: "yes".into(),
        }];
        restore_source_clock(&mut result, 4.5);
        assert_eq!(result.text, "[0:05] yes\n");
        assert_eq!(result.segments[0].start, 5.25);
        assert_eq!(result.segments[0].end, 6.0);
        let word = &result.segments[0].words[0];
        assert_eq!((word.start, word.end), (5.3, 5.9));
    }

    #[test]
    fn the_stripped_clock_is_restored_for_each_word_across_a_cut() {
        // Output 0-1 s is input 0-1 s; output 1.3 s onward is input 61 s
        // onward. One segment spans the cut.
        let runs = [
            whisper_guard::audio::KeptRun {
                output_start: 0,
                input_start: 0,
                len: 16_000,
            },
            whisper_guard::audio::KeptRun {
                output_start: 20_800,
                input_start: 61 * 16_000,
                len: 5 * 16_000,
            },
        ];
        let word = |start: f64, end: f64, text: &str| crate::word_timing::WordTiming {
            start,
            end,
            text: text.into(),
        };
        let mut result = TranscribeResult {
            text: "[0:00] before after\n".into(),
            stats: FilterStats::default(),
            segments: vec![TranscriptSegment {
                start: 0.5,
                end: 1.8,
                text: "before after".into(),
                words: vec![word(0.5, 0.9, "before"), word(1.3, 1.8, "after")],
            }],
            acoustic_confidence: Vec::new(),
            detected_language: None,
        };
        restore_stripped_clock(&mut result, &runs);
        let words = &result.segments[0].words;
        assert_eq!((words[0].start, words[0].end), (0.5, 0.9));
        assert_eq!((words[1].start, words[1].end), (61.0, 61.5));
    }

    /// A result as `transcribe_with_whisper` makes it from raw segments
    /// `(start, end, text)`: the real cleanup, then the real correlation.
    fn cleaned_result(raw: &[(f64, f64, &str)]) -> TranscribeResult {
        let lines: Vec<String> = raw
            .iter()
            .map(|(start, _, text)| {
                let secs = *start as u64;
                format!("[{}:{:02}] {}", secs / 60, secs % 60, text)
            })
            .collect();
        let seg_data: Vec<WhisperSegData> = raw
            .iter()
            .map(|(start, end, text)| {
                (
                    *start,
                    *end,
                    text.to_string(),
                    Vec::new(),
                    SegmentAcousticConfidence::default(),
                )
            })
            .collect();
        let cleanup = run_transcript_cleanup_pipeline(lines.clone());
        let (segments, acoustic_confidence) =
            correlate_whisper_segments(&cleanup.lines, &lines, &seg_data);
        TranscribeResult {
            text: format!("{}\n", cleanup.lines.join("\n")),
            stats: FilterStats::default(),
            segments,
            acoustic_confidence,
            detected_language: None,
        }
    }

    #[test]
    fn a_cleanup_annotation_does_not_take_the_exact_times_of_later_lines() {
        // Three identical segments, then the segment of the second chunk.
        // Cleanup keeps the first, adds an annotation line, and keeps the
        // last. So the text has three lines and the result two segments.
        let result = cleaned_result(&[
            (1.0, 3.0, "We agreed on the budget for March."),
            (3.0, 5.0, "We agreed on the budget for March."),
            (5.0, 7.0, "We agreed on the budget for March."),
            (9.8, 15.4, "Then let us look at the hiring plan."),
        ]);
        let lines: Vec<&str> = result.text.lines().collect();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[1].contains("identical segments collapsed"),
            "{lines:?}"
        );
        assert_eq!(result.segments.len(), 2);
        assert_eq!(
            line_segments(&result)
                .iter()
                .map(|(_, segment)| *segment)
                .collect::<Vec<_>>(),
            vec![Some(0), None, Some(1)]
        );

        // Each surviving segment keeps its exact times. The annotation has
        // no time and is dropped.
        let timed = timed_lines(&result);
        assert_eq!(timed.len(), 2);
        assert_eq!((timed[0].start, timed[0].end), (1.0, 3.0));
        assert_eq!((timed[1].start, timed[1].end), (9.8, 15.4));

        // Source chunks at 100 s and 160 s. The last segment starts in the
        // quiet end of the first chunk. With its exact times it belongs to
        // the second chunk, 160 s. With the rounded label 0:09 and no end, it
        // would be in the first chunk, 109 s.
        const S: usize = 16_000;
        let group = crate::decode_groups::DecodeGroup {
            chunks: vec![(100 * S, 110 * S), (160 * S, 165 * S)],
        };
        let samples = vec![0.1f32; 165 * S];
        let mut decoder = |_: &[f32]| {
            Ok(Some(crate::decode_groups::DecodedAudio {
                segments: timed_lines(&result),
                stats: FilterStats::default(),
            }))
        };
        let out = crate::decode_groups::decode_groups(&mut decoder, &samples, &[group], 0).unwrap();
        assert_eq!(
            out.lines,
            vec![
                "[1:41] We agreed on the budget for March.",
                "[2:40] Then let us look at the hiring plan.",
            ]
        );
    }

    #[test]
    fn a_line_that_cleanup_changed_keeps_its_label_and_the_next_line_its_segment() {
        let result = TranscribeResult {
            text: "[0:02] first\n[0:05] changed by cleanup\n[0:09] last\n".into(),
            stats: FilterStats::default(),
            segments: vec![
                TranscriptSegment {
                    start: 2.4,
                    end: 4.0,
                    text: "first".into(),
                    words: Vec::new(),
                },
                TranscriptSegment {
                    start: 9.7,
                    end: 12.0,
                    text: "last".into(),
                    words: Vec::new(),
                },
            ],
            acoustic_confidence: Vec::new(),
            detected_language: None,
        };
        let timed = timed_lines(&result);
        assert_eq!(timed.len(), 3);
        assert_eq!((timed[0].start, timed[0].end), (2.4, 4.0));
        // Only the label is known: the line starts somewhere in that second.
        assert_eq!((timed[1].start, timed[1].end), (5.0, 6.0));
        assert_eq!(timed[1].text, "changed by cleanup");
        assert_eq!((timed[2].start, timed[2].end), (9.7, 12.0));
    }

    #[test]
    fn energy_stripping_does_not_change_the_clock_of_a_decode_group() {
        const S: usize = 16_000;
        // 86 s: a 0.2 s burst at 0 s and at 19 s, and 5 s of speech at 80 s.
        // The chunker cannot close a chunk shorter than 1 s, so the first
        // chunk runs from the first burst to the end of the second.
        let tone = |n: usize| 0.5 * (2.0 * std::f32::consts::PI * 440.0 * n as f32 / 16000.0).sin();
        let mut samples = vec![0.0f32; 86 * S];
        for (start, len) in [(0, S / 5), (19 * S, S / 5), (80 * S, 5 * S)] {
            for n in 0..len {
                samples[start + n] = tone(n);
            }
        }
        let plan = crate::decode_groups::DecodePlan::for_source(&samples, 30 * S);
        assert_eq!(plan.groups().len(), 1);
        let chunks = &plan.groups()[0].chunks;
        assert_eq!(chunks.len(), 2, "{chunks:?}");
        assert_eq!((chunks[0].0, chunks[1].0), (0, 80 * S));
        assert!(chunks[0].1 > 19 * S, "{chunks:?}");

        // What the Whisper call does without a Silero model and without the
        // source-timeline hint: strip silence, decode, clean up. The stand-in
        // decoder reports one segment for the 5 s of speech, with the times
        // that it has in the audio it got.
        // A call on one chunk alone, from the lost-speech retry, gives no
        // line here. So the retry cannot hide a wrong clock in the group.
        let speech_in = |audio: &[f32]| {
            let mut run = 0;
            for (n, sample) in audio.iter().enumerate() {
                run = if *sample != 0.0 { run + 1 } else { 0 };
                if run == 2 * S {
                    return Some((n + 1 - run) as f64 / S as f64);
                }
            }
            None
        };
        let decode = |audio: &[f32], clock: CallClock| {
            let (stripped, runs) =
                prepare_whisper_samples_with_map(audio.to_vec(), false, &DecodeHints::default());
            assert!(runs.is_some(), "energy stripping ran");
            if audio.len() < 20 * S {
                return Ok(None);
            }
            assert!(stripped.len() < audio.len() / 2, "silence was stripped");
            let start = speech_in(&stripped).expect("speech in the group audio");
            let mut result = cleaned_result(&[(start, start + 5.0, "The speech at eighty.")]);
            put_on_call_clock(&mut result, runs.as_deref(), clock);
            Ok(Some(crate::decode_groups::DecodedAudio {
                segments: timed_lines(&result),
                stats: FilterStats::default(),
            }))
        };

        // The clock that a decode group call uses.
        let mut kept = |audio: &[f32]| decode(audio, DECODE_GROUP_CLOCK);
        let out =
            crate::decode_groups::decode_groups(&mut kept, &samples, plan.groups(), 0).unwrap();
        assert_eq!(out.lines, vec!["[1:20] The speech at eighty."]);

        // On the stripped clock, the same segment is inside the first chunk.
        let mut lost = |audio: &[f32]| decode(audio, CallClock::Stripped);
        let out =
            crate::decode_groups::decode_groups(&mut lost, &samples, plan.groups(), 0).unwrap();
        assert_ne!(out.lines, vec!["[1:20] The speech at eighty."]);
    }

    #[test]
    fn the_stripped_clock_is_restored_in_segments_and_labels() {
        // 1 s kept, a pad, then input 61 s onward at output 1.3 s.
        let runs = [
            whisper_guard::audio::KeptRun {
                output_start: 0,
                input_start: 0,
                len: 16_000,
            },
            whisper_guard::audio::KeptRun {
                output_start: 20_800,
                input_start: 61 * 16_000,
                len: 5 * 16_000,
            },
        ];
        let mut result = TranscribeResult {
            text: "[0:00] one\n[...] [repeated audio removed - 2 identical segments collapsed]\n[0:02] changed\n[0:03] two\n".into(),
            stats: FilterStats::default(),
            segments: vec![
                TranscriptSegment {
                    start: 0.25,
                    end: 0.9,
                    text: "one".into(),
                    words: Vec::new(),
                },
                TranscriptSegment {
                    start: 3.8,
                    end: 5.3,
                    text: "two".into(),
                    words: Vec::new(),
                },
            ],
            acoustic_confidence: Vec::new(),
            detected_language: None,
        };
        restore_stripped_clock(&mut result, &runs);
        assert_eq!(
            result.text,
            "[0:00] one\n[...] [repeated audio removed - 2 identical segments collapsed]\n\
             [1:01] changed\n[1:03] two\n"
        );
        assert_eq!(
            (result.segments[0].start, result.segments[0].end),
            (0.25, 0.9)
        );
        assert_eq!(
            (result.segments[1].start, result.segments[1].end),
            (63.5, 65.0)
        );
    }

    #[test]
    fn independent_sources_preserve_silence_and_the_original_clock_even_on_vad_retry() {
        let mut samples = vec![0.0; 16000 * 4];
        samples.extend(
            (0..16000)
                .map(|i| 0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin()),
        );
        samples.extend(vec![0.0; 16000 * 4]);
        let hints = DecodeHints::default()
            .with_source_timeline()
            .with_additional_candidates(&["Minutes".into()], &[]);
        assert_eq!(
            prepare_whisper_samples(samples.clone(), false, &hints),
            samples
        );
        assert_eq!(
            prepare_whisper_samples(samples.clone(), true, &hints),
            samples
        );
        assert!(
            prepare_whisper_samples(samples.clone(), false, &DecodeHints::default()).len()
                < samples.len()
        );
    }

    #[test]
    fn strip_silence_preserves_speech() {
        // 1s of "speech" (high energy sine wave)
        let speech: Vec<f32> = (0..16000)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin())
            .collect();
        let result = strip_silence(&speech, 16000);
        // All speech — nothing should be stripped
        assert_eq!(result.len(), speech.len());
    }

    #[test]
    fn strip_silence_trims_long_silence() {
        let mut samples = Vec::new();
        // 1s speech
        for i in 0..16000 {
            samples.push(0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin());
        }
        // 5s silence
        samples.extend(vec![0.0f32; 16000 * 5]);
        // 1s speech
        for i in 0..16000 {
            samples.push(0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin());
        }

        let result = strip_silence(&samples, 16000);
        // Should be significantly shorter than 7s (5s of silence trimmed)
        let original_secs = samples.len() as f64 / 16000.0;
        let result_secs = result.len() as f64 / 16000.0;
        assert!(
            result_secs < original_secs * 0.7,
            "expected significant trimming: {:.1}s → {:.1}s",
            original_secs,
            result_secs
        );
        // But should still have both speech segments + padding
        assert!(
            result_secs > 2.0,
            "should preserve both speech segments: {:.1}s",
            result_secs
        );
    }

    #[test]
    fn strip_silence_keeps_short_pauses() {
        let mut samples = Vec::new();
        // 1s speech
        for i in 0..16000 {
            samples.push(0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin());
        }
        // 400ms silence (short natural pause — should be kept)
        samples.extend(vec![0.0f32; 6400]);
        // 1s speech
        for i in 0..16000 {
            samples.push(0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin());
        }

        let result = strip_silence(&samples, 16000);
        // Short pause should be preserved — output ≈ input length
        let ratio = result.len() as f64 / samples.len() as f64;
        assert!(
            ratio > 0.9,
            "short pauses should be preserved: ratio {:.2}",
            ratio
        );
    }

    #[test]
    fn strip_silence_handles_all_silence() {
        let samples = vec![0.0f32; 16000 * 10]; // 10s of silence
        let result = strip_silence(&samples, 16000);
        // Should still produce something (short pad at minimum)
        assert!(result.len() < samples.len() / 2, "should trim most silence");
    }

    #[test]
    fn sinc_resample_no_aliasing() {
        // Generate a 440Hz tone at 44100Hz, resample to 16000Hz.
        // 440Hz is well below Nyquist (8000Hz), so it should survive.
        let n = 44100;
        let samples: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 44100.0).sin())
            .collect();
        let resampled = resample(&samples, 44100, 16000);

        // Check the resampled signal has reasonable amplitude (not attenuated to nothing)
        let peak = resampled.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(
            peak > 0.8,
            "440Hz tone should survive resampling with peak > 0.8, got {}",
            peak
        );
    }

    #[test]
    fn dedup_no_repetition() {
        let lines = vec![
            "[0:00] Hello world".into(),
            "[0:03] How are you".into(),
            "[0:06] Fine thanks".into(),
        ];
        let result = dedup_segments(lines.clone());
        assert_eq!(result, lines);
    }

    #[test]
    fn tinyasr_resolution_reports_unavailable_reason_and_falls_back_to_whisper() {
        let mut config = Config::default();
        let temp = tempfile::tempdir().unwrap();
        config.transcription.engine = "tinyasr".into();
        config.transcription.model_path = temp.path().to_path_buf();
        config.transcription.tinyasr_pack = "en-es-it-pt".into();
        let res = transcription_engine_resolution(&config);
        assert_eq!(res.engine, "whisper");
        assert!(
            res.reason.contains("tinyasr"),
            "unexpected resolution reason: {}",
            res.reason
        );
    }

    #[test]
    fn dedup_collapses_exact_repetition() {
        let lines = vec![
            "[0:00] Hello world".into(),
            "[0:03] Hello world".into(),
            "[0:06] Hello world".into(),
            "[0:09] Hello world".into(),
            "[0:12] Something different".into(),
        ];
        let result = dedup_segments(lines);
        assert_eq!(result.len(), 3); // first + marker + different
        assert!(result[0].contains("Hello world"));
        assert!(result[1].contains("repeated audio removed"));
        assert!(result[2].contains("Something different"));
    }

    #[test]
    fn dedup_collapses_near_identical() {
        // Whisper often produces slight variations of the same repeated text
        let lines = vec![
            "[0:00] Ok bene le macedi diesel".into(),
            "[0:03] Ok, bene le macedi diesel".into(),
            "[0:06] Ok bene, le macedi diesel".into(),
            "[0:09] Good morning".into(),
        ];
        let result = dedup_segments(lines);
        assert_eq!(result.len(), 3); // first + marker + different
        assert!(result[1].contains("repeated audio removed"));
    }

    #[test]
    fn dedup_leaves_two_similar_alone() {
        // Only 2 similar — below threshold of 3
        let lines = vec![
            "[0:00] Hello world".into(),
            "[0:03] Hello world".into(),
            "[0:06] Something else".into(),
        ];
        let result = dedup_segments(lines.clone());
        assert_eq!(result, lines);
    }

    #[test]
    fn transcript_cleanup_pipeline_matches_legacy_cleanup_behavior() {
        let lines = vec![
            "[0:00] Hello world".into(),
            "[0:03] Hello world".into(),
            "[0:06] Hello world".into(),
            "[0:09] [music]".into(),
        ];

        let pipeline = run_transcript_cleanup_pipeline(lines.clone());
        let legacy = trim_trailing_noise(collapse_noise_markers(strip_foreign_script(
            dedup_interleaved(dedup_segments(lines)),
        )));

        assert_eq!(pipeline.lines, legacy);
        assert_eq!(
            pipeline
                .stats
                .iter()
                .map(|stat| stat.stage)
                .collect::<Vec<_>>(),
            vec![
                TranscriptCleanupStage::DedupSegments,
                TranscriptCleanupStage::DedupInterleaved,
                TranscriptCleanupStage::StripForeignScript,
                TranscriptCleanupStage::CollapseNoiseMarkers,
                TranscriptCleanupStage::TrimTrailingNoise,
            ]
        );
        assert_eq!(
            pipeline.after(TranscriptCleanupStage::TrimTrailingNoise),
            pipeline.lines.len()
        );
    }

    /// Raw segment data as the sherpa path builds it from `(start_ms, text)`:
    /// `(line, start_secs, end_secs, text, words)`, each segment ending where the
    /// next one starts and the last one at the end of the audio.
    fn sherpa_seg_data(raw: &[(u64, &str)], audio_secs: f64) -> Vec<SherpaSegData> {
        raw.iter()
            .enumerate()
            .map(|(i, (start_ms, text))| {
                let end_secs = raw
                    .get(i + 1)
                    .map_or(audio_secs, |(next_ms, _)| *next_ms as f64 / 1000.0);
                let secs = start_ms / 1000;
                (
                    format!("[{}:{:02}] {}", secs / 60, secs % 60, text),
                    *start_ms as f64 / 1000.0,
                    end_secs,
                    text.to_string(),
                    Vec::new(),
                )
            })
            .collect()
    }

    #[test]
    fn sherpa_lines_after_a_cleanup_annotation_keep_their_segments() {
        // Three identical replies, then three non-speech markers. Cleanup
        // keeps the first line of each run and adds an annotation after it.
        let seg_data = sherpa_seg_data(
            &[
                (0, "Shall we start?"),
                (2_400, "Yeah."),
                (4_100, "Yeah."),
                (5_800, "Yeah."),
                (7_250, "Okay, the agenda first."),
                (12_000, "[Music]"),
                (13_500, "[Applause]"),
                (15_000, "[Laughter]"),
                (16_750, "Then the budget."),
            ],
            20.0,
        );
        let lines: Vec<String> = seg_data.iter().map(|(line, ..)| line.clone()).collect();
        let cleanup = run_transcript_cleanup_pipeline(lines.clone());
        assert_eq!(cleanup.lines.len(), 7, "{:?}", cleanup.lines);
        assert!(
            cleanup.lines[2].contains("repeated audio removed"),
            "{:?}",
            cleanup.lines
        );
        assert!(
            cleanup.lines[5].contains("non-speech audio removed"),
            "{:?}",
            cleanup.lines
        );

        // The annotations get no segment. Every line that cleanup kept gets
        // its own, with its exact times.
        let segments = correlate_sherpa_segments(&cleanup.lines, &lines, &seg_data);
        assert_eq!(
            segments
                .iter()
                .map(|s| (s.start, s.end, s.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (0.0, 2.4, "Shall we start?"),
                (2.4, 4.1, "Yeah."),
                (7.25, 12.0, "Okay, the agenda first."),
                (12.0, 13.5, "[Music]"),
                (16.75, 20.0, "Then the budget."),
            ]
        );
    }

    fn constant_samples(seconds: usize, amplitude: f32) -> Vec<f32> {
        vec![amplitude; seconds * 16_000]
    }

    #[test]
    fn meeting_vad_chunks_split_on_long_silence() {
        let mut samples = constant_samples(2, 0.05);
        samples.extend(constant_samples(2, 0.0));
        samples.extend(constant_samples(2, 0.05));

        let chunks = detect_meeting_vad_chunks(&samples);
        assert_eq!(
            chunks.len(),
            2,
            "expected split around long silence: {chunks:?}"
        );
    }

    #[test]
    fn meeting_vad_chunks_keep_short_pause_inside_chunk() {
        let mut samples = constant_samples(2, 0.05);
        samples.extend(constant_samples(0, 0.0));
        samples.extend(vec![0.0; 4_800]); // 300ms silence
        samples.extend(constant_samples(2, 0.05));

        let chunks = detect_meeting_vad_chunks(&samples);
        assert_eq!(
            chunks.len(),
            1,
            "short pause should stay in one chunk: {chunks:?}"
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn fixed_length_chunks_splits_audio_without_gaps() {
        let chunks = fixed_length_chunks(16_000 * 95, 16_000 * 45);
        assert_eq!(
            chunks,
            vec![
                (0, 16_000 * 45),
                (16_000 * 45, 16_000 * 90),
                (16_000 * 90, 16_000 * 95)
            ]
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn fixed_length_chunks_handles_empty_audio() {
        let chunks = fixed_length_chunks(0, 16_000 * 45);
        assert!(chunks.is_empty());
    }

    #[test]
    fn offset_timestamped_lines_applies_chunk_offset() {
        let lines = offset_timestamped_lines(["[0:02] hello", "[0:07] world"].into_iter(), 10.0, 0);
        assert_eq!(lines, vec!["[0:12] hello", "[0:17] world"]);
    }

    #[test]
    fn dedup_handles_empty() {
        let result = dedup_segments(vec![]);
        assert!(result.is_empty());
    }

    #[test]
    fn dedup_handles_single_line() {
        let lines = vec!["[0:00] Hello".into()];
        let result = dedup_segments(lines.clone());
        assert_eq!(result, lines);
    }

    #[test]
    fn dedup_multiple_runs() {
        let lines = vec![
            "[0:00] First phrase".into(),
            "[0:03] First phrase".into(),
            "[0:06] First phrase".into(),
            "[0:09] Second phrase".into(),
            "[0:12] Second phrase".into(),
            "[0:15] Second phrase".into(),
            "[0:18] Second phrase".into(),
            "[0:21] Normal text".into(),
        ];
        let result = dedup_segments(lines);
        // Two collapsed runs + normal text
        assert_eq!(result.len(), 5); // first + marker + second + marker + normal
        assert!(result[1].contains("2 identical"));
        assert!(result[3].contains("3 identical"));
    }

    #[test]
    fn engine_defaults_to_auto() {
        let config = Config::default();
        assert_eq!(config.transcription.engine, "auto");
    }

    #[test]
    fn resolve_auto_engine_covers_compiled_platform_plugin_and_model_table() {
        for sherpa_compiled in [false, true] {
            for apple_silicon in [false, true] {
                for plugin_present in [false, true] {
                    for model_present in [false, true] {
                        let resolution = resolve_auto_transcription_engine(
                            sherpa_compiled,
                            apple_silicon,
                            plugin_present,
                            model_present,
                        );
                        let expected = if !sherpa_compiled {
                            ("whisper", "whisper: sherpa not compiled")
                        } else if !apple_silicon {
                            (
                                "whisper",
                                "whisper: sherpa auto-selection requires Apple Silicon",
                            )
                        } else if !plugin_present {
                            (
                                "whisper",
                                "whisper: sherpa plugin not found beside the binary — install the macOS sherpa archive or the desktop app",
                            )
                        } else if !model_present {
                            (
                                "whisper",
                                "whisper: parakeet model missing — run minutes setup",
                            )
                        } else {
                            ("sherpa", "sherpa: model present")
                        };
                        assert_eq!(
                            (resolution.engine, resolution.reason),
                            expected,
                            "compiled={sherpa_compiled} apple_silicon={apple_silicon} plugin_present={plugin_present} model_present={model_present}"
                        );
                    }
                }
            }
        }
    }

    #[cfg(feature = "engine-sherpa")]
    #[test]
    fn explicit_sherpa_resolution_distinguishes_plugin_and_model_failures() {
        let _env_lock = crate::test_home_env_lock();
        let previous = std::env::var_os("MINUTES_SHERPA_PLUGIN");
        let temp = tempfile::TempDir::new().unwrap();
        let plugin = temp.path().join("synthetic-sherpa-plugin");
        let config = Config {
            transcription: crate::config::TranscriptionConfig {
                engine: "sherpa".into(),
                model_path: temp.path().join("models"),
                ..Config::default().transcription
            },
            ..Config::default()
        };

        std::env::set_var("MINUTES_SHERPA_PLUGIN", temp.path().join("missing-plugin"));
        let plugin_missing = transcription_engine_resolution(&config);
        assert_eq!(
            plugin_missing.reason,
            "whisper: configured sherpa plugin missing"
        );

        std::fs::write(&plugin, b"presence is enough for the cheap probe").unwrap();
        std::env::set_var("MINUTES_SHERPA_PLUGIN", &plugin);
        let model_missing = transcription_engine_resolution(&config);

        if let Some(previous) = previous {
            std::env::set_var("MINUTES_SHERPA_PLUGIN", previous);
        } else {
            std::env::remove_var("MINUTES_SHERPA_PLUGIN");
        }
        assert_eq!(
            model_missing.reason,
            "whisper: configured sherpa model missing"
        );
    }

    #[test]
    fn retained_parakeet_resolves_to_whisper_in_every_build() {
        let config = Config {
            transcription: crate::config::TranscriptionConfig {
                engine: "parakeet".into(),
                ..crate::config::TranscriptionConfig::default()
            },
            ..Config::default()
        };
        assert_eq!(effective_batch_engine(&config), "whisper");
    }

    #[test]
    fn retained_apple_speech_resolves_to_whisper_in_every_build() {
        let config = Config {
            transcription: crate::config::TranscriptionConfig {
                engine: "apple-speech".into(),
                ..crate::config::TranscriptionConfig::default()
            },
            ..Config::default()
        };
        assert_eq!(effective_batch_engine(&config), "whisper");
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parakeet_dispatch_resolves_transport_before_parakeet_io() {
        let mut config = Config::default();
        config.transcription.engine = "parakeet".into();
        config.transcription.parakeet_model = "intentionally-invalid".into();
        let result = transcribe_parakeet_dispatch(
            Path::new("/nonexistent/transport-gate.wav"),
            &config,
            &DecodeHints::default(),
            &mut Default::default(),
        );
        assert!(
            !matches!(result, Err(TranscribeError::ParakeetFailed(_))),
            "the unavailable transport must route to Whisper before Parakeet model or path I/O"
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parakeet_batch_rejects_dispatch_when_transport_is_unavailable() {
        let result = transcribe_parakeet_batch(
            &[PathBuf::from("/nonexistent/transport-gate-batch.wav")],
            &Config::default(),
        );
        assert!(matches!(
            result,
            Err(TranscribeError::EngineNotAvailable(reason))
                if reason.contains("cannot receive secure private audio")
        ));
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parse_parakeet_text_basic() {
        let text = "[0.00 - 2.50] Hello world\n[3.00 - 5.10] How are you\n";
        let config = Config::default();
        let (_parsed, result, _) = parse_parakeet_output(text, &config).unwrap();
        let lines: Vec<&str> = result.trim().lines().collect();
        assert_eq!(lines.len(), 2, "should have 2 lines: {:?}", lines);
        assert!(
            lines[0].contains("[0:00] Hello world"),
            "first: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("[0:03] How are you"),
            "second: {}",
            lines[1]
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parse_parakeet_empty_input() {
        let config = Config::default();
        let result = parse_parakeet_output("", &config);
        assert!(result.is_err(), "empty input should fail");
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parse_parakeet_plain_text_rejected() {
        // Plain text without timestamps should be rejected (not faked as [0:00])
        let text = "this is plain text output without timestamps";
        let config = Config::default();
        let result = parse_parakeet_output(text, &config);
        assert!(result.is_err(), "plain text without timestamps should fail");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("no [start - end] timestamps"),
            "error should explain the issue: {}",
            err
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parse_parakeet_zero_token_banner_is_empty_transcript() {
        let text = "\
Loading model: tdt-600m
Model loaded (723 tensors)
Model moved to GPU
Encoder: 4 ms

--- Transcription (0 tokens) ---

--- Word Timestamps ---
";
        let config = Config::default();
        let result = parse_parakeet_output(text, &config);
        assert!(
            matches!(result, Err(TranscribeError::EmptyTranscript(_))),
            "zero-token banner should be treated as empty transcript: {:?}",
            result
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parse_parakeet_nonzero_banner_without_timestamps_still_fails() {
        let text = "\
Loading model: tdt-600m
Model loaded (723 tensors)

--- Transcription (3 tokens) ---
hello there friend

--- Word Timestamps ---
";
        let config = Config::default();
        let result = parse_parakeet_output(text, &config);
        assert!(
            result.is_err(),
            "nonzero banner without timestamps should fail"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("no [start - end] timestamps"),
            "nonzero malformed output should still surface parser failure: {}",
            err
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parse_parakeet_timestamp_formatting() {
        // Verify that timestamps > 60s are formatted correctly
        let text = "[125.00 - 126.00] late segment\n";
        let config = Config::default();
        let (_parsed, result, _) = parse_parakeet_output(text, &config).unwrap();
        assert!(
            result.contains("[2:05]"),
            "125s should be [2:05]: {}",
            result
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parse_parakeet_dedup_applied() {
        // Repeated lines should be collapsed by the anti-hallucination pipeline
        let text = "[0.00 - 1.00] Hello world\n\
                     [1.00 - 2.00] Hello world\n\
                     [2.00 - 3.00] Hello world\n\
                     [3.00 - 4.00] Hello world\n\
                     [5.00 - 6.00] Something different\n";
        let config = Config::default();
        let (_parsed, result, _) = parse_parakeet_output(text, &config).unwrap();
        let lines: Vec<&str> = result.trim().lines().collect();
        assert!(
            lines.len() < 5,
            "dedup should collapse repetitions: {:?}",
            lines
        );
        assert!(lines.last().unwrap().contains("Something different"));
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parse_parakeet_groups_word_level_segments() {
        let text = "\
[0.00s - 0.10s] (0.90) Hello\n\
[0.11s - 0.20s] (0.90) world.\n\
[1.40s - 1.50s] (0.80) Next\n\
[1.51s - 1.60s] (0.80) sentence\n";
        let config = Config::default();
        let (_parsed, result, _) = parse_parakeet_output(text, &config).unwrap();
        let lines: Vec<&str> = result.trim().lines().collect();
        assert_eq!(lines.len(), 2, "expected two grouped segments: {:?}", lines);
        assert!(lines[0].contains("Hello world."));
        assert!(lines[1].contains("Next sentence"));
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parakeet_transport_gate_precedes_model_and_path_validation() {
        let config = Config {
            transcription: crate::config::TranscriptionConfig {
                engine: "parakeet".into(),
                parakeet_model: "totally-fake-model".into(),
                ..crate::config::TranscriptionConfig::default()
            },
            ..Config::default()
        };
        let error =
            transcribe_parakeet_batch(&[PathBuf::from("/nonexistent.wav")], &config).unwrap_err();
        assert!(matches!(
            error,
            TranscribeError::EngineNotAvailable(ref reason)
                if reason.contains("cannot receive secure private audio")
        ));
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn write_wav_roundtrip() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("test.wav");

        let samples: Vec<f32> = (0..16000)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin())
            .collect();

        write_wav_16k_mono(&path, &samples).unwrap();

        let reader = hound::WavReader::open(&path).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.channels, 1);
        assert_eq!(spec.sample_rate, 16000);
        assert_eq!(spec.bits_per_sample, 16);
        let read_samples: Vec<i16> = reader.into_samples().filter_map(|s| s.ok()).collect();
        assert_eq!(read_samples.len(), 16000);
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn resolve_parakeet_model_missing() {
        let config = Config {
            transcription: crate::config::TranscriptionConfig {
                model_path: PathBuf::from("/tmp/no-such-dir"),
                parakeet_model: "tdt-600m".into(),
                ..crate::config::TranscriptionConfig::default()
            },
            ..Config::default()
        };
        let result = resolve_parakeet_model_path(&config);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("minutes setup --parakeet"),
            "error should tell user how to fix it: {}",
            err
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn resolve_parakeet_model_missing_suggests_pinning_110m_when_present() {
        let dir = tempfile::TempDir::new().unwrap();
        let model_dir = dir.path().join("parakeet");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("tdt-ctc-110m.safetensors"), b"legacy").unwrap();
        std::fs::write(
            model_dir.join("tdt-ctc-110m.tokenizer.vocab"),
            b"legacy-tokenizer",
        )
        .unwrap();

        let config = Config {
            transcription: crate::config::TranscriptionConfig {
                model_path: dir.path().to_path_buf(),
                parakeet_model: "tdt-600m".into(),
                ..crate::config::TranscriptionConfig::default()
            },
            ..Config::default()
        };

        let err = resolve_parakeet_model_path(&config)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("tdt-ctc-110m"),
            "should mention legacy 110m option: {}",
            err
        );
        assert!(
            err.contains("parakeet_vocab = \"tdt-ctc-110m.tokenizer.vocab\""),
            "should show how to pin the old tokenizer too: {}",
            err
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn resolve_parakeet_vocab_prefers_model_specific_tokenizer() {
        let dir = tempfile::TempDir::new().unwrap();
        let model_dir = dir.path().join("parakeet");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("tokenizer.vocab"), "wrong\t0\n").unwrap();
        std::fs::write(model_dir.join("tdt-ctc-110m.tokenizer.vocab"), "right\t0\n").unwrap();

        let config = Config {
            transcription: crate::config::TranscriptionConfig {
                model_path: dir.path().to_path_buf(),
                parakeet_model: "tdt-ctc-110m".into(),
                parakeet_vocab: "tokenizer.vocab".into(),
                ..crate::config::TranscriptionConfig::default()
            },
            ..Config::default()
        };

        let resolved = resolve_parakeet_vocab_path(&config).unwrap();
        assert_eq!(
            resolved.file_name().and_then(|name| name.to_str()),
            Some("tdt-ctc-110m.tokenizer.vocab")
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn resolve_parakeet_native_vad_prefers_packaged_weights() {
        let dir = tempfile::TempDir::new().unwrap();
        let model_dir = dir.path().join("parakeet");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("silero_vad_v5.safetensors"), "vad").unwrap();

        let config = Config {
            transcription: crate::config::TranscriptionConfig {
                model_path: dir.path().to_path_buf(),
                ..crate::config::TranscriptionConfig::default()
            },
            ..Config::default()
        };

        let resolved = resolve_parakeet_native_vad_path(&config).unwrap();
        assert_eq!(
            resolved.file_name().and_then(|name| name.to_str()),
            Some("silero_vad_v5.safetensors")
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parakeet_chunk_ranges_keep_shorter_audio_intact_with_native_vad() {
        let total_samples = 16000 * 120;
        let chunk_ranges = parakeet_chunk_ranges(total_samples, 120.0, true);
        assert!(
            chunk_ranges.is_none(),
            "native VAD should avoid 45s hard chunking for 2 minute audio"
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parakeet_chunk_ranges_raise_long_audio_boundary_with_native_vad() {
        let total_samples = 16000 * 301;
        let chunk_ranges = parakeet_chunk_ranges(total_samples, 301.0, true).unwrap();
        assert_eq!(chunk_ranges.len(), 2);
        assert_eq!(chunk_ranges[0], (0, 16000 * PARAKEET_NATIVE_VAD_CHUNK_SECS));
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parakeet_chunk_ranges_preserve_legacy_guardrails_without_native_vad() {
        let total_samples = 16000 * 61;
        let chunk_ranges = parakeet_chunk_ranges(total_samples, 61.0, false).unwrap();
        assert_eq!(chunk_ranges.len(), 2);
        assert_eq!(chunk_ranges[0], (0, 16000 * PARAKEET_LONG_AUDIO_CHUNK_SECS));
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parse_parakeet_batch_output_splits_sections() {
        let config = Config::default();
        let raw = r#"
Loading model: tdt-600m (batch mode, 2 files)
Batch transcription: 2296 ms (2 files)

--- [1/2] /tmp/a.wav (2 tokens) ---
Hello there.

--- Word Timestamps ---
  [1.00s - 1.40s] (0.95) Hello
  [1.50s - 1.90s] (0.93) there.

--- [2/2] /tmp/b.wav (0 tokens) ---
"#;

        let parsed = parse_parakeet_batch_output(raw, 2, &config).unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0]
            .as_ref()
            .unwrap()
            .transcript
            .contains("Hello there."));
        assert!(matches!(
            parsed[1],
            Err(TranscribeError::EmptyTranscript(_))
        ));
    }

    #[test]
    fn diagnosis_says_when_silero_heard_no_speech() {
        let stats = FilterStats {
            audio_duration_secs: 90.0,
            samples_after_silence_strip: 16_000 * 90,
            silero_found_no_speech: true,
            ..Default::default()
        };
        assert_eq!(
            stats.diagnosis(),
            "audio: 90.0s, Silero VAD heard no speech, so whisper did not run"
        );
    }

    #[test]
    fn diagnosis_shows_rescue_when_all_segments_would_be_filtered() {
        let stats = FilterStats {
            audio_duration_secs: 2585.0,
            samples_after_silence_strip: 16000 * 2585,
            raw_segments: 1,
            skipped_no_speech: 0, // 0 because rescue set it to 0
            after_no_speech_filter: 1,
            after_dedup: 1,
            after_interleaved: 1,
            after_script_filter: 1,
            after_noise_markers: 1,
            after_trailing_trim: 1,
            rescued_no_speech: 1,
            final_words: 5,
            cross_source_echo_suppressed: 0,
            sherpa_fell_back_to_whisper: false,
            transcribe_fell_back_to_whisper: false,
            tinyasr_fell_back_to_whisper: false,
            engine_provenance: None,
            silero_found_no_speech: false,
            prompt_echo_dropped: 0,
        };
        let d = stats.diagnosis();
        assert!(
            d.contains("no_speech rescue: 1 segments saved"),
            "should report rescue: {}",
            d
        );
        assert!(
            !d.contains("no_speech filter:"),
            "should not show filter when rescue happened: {}",
            d
        );
        assert!(
            d.contains("final: 5 words"),
            "should show final words: {}",
            d
        );
    }

    #[test]
    fn diagnosis_shows_normal_no_speech_filter_when_some_segments_survive() {
        let stats = FilterStats {
            audio_duration_secs: 300.0,
            samples_after_silence_strip: 16000 * 300,
            raw_segments: 50,
            skipped_no_speech: 5,
            after_no_speech_filter: 45,
            after_dedup: 45,
            after_interleaved: 45,
            after_script_filter: 45,
            after_noise_markers: 45,
            after_trailing_trim: 45,
            rescued_no_speech: 0,
            final_words: 500,
            cross_source_echo_suppressed: 0,
            sherpa_fell_back_to_whisper: false,
            transcribe_fell_back_to_whisper: false,
            tinyasr_fell_back_to_whisper: false,
            engine_provenance: None,
            silero_found_no_speech: false,
            prompt_echo_dropped: 0,
        };
        let d = stats.diagnosis();
        assert!(
            d.contains("no_speech filter: -5 → 45"),
            "should show normal filter: {}",
            d
        );
        assert!(!d.contains("rescue"), "should not mention rescue: {}", d);
    }

    #[test]
    fn timeout_cap_limits_to_one_hour() {
        // 43 minutes of audio: old formula gave 300 + 2580 * 10 = 26100s (7+ hours)
        // New formula: min(300 + 2580 * 3, 3600) = 3600s (1 hour)
        let audio_secs = 2580.0_f64;
        let timeout = (300.0 + (audio_secs * 3.0)).min(3600.0);
        assert_eq!(timeout, 3600.0, "should cap at 1 hour for long audio");

        // Short audio: 30 seconds → 300 + 90 = 390s (no cap needed)
        let short_audio = 30.0_f64;
        let timeout = (300.0 + (short_audio * 3.0)).min(3600.0);
        assert_eq!(timeout, 390.0, "short audio should not be capped");
    }

    #[test]
    fn decode_hints_keep_priority_names_and_filter_weak_context() {
        let hints = DecodeHints::from_candidates(
            &[
                "Mat".to_string(),
                "Mathieu".to_string(),
                "Mat".to_string(),
                "alex@example.com".to_string(),
            ],
            &[
                "X1 Integration".to_string(),
                "Box".to_string(),
                "plan".to_string(),
                "AI".to_string(),
            ],
        );

        assert_eq!(
            hints.combined_phrases(10),
            vec![
                "Mat".to_string(),
                "Mathieu".to_string(),
                "X1 Integration".to_string(),
            ]
        );
    }

    #[test]
    fn decode_hints_build_whisper_prompt() {
        let hints = DecodeHints::from_candidates(
            &["Mat".to_string(), "Alex Chen".to_string()],
            &["X1 Planning".to_string()],
        );

        let prompt = hints.whisper_initial_prompt().expect("prompt");
        assert!(prompt.contains("Mat"));
        assert!(prompt.contains("Alex Chen"));
        assert!(prompt.contains("X1 Planning"));
        assert!(prompt.contains("Preserve spelling exactly"));
    }

    #[test]
    fn prompt_echoes_from_issue_1430_are_recognized() {
        let hints = DecodeHints::from_candidates(
            &["Mat".to_string(), "Alex Chen".to_string(), "X1".to_string()],
            &["Planning Review".to_string()],
        );
        let prompt = hints.whisper_initial_prompt().expect("prompt");
        for echo in [
            "Mat, Alex Chen, X1, Planning Review. Preserve spelling exactly when heard.",
            "Preserve spelling exactly when heard.",
            "Preserve spelling exactly when heard. Preserve spelling exactly when heard.",
            "preserve spelling exactly when heard Preserve spelling exactly when heard",
            "Names and terms that may appear in this audio: Mat, Alex Chen.",
            "X1, Planning Review Preserve spelling exactly when heard",
        ] {
            assert!(is_decode_prompt_echo(echo, &prompt), "{echo}");
        }
    }

    #[test]
    fn speech_with_hinted_names_is_not_a_prompt_echo() {
        let hints = DecodeHints::from_candidates(
            &["Mat".to_string(), "Alex Chen".to_string(), "X1".to_string()],
            &["Planning Review".to_string()],
        );
        let prompt = hints.whisper_initial_prompt().expect("prompt");
        for speech in [
            "Mat.",
            "Alex Chen, X1.",
            "Mat, Alex Chen, X1, Planning Review.",
            "Alex Chen will send the X1 deck.",
            "Please preserve the spelling of Alex Chen.",
            "Hola a todos. Preserve spelling exactly when heard.",
            "",
        ] {
            assert!(!is_decode_prompt_echo(speech, &prompt), "{speech}");
        }
    }

    #[test]
    fn hints_without_prompt_keep_their_clock_fields() {
        let hints = DecodeHints::from_candidates(&["Mat".to_string()], &[]);
        let bare = hints.without_prompt();
        assert_eq!(bare.whisper_initial_prompt(), None);
        assert_eq!(
            bare.preserve_source_timeline,
            hints.preserve_source_timeline
        );
        assert_eq!(bare.audio_format_extension, hints.audio_format_extension);
    }

    #[test]
    fn decode_hints_merge_additional_candidates() {
        let base = DecodeHints::from_candidates(&["Mat".to_string()], &["X1 Planning".to_string()]);
        let merged = base.with_additional_candidates(
            &["Casey Rowan".to_string()],
            &["Northstar Studio".to_string()],
        );

        assert_eq!(
            merged.combined_phrases(10),
            vec![
                "Mat".to_string(),
                "Casey Rowan".to_string(),
                "X1 Planning".to_string(),
                "Northstar Studio".to_string(),
            ]
        );
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn local_parakeet_hints_apply_even_when_global_boost_disabled() {
        let config = Config::default();
        let hints = DecodeHints::from_candidates(
            &["Mat".to_string(), "Alex Chen".to_string()],
            &["X1 Planning".to_string()],
        );

        let phrases = combined_parakeet_boost_phrases(&config, &hints);
        assert_eq!(phrases, vec!["Alex Chen".to_string(),]);
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn local_parakeet_hints_keep_priority_names_and_drop_context_terms() {
        let config = Config::default();
        let hints = DecodeHints::from_candidates(
            &["Casey Rowan".to_string()],
            &[
                "Northstar Studio".to_string(),
                "direct response projects".to_string(),
            ],
        );

        let phrases = combined_parakeet_boost_phrases(&config, &hints);
        assert_eq!(phrases, vec!["Casey Rowan".to_string()]);
    }

    #[test]
    #[cfg(feature = "parakeet")]
    fn parakeet_gpu_unavailable_matches_runtime_error() {
        assert!(parakeet_gpu_unavailable("Error: Metal GPU not available"));
        assert!(!parakeet_gpu_unavailable("Error: tokenizer file missing"));
    }

    /// Regression guard for the loud-once log gate that
    /// `log_parakeet_helper_failure_once` and its spawn-failure twin rely
    /// on. The original issue #163 stayed invisible to maintainers
    /// partly because every helper failure was silently swallowed; the
    /// fix logs warn on first failure and debug afterward. If a future
    /// change weakens the gate (e.g. swaps `swap` for `load+store`,
    /// breaking atomicity) the log volume during a real recording goes
    /// back to one warn per audio chunk. This test exercises the gate
    /// with a non-static AtomicBool so test order does not interfere.
    #[test]
    #[cfg(feature = "parakeet")]
    fn loud_once_gate_signals_first_call_only() {
        let gate = AtomicBool::new(false);
        assert!(loud_once(&gate), "first call must signal loud");
        assert!(!loud_once(&gate), "second call must signal quiet");
        assert!(!loud_once(&gate), "third call must signal quiet");
    }

    /// Confirms the function treats each caller-owned gate independently.
    /// This is a property of `loud_once` itself; it does NOT catch a
    /// hypothetical regression where the production helpers
    /// (`log_parakeet_helper_failure_once`,
    /// `log_parakeet_helper_spawn_failure_once`) collapse onto a shared
    /// static gate, because that would require introspecting the
    /// production statics rather than the function's argument behavior.
    #[test]
    #[cfg(feature = "parakeet")]
    fn loud_once_gates_are_independent_per_instance() {
        let gate_a = AtomicBool::new(false);
        let gate_b = AtomicBool::new(false);
        assert!(loud_once(&gate_a));
        assert!(loud_once(&gate_b), "second gate must fire independently");
        assert!(!loud_once(&gate_a));
        assert!(!loud_once(&gate_b));
    }

    #[test]
    fn chunk_offset_and_finish_preserve_word_timings_for_speaker_attribution() {
        use crate::diarize::{apply_speakers_with_segments, DiarizationResult, SpeakerSegment};
        use crate::word_timing::WordTiming;

        // Chunk starts at a fractional VAD boundary (10.7s) and emits a segment
        // starting at 1.6s inside the chunk. 1.6 + 10.7 = 12.3s ("0:12"),
        // whereas flooring 1.6 -> 1.0 before adding 10.7 would yield "0:11" and
        // cause word-level speaker lookup to miss the segment.
        let chunk_result = TranscribeResult {
            text: "[0:01] Alice opens Bob replies\n".to_string(),
            stats: FilterStats {
                raw_segments: 1,
                ..Default::default()
            },
            segments: vec![TranscriptSegment {
                start: 1.6,
                end: 4.4,
                text: "Alice opens Bob replies".to_string(),
                words: vec![
                    WordTiming {
                        start: 1.6,
                        end: 2.1,
                        text: "Alice".to_string(),
                    },
                    WordTiming {
                        start: 2.2,
                        end: 2.8,
                        text: "opens".to_string(),
                    },
                    WordTiming {
                        start: 3.2,
                        end: 3.7,
                        text: "Bob".to_string(),
                    },
                    WordTiming {
                        start: 3.8,
                        end: 4.4,
                        text: "replies".to_string(),
                    },
                ],
            }],
            acoustic_confidence: Vec::new(),
            detected_language: None,
        };

        let (mut lines, mut segments) = offset_chunk_result(chunk_result, 10.7, 0);
        assert_eq!(lines, vec!["[0:12] Alice opens Bob replies"]);
        assert_eq!(segments.len(), 1);
        assert!((segments[0].start - 12.3).abs() < 1e-6);
        assert!((segments[0].words[2].start - 13.9).abs() < 1e-6);

        // A hallucination loop (3+ consecutive identical lines) across chunks is
        // collapsed with an annotation line by cleanup; correlate_chunk_segments
        // must drop the removed duplicates' segments and skip the annotation.
        lines.push("[0:12] Alice opens Bob replies".to_string());
        segments.push(segments[0].clone());
        lines.push("[0:12] Alice opens Bob replies".to_string());
        segments.push(segments[0].clone());

        let finished = finish_chunk_lines(ChunkLines {
            lines,
            segments,
            stats: FilterStats {
                raw_segments: 3,
                ..Default::default()
            },
        })
        .expect("non-empty chunk lines produce a TranscribeResult");

        assert_eq!(
            finished.text,
            "[0:12] Alice opens Bob replies\n[...] [repeated audio removed - 2 identical segments collapsed]\n"
        );
        assert_eq!(finished.segments.len(), 1);
        assert_eq!(finished.segments[0].words.len(), 4);

        let diarization = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_1".to_string(),
                    start: 12.0,
                    end: 13.7,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_2".to_string(),
                    start: 13.7,
                    end: 16.0,
                },
            ],
            num_speakers: 2,
            ..Default::default()
        };

        let labeled =
            apply_speakers_with_segments(&finished.text, &finished.segments, &diarization);
        assert_eq!(
            labeled,
            "[SPEAKER_1 0:12] Alice opens\n[SPEAKER_2 0:13] Bob replies\n[...] [repeated audio removed - 2 identical segments collapsed]\n"
        );
    }

    #[test]
    fn per_chunk_config_caps_min_words_and_meeting_gate_enforces_recording_minimum() {
        let mut config = Config::default();
        config.transcription.min_words = 3;
        assert_eq!(
            per_chunk_transcription_config(&config)
                .transcription
                .min_words,
            1
        );

        config.transcription.min_words = 10;
        assert_eq!(
            per_chunk_transcription_config(&config)
                .transcription
                .min_words,
            1
        );

        config.transcription.min_words = 0;
        assert_eq!(
            per_chunk_transcription_config(&config)
                .transcription
                .min_words,
            0
        );

        let short_chunk = finish_chunk_lines(ChunkLines {
            lines: vec!["[0:00] Yeah.".into()],
            segments: Vec::new(),
            stats: FilterStats {
                raw_segments: 1,
                ..Default::default()
            },
        })
        .expect("single-word turn survives chunk assembly");
        assert_eq!(short_chunk.stats.final_words, 2);

        config.transcription.min_words = 3;
        assert!(
            !meets_meeting_min_words(&short_chunk, &config),
            "recording-level gate still rejects a 1-word whole recording below min_words=3"
        );
        config.transcription.min_words = 2;
        assert!(meets_meeting_min_words(&short_chunk, &config));
        config.transcription.min_words = 0;
        assert!(meets_meeting_min_words(&short_chunk, &config));
    }

    #[test]
    fn sherpa_native_vad_bypass_requires_sherpa_and_installed_silero_vad() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.transcription.model_path = temp.path().to_path_buf();
        config.transcription.engine = "whisper".into();
        assert!(!sherpa_uses_native_vad(&config));

        config.transcription.engine = "sherpa".into();
        config.transcription.vad_model = temp.path().join("absent-vad.bin").display().to_string();
        assert!(
            !sherpa_uses_native_vad(&config),
            "missing Silero VAD must keep chunked path (e.g. sherpa_meeting_reuse)"
        );

        #[cfg(all(feature = "engine-sherpa", feature = "whisper"))]
        {
            let vad_file = temp.path().join("ggml-silero-v6.2.0.bin");
            std::fs::write(&vad_file, b"fixture").unwrap();
            config.transcription.vad_model = "silero-v6.2.0".into();
            assert!(crate::sherpa_engine::silero_vad_available(&config));
        }

        #[cfg(all(
            feature = "engine-sherpa",
            feature = "vad-ort",
            not(feature = "whisper")
        ))]
        {
            let vad_file = temp.path().join("silero-vad-v6.2.0.onnx");
            std::fs::write(&vad_file, b"fixture").unwrap();
            config.transcription.vad_model = "silero-v6.2.0".into();
            assert!(crate::sherpa_engine::silero_vad_available(&config));
        }
    }

    #[test]
    fn pack_silero_ranges_merges_short_pauses_respects_bounds_and_packs_into_decode_plan() {
        const S: usize = 16_000;
        let total = 120 * S;

        // Empty / invalid inputs produce no chunks.
        assert!(pack_silero_ranges_into_meeting_chunks(&[], total).is_empty());
        assert!(pack_silero_ranges_into_meeting_chunks(&[(100, 200)], 0).is_empty());
        assert!(
            pack_silero_ranges_into_meeting_chunks(&[(500, 500), (600, 400)], total).is_empty()
        );

        // Short pause (400 ms < 800 ms) merges; long pause (2.0 s >= 800 ms) separates.
        // Leading pad clamps to 0; trailing pad clamps to total.
        let ranges = vec![
            (10, 200),      // 0.1s..2.0s -> padded start clamps to 0
            (240, 500),     // 2.4s..5.0s (400ms gap -> merges into first chunk)
            (700, 950),     // 7.0s..9.5s (2.0s gap -> separate chunk)
            (11990, 12050), // near/beyond end -> padded end clamps to total
        ];
        let chunks = pack_silero_ranges_into_meeting_chunks(&ranges, total);
        assert_eq!(
            chunks,
            vec![
                (0, 5 * S + SILERO_MEETING_PAD_SAMPLES),
                (
                    7 * S - SILERO_MEETING_PAD_SAMPLES,
                    9 * S + S / 2 + SILERO_MEETING_PAD_SAMPLES
                ),
                (119 * S + 9 * S / 10 - SILERO_MEETING_PAD_SAMPLES, total),
            ]
        );

        // Chunks feed cleanly into DecodePlan::from_complete_chunks without panicking.
        let plan = crate::decode_groups::DecodePlan::from_complete_chunks(
            &chunks,
            total,
            crate::decode_groups::WHISPER_GROUP_TARGET_SAMPLES,
        );
        assert_eq!(plan.chunk_count(), 3);
        assert_eq!(plan.groups().len(), 1);
    }

    #[test]
    fn pack_silero_ranges_breaks_at_natural_pause_before_30s_and_splits_monologues() {
        const S: usize = 16_000;
        let total = 150 * S;

        // Three stretches separated by 300ms pauses (each < 800ms), totaling 35s:
        // first two fit within 30s (0..22s), third pushes past 30s so it breaks
        // cleanly at the natural 300ms pause midpoint without overlapping.
        let natural = vec![
            (100, 1100),  // 1s..11s
            (1130, 2200), // 11.3s..22s (merges with first: 0.8s..22.2s = 21.4s <= 30s)
            (2230, 3500), // 22.3s..35s (would be 34.4s > 30s -> splits at midpoint 22.15s)
        ];
        let chunks = pack_silero_ranges_into_meeting_chunks(&natural, total);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].0, S - SILERO_MEETING_PAD_SAMPLES);
        assert_eq!(
            chunks[0].1, chunks[1].0,
            "overlapping pads split at gap midpoint"
        );
        assert_eq!(chunks[0].1, 22 * S + 15 * S / 100);
        assert_eq!(chunks[1].1, 35 * S + SILERO_MEETING_PAD_SAMPLES);

        // Uninterrupted 100s monologue still hard-splits at VAD_MAX_CHUNK_SAMPLES (45s).
        let monologue = vec![(0, 10000)];
        let mono_chunks = pack_silero_ranges_into_meeting_chunks(&monologue, total);
        assert_eq!(mono_chunks.len(), 3);
        assert_eq!(mono_chunks[0], (0, VAD_MAX_CHUNK_SAMPLES));
        assert_eq!(
            mono_chunks[1],
            (VAD_MAX_CHUNK_SAMPLES, 2 * VAD_MAX_CHUNK_SAMPLES)
        );
        assert_eq!(
            mono_chunks[2],
            (
                2 * VAD_MAX_CHUNK_SAMPLES,
                100 * S + SILERO_MEETING_PAD_SAMPLES
            )
        );

        // Every chunk pair across both cases is strictly non-overlapping and non-empty.
        for pair in mono_chunks.windows(2) {
            assert!(pair[0].0 < pair[0].1);
            assert!(pair[0].1 <= pair[1].0);
        }
    }

    #[test]
    fn detected_meeting_language_locks_only_on_clean_sufficient_group() {
        let make_result = |words: usize, text: &str, lang: Option<&str>| TranscribeResult {
            text: text.to_string(),
            stats: FilterStats {
                final_words: words,
                ..Default::default()
            },
            segments: Vec::new(),
            acoustic_confidence: Vec::new(),
            detected_language: lang.map(str::to_string),
        };

        let clean_text =
            "[0:00] So we can put the speaker menu on right click instead of left click.";
        // Too short (< 8s) -> do not lock
        assert_eq!(
            detected_meeting_language_to_lock(
                MEETING_LANG_LOCK_MIN_SAMPLES - 1,
                &make_result(14, clean_text, Some("en"))
            ),
            None
        );
        // Too few words (< 10) -> do not lock
        assert_eq!(
            detected_meeting_language_to_lock(
                MEETING_LANG_LOCK_MIN_SAMPLES,
                &make_result(9, clean_text, Some("en"))
            ),
            None
        );
        // Repetition loop (covers >= LOOP_MIN_WORDS=16 with >= LOOP_MIN_REPEATS=4) -> do not lock
        let looping =
            "[0:00] mae yn ymwneud mae yn ymwneud mae yn ymwneud mae yn ymwneud mae yn ymwneud mae yn ymwneud";
        assert_eq!(
            detected_meeting_language_to_lock(
                MEETING_LANG_LOCK_MIN_SAMPLES,
                &make_result(18, looping, Some("cy"))
            ),
            None
        );
        // Clean group meeting both thresholds -> locks detected language
        assert_eq!(
            detected_meeting_language_to_lock(
                MEETING_LANG_LOCK_MIN_SAMPLES,
                &make_result(14, clean_text, Some("en"))
            ),
            Some("en".to_string())
        );
    }
}
