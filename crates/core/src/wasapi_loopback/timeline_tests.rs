use super::*;

const TICK: Duration = Duration::from_millis(20);
/// The band-limited resampler delays audio by about 1 ms, so allow 2 ms.
const TOLERANCE_SAMPLES: usize = 32;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// A fake recording: a clock, the timeline, and everything it handed out.
struct Recording {
    origin: Instant,
    timeline: LoopbackTimeline,
    out: Vec<f32>,
}

impl Recording {
    fn new() -> Self {
        let origin = Instant::now() + Duration::from_secs(100_000);
        Self {
            origin,
            timeline: LoopbackTimeline::new(origin),
            out: Vec::new(),
        }
    }

    /// One 10 ms packet of a constant level, captured at `at` after the start.
    fn packet(&mut self, at: Duration, rate: u32, level: f32) {
        self.stamped_packet(self.origin + at, at, rate, level);
    }

    /// The same packet with a timestamp that differs from the real time `at`.
    fn stamped_packet(&mut self, stamp: Instant, at: Duration, rate: u32, level: f32) {
        let packet = LoopbackPacket {
            captured_at: stamp,
            received_at: self.origin + at + ms(12),
            sample_rate: rate,
            samples: vec![level; rate as usize / 100],
        };
        self.timeline.push(&packet, &mut self.out);
    }

    /// Packets back to back for `length`, with the clock running.
    fn play(&mut self, from: Duration, length: Duration, rate: u32, level: f32) {
        let mut at = from;
        while at < from + length {
            self.packet(at, rate, level);
            self.timeline
                .advance(self.origin + at + ms(12), &mut self.out);
            at += ms(10);
        }
    }

    /// The clock runs and the device sends nothing.
    fn idle(&mut self, from: Duration, length: Duration) {
        let mut at = from;
        while at <= from + length {
            self.timeline.advance(self.origin + at, &mut self.out);
            at += TICK;
        }
    }

    fn assert_level_starts_at(&self, level: f32, at: Duration) {
        let expected = at.as_millis() as usize * 16;
        let actual = self
            .out
            .iter()
            .position(|sample| (sample - level).abs() < level * 0.5)
            .expect("the level is in the output");
        assert!(
            actual.abs_diff(expected) <= TOLERANCE_SAMPLES,
            "level {level} starts at sample {actual}, expected {expected}"
        );
    }

    fn assert_length(&self, expected: Duration) {
        let expected = expected.as_millis() as usize * 16;
        assert!(
            self.out.len().abs_diff(expected) <= TOLERANCE_SAMPLES,
            "{} samples, expected {expected}",
            self.out.len()
        );
    }
}

#[test]
fn continuous_packets_pass_through_with_no_added_silence() {
    let mut recording = Recording::new();
    recording.play(ms(0), ms(3_000), 16_000, 0.5);
    assert_eq!(recording.out, vec![0.5; 48_000]);
}

#[test]
fn timestamp_jitter_adds_and_removes_nothing() {
    let mut recording = Recording::new();
    for index in 0..300_u64 {
        let at = ms(index * 10);
        let jitter = ms([0, 7, 2, 12, 5][index as usize % 5]);
        let stamp = recording.origin + at + jitter;
        recording.stamped_packet(stamp, at, 16_000, 0.5);
        recording
            .timeline
            .advance(recording.origin + at + ms(12), &mut recording.out);
    }
    assert_eq!(recording.out, vec![0.5; 48_000]);
}

#[test]
fn clock_skew_is_not_chased() {
    let mut recording = Recording::new();
    // 1000 ppm for five minutes: the stamps end 300 ms after the count.
    for index in 0..30_000_u64 {
        let at = Duration::from_micros(index * 10_010);
        recording.packet(at, 16_000, 0.5);
        recording
            .timeline
            .advance(recording.origin + at + ms(12), &mut recording.out);
    }
    assert_eq!(recording.out.len(), 30_000 * 160);
    assert!(recording.out.iter().all(|sample| *sample == 0.5));
}

#[test]
fn audio_after_a_long_idle_gap_keeps_its_place() {
    for rate in [16_000, 48_000] {
        let mut recording = Recording::new();
        recording.play(ms(0), ms(1_000), rate, 0.25);
        recording.idle(ms(1_020), ms(29_980));
        recording.play(ms(31_000), ms(1_000), rate, 0.75);
        recording.assert_level_starts_at(0.75, ms(31_000));
        recording.assert_length(ms(32_000));
    }
}

#[test]
fn a_device_that_never_sends_a_packet_gives_silence_at_the_pace_of_the_clock() {
    let mut recording = Recording::new();
    for second in 1..=5 {
        recording.idle(ms((second - 1) * 1_000), ms(1_000));
        let behind = (second as usize * 16_000) - recording.out.len();
        assert!(behind <= 16 * 300, "{behind} samples behind the clock");
    }
    assert!(recording.out.iter().all(|sample| *sample == 0.0));
}

#[test]
fn a_lost_burst_becomes_silence_of_the_same_length() {
    let mut recording = Recording::new();
    recording.play(ms(0), ms(1_000), 16_000, 0.25);
    recording.play(ms(1_076), ms(1_000), 16_000, 0.75);
    assert_eq!(recording.out[..16_000], vec![0.25; 16_000]);
    assert_eq!(recording.out[16_000..17_216], vec![0.0; 1_216]);
    assert_eq!(recording.out[17_216..], vec![0.75; 16_000]);
}

#[test]
fn a_new_stream_with_another_rate_continues_the_timeline() {
    let mut recording = Recording::new();
    recording.play(ms(0), ms(1_000), 48_000, 0.25);
    recording.timeline.realign();
    recording.idle(ms(1_020), ms(700));
    recording.play(ms(1_750), ms(1_000), 44_100, 0.75);
    recording.assert_level_starts_at(0.75, ms(1_750));
    recording.assert_length(ms(2_750));
}

#[test]
fn a_new_stream_after_a_gap_too_short_to_count_as_lost_audio_is_still_aligned() {
    let mut recording = Recording::new();
    recording.play(ms(0), ms(1_000), 16_000, 0.25);
    recording.timeline.realign();
    recording.play(ms(1_023), ms(1_000), 16_000, 0.75);
    assert_eq!(recording.out.len(), 2_023 * 16);
    assert_eq!(recording.out[1_023 * 16], 0.75);
}

#[test]
fn timestamps_that_go_backwards_do_not_repeat_time() {
    let mut recording = Recording::new();
    recording.play(ms(0), ms(1_000), 16_000, 0.25);
    // The stamps step back 150 ms. That time is already written.
    for index in 0..100_u64 {
        let at = ms(1_000 + index * 10);
        let stamp = recording.origin + at - ms(150);
        recording.stamped_packet(stamp, at, 16_000, 0.75);
    }
    recording.assert_length(ms(1_850));
    assert_eq!(recording.out[..16_000], vec![0.25; 16_000]);
}

#[test]
fn a_late_packet_does_not_push_later_audio_back() {
    let mut recording = Recording::new();
    recording.idle(ms(0), ms(1_000));
    let written = recording.out.len();
    // Captured where silence is already written, so its place is gone.
    recording.packet(ms(700), 16_000, 0.25);
    assert_eq!(recording.out.len(), written);
    recording.play(ms(1_000), ms(500), 16_000, 0.75);
    recording.assert_level_starts_at(0.75, ms(1_000));
}

#[test]
fn a_nonsense_timestamp_falls_back_to_the_arrival_time() {
    for wrong in [-90_000_i64, 90_000] {
        let mut recording = Recording::new();
        for index in 0..100_u64 {
            let at = ms(index * 10);
            let stamp = if wrong < 0 {
                recording.origin - ms(wrong.unsigned_abs())
            } else {
                recording.origin + ms(wrong as u64)
            };
            recording.stamped_packet(stamp, at, 16_000, 0.5);
        }
        recording.assert_length(ms(1_002));
        recording.assert_level_starts_at(0.5, ms(2));
    }
}

#[test]
fn stopping_at_any_moment_of_a_gap_leaves_a_stem_close_to_the_clock() {
    let mut recording = Recording::new();
    recording.play(ms(0), ms(1_000), 48_000, 0.25);
    for step in 1..200_u64 {
        let now = ms(1_000 + step * 20);
        recording
            .timeline
            .advance(recording.origin + now, &mut recording.out);
        let clock = now.as_millis() as usize * 16;
        assert!(recording.out.len() <= clock + TOLERANCE_SAMPLES);
        assert!(clock - recording.out.len().min(clock) <= 16 * 300);
    }
}

#[test]
fn time_the_computer_slept_is_not_recorded_as_silence() {
    let mut recording = Recording::new();
    recording.play(ms(0), ms(1_000), 16_000, 0.25);
    let asleep = Duration::from_secs(3 * 3_600);
    recording.idle(ms(1_000) + asleep, ms(1_000));
    recording.play(ms(2_000) + asleep, ms(1_000), 16_000, 0.75);
    let seconds = recording.out.len() as f64 / 16_000.0;
    assert!((2.9..=3.1).contains(&seconds), "{seconds} s");
    // The first thing after the sleep can also be a packet.
    recording.play(ms(3_000) + asleep * 2, ms(1_000), 16_000, 0.75);
    let seconds = recording.out.len() as f64 / 16_000.0;
    assert!((3.9..=4.1).contains(&seconds), "{seconds} s");
}

#[test]
fn a_stereo_call_keeps_its_level_on_a_surround_output() {
    assert_eq!(mono_mix([0.5].into_iter(), 1), vec![0.5]);
    assert_eq!(
        mono_mix([0.5, 0.25, 1.0, 1.0].into_iter(), 2),
        vec![0.375, 1.0]
    );
    let surround = [0.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    assert_eq!(mono_mix(surround.into_iter(), 8), vec![0.5]);
}

#[test]
fn a_fork_puts_audio_at_the_same_time_as_the_original() {
    let mut recording = Recording::new();
    recording.play(ms(0), ms(1_000), 16_000, 0.25);
    let mut fork = recording.timeline.fork_at(recording.out.len() as u64);
    std::mem::swap(&mut recording.timeline, &mut fork);
    recording.play(ms(1_500), ms(500), 48_000, 0.75);
    recording.assert_level_starts_at(0.75, ms(1_500));
    recording.assert_length(ms(2_000));
}

/// Share of ten seconds of tone that survives when every packet arrives `age`
/// after it was captured, with the clock running between the packets.
fn kept_at_age(age: impl Fn(u64) -> Duration) -> f64 {
    let mut recording = Recording::new();
    for index in 0..1_000_u64 {
        let captured_at = recording.origin + ms(1_000 + index * 10);
        let received_at = captured_at + age(index);
        for early in [6, 3, 0] {
            let now = received_at - ms(early);
            recording.timeline.advance(now, &mut recording.out);
        }
        let packet = LoopbackPacket {
            captured_at,
            received_at,
            sample_rate: 16_000,
            samples: vec![0.5; 160],
        };
        recording.timeline.push(&packet, &mut recording.out);
    }
    let length = recording.out.len() as f64 / 16_000.0;
    assert!((10.7..=11.8).contains(&length), "{length} s for 11 s");
    let loud = recording.out.iter().filter(|sample| **sample == 0.5);
    loud.count() as f64 / 160_000.0
}

#[test]
fn a_device_with_old_timestamps_is_recorded_and_not_silent() {
    for age in (0..=600).step_by(10) {
        let steady = kept_at_age(|_| ms(10 + age));
        assert!(steady >= 0.94, "{age} ms: {steady}");
        let jitter = kept_at_age(|index| ms(10 + age + [0, 9, 4, 12, 1][index as usize % 5]));
        assert!(jitter >= 0.94, "{age} ms with jitter: {jitter}");
    }
}

#[test]
fn one_late_burst_does_not_move_the_audio_after_it() {
    let mut recording = Recording::new();
    recording.play(ms(0), ms(1_000), 16_000, 0.25);
    // The callback thread stalls, and then 20 packets arrive at once.
    let received_at = recording.origin + ms(1_210);
    recording.timeline.advance(received_at, &mut recording.out);
    for index in 0..20_u64 {
        let packet = LoopbackPacket {
            captured_at: recording.origin + ms(1_000 + index * 10),
            received_at,
            sample_rate: 16_000,
            samples: vec![0.25; 160],
        };
        recording.timeline.push(&packet, &mut recording.out);
    }
    recording.play(ms(1_200), ms(1_000), 16_000, 0.75);
    recording.assert_level_starts_at(0.75, ms(1_200));
    recording.assert_length(ms(2_200));
}

#[test]
fn a_headset_that_wakes_up_with_future_timestamps_loses_nothing() {
    let mut recording = Recording::new();
    let mut at = 0_u64;
    // Measured on a Bluetooth headset: packets come faster at first, until their time is
    // 180 ms ahead. After two seconds there is a gap, and then they are on time.
    for index in 0..200_u64 {
        let ahead = (index * 5).min(180);
        let received_at = recording.origin + ms(index * 10 + 200 - ahead);
        recording.timeline.advance(received_at, &mut recording.out);
        let packet = LoopbackPacket {
            captured_at: recording.origin + ms(200 + index * 10),
            received_at,
            sample_rate: 16_000,
            samples: vec![0.25; 160],
        };
        recording.timeline.push(&packet, &mut recording.out);
        at = 200 + index * 10;
    }
    let loud = |out: &[f32]| out.iter().filter(|sample| **sample == 0.25).count();
    assert_eq!(loud(&recording.out), 32_000);
    recording.assert_level_starts_at(0.25, ms(200));
    recording.play(ms(at + 414), ms(1_000), 16_000, 0.75);
    recording.assert_level_starts_at(0.75, ms(at + 414));
}

/// Plays packets of 10 ms that begin one second after the start. `packet` gives the
/// level and the age of each one.
fn play_with_age(count: u64, packet: impl Fn(u64) -> (f32, u64)) -> Recording {
    let mut recording = Recording::new();
    let mut received_at = recording.origin;
    for index in 0..count {
        let (level, age) = packet(index);
        let captured_at = recording.origin + ms(1_000 + index * 10);
        received_at = received_at.max(captured_at + ms(age));
        recording.timeline.advance(received_at, &mut recording.out);
        let packet = LoopbackPacket {
            captured_at,
            received_at,
            sample_rate: 16_000,
            samples: vec![level; 160],
        };
        recording.timeline.push(&packet, &mut recording.out);
    }
    recording
}

fn samples_of(recording: &Recording, level: f32) -> usize {
    recording.out.iter().filter(|s| **s == level).count()
}

/// Some outputs send late packets for a moment after they wake up. While the sound goes
/// on, there is nothing that may be left out.
#[test]
fn a_late_spell_that_ends_cuts_no_sound() {
    for late in (205..=250).step_by(5) {
        for packets in [10, 22, 25, 60, 300] {
            let spell = 100..100 + packets;
            let recording = play_with_age(1_000, |index| {
                (0.25, if spell.contains(&index) { late } else { 20 })
            });
            let kept = samples_of(&recording, 0.25);
            assert_eq!(kept, 160_000, "{packets} packets, {late} ms late");
        }
    }
}

/// The delay of a longer spell needs a correction, and its end cuts nothing either.
#[test]
fn the_end_of_a_long_delay_cuts_no_sound() {
    for late in [260, 300, 500, 900] {
        let recording = play_with_age(1_000, |index| match index {
            0..=299 => (0.25, late),
            _ => (0.75, 20),
        });
        assert_eq!(samples_of(&recording, 0.75), 112_000, "{late} ms");
    }
}

#[test]
fn an_output_at_the_limit_of_lateness_loses_no_sound() {
    for (low, high) in [(195, 205), (235, 245), (140, 260)] {
        let recording = play_with_age(6_000, |index| {
            (0.25, if index / 30 % 2 == 0 { high } else { low })
        });
        let lost = 960_000 - samples_of(&recording, 0.25);
        // Until the delay is known, a packet can come after silence took its place.
        assert!(lost <= 3_200, "{low} to {high} ms: {lost} samples");
    }
}

/// The delay goes away in the next pause, and all later sound is on time.
#[test]
fn a_late_spell_that_ends_leaves_no_delay() {
    for noise in [0.0, 0.003] {
        for late in (205..=400).step_by(15) {
            let recording = play_with_age(1_400, |index| {
                let level = match index {
                    400..=499 => noise,
                    1_300.. => 0.75,
                    _ => 0.25,
                };
                (level, if index < 60 { late } else { 20 })
            });
            recording.assert_level_starts_at(0.75, ms(14_000));
        }
    }
}

/// The output rests until the next reply, and then it is on time. A stream that begins
/// again is placed by the clock at once, and nothing is cut for it.
#[test]
fn a_reply_after_a_late_spell_and_a_rest_is_on_time() {
    for late in [290, 500, 900, 1_190] {
        let mut recording = play_with_age(300, |_| (0.25, late));
        recording.idle(ms(4_000 + late), ms(6_000 - late));
        recording.play(ms(10_000), ms(1_000), 16_000, 0.75);
        recording.assert_level_starts_at(0.75, ms(10_000));
        assert_eq!(samples_of(&recording, 0.75), 16_000, "{late} ms");
    }
}

/// A short soft sound is a part of a word and no pause.
#[test]
fn a_soft_sound_between_loud_ones_is_kept_after_a_late_spell() {
    let recording = play_with_age(1_000, |index| {
        let soft = index >= 100 && index % 30 < 15;
        (
            if soft { 0.004 } else { 0.25 },
            if index < 60 { 300 } else { 20 },
        )
    });
    assert_eq!(samples_of(&recording, 0.004), 450 * 160);
}

/// The clocks of the device and of the computer drift apart in a long call. That does
/// not make a short gap cut the sound after it.
#[test]
fn a_gap_after_hours_of_drift_removes_no_sound() {
    for fast_ppm in [50, 100, 300] {
        let mut recording = Recording::new();
        // The device sends more samples than the clock allows, for an hour.
        let hour_ms = 3_600_000;
        let count = (hour_ms + hour_ms * fast_ppm / 1_000_000) / 10;
        let at = |index: u64| Duration::from_nanos(hour_ms * 1_000_000 / count * index);
        for index in 0..count {
            recording.packet(at(index), 16_000, 0.25);
            recording.out.clear();
        }
        for index in 0..100_u64 {
            recording.packet(at(count) + ms(60 + index * 10), 16_000, 0.75);
        }
        let kept = recording.out.iter().filter(|s| **s == 0.75);
        assert_eq!(kept.count(), 16_000, "{fast_ppm} ppm");
    }
}
