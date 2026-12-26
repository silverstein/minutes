//! Keeps a microphone in step with the clock.
//!
//! A Bluetooth headset in hands-free mode can lose about a tenth of its audio, in
//! pieces of 10 ms, and Windows reports no error for that. Counted samples then
//! run behind the call side, which is placed by the clock, by six seconds in each
//! minute. The lost audio cannot come back. This type says how much silence must
//! take its place, and it waits for a pause so that no word is cut.

use crate::microphone_recovery::Silence;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const SAMPLES_PER_SECOND: i64 = 16_000;

/// Less than this is the normal jitter of the arrival times.
const NOTICEABLE: i64 = SAMPLES_PER_SECOND / 25;

/// Do not wait for a pause when this much is missing.
const TOO_MUCH: i64 = SAMPLES_PER_SECOND * 3 / 10;

/// Audio that is only late arrives within this time, so it is not missing. After a pause
/// that is longer, the audio waits for as long until it is known what is lost.
const LATE: Duration = Duration::from_millis(250);

/// A break this long inside the first chunk is not jitter. A headset can stall while it
/// switches to hands-free mode.
const EARLY_BREAK: Duration = Duration::from_millis(100);
const FIRST_CHUNK: i64 = SAMPLES_PER_SECOND / 10;

/// The computer slept, and the call side does not count that time. A microphone wakes up
/// at another moment than the call side, so its own pause does not say how long it was.
const ASLEEP: Duration = Duration::from_secs(10);

/// Below this level nobody speaks. It is about -54 dBFS.
const SILENT: f32 = 0.002;

/// The age of a chunk's first sample when the chunk is complete: the chunk itself
/// and one device packet.
pub(crate) const CHUNK_AGE: Duration = Duration::from_millis(110);

/// When chunk `index` was complete on the clock, if chunk zero began at `origin`.
pub(crate) fn chunk_time(origin: Instant, index: u64) -> Instant {
    origin + Duration::from_millis(index * 100) + CHUNK_AGE
}

pub(crate) struct MicrophoneClock {
    /// The first sample goes to its place in a chunk that begins a whole number of
    /// chunks after this time. It can be set until the first sample arrives.
    grid: Option<Instant>,
    /// When sample zero was captured, and the last callback.
    running: Option<(Instant, Instant)>,
    written: i64,
    /// How far the count was behind the clock at each recent callback.
    behind: VecDeque<(Instant, i64)>,
    /// The usual level of the last second.
    level: f32,
    /// The audio stalled at the very beginning.
    stalled_early: bool,
    /// The audio after a pause. The part that is late arrives all at once.
    held: Vec<f32>,
    waiting: Option<Waiting>,
    /// The last silence for audio that a pause has lost.
    lost: Option<Silence>,
}

struct Waiting {
    since: Instant,
    /// How far the count was behind the clock at the least, and at `since`. Late audio
    /// can arrive in many small steps.
    least: i64,
    least_then: i64,
    /// When the last audio before the pause came.
    after: Instant,
}

impl MicrophoneClock {
    pub(crate) fn new(grid: Option<Instant>) -> Self {
        Self {
            grid,
            running: None,
            written: 0,
            behind: VecDeque::with_capacity(64),
            level: 0.0,
            stalled_early: false,
            held: Vec::with_capacity(SAMPLES_PER_SECOND as usize),
            waiting: None,
            lost: None,
        }
    }

    /// Sets the grid, if there is none yet.
    pub(crate) fn join(&mut self, grid: Instant) {
        self.grid.get_or_insert(grid);
    }

    /// The silence that went in since the last call, in place of audio that a pause has
    /// lost.
    pub(crate) fn take_lost(&mut self) -> Option<Silence> {
        self.lost.take()
    }

    /// Writes `samples`, which arrived now, and silence in place of the audio that is lost.
    /// `write` also gets the time when sample zero was captured.
    ///
    /// Returns false after a sleep. The place of the audio is not known then, so the
    /// microphone must be opened again.
    pub(crate) fn push(
        &mut self,
        samples: &[f32],
        now: Instant,
        mut write: impl FnMut(&[f32], Instant),
    ) -> bool {
        let last = self.running.map_or(now, |(_, last)| last);
        let pause = now.saturating_duration_since(last);
        if pause >= ASLEEP {
            return false;
        }
        if pause > LATE {
            self.end_wait(now, &mut write);
            self.waiting = Some(Waiting {
                since: now,
                least: i64::MAX,
                least_then: i64::MAX,
                after: last,
            });
        }
        if self.waiting.is_none() {
            let missing = self.missing_before(samples, now);
            let origin = self.origin(now);
            write_silence(missing, |silence| write(silence, origin));
            write(samples, origin);
            return true;
        }
        self.held.extend_from_slice(samples);
        let behind = self.behind_at(now, self.held.len() as i64);
        let Some(waiting) = &mut self.waiting else {
            return true;
        };
        if behind < waiting.least_then.saturating_sub(NOTICEABLE) {
            waiting.since = now;
            waiting.least_then = behind;
        }
        waiting.least = behind.min(waiting.least);
        let settled = now.saturating_duration_since(waiting.since) >= LATE;
        if let Some((_, last)) = &mut self.running {
            *last = now;
        }
        if settled {
            self.end_wait(now, &mut write);
        }
        true
    }

    /// Writes the audio that still waits, because the recording ends here.
    pub(crate) fn finish(&mut self, now: Instant, mut write: impl FnMut(&[f32], Instant)) {
        self.end_wait(now, &mut write);
    }

    fn end_wait(&mut self, now: Instant, write: &mut impl FnMut(&[f32], Instant)) {
        let Some(Waiting { least, after, .. }) = self.waiting.take() else {
            return;
        };
        let missing = if least >= NOTICEABLE { least } else { 0 };
        if missing > 0 {
            let length = Duration::from_micros(missing as u64 * 1_000_000 / 16_000);
            self.lost = Some((after, length));
        }
        self.written += missing + self.held.len() as i64;
        self.behind.clear();
        let origin = self.origin(now);
        write_silence(missing as usize, |silence| write(silence, origin));
        write(&self.held, origin);
        self.held.clear();
    }

    /// How far the count is behind the clock, with `count` samples more.
    fn behind_at(&self, now: Instant, count: i64) -> i64 {
        let clock = now.saturating_duration_since(self.origin(now)).as_micros() as i64;
        clock * SAMPLES_PER_SECOND / 1_000_000 - self.written - count
    }

    /// The number of silent samples to insert before `samples`, which arrived now.
    fn missing_before(&mut self, samples: &[f32], now: Instant) -> usize {
        let count = samples.len() as i64;
        let length = Duration::from_micros(count.unsigned_abs() * 1_000_000 / 16_000);
        let start = now.checked_sub(length).unwrap_or(now);
        let grid = self.grid.filter(|_| self.running.is_none());
        if let Some(grid) = grid {
            let into_chunk = start.saturating_duration_since(grid).as_micros() % 100_000;
            let missing = into_chunk as i64 * SAMPLES_PER_SECOND / 1_000_000;
            let origin = start.checked_sub(Duration::from_micros(into_chunk as u64));
            self.running = Some((origin.unwrap_or(start), now));
            self.written = missing + count;
            return missing as usize;
        }
        let (origin, last) = *self.running.get_or_insert((start, now));
        let pause = now.saturating_duration_since(last);
        self.running = Some((origin, now));

        let behind = self.behind_at(now, count);
        // Nobody waits for a pause in the first second. All that follows would be early.
        self.stalled_early |= pause >= EARLY_BREAK && self.written < FIRST_CHUNK;
        self.stalled_early &= self.written < SAMPLES_PER_SECOND;
        let quiet = self.is_quiet(samples) || self.stalled_early;
        let missing = self.lasting(behind, now);
        let insert = missing >= NOTICEABLE && (quiet || missing >= TOO_MUCH);
        let insert = if insert { missing } else { 0 };
        if insert > 0 {
            self.behind.clear();
        }
        self.written += insert + count;
        insert as usize
    }

    /// The time of the first sample of the first chunk. The arrival of a chunk says
    /// less, because the audio can stall inside it.
    fn origin(&self, now: Instant) -> Instant {
        self.running.map_or(now, |(origin, _)| origin)
    }

    /// The part of the delay that every callback of the last moments had. A burst
    /// after a stall brings the count back, so its delay does not last.
    fn lasting(&mut self, behind: i64, now: Instant) -> i64 {
        self.behind.push_back((now, behind));
        let mut covered = false;
        while let Some(&(at, _)) = self.behind.front() {
            if now.saturating_duration_since(at) <= LATE {
                break;
            }
            covered = true;
            self.behind.pop_front();
        }
        if !covered {
            return 0;
        }
        self.behind
            .iter()
            .map(|(_, behind)| *behind)
            .min()
            .unwrap_or(0)
    }

    fn is_quiet(&mut self, samples: &[f32]) -> bool {
        let level = crate::streaming::compute_rms(samples);
        let quiet = level < SILENT || level < self.level / 4.0;
        let share = samples.len() as f32 / SAMPLES_PER_SECOND as f32;
        self.level += (level - self.level) * share.min(1.0);
        quiet
    }
}

fn write_silence(mut length: usize, mut write: impl FnMut(&[f32])) {
    const SILENCE: [f32; 1_600] = [0.0; 1_600];
    while length > 0 {
        let part = length.min(SILENCE.len());
        write(&SILENCE[..part]);
        length -= part;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A microphone with 10 ms packets, and what the recorder writes from it.
    struct Microphone {
        start: Instant,
        clock: MicrophoneClock,
        written: usize,
        /// Time and length in ms of each inserted silence.
        inserted: Vec<(u64, usize)>,
    }

    impl Microphone {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                clock: MicrophoneClock::new(None),
                written: 0,
                inserted: Vec::new(),
            }
        }

        fn packet(&mut self, arrives_ms: u64, level: f32) -> bool {
            let now = self.start + Duration::from_millis(arrives_ms);
            let mut missing = 0;
            let in_step = self.clock.push(&[level; 160], now, |samples, _| {
                if samples[0] == 0.0 {
                    missing += samples.len();
                }
                self.written += samples.len();
            });
            if missing > 0 {
                self.inserted.push((arrives_ms, missing / 16));
            }
            in_step
        }

        fn behind_ms(&self, now_ms: u64) -> i64 {
            now_ms as i64 - (self.written / 16) as i64
        }
    }

    /// Two seconds of speech, then half a second of room noise.
    fn speech(ms: u64) -> f32 {
        if ms % 2_500 < 2_000 {
            0.1
        } else {
            0.003
        }
    }

    #[test]
    fn a_healthy_microphone_is_left_alone() {
        let mut microphone = Microphone::new();
        for index in 0..60_000_u64 {
            let at = 10 + index * 10;
            microphone.packet(at + [0, 7, 3, 9, 1][index as usize % 5], speech(at));
        }
        assert_eq!(microphone.inserted, []);
    }

    #[test]
    fn a_headset_that_loses_a_tenth_of_its_audio_stays_in_step() {
        let mut microphone = Microphone::new();
        for index in 0..30_000_u64 {
            let at = 10 + index * 10;
            if index % 9 == 8 {
                continue;
            }
            microphone.packet(at, speech(at));
            let behind = microphone.behind_ms(at);
            assert!((-20..=340).contains(&behind), "{behind} ms at {at} ms");
        }
        let in_words = microphone.inserted.iter();
        let in_words = in_words.filter(|(at, _)| speech(*at) > 0.05).count();
        assert_eq!(in_words, 0, "silence goes into the pauses");
        assert!(microphone.inserted.len() > 100);
    }

    #[test]
    fn a_speaker_without_pauses_is_corrected_all_the_same() {
        let mut microphone = Microphone::new();
        for index in (0..6_000_u64).filter(|index| index % 9 != 8) {
            microphone.packet(10 + index * 10, 0.1);
        }
        let behind = microphone.behind_ms(60_000);
        assert!((-20..=340).contains(&behind), "{behind} ms");
    }

    #[test]
    fn packets_that_are_only_late_are_not_replaced() {
        let mut microphone = Microphone::new();
        for index in 0..1_000_u64 {
            // At the start of every second but the first, 150 ms arrive at once.
            let at = 10 + index * 10;
            let into_second = at % 1_000;
            let stalled = at >= 1_000 && into_second < 150;
            let late = if stalled { 150 - into_second } else { 0 };
            microphone.packet(at + late, 0.001);
        }
        assert_eq!(microphone.inserted, []);
    }

    /// Late packets that lose nothing, at any length of the stall and at any level.
    #[test]
    fn late_audio_is_written_once() {
        for stall in [100, 240, 260, 280, 300, 380, 420, 600, 1_900] {
            for level in [0.1, 0.001] {
                let mut microphone = Microphone::new();
                for index in 0..2_900_u64 {
                    let at = 10 + index * 10;
                    let into = at % 5_000;
                    let stalled = at >= 5_000 && into < stall;
                    microphone.packet(at + if stalled { stall - into } else { 0 }, level);
                }
                assert_eq!(microphone.inserted, [], "{stall} ms, level {level}");
                assert_eq!(microphone.written, 2_900 * 160);
            }
        }
    }

    /// The late packets come one by one, and all of them need longer than `LATE`.
    #[test]
    fn late_audio_that_arrives_slowly_is_written_once() {
        for step in [1, 3, 5, 7] {
            let mut microphone = Microphone::new();
            let mut last = 0;
            for index in 0..2_900_u64 {
                let at = 10 + index * 10;
                let stalled = (5_000..6_900).contains(&at);
                last = (last + step).max(if stalled { 6_900 } else { at });
                microphone.packet(last, 0.1);
            }
            assert_eq!(microphone.inserted, [], "{step} ms between two packets");
            assert_eq!(microphone.written, 2_900 * 160);
            assert_eq!(microphone.clock.take_lost(), None);
        }
    }

    /// The recording can stop at any moment after a stall.
    #[test]
    fn a_stop_after_a_stall_keeps_the_late_audio() {
        for stop_after_ms in [0, 100, 240, 400] {
            let mut microphone = Microphone::new();
            let end_ms = 6_900 + stop_after_ms;
            for at in (10..=end_ms).step_by(10) {
                let stalled = (5_000..6_900).contains(&at);
                microphone.packet(if stalled { 6_900 } else { at }, 0.1);
            }
            let stop = microphone.start + Duration::from_millis(end_ms);
            let mut last = 0;
            microphone
                .clock
                .finish(stop, |samples, _| last += samples.len());
            assert_eq!(microphone.written + last, end_ms as usize * 16);
            assert_eq!(microphone.inserted, []);
        }
    }

    #[test]
    fn a_long_break_becomes_silence_in_its_place() {
        let mut microphone = Microphone::new();
        for index in (0..1_000_u64).filter(|index| !(300..500).contains(index)) {
            microphone.packet(10 + index * 10, 0.1);
        }
        // What came after the break waited for a moment.
        assert_eq!(microphone.inserted, [(5_260, 2_000)]);
        let began = microphone.start + Duration::from_millis(3_000);
        let lost = Some((began, Duration::from_millis(2_000)));
        assert_eq!(microphone.clock.take_lost(), lost, "for the log");
        assert_eq!(microphone.behind_ms(10_000), 0);
    }

    #[test]
    fn a_microphone_that_joins_begins_inside_the_chunk_of_the_call_side() {
        let mut microphone = Microphone::new();
        let call_side = microphone.start;
        microphone.clock = MicrophoneClock::new(Some(call_side));
        for index in 0..500 {
            microphone.packet(5_240 + index * 10, 0.1);
        }
        assert_eq!(microphone.inserted, [(5_240, 30)]);
        assert_eq!(microphone.behind_ms(10_230 - 5_200), 0);
    }

    #[test]
    fn a_microphone_that_slept_is_opened_again() {
        let mut microphone = Microphone::new();
        for index in 0..200_u64 {
            let slept = if index >= 100 { 3_600_000 } else { 0 };
            let in_step = microphone.packet(10 + index * 10 + slept, 0.001);
            assert_eq!(in_step, index < 100);
        }
        assert_eq!(microphone.inserted, []);
        assert_eq!(microphone.written, 16_000);
    }
}
