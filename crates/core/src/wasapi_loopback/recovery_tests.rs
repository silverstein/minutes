use super::*;

fn after(start: Instant, millis: u64) -> Instant {
    start + Duration::from_millis(millis)
}

fn failed() -> OpenError {
    OpenError::Failed("busy".into())
}

/// A recovery whose first stream opened at once and has been stable since.
fn running() -> (Recovery, Instant) {
    let start = Instant::now();
    let mut recovery = Recovery::new(start);
    assert_eq!(recovery.poll(start), Some(Step::Open(1)));
    assert!(recovery.opened(1, start));
    let now = after(start, 60_000);
    assert_eq!(recovery.poll(now), None);
    (recovery, now)
}

#[test]
fn a_device_change_reopens_once_although_the_old_stream_fails_twice() {
    let (mut recovery, now) = running();
    assert!(recovery.stream_failed(1, now));
    assert!(!recovery.stream_failed(1, now), "second error, same stream");
    assert_eq!(recovery.poll(now), Some(Step::Open(2)));
    assert!(!recovery.stream_failed(1, now), "stale error while opening");
    assert!(recovery.opened(2, after(now, 500)));
    assert!(
        !recovery.stream_failed(1, after(now, 501)),
        "stale error later"
    );
    assert_eq!(recovery.poll(after(now, 5_000)), None);
}

#[test]
fn a_change_while_the_new_stream_opens_discards_that_stream() {
    let (mut recovery, now) = running();
    recovery.stream_failed(1, now);
    assert_eq!(recovery.poll(now), Some(Step::Open(2)));
    assert!(recovery.stream_failed(2, after(now, 100)));
    assert!(!recovery.opened(2, after(now, 200)));
    assert_eq!(recovery.poll(after(now, 2_500)), Some(Step::Open(3)));
}

#[test]
fn failed_opens_are_retried_with_growing_delays_and_then_given_up() {
    let (mut recovery, start) = running();
    recovery.stream_failed(1, start);
    let mut opens = Vec::new();
    let mut gave_up = None;
    for millis in (0..60_000).step_by(20) {
        let now = after(start, millis);
        match recovery.poll(now) {
            Some(Step::Open(generation)) => {
                opens.push(millis);
                recovery.open_failed(generation, &failed(), now);
            }
            Some(Step::GiveUp) => {
                gave_up = Some(millis);
                break;
            }
            None => {}
        }
    }
    assert_eq!(opens[0], 0, "the first retry is immediate");
    assert!((5..=20).contains(&opens.len()), "{opens:?}");
    let delays: Vec<u64> = opens.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert!(
        delays.windows(2).all(|pair| pair[1] >= pair[0]),
        "{delays:?}"
    );
    assert!((10_000..=20_000).contains(&gave_up.expect("gives up")));
    assert_eq!(recovery.phase(), Phase::Lost);
    assert_eq!(recovery.poll(after(start, 120_000)), None, "says it once");
}

#[test]
fn an_open_call_that_never_returns_is_given_up() {
    let (mut recovery, start) = running();
    recovery.stream_failed(1, start);
    assert_eq!(recovery.poll(start), Some(Step::Open(2)));
    assert_eq!(recovery.poll(after(start, 5_000)), None);
    assert_eq!(recovery.poll(after(start, 20_000)), Some(Step::GiveUp));
    assert!(!recovery.opened(2, after(start, 21_000)));
    assert!(!recovery.is_current(2));
}

#[test]
fn a_stream_that_opens_and_dies_again_and_again_is_given_up() {
    let (mut recovery, start) = running();
    recovery.stream_failed(1, start);
    let mut gave_up = false;
    let mut opens = 0;
    for millis in (0..60_000).step_by(20) {
        let now = after(start, millis);
        match recovery.poll(now) {
            Some(Step::Open(generation)) => {
                opens += 1;
                recovery.opened(generation, now);
                recovery.stream_failed(generation, now);
            }
            Some(Step::GiveUp) => {
                gave_up = true;
                break;
            }
            None => {}
        }
    }
    assert!(gave_up);
    assert!(opens <= 20, "{opens} opens");
}

#[test]
fn a_stable_stream_clears_earlier_trouble() {
    let (mut recovery, mut now) = running();
    for generation in 1..=20 {
        assert!(recovery.stream_failed(generation, now));
        assert_eq!(recovery.poll(now), Some(Step::Open(generation + 1)));
        recovery.opened(generation + 1, now);
        now = after(now, 3_000);
        assert_eq!(recovery.poll(now), None);
    }
}

#[test]
fn a_missing_output_device_is_waited_for_and_never_counts_as_lost() {
    let (mut recovery, start) = running();
    recovery.stream_failed(1, start);
    let mut opens = 0_u64;
    for second in 0..600 {
        let now = after(start, second * 1_000);
        if let Some(step) = recovery.poll(now) {
            let Step::Open(generation) = step else {
                panic!("gave up after {second} s");
            };
            opens += 1;
            recovery.open_failed(generation, &OpenError::NoOutputDevice, now);
            assert!(matches!(recovery.phase(), Phase::WithoutDevice { .. }));
        }
    }
    // The opener watches for a device. This is for one that hangs.
    assert!((50..=61).contains(&opens), "{opens}");
}

#[test]
fn a_device_that_appears_is_opened_at_once() {
    let (mut recovery, start) = running();
    recovery.stream_failed(1, start);
    assert_eq!(recovery.poll(start), Some(Step::Open(2)));
    recovery.open_failed(2, &OpenError::NoOutputDevice, start);
    let now = after(start, 700);
    recovery.device_appeared(1, now);
    assert_eq!(recovery.poll(now), None, "news from an old attempt");
    recovery.device_appeared(2, now);
    assert_eq!(recovery.poll(now), Some(Step::Open(3)));
}

#[test]
fn a_start_that_keeps_failing_is_reported_sooner_than_a_lost_stream() {
    let start = Instant::now();
    let mut recovery = Recovery::new(start);
    for millis in (0..30_000).step_by(20) {
        let now = after(start, millis);
        match recovery.poll(now) {
            Some(Step::Open(generation)) => {
                recovery.open_failed(generation, &failed(), now);
            }
            Some(Step::GiveUp) => {
                // The microphone queue holds 6.4 s while the caller waits.
                assert!((3_000..=6_000).contains(&millis), "{millis} ms");
                return;
            }
            None => {}
        }
    }
    panic!("never gave up");
}

#[test]
fn a_lost_role_can_start_over_with_a_fresh_budget() {
    let (mut recovery, start) = running();
    recovery.stream_failed(1, start);
    assert_eq!(recovery.poll(start), Some(Step::Open(2)));
    let lost = after(start, 20_000);
    assert_eq!(recovery.poll(lost), Some(Step::GiveUp));
    recovery.start_over(after(lost, 10_000));
    assert_eq!(recovery.poll(after(lost, 9_000)), None);
    assert_eq!(recovery.poll(after(lost, 10_000)), Some(Step::Open(3)));
    assert!(
        !recovery.opened(2, after(lost, 10_001)),
        "still the old one"
    );
    assert!(recovery.opened(3, after(lost, 10_002)));
}

/// Calls `poll` until `end`, and returns the generations to open, with their times.
fn opens_until(recovery: &mut Recovery, start: Instant, end: u64) -> Vec<(u64, u64)> {
    let opens =
        (0..=end)
            .step_by(20)
            .filter_map(|millis| match recovery.poll(after(start, millis)) {
                Some(Step::Open(generation)) => Some((generation, millis)),
                Some(Step::GiveUp) => panic!("gave up at {millis} ms"),
                None => None,
            });
    opens.collect()
}

/// Nothing may stand in for the output when a recording starts.
#[test]
fn a_slow_output_can_start_a_recording() {
    let start = Instant::now();
    let mut recovery = Recovery::new(start);
    assert_eq!(opens_until(&mut recovery, start, 3_800), [(1, 0)]);
    assert!(recovery.opened(1, after(start, 3_800)));
}

#[test]
fn a_slow_output_takes_over_from_the_one_that_stands_in() {
    let (mut recovery, start) = running();
    recovery.stream_failed(1, start);
    let opens = opens_until(&mut recovery, start, 2_500);
    let [(2, 0), (3, _)] = opens[..] else {
        panic!("{opens:?}");
    };
    assert!(recovery.opened(3, after(start, 2_600)));
    assert!(recovery.is_late(2) && !recovery.is_current(2));
    assert!(recovery.opened(2, after(start, 3_800)));
    assert!(recovery.is_current(2) && !recovery.is_current(3));
    assert!(!recovery.stream_failed(3, after(start, 3_900)), "stale");
    assert_eq!(recovery.poll(after(start, 59_000)), None);
    assert!(recovery.stream_failed(2, after(start, 60_000)));
    let next = recovery.poll(after(start, 60_000));
    assert_eq!(next, Some(Step::Open(4)), "no number is used again");
}

#[test]
fn a_slow_output_that_fails_in_the_end_changes_nothing() {
    let (mut recovery, start) = running();
    recovery.stream_failed(1, start);
    opens_until(&mut recovery, start, 2_500);
    assert!(recovery.opened(3, after(start, 2_600)));
    assert!(!recovery.open_failed(2, &failed(), after(start, 3_000)));
    assert!(!recovery.opened(2, after(start, 3_100)));
    assert!(recovery.is_current(3));
}

#[test]
fn an_output_stands_in_soon_for_one_that_hangs() {
    let (mut recovery, start) = running();
    recovery.stream_failed(1, start);
    let stands_in = (0..60_000).step_by(20).find(|millis| {
        let step = recovery.poll(after(start, *millis));
        matches!(step, Some(Step::Open(_))) && recovery.failures() >= PATIENCE
    });
    let waited = stands_in.expect("no stand-in");
    assert!(waited <= 3_000, "{waited} ms");
}
