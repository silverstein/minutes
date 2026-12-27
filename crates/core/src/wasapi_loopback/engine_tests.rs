use super::*;
use crossbeam_channel::{bounded, Receiver};
use std::time::Duration;

const TICK_MS: u64 = 20;

fn default(generation: u64) -> StreamId {
    let role = Role::Default;
    StreamId { role, generation }
}

fn communications(generation: u64) -> StreamId {
    let role = Role::Communications;
    StreamId { role, generation }
}

/// The engine on a fake clock, with a mixer that empties the channel.
struct Session {
    start: Instant,
    now_ms: u64,
    engine: LoopbackEngine,
    chunks: Receiver<AudioChunk>,
    received: Vec<AudioChunk>,
    opens: Vec<StreamId>,
    notices: Vec<Notice>,
    /// Answer each request for a communications device with "same as the default".
    one_device: bool,
}

impl Session {
    fn new(capacity: usize) -> Self {
        let start = Instant::now() + Duration::from_secs(1_000);
        let (sink, chunks) = bounded(capacity);
        Self {
            start,
            now_ms: 0,
            engine: LoopbackEngine::new(start, sink),
            chunks,
            received: Vec::new(),
            opens: Vec::new(),
            notices: Vec::new(),
            one_device: false,
        }
    }

    /// A session whose first stream is open.
    fn running() -> Self {
        let mut session = Self::new(64);
        session.idle(TICK_MS);
        assert_eq!(session.opens, vec![default(1), communications(1)]);
        session.open(default(1), "Speakers");
        session.no_device(communications(1));
        session.one_device = true;
        session
    }

    fn now(&self) -> Instant {
        self.start + Duration::from_millis(self.now_ms)
    }

    fn send(&mut self, event: LoopbackEvent) {
        self.engine.handle(event, self.now());
        self.notices.extend(self.engine.take_notices());
    }

    fn open(&mut self, stream: StreamId, device: &str) {
        self.send(LoopbackEvent::Opened {
            stream,
            device: device.into(),
        });
    }

    fn no_device(&mut self, stream: StreamId) {
        self.send(LoopbackEvent::OpenFailed {
            stream,
            error: OpenError::NoOutputDevice,
        });
    }

    fn refuse(&mut self, stream: StreamId) {
        self.send(LoopbackEvent::OpenFailed {
            stream,
            error: OpenError::Failed("access denied".into()),
        });
    }

    /// The last stream that the engine asked for in this role.
    fn last_open(&self, role: Role) -> StreamId {
        let mut opens = self.opens.iter().rev();
        *opens.find(|stream| stream.role == role).unwrap()
    }

    fn opens_of(&self, role: Role) -> usize {
        self.opens.iter().filter(|open| open.role == role).count()
    }

    fn fail(&mut self, stream: StreamId) {
        self.send(LoopbackEvent::StreamFailed {
            stream,
            reason: "default output changed".into(),
        });
    }

    fn tick(&mut self) {
        let now = self.now();
        for stream in self.engine.tick(now) {
            self.opens.push(stream);
            if self.one_device && stream.role == Role::Communications {
                self.no_device(stream);
            }
        }
        self.notices.extend(self.engine.take_notices());
    }

    fn idle(&mut self, millis: u64) {
        for _ in 0..millis / TICK_MS {
            self.tick();
            self.received.extend(self.chunks.try_iter());
            self.now_ms += TICK_MS;
        }
    }

    fn play(&mut self, stream: StreamId, millis: u64, level: f32) {
        self.play_all(&[(stream, level)], millis);
    }

    fn play_all(&mut self, streams: &[(StreamId, f32)], millis: u64) {
        for _ in 0..millis / TICK_MS {
            for &(stream, level) in streams {
                self.packets(stream, level);
            }
            self.idle(TICK_MS);
        }
    }

    fn packets(&mut self, stream: StreamId, level: f32) {
        for offset in [0, 10] {
            let captured_at = self.now() + Duration::from_millis(offset);
            self.send(LoopbackEvent::Packet {
                stream,
                packet: LoopbackPacket {
                    captured_at,
                    received_at: captured_at + Duration::from_millis(10),
                    sample_rate: 16_000,
                    samples: vec![level; 160],
                },
            });
        }
    }

    /// The level of the recording at a time after the start.
    fn level_at(&self, millis: u64) -> f32 {
        let sample = millis as usize * 16;
        self.received[sample / 1_600].samples[sample % 1_600]
    }

    fn assert_even_chunks(&self) {
        for (index, chunk) in self.received.iter().enumerate() {
            assert_eq!(chunk.index, index as u64);
            assert_eq!(chunk.samples.len(), 1_600);
            assert_eq!(chunk.source, SourceRole::Call);
        }
        let covered_ms = self.received.len() as u64 * 100;
        assert!(
            covered_ms <= self.now_ms && self.now_ms - covered_ms <= 400,
            "{covered_ms} ms of chunks after {} ms",
            self.now_ms
        );
    }
}

#[test]
fn a_device_that_plays_nothing_still_feeds_the_mixer() {
    let mut session = Session::running();
    session.idle(30_000);
    session.assert_even_chunks();
    assert!(session.received.iter().all(|chunk| chunk.rms == 0.0));
    assert!(session.notices.is_empty());
}

#[test]
fn a_device_change_opens_one_new_stream_and_keeps_the_pace() {
    let mut session = Session::running();
    session.play(default(1), 5_000, 0.25);
    session.fail(default(1));
    session.fail(default(1));
    session.idle(700);
    assert_eq!(session.opens_of(Role::Default), 2);
    session.fail(default(1));
    session.open(default(2), "Headphones");
    assert_eq!(session.engine.device().as_deref(), Some("Headphones"));
    session.play(default(1), 100, 0.9);
    session.play(default(2), 5_000, 0.75);
    session.idle(1_000);
    assert_eq!(session.opens_of(Role::Default), 2);
    session.assert_even_chunks();
    let loudest = session.received.iter().map(|chunk| chunk.rms);
    assert!(loudest.fold(0.0, f32::max) < 0.8, "old stream is ignored");
    assert_eq!(
        session.notices,
        vec![
            Notice::Interrupted {
                reason: "default output changed".into()
            },
            Notice::Following {
                device: "Headphones".into()
            }
        ]
    );
}

#[test]
fn a_missing_output_device_is_announced_once_and_followed_when_it_returns() {
    let mut session = Session::running();
    session.fail(default(1));
    for _ in 0..500 {
        session.idle(TICK_MS);
        let last = session.last_open(Role::Default);
        session.no_device(last);
    }
    assert_eq!(session.engine.device(), None);
    session.idle(2_000);
    let last = session.last_open(Role::Default);
    session.open(last, "Speakers");
    session.play(last, 1_000, 0.5);
    session.assert_even_chunks();
    assert_eq!(session.notices.len(), 3, "{:?}", session.notices);
    assert_eq!(session.notices[1], Notice::NoOutputDevice);
    assert!(matches!(session.notices[2], Notice::Following { .. }));
}

#[test]
fn a_mixer_that_stops_reading_loses_chunks_but_not_the_place_of_later_ones() {
    let mut session = Session::new(4);
    session.tick();
    session.open(default(1), "Speakers");
    // The mixer reads nothing for two seconds. The engine must not wait.
    for _ in 0..100 {
        session.tick();
        session.now_ms += TICK_MS;
    }
    session.received.extend(session.chunks.try_iter());
    assert_eq!(session.received.len(), 4);
    session.idle(1_000);
    let last = session.received.last().unwrap().index;
    assert!((24..=29).contains(&last), "last chunk is slot {last}");
    session.engine.finish();
    let notices = session.engine.take_notices();
    assert!(matches!(notices[..], [Notice::ChunksDropped { count }] if count > 10));
}

/// A call app on the headset, while Windows plays everything else on the speakers.
fn with_separate_communications_device() -> Session {
    let mut session = Session::new(64);
    session.idle(TICK_MS);
    session.open(default(1), "Speakers");
    session.open(communications(1), "Headset");
    session
}

#[test]
fn a_call_on_the_communications_device_is_heard_while_the_default_plays_zeros() {
    let mut session = with_separate_communications_device();
    let zeros = (default(1), 0.0);
    session.play_all(&[zeros], 2_000);
    session.play_all(&[zeros, (communications(1), 0.5)], 1_000);
    session.play_all(&[zeros], 1_000);
    session.assert_even_chunks();
    assert_eq!(session.level_at(1_990), 0.0);
    assert_eq!(session.level_at(2_050), 0.5);
    assert_eq!(session.level_at(2_990), 0.5);
    assert_eq!(session.level_at(3_050), 0.0);
    assert_eq!(
        session.engine.device().as_deref(),
        Some("Speakers + Headset")
    );
    assert_eq!(
        session.notices,
        vec![Notice::AlsoFollowing {
            device: "Headset".into()
        }]
    );
}

#[test]
fn both_devices_are_summed_at_the_same_time_without_overflow() {
    let mut session = with_separate_communications_device();
    session.play_all(&[(default(1), 0.25), (communications(1), 0.5)], 1_000);
    session.play_all(&[(default(1), -0.8), (communications(1), -0.7)], 1_000);
    session.idle(500);
    assert_eq!(session.level_at(500), 0.75);
    assert_eq!(session.level_at(1_500), -1.0);
}

#[test]
fn an_idle_device_does_not_hold_back_the_other_one() {
    for plays in [default(1), communications(1)] {
        let mut session = with_separate_communications_device();
        session.play(plays, 30_000, 0.5);
        session.assert_even_chunks();
        let quiet = session.received.iter().filter(|chunk| chunk.rms < 0.49);
        assert!(quiet.count() <= 1, "only the start can be quiet");
    }
}

#[test]
fn a_change_of_the_communications_device_leaves_the_default_stream_alone() {
    let mut session = with_separate_communications_device();
    session.play(default(1), 5_000, 0.25);
    session.fail(communications(1));
    session.idle(TICK_MS);
    session.open(communications(2), "Earbuds");
    session.play_all(&[(default(1), 0.25), (communications(2), 0.5)], 2_000);
    assert_eq!(session.opens_of(Role::Default), 1);
    session.assert_even_chunks();
    assert_eq!(session.level_at(6_000), 0.75);
}

#[test]
fn a_change_of_the_default_leaves_the_communications_stream_alone() {
    let mut session = with_separate_communications_device();
    session.play(communications(1), 5_000, 0.5);
    session.fail(default(1));
    session.play(communications(1), 2_000, 0.5);
    assert_eq!(session.opens_of(Role::Communications), 1);
    session.assert_even_chunks();
    assert_eq!(session.level_at(6_000), 0.5);
}

#[test]
fn a_communications_device_that_cannot_be_captured_is_reported_and_tried_again() {
    let mut session = Session::new(64);
    session.idle(TICK_MS);
    session.open(default(1), "Speakers");
    for _ in 0..6_000 {
        let last = session.last_open(Role::Communications);
        session.refuse(last);
        session.play(default(1), TICK_MS, 0.5);
    }
    assert!(matches!(session.engine.phase(), Phase::Running { .. }));
    session.assert_even_chunks();
    assert_eq!(
        session.notices,
        vec![Notice::CommunicationsLost {
            reason: "access denied".into()
        }]
    );
    // It is tried again, so a later success is possible.
    let tried = session.opens_of(Role::Communications);
    while session.opens_of(Role::Communications) == tried {
        session.idle(TICK_MS);
        assert!(session.now_ms < 150_000, "never tried again");
    }
    let last = session.last_open(Role::Communications);
    session.open(last, "Headset");
    session.play(last, 1_000, 0.5);
    session.assert_even_chunks();
}

#[test]
fn one_device_for_both_roles_adds_no_delay_and_no_notice() {
    let mut session = Session::running();
    for _ in 0..200 {
        session.play(default(1), TICK_MS, 0.5);
    }
    assert!(session.notices.is_empty());
    let covered_ms = session.received.len() as u64 * 100;
    assert!(session.now_ms - covered_ms <= 100 + TICK_MS);
}

#[test]
fn when_both_roles_meet_on_one_device_again_the_delay_goes_away() {
    let mut session = with_separate_communications_device();
    session.play(communications(1), 2_000, 0.5);
    session.one_device = true;
    session.fail(communications(1));
    session.play(default(1), 4_000, 0.25);
    let covered_ms = session.received.len() as u64 * 100;
    assert!(session.now_ms - covered_ms <= 100 + TICK_MS);
    assert_eq!(session.level_at(1_900), 0.5);
    assert_eq!(session.level_at(5_000), 0.25);
    assert_eq!(session.engine.device().as_deref(), Some("Speakers"));
}

#[test]
fn a_communications_device_that_joins_later_is_heard_at_the_right_time() {
    let mut session = Session::running();
    session.play(default(1), 5_000, 0.25);
    session.one_device = false;
    let quiet = session.opens_of(Role::Communications);
    while session.opens_of(Role::Communications) == quiet {
        session.play(default(1), TICK_MS, 0.25);
    }
    let headset = session.last_open(Role::Communications);
    session.open(headset, "Headset");
    session.play(default(1), 1_000, 0.25);
    let call_begins = session.now_ms;
    session.play_all(&[(default(1), 0.25), (headset, 0.5)], 2_000);
    session.idle(500);
    session.assert_even_chunks();
    assert_eq!(session.level_at(call_begins - 20), 0.25);
    assert_eq!(session.level_at(call_begins + 20), 0.75);
}

#[test]
fn a_fast_change_of_device_does_not_shift_the_audio_after_it() {
    let mut session = Session::running();
    session.play(default(1), 1_000, 0.25);
    // One tick is too short to be a gap, but the time has passed all the same.
    session.fail(default(1));
    session.idle(TICK_MS);
    session.open(default(2), "Headphones");
    let resumes = session.now_ms;
    session.play(default(2), 1_000, 0.5);
    session.idle(500);
    assert_eq!(session.level_at(resumes - 5), 0.0);
    assert_eq!(session.level_at(resumes + 5), 0.5);
}

#[test]
fn a_lost_default_is_tried_again_until_it_works() {
    let mut session = Session::running();
    session.fail(default(1));
    while session.now_ms < 120_000 {
        let last = session.last_open(Role::Default);
        session.refuse(last);
        session.idle(TICK_MS);
    }
    let lost = |notice: &&Notice| matches!(notice, Notice::Lost { .. });
    assert_eq!(session.notices.iter().filter(lost).count(), 1, "said once");
    let tried = session.opens_of(Role::Default);
    while session.opens_of(Role::Default) == tried {
        session.idle(TICK_MS);
        assert!(session.now_ms < 150_000, "never tried again");
    }
    let last = session.last_open(Role::Default);
    session.open(last, "Speakers");
    session.play(last, 1_000, 0.5);
    assert!(!session.engine.has_given_up());
    assert!(matches!(
        session.notices.last(),
        Some(Notice::Following { .. })
    ));
    session.assert_even_chunks();
}

#[test]
fn a_device_that_works_again_is_heard_soon_no_matter_how_long_it_failed() {
    let mut session = Session::running();
    let mut last = default(1);
    for failing_ms in [300, 2_900, 15_500, 47_000, 100, 200_000] {
        session.fail(last);
        let works_again = session.now_ms + failing_ms;
        while session.now_ms < works_again {
            last = session.last_open(Role::Default);
            session.refuse(last);
            session.idle(TICK_MS);
        }
        let tried = session.last_open(Role::Default);
        while session.last_open(Role::Default) == tried {
            session.idle(TICK_MS);
        }
        let waited = session.now_ms - works_again;
        assert!(waited <= 1_100, "{waited} ms after {failing_ms} ms");
        last = session.last_open(Role::Default);
        session.open(last, "Headphones");
        session.play(last, 3_000, 0.5);
    }
    session.assert_even_chunks();
}

#[test]
fn a_device_that_stands_in_is_not_said_to_be_the_followed_one() {
    let mut session = Session::running();
    session.fail(default(1));
    session.idle(TICK_MS);
    let stream = session.last_open(Role::Default);
    session.send(LoopbackEvent::StandsIn { stream });
    session.open(stream, "Monitor");
    session.play(stream, 3_000, 0.5);
    session.fail(stream);
    session.idle(TICK_MS);
    let last = session.last_open(Role::Default);
    session.open(last, "Speakers");
    let device = |name: &str| name.to_string();
    assert_eq!(
        session.notices,
        vec![
            Notice::Interrupted {
                reason: "default output changed".into()
            },
            Notice::StandIn {
                device: device("Monitor")
            },
            Notice::Following {
                device: device("Speakers")
            },
        ]
    );
}

#[test]
fn a_slow_output_is_recorded_as_soon_as_it_opens() {
    let mut session = Session::running();
    session.fail(default(1));
    session.idle(2_600);
    let (slow, stand_in) = (default(2), session.last_open(Role::Default));
    assert_ne!(slow, stand_in);
    session.send(LoopbackEvent::StandsIn { stream: stand_in });
    session.open(stand_in, "Monitor");
    session.play(stand_in, 400, 0.5);
    session.open(slow, "Speakers");
    let opened_ms = session.now_ms;
    session.play_all(&[(slow, 0.25), (stand_in, 0.5)], 5_000);
    session.idle(1_000);
    assert_eq!(session.level_at(opened_ms - 200), 0.5);
    assert_eq!(session.level_at(opened_ms + 200), 0.25);
    assert_eq!(session.engine.device().as_deref(), Some("Speakers"));
    assert_eq!(session.last_open(Role::Default), stand_in);
    session.assert_even_chunks();
    let device = "Speakers".into();
    assert_eq!(session.notices.last(), Some(&Notice::Following { device }));
}

/// The late output is no longer the wanted one when that one works already.
#[test]
fn an_output_that_opens_after_the_wanted_one_is_ignored() {
    let mut session = Session::running();
    session.fail(default(1));
    session.idle(2_600);
    let last = session.last_open(Role::Default);
    session.open(last, "Headphones");
    session.open(default(2), "Speakers");
    assert_eq!(session.engine.device().as_deref(), Some("Headphones"));
}

/// The log of the lost parts needs it, because the recording does not have that time.
#[test]
fn sleep_is_told_once_with_its_length() {
    let mut session = Session::running();
    session.play(default(1), 1_000, 0.5);
    session.now_ms += 3_600_000;
    session.idle(2_000);
    let [Notice::Slept { length }] = session.notices[..] else {
        panic!("{:?}", session.notices);
    };
    assert!(length.as_secs().abs_diff(3_600) <= 1, "{length:?}");
}

#[test]
fn only_overruns_that_lost_audio_are_counted() {
    let mut session = Session::running();
    let overrun = |session: &mut Session, stream| {
        session.send(LoopbackEvent::Overrun { stream });
    };
    // Each stream starts with one, and a Bluetooth headset reports one with nearly
    // every packet. No audio is missing.
    for _ in 0..50 {
        overrun(&mut session, default(1));
        session.play(default(1), TICK_MS, 0.5);
    }
    session.engine.finish();
    assert_eq!(session.engine.take_notices(), []);

    for lost_ms in [60, 100, 200] {
        session.now_ms += lost_ms;
        overrun(&mut session, default(1));
        session.play(default(1), 200, 0.5);
    }
    // Neither is a gap that Windows did not report, or a pause in the sound.
    session.now_ms += 100;
    session.play(default(1), 200, 0.5);
    session.idle(2_000);
    overrun(&mut session, default(1));
    session.play(default(1), 200, 0.5);
    session.engine.finish();
    let notices = session.engine.take_notices();
    assert_eq!(notices, [Notice::Overruns { count: 3 }]);
}
