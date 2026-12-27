//! A whole Windows call on a fake clock.
//!
//! Real parts: the loopback engine, the way of the microphone's audio, the mixer slots
//! and the WAV writers. Only the devices and the time are made up. Both sides hear the
//! same bursts, so a burst must begin at the same sample in both stems.

use super::*;
use crate::resample::BandLimitedResampler;
use crate::streaming::ClockedInput;
use crate::wasapi_loopback::{LoopbackEngine, LoopbackEvent, LoopbackPacket, Role, StreamId};
use std::collections::VecDeque;
use std::time::Duration;

const PACKET_MS: u64 = 10;
const LOOP_MS: u64 = 50;
/// A burst of 300 ms begins 2 s into each period.
const PERIOD_MS: u64 = 5_000;
const BURST_MS: u64 = 2_000;

fn level(at_ms: u64) -> f32 {
    let into = at_ms % PERIOD_MS;
    if (BURST_MS..BURST_MS + 300).contains(&into) {
        0.5
    } else {
        0.003
    }
}

struct FakeMicrophone {
    input: ClockedInput,
    receiver: Receiver<AudioChunk>,
    resampler: BandLimitedResampler,
    rate: u32,
    /// The audio that arrives in this time comes in one burst after it.
    stall: std::ops::Range<u64>,
    /// The stalled audio never arrives.
    stall_loses: bool,
    /// Nothing is captured before this time.
    awake_ms: u64,
    held: Vec<f32>,
    out_of_step: bool,
}

impl FakeMicrophone {
    fn new(rate: u32) -> Self {
        let (tx, receiver) = crossbeam_channel::bounded(64);
        Self {
            input: ClockedInput::new(tx),
            receiver,
            resampler: BandLimitedResampler::new(rate),
            rate,
            stall: 0..0,
            stall_loses: false,
            awake_ms: 0,
            held: Vec::new(),
            out_of_step: false,
        }
    }

    /// The packet with the audio of the last 10 ms arrives. As in
    /// `AudioStream::start_on_clock`.
    fn packet(&mut self, now_ms: u64, now: Instant) {
        if now_ms < self.awake_ms {
            return;
        }
        let level = level(now_ms - PACKET_MS);
        let samples = vec![level; self.rate as usize * PACKET_MS as usize / 1_000];
        if self.stall.contains(&now_ms) {
            if !self.stall_loses {
                self.held.extend(samples);
            }
            return;
        }
        let mut samples_now = std::mem::take(&mut self.held);
        samples_now.extend(samples);
        let Self {
            input,
            resampler,
            out_of_step,
            ..
        } = self;
        let mut write = |resampled: &[f32]| *out_of_step |= !input.push(resampled, now);
        resampler.process(samples_now.into_iter(), &mut [0.0; 1024], &mut write);
    }
}

struct Call {
    start: Instant,
    now_ms: u64,
    /// The time that the files do not have.
    skipped_ms: u64,
    restarts: u32,
    shared_clock: SharedClock,
    slots: DualSourceSlots,
    stats: DualSlotStats,
    writers: Option<DualCaptureWriters>,
    dir: tempfile::TempDir,
    engine: LoopbackEngine,
    system_rx: Receiver<AudioChunk>,
    stream: Option<StreamId>,
    /// A Bluetooth output sends no packets while nothing plays.
    idle_output: bool,
    /// The packets of this time arrive so many ms late.
    late_output: (std::ops::Range<u64>, u64),
    /// Packets on their way: when they arrive, and when they were captured.
    in_flight: VecDeque<(u64, u64)>,
    microphone: FakeMicrophone,
    /// Where the bursts that both sides can hear are in the files.
    bursts: Vec<usize>,
    heard_since_ms: Option<u64>,
}

impl Call {
    fn start() -> Self {
        let start = Instant::now();
        let (sink, system_rx) = crossbeam_channel::bounded(DUAL_SYSTEM_QUEUE_CAPACITY);
        let dir = tempfile::tempdir().unwrap();
        let writers = DualCaptureWriters::new(&dir.path().join("call.wav")).unwrap();
        let mut call = Self {
            start,
            now_ms: 0,
            skipped_ms: 0,
            restarts: 0,
            shared_clock: SharedClock::default(),
            slots: DualSourceSlots::default(),
            stats: DualSlotStats::default(),
            writers: Some(writers),
            dir,
            engine: LoopbackEngine::new(start, sink.clone()),
            system_rx,
            stream: None,
            idle_output: false,
            late_output: (0..0, 0),
            in_flight: VecDeque::new(),
            microphone: FakeMicrophone::new(48_000),
            bursts: Vec::new(),
            heard_since_ms: None,
        };
        call.connect(48_000, sink);
        call
    }

    /// As `start_on_clock`: the microphone starts, and its first sample is the first
    /// one of the call side.
    fn connect(&mut self, rate: u32, sink: Sender<AudioChunk>) {
        self.microphone = FakeMicrophone::new(rate);
        let origin = loop {
            self.now_ms += PACKET_MS;
            self.microphone.packet(self.now_ms, self.at(self.now_ms));
            if let Some(origin) = self.microphone.input.first_sample {
                break origin;
            }
        };
        self.engine = LoopbackEngine::new(origin, sink);
        self.stream = None;
        self.in_flight.clear();
        self.heard_since_ms = None;
        self.shared_clock = SharedClock::default();
        self.skipped_ms = (origin - self.start).as_millis() as u64 - self.slots.slot_base * 100;
    }

    /// Both sides are gone for a time, and then they start again.
    fn restart(&mut self, away_ms: u64, rate: u32) {
        self.microphone.input.finish(self.at(self.now_ms));
        self.drain();
        let (_, no_audio) = crossbeam_channel::bounded(1);
        let retired = std::mem::replace(&mut self.system_rx, no_audio);
        let never = crossbeam_channel::never();
        let (sink, system_rx) = self.slots.begin_next_generation(never, retired, || false);
        self.system_rx = system_rx;
        self.restarts += 1;
        self.now_ms += away_ms;
        self.connect(rate, sink);
    }

    fn at(&self, ms: u64) -> Instant {
        self.start + Duration::from_millis(ms)
    }

    fn change_output(&mut self) {
        let stream = self.stream.take().unwrap();
        let reason = "gone".into();
        let event = LoopbackEvent::StreamFailed { stream, reason };
        self.engine.handle(event, self.at(self.now_ms));
    }

    fn drain(&mut self) {
        for chunk in self.microphone.receiver.try_iter() {
            self.slots.queue_voice(chunk, false);
        }
        for chunk in self.system_rx.try_iter() {
            self.slots.queue_system(chunk);
        }
    }

    fn step(&mut self) {
        self.now_ms += PACKET_MS;
        let (now_ms, now) = (self.now_ms, self.at(self.now_ms));
        self.microphone.packet(now_ms, now);
        for stream in self.engine.tick(now) {
            let event = if stream.role == Role::Default {
                self.stream = Some(stream);
                let device = "Speakers".into();
                LoopbackEvent::Opened { stream, device }
            } else {
                let error = crate::wasapi_loopback::OpenError::NoOutputDevice;
                LoopbackEvent::OpenFailed { stream, error }
            };
            self.engine.handle(event, now);
        }
        self.play(now_ms - PACKET_MS);
        if now_ms % LOOP_MS == 0 {
            self.drain();
            let safe = self.slots.safe_slot();
            let writers = self.writers.as_mut().unwrap();
            self.slots
                .flush_through(safe, writers, &None, &mut self.stats)
                .unwrap();
            let origin = Some(self.engine.origin());
            let packets = self.microphone.input.packets;
            if self.shared_clock.is_broken(origin, packets, now) || self.microphone.out_of_step {
                self.restart(300, 16_000);
            }
        }
        self.note_burst();
    }

    /// The output plays the audio of 10 ms, and all packets that are due arrive.
    fn play(&mut self, captured_ms: u64) {
        let Some(stream) = self.stream else {
            return self.in_flight.clear();
        };
        if level(captured_ms) > 0.1 || !self.idle_output {
            let (spell, late_ms) = &self.late_output;
            let late_ms = if spell.contains(&captured_ms) {
                *late_ms
            } else {
                0
            };
            let last = self.in_flight.back().map_or(0, |(arrives, _)| *arrives);
            let arrives = last.max(self.now_ms + late_ms);
            self.in_flight.push_back((arrives, captured_ms));
        }
        let now = self.at(self.now_ms);
        while let Some(&(_, captured_ms)) = self.in_flight.front().filter(|p| p.0 <= self.now_ms) {
            self.in_flight.pop_front();
            let packet = LoopbackPacket {
                captured_at: self.at(captured_ms),
                received_at: now,
                sample_rate: 16_000,
                samples: vec![level(captured_ms); 160],
            };
            self.engine
                .handle(LoopbackEvent::Packet { stream, packet }, now);
        }
    }

    fn note_burst(&mut self) {
        let microphone = &self.microphone;
        let lost = microphone.stall_loses && microphone.stall.contains(&self.now_ms);
        if lost || microphone.awake_ms > self.now_ms || self.stream.is_none() {
            self.heard_since_ms = None;
            return;
        }
        let since = *self.heard_since_ms.get_or_insert(self.now_ms);
        let into = self.now_ms % PERIOD_MS;
        if into == BURST_MS + 1_000 && self.now_ms - since >= 2_000 {
            let place = self.now_ms - 1_000 - self.skipped_ms;
            self.bursts.push(place as usize);
        }
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms / PACKET_MS {
            self.step();
        }
    }

    /// Stops, and returns the largest distances in ms: between the two stems, and of
    /// either stem from the clock.
    fn stop(mut self, bursts: usize) -> [i64; 2] {
        self.microphone.input.finish(self.at(self.now_ms));
        self.drain();
        let mut writers = self.writers.take().unwrap();
        let last = self.slots.last_slot();
        self.slots
            .flush_through(last, &mut writers, &None, &mut self.stats)
            .unwrap();
        writers.finalize().unwrap();
        let paths = stem_paths_for(&self.dir.path().join("call.wav")).unwrap();
        let stems = [paths.voice, paths.system].map(|path| {
            let samples = hound::WavReader::open(path).unwrap().into_samples::<i16>();
            samples.map(Result::unwrap).collect::<Vec<i16>>()
        });
        assert_eq!(stems[0].len(), stems[1].len(), "the stems have one length");
        let length = stems[0].len() as i64 / 16;
        let expected = (self.now_ms - self.skipped_ms) as i64;
        assert!((expected - length).abs() <= 500, "{length} for {expected}");

        assert!(self.bursts.len() >= bursts, "{:?}", self.bursts);
        let mut worst = [0, 0];
        for &expected in &self.bursts {
            let [voice, system] = [&stems[0], &stems[1]].map(|stem| {
                let from = (expected - 1_500) * 16;
                let found = stem[from..]
                    .iter()
                    .take(4_000 * 16)
                    .position(|s| *s > 9_000);
                let found = found.unwrap_or_else(|| panic!("no burst at {expected} ms"));
                (from + found) as i64 / 16 - expected as i64
            });
            worst[0] = worst[0].max((voice - system).abs());
            worst[1] = worst[1].max(voice.abs()).max(system.abs());
        }
        worst
    }
}

fn assert_in_step(call: Call, bursts: usize) {
    let [apart, off] = call.stop(bursts);
    assert!(apart <= 30 && off <= 40, "apart {apart} ms, off {off} ms");
}

/// Every time at which both sides can start again, within the 100 ms of a chunk.
#[test]
fn both_sides_start_again_in_step() {
    for (late_ms, rate) in (0..100)
        .step_by(10)
        .zip([16_000, 44_100, 48_000].iter().cycle())
    {
        let mut call = Call::start();
        call.run(8_340);
        call.restart(700 + late_ms, *rate);
        call.run(12_000);
        call.restart(3_000 + late_ms, 48_000);
        call.run(12_000);
        assert_in_step(call, 5);
    }
}

/// The microphone and the call side do not wake up at the same moment.
#[test]
fn both_sides_are_in_step_after_a_sleep() {
    for wakes_ms in [0, 200, 500, 1_000, 1_500] {
        let mut call = Call::start();
        call.run(11_000);
        call.now_ms += 3_600_000;
        call.microphone.awake_ms = call.now_ms + wakes_ms;
        call.run(20_000);
        assert_eq!(call.restarts, 1);
        assert_in_step(call, 5);
    }
}

#[test]
fn a_microphone_that_goes_silent_with_no_error_is_replaced() {
    let mut call = Call::start();
    call.run(11_000);
    call.microphone.awake_ms = u64::MAX;
    call.run(20_000);
    assert_eq!(call.restarts, 1);
    assert_in_step(call, 5);
}

/// Audio that is only late is written once, and lost audio becomes silence.
#[test]
fn a_microphone_that_stalls_during_a_call_stays_in_step() {
    for (stall_ms, loses) in [(260, false), (420, false), (1_900, false), (1_900, true)] {
        let mut call = Call::start();
        for _ in 0..4 {
            call.run(7_000);
            let now_ms = call.now_ms;
            let microphone = &mut call.microphone;
            microphone.stall = now_ms..now_ms + stall_ms;
            microphone.stall_loses = loses;
        }
        call.run(12_000);
        assert_in_step(call, 6);
    }
}

/// The audio of the stall arrives, and then the recording stops at once.
#[test]
fn a_stop_after_a_stall_keeps_what_was_said() {
    for stop_after_ms in [10, 100, 200, 300] {
        let mut call = Call::start();
        call.run(11_490);
        // The burst that begins at 12 s is in the audio that comes late.
        call.microphone.stall = 11_600..13_500;
        call.run(13_500 - call.now_ms + stop_after_ms);
        let place = 12_000 - call.skipped_ms;
        call.bursts.push(place as usize);
        assert_in_step(call, 3);
    }
}

/// A Bluetooth output sends nothing while nobody speaks, and then it is replaced.
#[test]
fn an_output_that_pauses_and_changes_stays_in_step() {
    let mut call = Call::start();
    call.idle_output = true;
    call.run(26_000);
    call.change_output();
    call.run(15_000);
    assert_in_step(call, 7);
}

/// A Bluetooth output that wakes up can be late for a moment. It is on time after that.
#[test]
fn an_output_whose_late_spell_ends_stays_in_step() {
    for late_ms in [205, 230, 250, 270] {
        let mut call = Call::start();
        call.run(9_000);
        call.late_output = (call.now_ms..call.now_ms + 250, late_ms);
        call.run(30_000);
        assert_in_step(call, 7);
    }
}
