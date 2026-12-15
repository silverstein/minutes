//! Decode groups: how meeting audio is cut into decoder calls.
//!
//! Whisper encodes a full 30 s window for every call and pads shorter audio to
//! 30 s. With one call per VAD chunk, most of that work is padding, because
//! most meeting chunks are short (issue #1340). The Whisper meeting path packs
//! adjacent VAD chunks into groups and decodes each group in one call.
//!
//! The decoder gets the chunks of a group with the pauses between them. A
//! pause of up to [`GROUP_PAUSE_SAMPLES`] is kept whole. A longer pause is cut
//! to that length: half of it stays after the chunk before, half before the
//! chunk after. Whisper needs the pauses to keep short answers apart and to
//! time them. Without them it joins the end of one chunk to the start of the
//! next. The kept pauses count toward the group target. The decoder audio is
//! made of [runs](Run) of source audio, and each output time is mapped back to
//! the source clock through the run that holds it, sample for sample.
//!
//! One plan serves all three paths: the whole-file pass, the checkpoint spans
//! that a host transcribes while recording, and the gaps between accepted
//! spans. Groups are packed greedily from the start of each source. Each
//! finished group has a [cut](DecodePlan::cuts): the point after it where the
//! VAD chunker resets. A span that starts at one cut and ends at another gets
//! the same chunks and the same groups as the whole-source plan. The
//! recording-time producer cuts spans only there. While a source is still
//! recording, a group whose end is not known yet has no cut, and is left to
//! the final pass. The final pass accepts a span only when its own plan is
//! exactly the whole-source plan for that audio ([`DecodePlan::matches_span`]).
//!
//! The loop guard: when a line of a group with more than one chunk is a
//! repetition loop ([`whisper_guard::find_repetition_loop`]), the group is
//! decoded again once, one call per chunk. The per-chunk output is kept even
//! if it loops too. That is what the per-chunk pass produced before grouping,
//! and it bounds the extra work to one call per chunk of a flagged group.
//!
//! The lost-speech guard: in a group, Whisper can drop a short reply ("Okay.",
//! "Love it.") that it keeps when the chunk is decoded alone. Each line of a
//! group starts in a [stretch of speech](speech_stretches) or in a pause.
//! When a stretch of a chunk has no line that starts in it, that chunk is
//! decoded again on its own, once, and its lines replace the lines that the
//! group gave for it. The other chunks keep the group lines. This is the
//! per-chunk output for that chunk, so the extra work is at most one call per
//! chunk, as for the loop guard.
//!
//! Other engines keep one call per chunk: their plan has one chunk per group.

use crate::error::TranscribeError;
use crate::transcribe::{ChunkLines, FilterStats, TranscriptSegment};
use crate::word_timing::WordTiming;
use whisper_guard::segments::{find_repetition_loop, LOOP_MIN_REPEATS, LOOP_MIN_WORDS};

const RATE: usize = 16_000;

/// The packing target for one Whisper call: the audio the decoder gets for a
/// group, which is its chunks and the kept pauses between them. It is a
/// target, not a maximum. A VAD chunk longer than the target (the chunker
/// splits speech only at 45 s) is a group of its own.
pub const WHISPER_GROUP_TARGET_SAMPLES: usize = 30 * RATE;

/// The longest pause that the decoder gets between two chunks of a group.
/// The chunker closes a chunk after 0.8 s of silence, so most pauses inside a
/// conversation are kept whole. A stem of a call is quiet while the other
/// side speaks. Those long pauses are cut to this length, so that they do not
/// use up the 30 s window.
pub const GROUP_PAUSE_SAMPLES: usize = RATE;

/// Change when grouping, the line timing or a retry changes in a way that the
/// values in [`strategy_id`] do not show. Checkpoint spans made with another
/// strategy are then rejected and decoded again.
const GROUPED_STRATEGY_VERSION: u32 = 4;

/// The pause that a group keeps between two chunks that are `gap` samples
/// apart.
fn kept_pause(gap: usize) -> usize {
    gap.min(GROUP_PAUSE_SAMPLES)
}

/// The group target that the Whisper meeting path uses.
pub(crate) fn whisper_group_target_samples() -> usize {
    WHISPER_GROUP_TARGET_SAMPLES
}

/// The decode strategy for a group target, as recorded in the checkpoint
/// settings fingerprint. A target of 0 means one call per chunk. The speech
/// stretch values set both the line times and the lost-speech retry, so they
/// are part of it.
pub(crate) fn strategy_id(group_target: usize) -> String {
    if group_target == 0 {
        return "per-chunk".into();
    }
    format!(
        "groups-v{GROUPED_STRATEGY_VERSION};target={group_target};\
         pause={GROUP_PAUSE_SAMPLES};loop={LOOP_MIN_REPEATS}x{LOOP_MIN_WORDS}w;\
         retry=per-chunk-once;lost-speech=per-chunk-once;\
         speech=window{window},loud-p{SPEECH_LOUD_PERCENTILE},floor-div{SPEECH_FLOOR_DIVISOR},\
         gap{gap},start{SPEECH_START_MIN_SAMPLES}",
        window = crate::transcribe::VAD_WINDOW_SAMPLES,
        gap = crate::transcribe::VAD_HANGOVER_SAMPLES,
    )
}

/// Adjacent VAD chunks that are decoded in one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeGroup {
    /// VAD chunks `[start, end)`, in samples of the planned audio, in order.
    pub chunks: Vec<(usize, usize)>,
}

impl DecodeGroup {
    pub fn start(&self) -> usize {
        self.chunks[0].0
    }

    pub fn end(&self) -> usize {
        self.chunks[self.chunks.len() - 1].1
    }

    /// The samples the decoder gets for this group: its chunks and the kept
    /// pauses between them.
    pub fn audio_samples(&self) -> usize {
        let chunks: usize = self.chunks.iter().map(|&(start, end)| end - start).sum();
        let pauses: usize = self
            .chunks
            .windows(2)
            .map(|pair| kept_pause(pair[1].0 - pair[0].1))
            .sum();
        chunks + pauses
    }

    /// [`audio_samples`](Self::audio_samples) of this group with `chunk`
    /// added after its last chunk.
    fn audio_samples_with(&self, (start, end): (usize, usize)) -> usize {
        self.audio_samples() + kept_pause(start - self.end()) + (end - start)
    }

    fn offset(&self, by: usize) -> Self {
        Self {
            chunks: self
                .chunks
                .iter()
                .map(|&(start, end)| (start + by, end + by))
                .collect(),
        }
    }
}

/// Pack chunks greedily, in order. A chunk joins the open group while the
/// group's audio, with the kept pause before this chunk and this chunk, is at
/// most `target` samples. Otherwise it starts a new group. So a chunk longer
/// than `target` is a group of its own, and a target of 0 gives one group per
/// chunk.
pub fn pack_groups(chunks: &[(usize, usize)], target: usize) -> Vec<DecodeGroup> {
    let mut groups: Vec<DecodeGroup> = Vec::new();
    for &chunk in chunks {
        match groups.last_mut() {
            Some(group) if group.audio_samples_with(chunk) <= target => group.chunks.push(chunk),
            _ => groups.push(DecodeGroup {
                chunks: vec![chunk],
            }),
        }
    }
    groups
}

/// The decode groups of one source, or of a span of it, and the points where
/// a span may start or end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodePlan {
    chunk_count: usize,
    groups: Vec<DecodeGroup>,
    /// Groups whose end is known. All of them for complete audio.
    finished: usize,
    /// `cuts[k]` is where a span that ends with group `k` ends.
    cuts: Vec<usize>,
}

impl DecodePlan {
    /// The plan for complete audio: a whole source in the final pass, or one
    /// checkpoint span. Its last group ends at the end of `samples`.
    pub fn for_source(samples: &[f32], group_target: usize) -> Self {
        let chunks = crate::transcribe::detect_meeting_vad_chunks(samples);
        Self::from_chunks(&chunks, samples.len(), group_target, true)
    }

    /// The plan for complete audio using pre-computed non-overlapping speech
    /// chunks (for example from Silero VAD on the Whisper meeting path).
    pub fn from_complete_chunks(
        chunks: &[(usize, usize)],
        len: usize,
        group_target: usize,
    ) -> Self {
        Self::from_chunks(chunks, len, group_target, true)
    }

    /// The plan for the audio received so far of a source that is still
    /// recording. `samples` must start at the source start or at a cut of an
    /// earlier plan. Only groups whose end is known get a cut.
    pub fn for_growing_source(samples: &[f32], group_target: usize) -> Self {
        let chunks = crate::transcribe::detect_meeting_vad_chunks(samples);
        Self::from_chunks(&chunks, samples.len(), group_target, false)
    }

    fn from_chunks(chunks: &[(usize, usize)], len: usize, target: usize, complete: bool) -> Self {
        let groups = pack_groups(chunks, target);
        let mut cuts = Vec::with_capacity(groups.len());
        if complete && groups.is_empty() {
            cuts.push(len);
        }
        for (index, group) in groups.iter().enumerate() {
            let Some(next) = groups.get(index + 1) else {
                if complete {
                    cuts.push(len);
                }
                break;
            };
            // Only the last chunk of growing audio can still change, and it
            // only grows. Its group is the last one. The group before it is
            // finished when even its current length does not fit.
            let next_is_open = !complete && index + 2 == groups.len() && next.chunks.len() == 1;
            if next_is_open && group.audio_samples_with(next.chunks[0]) <= target {
                break;
            }
            // Keep every cut strictly <= next.start() so external VAD planners
            // (e.g. Silero with pauses < 800ms) never land a cut inside the next group.
            let raw_cut = chunker_reset_after(group.chunks[group.chunks.len() - 1]);
            cuts.push(raw_cut.min(next.start()));
        }
        Self {
            chunk_count: chunks.len(),
            finished: cuts.len().min(groups.len()),
            groups,
            cuts,
        }
    }

    /// VAD chunks in the planned audio.
    pub fn chunk_count(&self) -> usize {
        self.chunk_count
    }

    /// All groups, in order. For growing audio, the groups after
    /// [`finished_groups`](Self::finished_groups) can still change.
    pub fn groups(&self) -> &[DecodeGroup] {
        &self.groups
    }

    /// The groups whose end is known.
    pub fn finished_groups(&self) -> &[DecodeGroup] {
        &self.groups[..self.finished]
    }

    /// Where a span may end, one point after each finished group, in order.
    /// It is the point where the VAD chunker resets after that group, so the
    /// next span starts in the state that the whole-source pass has there.
    /// For complete audio, the last cut is the end of the audio.
    pub fn cuts(&self) -> &[usize] {
        &self.cuts
    }

    /// Whether `span_samples`, taken from `start` of the audio this plan
    /// covers, have exactly this plan's groups. Then decoding the span gives
    /// the lines that the whole-source pass gives for that audio. A group
    /// that crosses either edge of the span fails the check.
    pub fn matches_span(&self, span_samples: &[f32], start: usize, group_target: usize) -> bool {
        let span = Self::for_source(span_samples, group_target);
        self.matches_span_plan(start, start + span_samples.len(), &span)
    }

    /// True when the groups of `self` intersecting `[start, end)` match `span`
    /// shifted by `start`. Used so both energy and Silero meeting planners validate
    /// checkpoint span edges with the same planner that produced them.
    pub fn matches_span_plan(&self, start: usize, end: usize, span: &DecodePlan) -> bool {
        let inside: Vec<&DecodeGroup> = self
            .groups
            .iter()
            .filter(|group| group.end() > start && group.start() < end)
            .collect();
        span.groups.len() == inside.len()
            && span
                .groups
                .iter()
                .zip(inside)
                .all(|(own, whole)| own.offset(start) == *whole)
    }
}

/// The sample where the VAD chunker is back in its start state after it
/// closes `chunk`. It closes a chunk at a pause after 800 ms of silence, or
/// splits speech without a pause at 45 s.
fn chunker_reset_after((start, end): (usize, usize)) -> usize {
    if end - start >= crate::transcribe::VAD_MAX_CHUNK_SAMPLES {
        end
    } else {
        end + crate::transcribe::VAD_CLOSE_PAUSE_SAMPLES
    }
}

/// One line of decoder output. Times are seconds from the start of the audio
/// that the decoder got.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TimedText {
    pub(crate) start: f64,
    pub(crate) end: f64,
    pub(crate) text: String,
    pub(crate) words: Vec<WordTiming>,
}

/// What a decoder returned for one call.
pub(crate) struct DecodedAudio {
    pub(crate) segments: Vec<TimedText>,
    pub(crate) stats: FilterStats,
}

/// One decoder call on 16 kHz mono audio. `Ok(None)` when the audio has no
/// speech.
pub(crate) trait AudioDecoder {
    fn decode(&mut self, audio: &[f32]) -> Result<Option<DecodedAudio>, TranscribeError>;

    /// Decode one chunk again on its own, after its group's call lost its
    /// speech or looped. A lone short chunk is where Whisper most often reads
    /// its decode-hint prompt back as speech (#1430), so a decoder that sends
    /// a prompt leaves it out here.
    fn decode_retry(&mut self, audio: &[f32]) -> Result<Option<DecodedAudio>, TranscribeError> {
        self.decode(audio)
    }
}

impl<F> AudioDecoder for F
where
    F: FnMut(&[f32]) -> Result<Option<DecodedAudio>, TranscribeError>,
{
    fn decode(&mut self, audio: &[f32]) -> Result<Option<DecodedAudio>, TranscribeError> {
        self(audio)
    }
}

/// What the retries of one decode did, for the log.
#[derive(Debug, Default)]
struct Tally {
    calls: usize,
    loop_retried: usize,
    still_looping: usize,
    lost_speech_groups: usize,
    lost_speech_chunks: usize,
}

/// [`decode_groups_reporting`] without the report.
#[cfg(test)]
pub(crate) fn decode_groups(
    decoder: &mut impl AudioDecoder,
    samples: &[f32],
    groups: &[DecodeGroup],
    clock_offset: usize,
) -> Result<ChunkLines, TranscribeError> {
    decode_groups_reporting(decoder, samples, groups, clock_offset, &mut |_, _| {})
}

/// Decode `groups` of `samples`, one call per group, with the loop guard and
/// the lost-speech guard. Lines are `[m:ss] text` on the source clock:
/// `clock_offset` is the source sample at which `samples` starts. Lines are
/// not cleaned up here. Cleanup runs once over the whole assembled source.
///
/// After each group, before the next group starts, `finished(index, lines)`
/// gets that group's lines, after any retry. `index` is the group's place in
/// `groups`. The final pass uses this to save finished work while a source
/// still decodes.
#[cfg_attr(not(feature = "whisper"), allow(dead_code))]
pub(crate) fn decode_groups_reporting(
    decoder: &mut impl AudioDecoder,
    samples: &[f32],
    groups: &[DecodeGroup],
    clock_offset: usize,
    finished: &mut dyn FnMut(usize, &ChunkLines),
) -> Result<ChunkLines, TranscribeError> {
    let mut out = ChunkLines {
        lines: Vec::new(),
        segments: Vec::new(),
        stats: FilterStats::default(),
    };
    let mut tally = Tally::default();
    for (index, group) in groups.iter().enumerate() {
        let lines = decode_group(decoder, samples, group, clock_offset, &mut tally)?;
        finished(index, &lines);
        out.add_stats(&lines.stats);
        out.lines.extend(lines.lines);
        out.segments.extend(lines.segments);
    }
    tracing::info!(
        groups = groups.len(),
        calls = tally.calls,
        retried = tally.loop_retried,
        still_looping = tally.still_looping,
        lost_speech_groups = tally.lost_speech_groups,
        lost_speech_chunks = tally.lost_speech_chunks,
        "decoded meeting audio in groups"
    );
    if tally.loop_retried > 0 {
        crate::logging::log_step(
            "decode_group_loop_retry",
            "",
            0,
            serde_json::json!({
                "groups": groups.len(), "calls": tally.calls,
                "retried": tally.loop_retried, "still_looping": tally.still_looping,
            }),
        );
    }
    if tally.lost_speech_chunks > 0 {
        crate::logging::log_step(
            "decode_group_lost_speech_retry",
            "",
            0,
            serde_json::json!({
                "groups": groups.len(), "calls": tally.calls,
                "groups_retried": tally.lost_speech_groups,
                "chunks_retried": tally.lost_speech_chunks,
            }),
        );
    }
    Ok(out)
}

/// One group: one call, then at most one call per chunk from a retry.
fn decode_group(
    decoder: &mut impl AudioDecoder,
    samples: &[f32],
    group: &DecodeGroup,
    clock_offset: usize,
    tally: &mut Tally,
) -> Result<ChunkLines, TranscribeError> {
    tally.calls += 1;
    let call = decode_chunks(decoder, samples, &group.chunks, false)?;
    if group.chunks.len() == 1 {
        return Ok(call.into_lines(clock_offset));
    }

    let looping = call
        .lines
        .iter()
        .find_map(|line| find_repetition_loop(&line.label(clock_offset)));
    if let Some(found) = looping {
        tally.loop_retried += 1;
        tracing::warn!(
            start_sample = clock_offset + group.start(),
            end_sample = clock_offset + group.end(),
            chunks = group.chunks.len(),
            phrase_words = found.phrase_words,
            repeats = found.repeats,
            "repetition loop in a decode group; decoding its chunks one by one"
        );
        let mut lines = ChunkLines {
            lines: Vec::new(),
            segments: Vec::new(),
            stats: FilterStats::default(),
        };
        for chunk in &group.chunks {
            tally.calls += 1;
            let one = decode_chunks(decoder, samples, std::slice::from_ref(chunk), true)?;
            let one = one.into_lines(clock_offset);
            lines.add_stats(&one.stats);
            lines.lines.extend(one.lines);
            lines.segments.extend(one.segments);
        }
        if lines
            .lines
            .iter()
            .any(|line| find_repetition_loop(line).is_some())
        {
            tally.still_looping += 1;
        }
        return Ok(lines);
    }

    let lost = call.chunks_with_lost_speech();
    if lost.is_empty() {
        return Ok(call.into_lines(clock_offset));
    }
    tally.lost_speech_groups += 1;
    tally.lost_speech_chunks += lost.len();
    tracing::info!(
        start_sample = clock_offset + group.start(),
        end_sample = clock_offset + group.end(),
        chunks = group.chunks.len(),
        lost_chunks = lost.len(),
        "speech without a line in a decode group; decoding those chunks alone"
    );
    let mut lines = ChunkLines {
        lines: Vec::new(),
        segments: Vec::new(),
        stats: call.stats.clone(),
    };
    for (index, chunk) in group.chunks.iter().enumerate() {
        if lost.contains(&index) {
            tally.calls += 1;
            let one = decode_chunks(decoder, samples, std::slice::from_ref(chunk), true)?;
            let one = one.into_lines(clock_offset);
            lines.add_stats(&one.stats);
            lines.lines.extend(one.lines);
            lines.segments.extend(one.segments);
        } else {
            for line in call.lines.iter().filter(|line| line.chunk == index) {
                lines.lines.push(line.label(clock_offset));
                lines.segments.push(line.to_segment(clock_offset));
            }
        }
    }
    Ok(lines)
}

/// A run of source audio in the audio of one decoder call: `len` samples
/// from `source` of the planned audio are at `joined` of the decoder audio.
/// The decoder clock and the source clock run together inside a run. Between
/// two runs, a part of a pause is left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    joined: usize,
    source: usize,
    len: usize,
}

/// The runs of one decoder call on `chunks`: the chunks and the kept pauses
/// between them. Two chunks with a pause of at most [`GROUP_PAUSE_SAMPLES`]
/// between them are in one run.
fn group_runs(chunks: &[(usize, usize)]) -> Vec<Run> {
    let keep = GROUP_PAUSE_SAMPLES;
    let mut runs: Vec<Run> = Vec::new();
    for &(start, end) in chunks {
        let Some(run) = runs.last_mut() else {
            runs.push(Run {
                joined: 0,
                source: start,
                len: end - start,
            });
            continue;
        };
        let gap = start - (run.source + run.len);
        if gap <= keep {
            run.len += gap + (end - start);
            continue;
        }
        let after = keep / 2;
        let before = keep - after;
        run.len += after;
        let joined = run.joined + run.len;
        runs.push(Run {
            joined,
            source: start - before,
            len: before + (end - start),
        });
    }
    runs
}

/// One line of a decoder call, placed in the planned audio.
#[derive(Debug, Clone)]
struct PlacedLine {
    /// Where the line starts, in samples of the planned audio.
    at: f64,
    /// Where the line ends, in seconds of the planned audio.
    end_secs: f64,
    /// The index of the chunk of the call that the line belongs to.
    chunk: usize,
    /// The index of the speech stretch of the call that the line starts in.
    stretch: Option<usize>,
    text: String,
    /// Word timings in seconds of the planned audio (before adding `clock_offset`).
    words: Vec<WordTiming>,
}

impl PlacedLine {
    /// The `[m:ss] text` line on the source clock.
    fn label(&self, clock_offset: usize) -> String {
        let secs = (clock_offset as f64 + self.at) / RATE as f64;
        let secs = secs.max(0.0).floor() as u64;
        format!("[{}:{:02}] {}", secs / 60, secs % 60, self.text)
    }

    /// The timed segment on the source clock, matching [`label`](Self::label).
    fn to_segment(&self, clock_offset: usize) -> TranscriptSegment {
        let clock_secs = clock_offset as f64 / RATE as f64;
        let start = ((clock_offset as f64 + self.at) / RATE as f64).max(0.0);
        let end = (clock_secs + self.end_secs).max(start);
        let words = self
            .words
            .iter()
            .map(|word| {
                let w_start = (clock_secs + word.start).clamp(start, end);
                let w_end = (clock_secs + word.end).clamp(w_start, end);
                WordTiming {
                    start: w_start,
                    end: w_end,
                    text: word.text.clone(),
                }
            })
            .collect();
        TranscriptSegment {
            start,
            end,
            text: self.text.clone(),
            words,
        }
    }
}

/// The result of one decoder call on some chunks.
struct DecodedCall {
    lines: Vec<PlacedLine>,
    stretches: Vec<Stretch>,
    stats: FilterStats,
}

impl DecodedCall {
    fn into_lines(self, clock_offset: usize) -> ChunkLines {
        let lines = self
            .lines
            .iter()
            .map(|line| line.label(clock_offset))
            .collect();
        let segments = self
            .lines
            .iter()
            .map(|line| line.to_segment(clock_offset))
            .collect();
        ChunkLines {
            lines,
            segments,
            stats: self.stats,
        }
    }

    /// True when an emitted line containing actual spoken words either starts in
    /// `stretch` or overlaps a meaningful portion of it on the planned clock.
    /// Checking coverage (not only `line.stretch == Some(index)`) avoids falsely
    /// retrying a chunk whose speech was already transcribed as part of a
    /// multi-stretch or cross-chunk segment, while ignoring tag-only non-speech
    /// lines (e.g. `[Laughter]`, `[Multiple voices]`, `[inaudible]`) so a single
    /// sound tag spanning a 30 s group never suppresses lost-speech retries.
    fn stretch_is_covered(&self, index: usize, stretch: &Stretch) -> bool {
        let stretch_start = stretch.start as f64;
        let stretch_end = stretch.end as f64;
        let stretch_len = (stretch_end - stretch_start).max(0.0);
        let min_overlap = (SPEECH_START_MIN_SAMPLES as f64).min(stretch_len * 0.5);
        self.lines.iter().any(|line| {
            if !line_has_spoken_words(&line.text) {
                return false;
            }
            if line.stretch == Some(index) {
                return true;
            }
            let line_start = line.at;
            let line_end = line.end_secs * RATE as f64;
            let overlap = line_end.min(stretch_end) - line_start.max(stretch_start);
            overlap > 0.0 && overlap >= min_overlap
        })
    }

    /// The chunks, by index in the call, that have a stretch of speech with
    /// no line covering it.
    fn chunks_with_lost_speech(&self) -> Vec<usize> {
        let mut lost: Vec<usize> = self
            .stretches
            .iter()
            .enumerate()
            .filter(|&(index, stretch)| !self.stretch_is_covered(index, stretch))
            .map(|(_, stretch)| stretch.chunk)
            .collect();
        lost.dedup();
        lost
    }
}

/// True when `text` contains at least one alphanumeric character outside
/// matched `[...]` or `(...)` non-speech sound tags (e.g. `[Laughter]`,
/// `[Multiple voices]`, `[inaudible]`, `(music)`). Unclosed delimiters are
/// treated as literal text so real speech is never discarded.
fn line_has_spoken_words(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        let b = bytes[idx];
        if b == b'[' || b == b'(' {
            let close = if b == b'[' { b']' } else { b')' };
            if let Some(rel_end) = bytes[idx + 1..].iter().position(|&c| c == close) {
                idx += 1 + rel_end + 1;
                continue;
            }
        }
        let ch = text[idx..].chars().next().unwrap();
        if ch.is_alphanumeric() {
            return true;
        }
        idx += ch.len_utf8();
    }
    false
}

/// One decoder call on `chunks` with the kept pauses between them. `retry`
/// is a chunk decoded again on its own ([`AudioDecoder::decode_retry`]).
fn decode_chunks(
    decoder: &mut impl AudioDecoder,
    samples: &[f32],
    chunks: &[(usize, usize)],
    retry: bool,
) -> Result<DecodedCall, TranscribeError> {
    let stretches = speech_stretches(samples, chunks);
    let mut out = DecodedCall {
        lines: Vec::new(),
        stretches,
        stats: FilterStats::default(),
    };
    let runs = group_runs(chunks);
    let audio: Vec<f32> = runs
        .iter()
        .flat_map(|run| samples[run.source..run.source + run.len].iter().copied())
        .collect();
    if audio.is_empty() {
        return Ok(out);
    }
    let decoded = if retry {
        decoder.decode_retry(&audio)?
    } else {
        decoder.decode(&audio)?
    };
    let Some(decoded) = decoded else {
        return Ok(out);
    };
    out.stats = decoded.stats;
    out.lines = decoded
        .segments
        .into_iter()
        .map(|segment| {
            let (at, stretch) = place_segment(&out.stretches, &runs, &segment);
            let chunk = match stretch {
                Some(index) => out.stretches[index].chunk,
                None => chunks
                    .iter()
                    .rposition(|&(start, _)| start as f64 <= at)
                    .unwrap_or(0),
            };
            let start_secs = at / RATE as f64;
            let end_secs = joined_end_secs_to_planned_secs(&runs, segment.end.max(segment.start))
                .max(start_secs);
            let words = segment
                .words
                .into_iter()
                .map(|word| {
                    let w_start = joined_start_secs_to_planned_secs(&runs, word.start)
                        .clamp(start_secs, end_secs);
                    let w_end =
                        joined_end_secs_to_planned_secs(&runs, word.end).clamp(w_start, end_secs);
                    WordTiming {
                        start: w_start,
                        end: w_end,
                        text: word.text,
                    }
                })
                .collect();
            PlacedLine {
                at,
                end_secs,
                chunk,
                stretch,
                text: segment.text,
                words,
            }
        })
        .collect();
    Ok(out)
}

/// A segment must have this much of a stretch of speech to start in it. The
/// end of the segment before it is where Whisper starts a segment, and that
/// time can be a little before the speech really ends.
const SPEECH_START_MIN_SAMPLES: usize = 3 * RATE / 10;

/// The loud level of a chunk is this percentile of its window levels.
const SPEECH_LOUD_PERCENTILE: usize = 95;

/// A window is speech when its level is above the loud level divided by this
/// (20 dB below it).
const SPEECH_FLOOR_DIVISOR: usize = 10;

/// Where a segment from a call on audio `runs` starts in the planned audio,
/// and the index of the stretch of `speech` it starts in, if any.
///
/// Whisper starts a segment where the segment before it ended. So a start is
/// often early: in the quiet end of the speech before, or anywhere in a
/// pause. The end of a segment is close to the end of its speech. So the
/// segment starts in the first stretch of speech that it holds at least
/// [`SPEECH_START_MIN_SAMPLES`] of, or else in the stretch it holds most of.
/// A segment that starts before that stretch gets the start of the stretch.
/// For the first speech of a chunk, that is the time the per-chunk pass gave
/// it. A segment that starts inside the stretch keeps its exact time.
fn place_segment(speech: &[Stretch], runs: &[Run], segment: &TimedText) -> (f64, Option<usize>) {
    let start = segment.start * RATE as f64;
    let end = segment.end.max(segment.start) * RATE as f64;
    let mut most: Option<(f64, usize, usize)> = None; // (held, joined start, stretch)
    for (index, stretch) in speech.iter().enumerate() {
        let joined = joined_position(runs, stretch.start);
        let from = joined as f64;
        let to = (joined + stretch.end - stretch.start) as f64;
        let held = end.min(to) - start.max(from);
        if held >= SPEECH_START_MIN_SAMPLES as f64 {
            most = Some((held, joined, index));
            break;
        }
        if held > 0.0 && most.is_none_or(|(most, _, _)| held > most) {
            most = Some((held, joined, index));
        }
    }
    match most {
        // The start of a stretch is known to one window. A segment that
        // starts less than that before it keeps its exact time.
        Some((_, joined, index)) => {
            let before = joined as f64 - start;
            let window = crate::transcribe::VAD_WINDOW_SAMPLES as f64;
            let early = if before < window { before } else { 0.0 };
            (speech[index].start as f64 - early, Some(index))
        }
        // No speech at all: the segment is in a pause or after the audio. It
        // keeps the exact source time of its start using the same rounded,
        // right-biased integer sample tick lookup as word starts so fractional
        // centiseconds like `4.02 * 16000` never fall before an omitted pause.
        None => {
            let sample = (segment.start * RATE as f64).round().max(0.0) as usize;
            let run = runs
                .iter()
                .rev()
                .find(|run| run.joined <= sample)
                .unwrap_or(&runs[0]);
            let offset_in_run = sample.saturating_sub(run.joined).min(run.len);
            ((run.source + offset_in_run) as f64, None)
        }
    }
}

/// Map an inclusive start timestamp in seconds on the joined decoder audio back
/// to planned-audio seconds (right-biased at splice boundaries, using rounded
/// integer sample ticks so fractional centiseconds like `4.03 * 16000` never
/// drift across a splice boundary).
fn joined_start_secs_to_planned_secs(runs: &[Run], joined_secs: f64) -> f64 {
    let sample = (joined_secs * RATE as f64).round().max(0.0) as usize;
    let run = runs
        .iter()
        .rev()
        .find(|run| run.joined <= sample)
        .unwrap_or(&runs[0]);
    let offset_in_run = sample.saturating_sub(run.joined).min(run.len);
    (run.source + offset_in_run) as f64 / RATE as f64
}

/// Map an exclusive end timestamp in seconds on the joined decoder audio back to
/// planned-audio seconds (left-biased at splice boundaries using rounded integer
/// sample ticks so a word or segment ending right at a splice stays at the end
/// of the preceding run instead of jumping across omitted silence).
fn joined_end_secs_to_planned_secs(runs: &[Run], joined_secs: f64) -> f64 {
    let sample = (joined_secs * RATE as f64).round().max(0.0) as usize;
    let run = runs
        .iter()
        .rev()
        .find(|run| run.joined < sample)
        .unwrap_or(&runs[0]);
    let offset_in_run = sample.saturating_sub(run.joined).min(run.len);
    (run.source + offset_in_run) as f64 / RATE as f64
}

/// Where the source sample `source` is in the decoder audio. `source` must be
/// inside a run.
fn joined_position(runs: &[Run], source: usize) -> usize {
    let run = runs
        .iter()
        .rev()
        .find(|run| run.source <= source)
        .unwrap_or(&runs[0]);
    run.joined + (source - run.source)
}

/// A stretch of speech `[start, end)` in samples of the planned audio, inside
/// the chunk with index `chunk` of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stretch {
    start: usize,
    end: usize,
    chunk: usize,
}

/// The stretches of speech inside `chunks`, in order.
///
/// A VAD chunk is not one stretch of speech. It ends with the quiet hangover
/// of the chunker. And the chunker does not close a chunk shorter than 1 s,
/// so a one-word answer and the sentence after a long silence can be one
/// chunk. The loud level of a chunk is a high percentile of its 100 ms window
/// levels. A window is speech when its level is within 20 dB of the loudest
/// chunk of the call. So a chunk that holds only faint talk or room noise
/// has no stretch, and a line does not start in it. Speech windows less than
/// the chunker hangover apart are one stretch. The result depends only on the
/// audio of the chunks of one call, which is the same in a checkpoint span
/// and in the whole-source pass. Change [`GROUPED_STRATEGY_VERSION`] when
/// this changes in a way that [`strategy_id`] does not show.
fn speech_stretches(samples: &[f32], chunks: &[(usize, usize)]) -> Vec<Stretch> {
    let window = crate::transcribe::VAD_WINDOW_SAMPLES;
    let hangover = crate::transcribe::VAD_HANGOVER_SAMPLES;
    let levels: Vec<Vec<f32>> = chunks
        .iter()
        .map(|&(start, end)| {
            samples[start..end]
                .chunks(window)
                .map(|w| (w.iter().map(|s| s * s).sum::<f32>() / w.len() as f32).sqrt())
                .collect()
        })
        .collect();
    let loud = levels
        .iter()
        .map(|levels| {
            let mut sorted = levels.clone();
            sorted.sort_by(f32::total_cmp);
            sorted
                .get((sorted.len() * SPEECH_LOUD_PERCENTILE / 100).min(sorted.len().max(1) - 1))
                .copied()
                .unwrap_or(0.0)
        })
        .fold(0.0f32, f32::max);
    let mut stretches: Vec<Stretch> = Vec::new();
    for (chunk, (&(chunk_start, chunk_end), levels)) in chunks.iter().zip(&levels).enumerate() {
        let first = stretches.len();
        for (index, level) in levels.iter().enumerate() {
            if *level <= loud / SPEECH_FLOOR_DIVISOR as f32 {
                continue;
            }
            let from = chunk_start + index * window;
            let to = (from + window).min(chunk_end);
            let in_this_chunk = stretches.len() > first;
            match stretches.last_mut() {
                Some(open) if in_this_chunk && from - open.end < hangover => open.end = to,
                _ => stretches.push(Stretch {
                    start: from,
                    end: to,
                    chunk,
                }),
            }
        }
    }
    stretches
}

/// A deterministic stand-in for Whisper, for tests that must not need a model.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    /// The constant level of the speech burst `id`.
    pub(crate) fn level(id: u32) -> f32 {
        0.1 + id as f32 * 0.001
    }

    /// Silence with constant-level bursts `(start secs, length secs, id)`.
    pub(crate) fn burst_audio(total_secs: f64, bursts: &[(f64, f64, u32)]) -> Vec<f32> {
        let mut samples = vec![0.0; (total_secs * RATE as f64) as usize];
        for &(start, len, id) in bursts {
            let from = (start * RATE as f64) as usize;
            let to = ((start + len) * RATE as f64) as usize;
            samples[from..to].fill(level(id));
        }
        samples
    }

    /// Decode a burst fixture: one segment `w<id>` where each burst starts in
    /// `audio`. A call that holds three or more bursts and a burst in
    /// `loop_ids` returns a looping segment for it. In the test fixtures a
    /// chunk holds at most two bursts, so only a group call loops. With
    /// `loop_always`, a call with fewer bursts loops too. Counts calls.
    ///
    /// A burst in `drop_ids` has no segment in a call that holds three or
    /// more bursts, as Whisper drops a short reply in a group.
    pub(crate) struct FakeWhisper {
        pub(crate) calls: usize,
        pub(crate) loop_ids: Vec<u32>,
        pub(crate) loop_always: bool,
        pub(crate) drop_ids: Vec<u32>,
    }

    impl FakeWhisper {
        pub(crate) fn new() -> Self {
            Self {
                calls: 0,
                loop_ids: Vec::new(),
                loop_always: false,
                drop_ids: Vec::new(),
            }
        }

        pub(crate) fn dropping(ids: &[u32]) -> Self {
            Self {
                drop_ids: ids.to_vec(),
                ..Self::new()
            }
        }

        pub(crate) fn looping(ids: &[u32]) -> Self {
            Self {
                loop_ids: ids.to_vec(),
                ..Self::new()
            }
        }
    }

    pub(crate) const LOOP_TEXT: &str = "we will send the deck by friday";

    impl AudioDecoder for FakeWhisper {
        fn decode(&mut self, audio: &[f32]) -> Result<Option<DecodedAudio>, TranscribeError> {
            self.calls += 1;
            let mut segments = Vec::new();
            for (index, &value) in audio.iter().enumerate() {
                let previous = if index == 0 { 0.0 } else { audio[index - 1] };
                if value == 0.0 || value == previous {
                    continue;
                }
                let end = audio[index..]
                    .iter()
                    .position(|&v| v != value)
                    .map_or(audio.len(), |n| index + n);
                let id = ((value - 0.1) / 0.001).round() as u32;
                segments.push(TimedText {
                    start: index as f64 / RATE as f64,
                    end: end as f64 / RATE as f64,
                    text: format!("w{id}"),
                    words: Vec::new(),
                });
            }
            if segments.is_empty() {
                return Ok(None);
            }
            let several = segments.len() > 2;
            if several {
                segments.retain(|segment| {
                    let id: u32 = segment.text[1..].parse().unwrap();
                    !self.drop_ids.contains(&id)
                });
            }
            for segment in &mut segments {
                let id: u32 = segment.text[1..].parse().unwrap();
                if self.loop_ids.contains(&id) && (several || self.loop_always) {
                    segment.text = format!("{} {}", segment.text, [LOOP_TEXT; 7].join(" "));
                }
            }
            Ok(Some(DecodedAudio {
                segments,
                stats: FilterStats::default(),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::*;
    use super::*;

    const S: usize = RATE;

    fn chunks_of(lens_secs: &[(f64, f64)]) -> Vec<(usize, usize)> {
        lens_secs
            .iter()
            .map(|&(start, end)| ((start * S as f64) as usize, (end * S as f64) as usize))
            .collect()
    }

    fn group_spans(groups: &[DecodeGroup]) -> Vec<Vec<(usize, usize)>> {
        groups.iter().map(|group| group.chunks.clone()).collect()
    }

    #[test]
    fn packing_counts_chunk_audio_and_kept_pauses() {
        // 10 s of speech, a 60 s pause, 10 s, a 60 s pause, 9 s. A long
        // pause counts as the 1 s that the decoder gets of it: 31 s is too
        // much for one call, 21 s is not.
        let chunks = chunks_of(&[(0.0, 10.0), (70.0, 80.0), (140.0, 149.0)]);
        let groups = pack_groups(&chunks, 30 * S);
        assert_eq!(
            group_spans(&groups),
            vec![chunks[..2].to_vec(), chunks[2..].to_vec()]
        );
        assert_eq!(groups[0].audio_samples(), 21 * S);
        assert_eq!((groups[0].start(), groups[0].end()), (0, 80 * S));
        // With 8 s at the end, the three chunks and two pauses are 30 s.
        let chunks = chunks_of(&[(0.0, 10.0), (70.0, 80.0), (140.0, 148.0)]);
        let groups = pack_groups(&chunks, 30 * S);
        assert_eq!(group_spans(&groups), vec![chunks.clone()]);
        assert_eq!(groups[0].audio_samples(), 30 * S);
        // A pause shorter than 1 s counts with its own length.
        let chunks = chunks_of(&[(0.0, 10.0), (10.9, 20.0)]);
        assert_eq!(pack_groups(&chunks, 30 * S)[0].audio_samples(), 20 * S);
    }

    #[test]
    fn the_decoder_gets_short_pauses_whole_and_long_pauses_cut() {
        // Chunks at 2 s, 5.9 s and 70 s: a 0.9 s pause, then a 60 s pause.
        let chunks = chunks_of(&[(2.0, 5.0), (5.9, 10.0), (70.0, 74.0)]);
        let runs = group_runs(&chunks);
        assert_eq!(
            runs,
            vec![
                // The first two chunks, the pause between them, and the
                // first 0.5 s of the long pause.
                Run {
                    joined: 0,
                    source: 2 * S,
                    len: 8 * S + S / 2
                },
                // The last 0.5 s of the long pause, and the third chunk.
                Run {
                    joined: 8 * S + S / 2,
                    source: 70 * S - S / 2,
                    len: 4 * S + S / 2
                },
            ]
        );
        let audio: usize = runs.iter().map(|run| run.len).sum();
        assert_eq!(audio, pack_groups(&chunks, 30 * S)[0].audio_samples());
        // The decoder audio is those runs of the source, sample for sample.
        let samples: Vec<f32> = (0..75 * S).map(|n| n as f32).collect();
        let mut heard = Vec::new();
        let mut decoder = |audio: &[f32]| -> Result<Option<DecodedAudio>, TranscribeError> {
            // The first call is the group. The calls after it are the
            // lost-speech retry, because this decoder finds no speech.
            if heard.is_empty() {
                heard = audio.to_vec();
            }
            Ok(None)
        };
        decode_groups(&mut decoder, &samples, &pack_groups(&chunks, 30 * S), 0).unwrap();
        assert_eq!(heard.len(), audio);
        assert_eq!(heard[0], (2 * S) as f32);
        assert_eq!(heard[8 * S + S / 2 - 1], (10 * S + S / 2 - 1) as f32);
        assert_eq!(heard[8 * S + S / 2], (70 * S - S / 2) as f32);
        assert_eq!(heard[audio - 1], (74 * S - 1) as f32);
    }

    #[test]
    fn a_group_that_reaches_the_target_exactly_is_full() {
        let exact = chunks_of(&[(0.0, 20.0), (21.0, 30.0), (31.0, 31.5)]);
        let groups = pack_groups(&exact, 30 * S);
        assert_eq!(
            group_spans(&groups),
            vec![exact[..2].to_vec(), exact[2..].to_vec()]
        );
        // One sample over the target starts a new group.
        let over = vec![(0, 20 * S), (21 * S, 30 * S + 1)];
        assert_eq!(pack_groups(&over, 30 * S).len(), 2);
    }

    #[test]
    fn a_chunk_longer_than_the_target_is_a_group_of_its_own() {
        // The chunker splits speech without a pause at 45 s.
        let chunks = chunks_of(&[(0.0, 5.0), (6.0, 51.0), (52.0, 55.0), (56.0, 58.0)]);
        let groups = pack_groups(&chunks, 30 * S);
        assert_eq!(
            group_spans(&groups),
            vec![vec![chunks[0]], vec![chunks[1]], vec![chunks[2], chunks[3]]]
        );
        assert!(groups[1].audio_samples() > 30 * S);
    }

    #[test]
    fn target_zero_is_one_call_per_chunk() {
        let chunks = chunks_of(&[(0.0, 2.0), (3.0, 4.0), (5.0, 9.0)]);
        let groups = pack_groups(&chunks, 0);
        assert_eq!(groups.len(), 3);
        assert_eq!(strategy_id(0), "per-chunk");
        assert_ne!(strategy_id(30 * S), strategy_id(25 * S));
        assert_ne!(strategy_id(30 * S), strategy_id(0));
    }

    #[test]
    fn groups_cover_every_chunk_once_in_order() {
        let mut chunks = Vec::new();
        let mut t = 0usize;
        for n in 0..200usize {
            let len = [S / 2, 3 * S, 11 * S, 29 * S, 30 * S, 31 * S, 45 * S][n % 7] + n;
            chunks.push((t, t + len));
            t += len + S + n % 5 * S;
        }
        for target in [0, 25 * S, 30 * S] {
            let groups = pack_groups(&chunks, target);
            let flat: Vec<_> = groups.iter().flat_map(|g| g.chunks.clone()).collect();
            assert_eq!(flat, chunks);
            for group in &groups {
                assert!(group.chunks.len() == 1 || group.audio_samples() <= target);
            }
        }
    }

    fn fixture() -> (Vec<f32>, Vec<(f64, f64, u32)>) {
        // Bursts of 1.2 to 9 s with pauses of 0.4 to 7 s, one 50 s monologue
        // that the chunker splits at 45 s, and a short tail at the end.
        let mut bursts = Vec::new();
        let mut t = 0.7;
        for id in 0..60u32 {
            let len = [1.2, 4.0, 9.0, 2.5, 6.3][id as usize % 5];
            let len = if id == 23 { 50.0 } else { len };
            bursts.push((t, len, id));
            t += len + [0.4, 1.5, 7.0, 0.9, 2.2, 3.1][id as usize % 6];
        }
        (burst_audio(t + 0.5, &bursts), bursts)
    }

    fn expected_lines(bursts: &[(f64, f64, u32)]) -> Vec<String> {
        bursts
            .iter()
            .map(|&(start, _, id)| {
                let secs = start.floor() as u64;
                format!("[{}:{:02}] w{id}", secs / 60, secs % 60)
            })
            .collect()
    }

    #[test]
    fn grouped_lines_keep_source_timestamps_across_pauses() {
        let (samples, bursts) = fixture();
        let plan = DecodePlan::for_source(&samples, 30 * S);
        let mut fake = FakeWhisper::new();
        let out = decode_groups(&mut fake, &samples, plan.groups(), 0).unwrap();
        assert_eq!(fake.calls, plan.groups().len());
        assert!(plan.groups().len() < plan.chunk_count() / 2, "{plan:?}");
        // The 50 s burst is decoded in two calls: one per 45 s chunk side.
        let mut expected = expected_lines(&bursts);
        let split = expected.iter().position(|l| l.ends_with(" w23")).unwrap();
        let rest = out.lines[split + 1].clone();
        assert!(rest.ends_with(" w23"), "{rest}");
        expected.insert(split + 1, rest);
        assert_eq!(out.lines, expected);
        // The per-chunk plan gives the same lines with more calls.
        let per_chunk = DecodePlan::for_source(&samples, 0);
        let mut fake = FakeWhisper::new();
        let lines = decode_groups(&mut fake, &samples, per_chunk.groups(), 0).unwrap();
        assert_eq!(lines.lines, out.lines);
        assert_eq!(fake.calls, plan.chunk_count());
    }

    #[test]
    fn clock_offset_moves_lines_to_the_source_clock() {
        let (samples, bursts) = fixture();
        let plan = DecodePlan::for_source(&samples, 30 * S);
        let out = decode_groups(
            &mut FakeWhisper::new(),
            &samples,
            &plan.groups()[..1],
            3_600 * S,
        )
        .unwrap();
        // The first burst starts at 0.7 s, so at 3600.7 s on the source clock.
        assert_eq!(bursts[0].0, 0.7);
        assert_eq!(out.lines[0], "[60:00] w0");
    }

    /// The source time of a segment `start..end` of a call on `chunks`,
    /// where each chunk is speech up to the 0.5 s hangover at its end.
    fn secs_of(chunks: &[(usize, usize)], start: f64, end: f64) -> f64 {
        let speech: Vec<(usize, usize)> = chunks.iter().map(|c| (c.0, c.1 - S / 2)).collect();
        secs_with_speech(chunks, &speech, start, end)
    }

    fn secs_with_speech(
        chunks: &[(usize, usize)],
        speech: &[(usize, usize)],
        start: f64,
        end: f64,
    ) -> f64 {
        let segment = TimedText {
            start,
            end,
            text: "x".into(),
            words: Vec::new(),
        };
        let speech: Vec<Stretch> = speech
            .iter()
            .map(|&(start, end)| Stretch {
                start,
                end,
                chunk: chunks.iter().rposition(|c| c.0 <= start).unwrap_or(0),
            })
            .collect();
        place_segment(&speech, &group_runs(chunks), &segment).0 / S as f64
    }

    #[test]
    fn a_segment_that_starts_early_keeps_its_own_speech_time() {
        // Chunks at 100 s and 160 s. The decoder gets 10 s, 0.5 s of the
        // pause, 0.5 s of the pause, 5 s: the second chunk is at 11 s.
        let chunks = [(100 * S, 110 * S), (160 * S, 165 * S)];
        // Whisper starts the second segment where the first ended: in the
        // quiet end of the first chunk, 9.6 s.
        assert_eq!(secs_of(&chunks, 9.6, 15.4), 160.0);
        // Or in the kept pause.
        assert_eq!(secs_of(&chunks, 10.2, 15.4), 160.0);
        // A segment that starts inside speech keeps its exact time.
        assert_eq!(secs_of(&chunks, 2.5, 4.0), 102.5);
        assert_eq!(secs_of(&chunks, 12.0, 15.0), 161.0);
        // Also a segment that goes on over the pause into the next chunk.
        assert_eq!(secs_of(&chunks, 8.0, 15.0), 108.0);
        // Without speech, a time is mapped through its run.
        assert_eq!(secs_of(&chunks, 2.5, 2.5), 102.5);
        assert_eq!(secs_of(&chunks, 10.2, 10.4), 110.2);
        assert_eq!(secs_of(&chunks, 10.6, 10.8), 159.6);
        assert_eq!(secs_of(&chunks, 20.0, 20.0), 165.0);
    }

    #[test]
    fn a_short_answer_is_not_given_to_the_speech_before_it() {
        // "Okay, then we ship on Friday." and, 1.2 s later, "Agreed.", as
        // the VAD chunker cuts them. Whisper ended the first segment 0.27 s
        // before the speech of the first chunk ends, and started "Agreed."
        // there. That is less than a segment needs to start in a stretch.
        let chunks = chunks_of(&[(112.4, 115.1), (116.3, 117.4)]);
        let first_speech_ends = 2.7 - 0.5;
        let agreed_at = 2.7 + 1.0;
        assert_eq!(
            secs_of(&chunks, first_speech_ends - 0.27, agreed_at + 0.6).floor(),
            116.0
        );
        // The same after a loop, with one call per chunk.
        let own = [chunks[1]];
        assert_eq!(secs_of(&own, 0.0, 0.6).floor(), 116.0);
    }

    #[test]
    fn a_sentence_after_a_one_word_answer_in_the_same_chunk_gets_its_own_time() {
        // "Right." is shorter than 1 s, so the chunker cannot close its
        // chunk. The chunk goes on over 13 s of silence into the next
        // sentence. Whisper starts that sentence where "Right." ended.
        let chunk = chunks_of(&[(520.6, 539.9)]);
        let speech = chunks_of(&[(520.6, 521.0), (534.4, 539.4)]);
        assert_eq!(secs_with_speech(&chunk, &speech, 0.0, 0.5), 520.6);
        let sentence = secs_with_speech(&chunk, &speech, 0.5, 18.7);
        assert!((sentence - 534.4).abs() < 0.001, "{sentence}");
    }

    #[test]
    fn speech_stretches_leave_out_the_quiet_parts_of_a_chunk() {
        // One chunk: 0.4 s of speech, 13 s of room noise, 5 s of speech,
        // 0.5 s of room noise. A second chunk of one level.
        let mut samples = vec![0.001f32; 30 * S];
        samples[S..S + 4 * S / 10].fill(0.2);
        samples[14 * S..19 * S].fill(0.3);
        // A dip of 0.3 s inside the speech does not split it.
        samples[16 * S..16 * S + 3 * S / 10].fill(0.001);
        samples[25 * S..28 * S].fill(0.2);
        let chunks = [(S, 19 * S + S / 2), (25 * S, 28 * S)];
        let found: Vec<(usize, usize, usize)> = speech_stretches(&samples, &chunks)
            .iter()
            .map(|s| (s.start, s.end, s.chunk))
            .collect();
        assert_eq!(
            found,
            vec![
                (S, S + 4 * S / 10, 0),
                (14 * S, 19 * S, 0),
                (25 * S, 28 * S, 1)
            ]
        );
        // A chunk of faint talk, 30 dB below the loudest chunk of the call,
        // has no stretch. Alone, it is its own loudest chunk.
        let mut faint = samples.clone();
        faint[25 * S..28 * S].fill(0.0095);
        let found = speech_stretches(&faint, &chunks);
        assert!(found.iter().all(|s| s.chunk == 0), "{found:?}");
        assert_eq!(speech_stretches(&faint, &chunks[1..]).len(), 1);
        // A louder or quieter recording has the same stretches.
        let quiet: Vec<f32> = samples.iter().map(|s| s / 50.0).collect();
        assert_eq!(
            speech_stretches(&quiet, &chunks),
            speech_stretches(&samples, &chunks)
        );
    }

    #[test]
    fn a_looping_group_is_decoded_again_chunk_by_chunk() {
        let (samples, bursts) = fixture();
        let plan = DecodePlan::for_source(&samples, 30 * S);
        let looped = plan
            .groups()
            .iter()
            .position(|group| group.chunks.len() > 2)
            .expect("a group with several chunks");
        let group = &plan.groups()[looped];
        let id = bursts
            .iter()
            .find(|b| (b.0 * S as f64) as usize >= group.start())
            .unwrap()
            .2;
        let mut fake = FakeWhisper::looping(&[id]);
        let out = decode_groups(&mut fake, &samples, plan.groups(), 0).unwrap();
        assert_eq!(fake.calls, plan.groups().len() + group.chunks.len());
        // The result is the per-chunk result: no loop, and the same lines.
        let mut clean = FakeWhisper::new();
        let expected = decode_groups(&mut clean, &samples, plan.groups(), 0).unwrap();
        assert_eq!(out.lines, expected.lines);
        assert!(out.lines.iter().all(|l| find_repetition_loop(l).is_none()));
    }

    #[test]
    fn each_group_is_reported_once_in_order_with_its_final_lines() {
        let (samples, bursts) = fixture();
        let plan = DecodePlan::for_source(&samples, 30 * S);
        let looped = plan
            .groups()
            .iter()
            .find(|group| group.chunks.len() > 2)
            .unwrap();
        let id = bursts
            .iter()
            .find(|b| (b.0 * S as f64) as usize >= looped.start())
            .unwrap()
            .2;
        let mut fake = FakeWhisper::looping(&[id]);
        let mut reported = Vec::new();
        let out = decode_groups_reporting(&mut fake, &samples, plan.groups(), 0, &mut |i, l| {
            reported.push((i, l.lines.clone()))
        })
        .unwrap();
        let order: Vec<usize> = reported.iter().map(|(i, _)| *i).collect();
        assert_eq!(order, (0..plan.groups().len()).collect::<Vec<_>>());
        // The report holds the retried lines, not the looping first call.
        let joined: Vec<String> = reported.into_iter().flat_map(|(_, l)| l).collect();
        assert_eq!(joined, out.lines);
        assert!(joined.iter().all(|l| find_repetition_loop(l).is_none()));

        // The same for a lost-speech retry: the report holds the reply.
        let (lost, _, _) = lone_burst_in_a_group(&plan, &bursts);
        let mut fake = FakeWhisper::dropping(&[lost]);
        let mut reported = Vec::new();
        let out = decode_groups_reporting(&mut fake, &samples, plan.groups(), 0, &mut |_, l| {
            reported.extend(l.lines.clone())
        })
        .unwrap();
        assert_eq!(reported, out.lines);
        assert!(reported.iter().any(|l| l.ends_with(&format!(" w{lost}"))));
    }

    #[test]
    fn a_retry_that_loops_again_is_kept_and_not_retried_further() {
        let (samples, bursts) = fixture();
        let plan = DecodePlan::for_source(&samples, 30 * S);
        let group = plan
            .groups()
            .iter()
            .find(|group| group.chunks.len() > 2)
            .unwrap();
        let id = bursts
            .iter()
            .find(|b| (b.0 * S as f64) as usize >= group.start())
            .unwrap()
            .2;
        let mut fake = FakeWhisper::looping(&[id]);
        fake.loop_always = true;
        let out = decode_groups(&mut fake, &samples, plan.groups(), 0).unwrap();
        assert_eq!(fake.calls, plan.groups().len() + group.chunks.len());
        let looping: Vec<_> = out
            .lines
            .iter()
            .filter(|l| find_repetition_loop(l).is_some())
            .collect();
        assert_eq!(looping.len(), 1, "{looping:?}");
        assert!(looping[0].contains(&format!("w{id} ")));
    }

    #[test]
    fn legitimate_repetition_and_changed_numbers_are_not_retried() {
        let chunks = [(0, 2 * S), (3 * S, 5 * S)];
        let samples = vec![0.2; 6 * S];
        let texts = [
            "No, no, no, no. That is not what I meant.",
            "We sold 5 units. We sold 6 units. We sold 7 units. We sold 8 units.",
            "It works now. It doesn't work now. It works now. It does not work now.",
        ];
        let mut calls = 0;
        let mut decoder = |_: &[f32]| -> Result<Option<DecodedAudio>, TranscribeError> {
            calls += 1;
            Ok(Some(DecodedAudio {
                // Two lines in the first chunk, one in the second.
                segments: texts
                    .iter()
                    .zip([0.0, 1.0, 3.0])
                    .map(|(text, start)| TimedText {
                        start,
                        end: start + 1.0,
                        text: text.to_string(),
                        words: Vec::new(),
                    })
                    .collect(),
                stats: FilterStats::default(),
            }))
        };
        let groups = pack_groups(&chunks, 30 * S);
        let out = decode_groups(&mut decoder, &samples, &groups, 0).unwrap();
        assert_eq!(calls, 1);
        let text: Vec<_> = out.lines.iter().map(|l| l[7..].to_string()).collect();
        assert_eq!(text, texts);
    }

    /// A burst that is the only speech of its chunk, in a group with other
    /// chunks: the burst, its chunk and the index of its group.
    fn lone_burst_in_a_group(
        plan: &DecodePlan,
        bursts: &[(f64, f64, u32)],
    ) -> (u32, (usize, usize), usize) {
        for (index, group) in plan.groups().iter().enumerate() {
            if group.chunks.len() < 3 {
                continue;
            }
            for &chunk in &group.chunks {
                let inside: Vec<_> = bursts
                    .iter()
                    .filter(|b| {
                        let at = (b.0 * S as f64) as usize;
                        at >= chunk.0 && at < chunk.1
                    })
                    .collect();
                if inside.len() == 1 {
                    return (inside[0].2, chunk, index);
                }
            }
        }
        panic!("no lone burst in a group");
    }

    #[test]
    fn a_reply_lost_in_a_group_is_found_by_decoding_its_chunk_alone() {
        let (samples, bursts) = fixture();
        let plan = DecodePlan::for_source(&samples, 30 * S);
        let (id, _, _) = lone_burst_in_a_group(&plan, &bursts);
        let mut fake = FakeWhisper::dropping(&[id]);
        let out = decode_groups(&mut fake, &samples, plan.groups(), 0).unwrap();
        // One more call, for that chunk only.
        assert_eq!(fake.calls, plan.groups().len() + 1);
        // The lines are those of a group decode that keeps the reply.
        let mut clean = FakeWhisper::new();
        let expected = decode_groups(&mut clean, &samples, plan.groups(), 0).unwrap();
        assert_eq!(clean.calls, plan.groups().len());
        assert_eq!(out.lines, expected.lines);
        assert!(out.lines.iter().any(|l| l.ends_with(&format!(" w{id}"))));
    }

    #[test]
    fn a_retried_chunk_replaces_only_its_own_lines() {
        // A group of three chunks. The decoder of the group gives the first
        // and last chunk, and drops the reply of the middle one. Alone, it
        // gives each chunk a line marked as its own call.
        let samples = burst_audio(20.0, &[(1.0, 3.0, 1), (6.0, 0.6, 2), (9.0, 4.0, 3)]);
        let plan = DecodePlan::for_source(&samples, 30 * S);
        assert_eq!(plan.groups().len(), 1);
        assert_eq!(plan.groups()[0].chunks.len(), 3);
        let mut calls = 0;
        let mut decoder = |audio: &[f32]| -> Result<Option<DecodedAudio>, TranscribeError> {
            calls += 1;
            let line = |start: f64, text: &str| TimedText {
                start,
                end: start + 0.5,
                text: text.into(),
                words: Vec::new(),
            };
            Ok(Some(DecodedAudio {
                segments: if audio.len() > 6 * S {
                    vec![line(0.0, "first"), line(6.6, "last")]
                } else {
                    vec![line(0.0, "alone")]
                },
                stats: FilterStats::default(),
            }))
        };
        let out = decode_groups(&mut decoder, &samples, plan.groups(), 0).unwrap();
        assert_eq!(calls, 2);
        assert_eq!(
            out.lines,
            vec!["[0:01] first", "[0:06] alone", "[0:09] last"]
        );
    }

    #[test]
    fn a_reply_after_faint_talk_is_timed_at_the_reply_and_not_decoded_again() {
        // Speech, then 10 s of faint talk from across the room, then a short
        // reply. Whisper writes nothing for the faint talk and starts the
        // reply where the speech before it ended.
        let mut samples = vec![0.0f32; 20 * S];
        samples[..3 * S].fill(0.2);
        samples[5 * S..15 * S].fill(0.005);
        samples[17 * S..17 * S + 6 * S / 10].fill(0.2);
        let group = DecodeGroup {
            chunks: vec![(0, 3 * S + S / 2), (5 * S, 15 * S), (17 * S, 18 * S)],
        };
        let mut calls = 0;
        let mut decoder = |_: &[f32]| -> Result<Option<DecodedAudio>, TranscribeError> {
            calls += 1;
            let line = |start: f64, end: f64, text: &str| TimedText {
                start,
                end,
                text: text.into(),
                words: Vec::new(),
            };
            Ok(Some(DecodedAudio {
                segments: vec![
                    line(0.0, 2.9, "We ship on Friday."),
                    line(2.9, 16.1, "Okay."),
                ],
                stats: FilterStats::default(),
            }))
        };
        let out = decode_groups(&mut decoder, &samples, &[group], 0).unwrap();
        assert_eq!(out.lines, vec!["[0:00] We ship on Friday.", "[0:17] Okay."]);
        assert_eq!(calls, 1);
    }

    #[test]
    fn chunks_decoded_again_alone_go_through_decode_retry() {
        // #1430: the retries are the calls that must not carry the prompt.
        struct Counting {
            first: usize,
            retries: usize,
        }
        impl AudioDecoder for Counting {
            fn decode(&mut self, _: &[f32]) -> Result<Option<DecodedAudio>, TranscribeError> {
                self.first += 1;
                Ok(None)
            }
            fn decode_retry(&mut self, _: &[f32]) -> Result<Option<DecodedAudio>, TranscribeError> {
                self.retries += 1;
                Ok(None)
            }
        }
        let (samples, _) = fixture();
        let plan = DecodePlan::for_source(&samples, 30 * S);
        let mut counting = Counting {
            first: 0,
            retries: 0,
        };
        decode_groups(&mut counting, &samples, plan.groups(), 0).unwrap();
        let chunks: usize = plan.groups().iter().map(|g| g.chunks.len()).sum();
        let lone = plan.groups().iter().filter(|g| g.chunks.len() == 1).count();
        assert_eq!(counting.first, plan.groups().len());
        assert!(chunks > lone);
        assert_eq!(counting.retries, chunks - lone);
    }

    #[test]
    fn a_group_without_lost_speech_is_not_decoded_again() {
        let (samples, _) = fixture();
        let plan = DecodePlan::for_source(&samples, 30 * S);
        let mut fake = FakeWhisper::new();
        decode_groups(&mut fake, &samples, plan.groups(), 0).unwrap();
        assert_eq!(fake.calls, plan.groups().len());
        // A group that the decoder finds no speech in is decoded chunk by
        // chunk, once.
        let mut nothing_in_groups = 0;
        let mut decoder = |audio: &[f32]| -> Result<Option<DecodedAudio>, TranscribeError> {
            nothing_in_groups += 1;
            let _ = audio;
            Ok(None)
        };
        decode_groups(&mut decoder, &samples, plan.groups(), 0).unwrap();
        let chunks: usize = plan.groups().iter().map(|g| g.chunks.len()).sum();
        let lone = plan.groups().iter().filter(|g| g.chunks.len() == 1).count();
        assert_eq!(nothing_in_groups, plan.groups().len() + chunks - lone);
    }

    #[test]
    fn growing_audio_leaves_a_group_without_a_known_end_to_the_final_pass() {
        // 10 s, pause, 5 s, pause, then speech still going at the end. All
        // three fit in one group so far.
        let samples = burst_audio(30.0, &[(0.0, 10.0, 1), (12.0, 5.0, 2), (20.0, 10.0, 3)]);
        let growing = DecodePlan::for_growing_source(&samples, 30 * S);
        // The open chunk may still grow past the target: no cut yet.
        assert_eq!(growing.groups().len(), 1);
        assert!(growing.finished_groups().is_empty());
        assert!(growing.cuts().is_empty());
        // Once the open chunk is too long to fit, the group before it ends.
        let samples = burst_audio(50.0, &[(0.0, 10.0, 1), (12.0, 5.0, 2), (20.0, 30.0, 3)]);
        let growing = DecodePlan::for_growing_source(&samples, 30 * S);
        assert_eq!(growing.finished_groups().len(), 1);
        let closed = growing.groups()[0].end();
        assert_eq!(
            growing.cuts(),
            &[closed + crate::transcribe::VAD_CLOSE_PAUSE_SAMPLES]
        );
        // The complete plan of the same audio has a cut at its end.
        let complete = DecodePlan::for_source(&samples, 30 * S);
        assert_eq!(complete.cuts().last(), Some(&samples.len()));
        assert_eq!(complete.finished_groups().len(), complete.groups().len());
    }

    #[test]
    fn a_span_between_cuts_matches_the_whole_source_plan() {
        let (samples, _) = fixture();
        let plan = DecodePlan::for_source(&samples, 30 * S);
        let cuts: Vec<usize> = std::iter::once(0)
            .chain(plan.cuts().iter().copied())
            .collect();
        assert!(cuts.len() > 4);
        for pair in cuts.windows(2) {
            assert!(
                plan.matches_span(&samples[pair[0]..pair[1]], pair[0], 30 * S),
                "span {pair:?}"
            );
        }
        // A span over several groups matches as well.
        assert!(plan.matches_span(&samples[cuts[1]..cuts[4]], cuts[1], 30 * S));
        // Edges inside a group do not.
        let g = (1..plan.groups().len())
            .find(|&g| plan.groups()[g].chunks.len() > 1)
            .unwrap();
        let inside = plan.groups()[g].chunks[0].1 + S / 10;
        assert!(!plan.matches_span(&samples[cuts[g]..inside], cuts[g], 30 * S));
        assert!(!plan.matches_span(&samples[inside..cuts[g + 1]], inside, 30 * S));
        // Another target gives other groups.
        assert!(!plan.matches_span(&samples[cuts[0]..cuts[4]], 0, 25 * S));
    }

    #[test]
    fn silence_has_no_groups_and_matches_any_silent_span() {
        let samples = vec![0.0; 90 * S];
        let plan = DecodePlan::for_source(&samples, 30 * S);
        assert!(plan.groups().is_empty());
        assert_eq!(plan.cuts(), &[samples.len()]);
        assert!(plan.matches_span(&samples[S..40 * S], S, 30 * S));
    }

    #[test]
    fn decode_groups_preserve_word_timings_across_omitted_pauses_and_clock_offset() {
        use crate::diarize::{apply_speakers_with_segments, DiarizationResult, SpeakerSegment};
        use crate::transcribe::finish_chunk_lines;

        // Two chunks separated by a 60s pause: group_runs cuts the pause down to
        // 1s (0.5s after chunk 1 + 0.5s before chunk 2), so chunk 2 starts at
        // joined time 4.0s while sitting at planned time 70.0s.
        let samples = burst_audio(76.0, &[(2.0, 3.0, 1), (70.0, 4.0, 2)]);
        let chunks = chunks_of(&[(2.0, 5.0), (70.0, 74.0)]);
        let groups = pack_groups(&chunks, 30 * S);
        assert_eq!(groups.len(), 1);
        let clock_offset = 100 * S;

        let mut decoder = |_audio: &[f32]| -> Result<Option<DecodedAudio>, TranscribeError> {
            Ok(Some(DecodedAudio {
                segments: vec![
                    TimedText {
                        start: 0.2,
                        end: 2.2,
                        text: "First chunk".to_string(),
                        words: vec![
                            WordTiming {
                                start: 0.2,
                                end: 1.0,
                                text: "First".to_string(),
                            },
                            WordTiming {
                                start: 1.2,
                                end: 2.2,
                                text: "chunk".to_string(),
                            },
                        ],
                    },
                    // Joined time 4.2..7.4 maps across the omitted pause to
                    // planned time 70.2..73.4 (+100s clock_offset => 170.2..173.4).
                    TimedText {
                        start: 4.2,
                        end: 7.4,
                        text: "Alice asks Bob answers".to_string(),
                        words: vec![
                            WordTiming {
                                start: 4.2,
                                end: 4.8,
                                text: "Alice".to_string(),
                            },
                            WordTiming {
                                start: 4.9,
                                end: 5.5,
                                text: "asks".to_string(),
                            },
                            WordTiming {
                                start: 6.1,
                                end: 6.7,
                                text: "Bob".to_string(),
                            },
                            WordTiming {
                                start: 6.8,
                                end: 7.4,
                                text: "answers".to_string(),
                            },
                        ],
                    },
                ],
                stats: FilterStats::default(),
            }))
        };

        let chunk_lines = decode_groups(&mut decoder, &samples, &groups, clock_offset).unwrap();
        assert_eq!(chunk_lines.lines.len(), 2);
        assert_eq!(chunk_lines.segments.len(), 2);
        assert!((chunk_lines.segments[0].start - 102.2).abs() < 0.05);
        assert!((chunk_lines.segments[1].start - 170.2).abs() < 0.05);
        assert!((chunk_lines.segments[1].end - 173.4).abs() < 0.05);
        assert!((chunk_lines.segments[1].words[2].start - 172.1).abs() < 0.05);

        let result = finish_chunk_lines(chunk_lines).expect("decoded lines");
        let diarization = DiarizationResult {
            segments: vec![
                SpeakerSegment {
                    speaker: "SPEAKER_1".to_string(),
                    start: 100.0,
                    end: 171.8,
                },
                SpeakerSegment {
                    speaker: "SPEAKER_2".to_string(),
                    start: 171.8,
                    end: 176.0,
                },
            ],
            num_speakers: 2,
            ..Default::default()
        };

        let labeled = apply_speakers_with_segments(&result.text, &result.segments, &diarization);
        assert_eq!(
            labeled,
            "[SPEAKER_1 1:42] First chunk\n[SPEAKER_1 2:50] Alice asks\n[SPEAKER_2 2:52] Bob answers\n"
        );
    }

    #[test]
    fn word_and_segment_end_at_joined_splice_stays_in_preceding_run() {
        // Two runs separated by 65s of omitted silence:
        // Run 0: source 0..5s -> joined 0..5s
        // Run 1: source 70..75s -> joined 5..10s
        let runs = vec![
            Run {
                source: 0,
                joined: 0,
                len: 5 * S,
            },
            Run {
                source: 70 * S,
                joined: 5 * S,
                len: 5 * S,
            },
        ];

        // A word ending right at joined 5.0s belongs to the end of Run 0 (5.0s),
        // NOT the start of Run 1 (70.0s).
        assert_eq!(joined_end_secs_to_planned_secs(&runs, 5.0), 5.0);
        // A word starting right at joined 5.0s belongs to the start of Run 1 (70.0s).
        assert_eq!(joined_start_secs_to_planned_secs(&runs, 5.0), 70.0);
        // Interior times map identically.
        assert_eq!(joined_start_secs_to_planned_secs(&runs, 2.5), 2.5);
        assert_eq!(joined_end_secs_to_planned_secs(&runs, 2.5), 2.5);
        assert_eq!(joined_end_secs_to_planned_secs(&runs, 0.0), 0.0);

        // Fractional centisecond boundary where `4.03 * 16000.0 = 64480.00000000001`:
        // integer sample rounding must keep end at 4.03s instead of jumping to 70.0s!
        let frac_runs = vec![
            Run {
                source: 0,
                joined: 0,
                len: 64_480,
            },
            Run {
                source: 70 * S,
                joined: 64_480,
                len: 5 * S,
            },
        ];
        assert!((joined_end_secs_to_planned_secs(&frac_runs, 4.03) - 4.03).abs() < 1e-6);
        assert_eq!(joined_start_secs_to_planned_secs(&frac_runs, 4.03), 70.0);

        // `place_segment` fallback (no overlapping speech stretch) at 4.02s
        // where `4.02 * 16000.0 = 64319.99999999999`: must round to sample 64320
        // and select Run 1 (70.0s) instead of falling before the omitted pause.
        let fallback_runs = vec![
            Run {
                source: 0,
                joined: 0,
                len: 64_320,
            },
            Run {
                source: 70 * S,
                joined: 64_320,
                len: 5 * S,
            },
        ];
        let seg = TimedText {
            start: 4.02,
            end: 4.50,
            text: "Hello".into(),
            words: Vec::new(),
        };
        let (at, stretch) = place_segment(&[], &fallback_runs, &seg);
        assert!(stretch.is_none());
        assert_eq!(at, (70 * S) as f64);
    }

    #[test]
    fn a_segment_spanning_multiple_stretches_or_chunks_is_not_retried_and_duplicated() {
        // Two chunks in one group separated by a 3 s pause (cut to 1 s in the
        // joined decoder audio), where Whisper emits one continuous sentence
        // spanning both chunks. Neither chunk is lost, so `decode_groups` must
        // keep the group decode instead of retrying chunk 1 alone and
        // duplicating its text.
        let samples = burst_audio(14.0, &[(1.0, 3.0, 1), (7.0, 3.0, 2)]);
        let plan = DecodePlan::for_source(&samples, 30 * S);
        assert_eq!(plan.groups().len(), 1);
        assert_eq!(plan.groups()[0].chunks.len(), 2);

        let mut calls = 0;
        let mut decoder = |audio: &[f32]| -> Result<Option<DecodedAudio>, TranscribeError> {
            calls += 1;
            let dur = audio.len() as f64 / S as f64;
            Ok(Some(DecodedAudio {
                segments: vec![TimedText {
                    start: 0.0,
                    end: dur,
                    text: "Single sentence across both chunks.".into(),
                    words: Vec::new(),
                }],
                stats: FilterStats::default(),
            }))
        };
        let out = decode_groups(&mut decoder, &samples, plan.groups(), 0).unwrap();
        assert_eq!(
            calls, 1,
            "covered second chunk must not trigger a lone-chunk retry"
        );
        assert_eq!(
            out.lines,
            vec!["[0:01] Single sentence across both chunks."]
        );
    }

    #[test]
    fn a_tiny_boundary_bleed_into_next_chunk_still_retries_lost_chunk() {
        // Two chunks in one group where Whisper's segment for chunk 0 ends only
        // 50 ms past the start of chunk 1 (< SPEECH_START_MIN_SAMPLES). Chunk 1
        // is still genuinely uncovered and must be retried alone.
        let samples = burst_audio(14.0, &[(1.0, 3.0, 1), (7.0, 3.0, 2)]);
        let plan = DecodePlan::for_source(&samples, 30 * S);
        assert_eq!(plan.groups().len(), 1);
        assert_eq!(plan.groups()[0].chunks.len(), 2);
        let runs = group_runs(&plan.groups()[0].chunks);
        let chunk1_joined_start =
            joined_position(&runs, plan.groups()[0].chunks[1].0) as f64 / S as f64;

        let mut calls = 0;
        let mut decoder = |audio: &[f32]| -> Result<Option<DecodedAudio>, TranscribeError> {
            calls += 1;
            if audio.len() > 5 * S {
                Ok(Some(DecodedAudio {
                    segments: vec![TimedText {
                        start: 0.0,
                        end: chunk1_joined_start + 0.05,
                        text: "First chunk only.".into(),
                        words: Vec::new(),
                    }],
                    stats: FilterStats::default(),
                }))
            } else {
                Ok(Some(DecodedAudio {
                    segments: vec![TimedText {
                        start: 0.0,
                        end: 2.8,
                        text: "Recovered second chunk.".into(),
                        words: Vec::new(),
                    }],
                    stats: FilterStats::default(),
                }))
            }
        };
        let out = decode_groups(&mut decoder, &samples, plan.groups(), 0).unwrap();
        assert_eq!(
            calls, 2,
            "tiny 50ms bleed must not suppress lost-speech retry"
        );
        assert_eq!(
            out.lines,
            vec!["[0:01] First chunk only.", "[0:07] Recovered second chunk."]
        );
    }

    #[test]
    fn non_speech_sound_tag_helper_distinguishes_tags_from_spoken_words() {
        assert!(!line_has_spoken_words(""));
        assert!(!line_has_spoken_words("   ...  "));
        assert!(!line_has_spoken_words("[Laughter]"));
        assert!(!line_has_spoken_words("[Multiple voices]"));
        assert!(!line_has_spoken_words("[inaudible]"));
        assert!(!line_has_spoken_words("[Sounds of a computer room]"));
        assert!(!line_has_spoken_words("(music) [laughter] ..."));
        assert!(!line_has_spoken_words("♪ ♪"));

        assert!(line_has_spoken_words(
            "[Laughter] I can't remember what I'm supposed to do."
        ));
        assert!(line_has_spoken_words("Hello (inaudible) world"));
        assert!(line_has_spoken_words("[unclosed real speech"));
        assert!(line_has_spoken_words("小林さんこんにちは"));
    }

    #[test]
    fn a_sound_tag_spanning_a_group_does_not_suppress_lost_speech_retry() {
        // Reproduces Discussion #1375 (@RazorII): Whisper emits a single
        // `[Laughter]` line spanning a multi-chunk group. Because the line has
        // no spoken words, neither chunk is covered and both must retry alone
        // to recover the real speech.
        let samples = burst_audio(14.0, &[(1.0, 3.0, 1), (7.0, 3.0, 2)]);
        let plan = DecodePlan::for_source(&samples, 30 * S);
        assert_eq!(plan.groups().len(), 1);
        assert_eq!(plan.groups()[0].chunks.len(), 2);

        let mut calls = 0;
        let mut decoder = |audio: &[f32]| -> Result<Option<DecodedAudio>, TranscribeError> {
            calls += 1;
            let dur = audio.len() as f64 / S as f64;
            if calls == 1 {
                Ok(Some(DecodedAudio {
                    segments: vec![TimedText {
                        start: 0.0,
                        end: dur,
                        text: "[Laughter]".into(),
                        words: Vec::new(),
                    }],
                    stats: FilterStats::default(),
                }))
            } else {
                let text = if calls == 2 {
                    "First chunk recovered."
                } else {
                    "Second chunk recovered."
                };
                Ok(Some(DecodedAudio {
                    segments: vec![TimedText {
                        start: 0.0,
                        end: dur.min(2.8),
                        text: text.into(),
                        words: Vec::new(),
                    }],
                    stats: FilterStats::default(),
                }))
            }
        };

        let out = decode_groups(&mut decoder, &samples, plan.groups(), 0).unwrap();
        assert_eq!(
            calls, 3,
            "a tag-only [Laughter] line spanning the group must retry both uncovered chunks"
        );
        assert_eq!(
            out.lines,
            vec![
                "[0:01] First chunk recovered.",
                "[0:07] Second chunk recovered."
            ]
        );
    }
}
