use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

const STEP: Duration = Duration::from_millis(50);

/// What the fake Windows does when a device is opened.
#[derive(Clone, Copy, PartialEq)]
enum Device {
    Works,
    /// RPC_E_CHANGED_MODE.
    Refuses,
    Hangs,
    /// Opens, and then sends nothing.
    Silent,
    /// Opens with some audio, and then reports an error at once.
    Dies,
    /// The first audio comes when `slow_answers` is set.
    Slow,
}

#[derive(Default)]
struct Windows {
    devices: BTreeMap<&'static str, Device>,
    default: &'static str,
    /// The calls that never returned.
    hanging: usize,
    slow_answers: Arc<AtomicBool>,
    /// How long Windows needs to name the default device.
    slow_default: Duration,
    /// Set to false when the device goes away.
    streams: Vec<(&'static str, Arc<AtomicBool>)>,
}

#[derive(Clone, Default)]
struct FakeSource(Arc<Mutex<Windows>>);

struct FakeMicrophone {
    name: &'static str,
    id: cpal::DeviceId,
    alive: Arc<AtomicBool>,
    packets: AtomicU64,
    silent: bool,
}

fn id(name: &str) -> cpal::DeviceId {
    cpal::DeviceId::new(crate::capture::cached_default_host().id(), name)
}

impl Microphone for FakeMicrophone {
    fn has_error(&self) -> bool {
        !self.alive.load(Ordering::Relaxed)
    }

    fn packets(&self) -> u64 {
        self.packets
            .fetch_add(u64::from(!self.silent), Ordering::Relaxed)
    }

    fn id(&self) -> Option<&cpal::DeviceId> {
        Some(&self.id)
    }

    fn name(&self) -> &str {
        self.name
    }
}

impl FakeSource {
    fn windows(&self) -> MutexGuard<'_, Windows> {
        self.0.lock().unwrap()
    }

    fn plug_in(&self, name: &'static str, device: Device) {
        let mut windows = self.windows();
        windows.devices.insert(name, device);
        windows.default = name;
    }

    fn unplug(&self, name: &'static str) {
        let mut windows = self.windows();
        windows.devices.remove(name);
        windows.default = windows.devices.keys().next().copied().unwrap_or_default();
        for (_, alive) in windows.streams.iter().filter(|stream| stream.0 == name) {
            alive.store(false, Ordering::Relaxed);
        }
    }
}

impl MicrophoneSource for FakeSource {
    type Microphone = FakeMicrophone;

    fn preferred(&self) -> Option<cpal::DeviceId> {
        let windows = self.windows();
        std::thread::sleep(windows.slow_default);
        (!windows.default.is_empty()).then(|| id(windows.default))
    }

    fn open(&self, attempt: u32, _origin: Instant) -> Result<FakeMicrophone, CaptureError> {
        let mut windows = self.windows();
        let default = windows.default;
        let others: Vec<_> = windows
            .devices
            .keys()
            .filter(|name| **name != default)
            .collect();
        let other = stand_in(attempt, PATIENCE).map(|index| index % others.len().max(1));
        let name = other.and_then(|index| others.get(index).map(|name| **name));
        let name = name.unwrap_or(default);
        match windows.devices.get(name).copied() {
            None => Err(CaptureError::DeviceNotFound),
            Some(Device::Refuses) => Err(CaptureError::Io(std::io::Error::other(
                "Cannot change thread mode after it is set. (os error -2147417850)",
            ))),
            Some(Device::Hangs) => {
                windows.hanging += 1;
                drop(windows);
                loop {
                    std::thread::park();
                }
            }
            Some(device) => {
                if device == Device::Slow {
                    let answers = Arc::clone(&windows.slow_answers);
                    drop(windows);
                    while !answers.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_micros(100));
                    }
                    windows = self.windows();
                }
                let alive = Arc::new(AtomicBool::new(device != Device::Dies));
                windows.streams.push((name, Arc::clone(&alive)));
                Ok(FakeMicrophone {
                    name,
                    id: id(name),
                    alive,
                    packets: AtomicU64::new(1),
                    silent: device == Device::Silent,
                })
            }
        }
    }
}

/// A recording on a fake clock.
struct Recording {
    windows: FakeSource,
    recovery: MicrophoneRecovery<FakeSource>,
    microphone: Option<FakeMicrophone>,
    /// The first sample of the call side.
    origin: Instant,
    now: Instant,
    /// How many times the silence stop began again.
    came_back: u32,
}

impl Recording {
    fn with(name: &'static str) -> Self {
        let windows = FakeSource::default();
        windows.plug_in(name, Device::Works);
        let now = Instant::now();
        let mut recording = Self {
            recovery: MicrophoneRecovery::new(windows.clone(), now),
            windows,
            microphone: None,
            origin: now,
            now,
            came_back: 0,
        };
        recording.run(1_000);
        assert_eq!(recording.name(), Some(name));
        recording
    }

    fn name(&self) -> Option<&'static str> {
        self.microphone.as_ref().map(|microphone| microphone.name)
    }

    fn step(&mut self) {
        let started = Instant::now();
        self.recovery
            .poll(&mut self.microphone, self.origin, self.now);
        self.came_back += u32::from(self.recovery.has_come_back());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "poll must not wait"
        );
        self.now += STEP;
        // Give an attempt the real time that it needs to end.
        for _ in 0..50 {
            if !self.recovery.opening.is_busy() && !self.recovery.asking.is_busy() {
                break;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    fn run(&mut self, millis: u64) {
        for _ in 0..millis / STEP.as_millis() as u64 {
            self.step();
        }
    }

    /// The time until `name` is recorded, in milliseconds.
    fn time_until(&mut self, name: &str) -> u128 {
        let start = self.now;
        while self.name() != Some(name) {
            self.step();
            let waited = self.now - start;
            assert!(waited < Duration::from_secs(30), "{name} never came");
        }
        (self.now - start).as_millis()
    }
}

#[test]
fn a_headset_that_goes_off_and_on_again_and_again_always_comes_back() {
    let mut recording = Recording::with("Headset");
    // The last ones are shorter than one attempt and one check.
    for off_ms in [24_000, 9_000, 3_000, 700, 60_000, 250, 100, 50] {
        recording.windows.unplug("Headset");
        recording.run(off_ms);
        assert_eq!(recording.name(), None);
        recording.windows.plug_in("Headset", Device::Works);
        let waited = recording.time_until("Headset");
        assert!(waited <= 3_000, "{waited} ms after {off_ms} ms");
    }
}

#[test]
fn the_other_microphone_takes_over_and_the_headset_takes_it_back() {
    let mut recording = Recording::with("Headset");
    recording
        .windows
        .windows()
        .devices
        .insert("Desk", Device::Works);
    for on_ms in [10_000, 400, 0, 5_000] {
        recording.windows.unplug("Headset");
        assert!(recording.time_until("Desk") <= 3_000);
        recording.run(on_ms);
        recording.windows.plug_in("Headset", Device::Works);
        assert!(recording.time_until("Headset") <= 3_000);
        recording.run(on_ms);
    }
}

#[test]
fn a_device_that_refuses_for_a_while_is_opened_when_it_stops() {
    let mut recording = Recording::with("Headset");
    for refuses_ms in [1_000, 33_000, 600_000] {
        recording.windows.unplug("Headset");
        recording.run(500);
        recording.windows.plug_in("Headset", Device::Refuses);
        recording.run(refuses_ms);
        assert_eq!(recording.name(), None);
        recording.windows.plug_in("Headset", Device::Works);
        assert!(recording.time_until("Headset") <= 3_000);
    }
}

#[test]
fn another_microphone_stands_in_for_one_that_always_refuses() {
    let mut recording = Recording::with("Headset");
    recording
        .windows
        .windows()
        .devices
        .insert("Desk", Device::Works);
    recording.windows.unplug("Headset");
    recording.windows.plug_in("Headset", Device::Refuses);
    assert!(recording.time_until("Desk") <= 3_000);
    recording.run(60_000);
    assert_eq!(recording.name(), Some("Desk"), "it is kept while it works");
    recording.windows.plug_in("Headset", Device::Works);
    assert!(recording.time_until("Headset") <= 3_000);
}

#[test]
fn an_attempt_that_hangs_does_not_stop_the_next_one() {
    let mut recording = Recording::with("Headset");
    recording.windows.unplug("Headset");
    recording.windows.plug_in("Headset", Device::Hangs);
    recording.run(1_000);
    recording.windows.plug_in("Headset", Device::Works);
    assert!(recording.time_until("Headset") <= 6_000);
}

#[test]
fn a_microphone_that_sends_nothing_is_replaced() {
    let mut recording = Recording::with("Headset");
    recording
        .windows
        .windows()
        .devices
        .insert("Desk", Device::Works);
    recording.windows.unplug("Headset");
    recording.windows.plug_in("Headset", Device::Silent);
    recording.time_until("Headset");
    recording.windows.plug_in("Desk", Device::Works);
    assert!(recording.time_until("Desk") <= 3_000);

    // It also works when Windows reports no error for a device that is gone.
    recording.windows.unplug("Headset");
    recording.microphone.as_mut().unwrap().silent = true;
    recording.run(2_500);
    assert!(recording.name() == Some("Desk") && !recording.microphone.as_ref().unwrap().silent);
}

fn headset_and_desk(headset: Device) -> Recording {
    let mut recording = Recording::with("Headset");
    let mut windows = recording.windows.windows();
    windows.devices.insert("Desk", Device::Works);
    drop(windows);
    recording.windows.unplug("Headset");
    recording.windows.plug_in("Headset", headset);
    recording.step();
    recording
}

/// An open that works is no success when the microphone then dies or sends nothing.
#[test]
fn a_headset_that_opens_and_fails_does_not_keep_the_desk_microphone_away() {
    for headset in [Device::Dies, Device::Silent] {
        let mut recording = headset_and_desk(headset);
        let mut on_desk = 0;
        for _ in 0..1_200 {
            recording.step();
            on_desk += u32::from(recording.name() == Some("Desk"));
        }
        let opened = recording.windows.windows().streams.len();
        assert!(
            on_desk > 900 && opened < 60,
            "{opened} streams in 60 s, {on_desk} of 1200 steps on the desk microphone"
        );
    }
}

/// The recording stops by itself after a long silence. A new microphone begins that time
/// again, but not one that only opens.
#[test]
fn only_a_microphone_that_works_counts_as_back() {
    let mut recording = Recording::with("Headset");
    recording.run(6_000);
    recording.came_back = 0;
    recording.windows.unplug("Headset");
    recording.windows.plug_in("Headset", Device::Dies);
    recording.run(60_000);
    let opened = recording.windows.windows().streams.len();
    assert!(opened > 5, "{opened} streams");
    assert_eq!(recording.came_back, 0);
    recording.windows.plug_in("Headset", Device::Works);
    recording.time_until("Headset");
    recording.run(30_000);
    assert_eq!(recording.came_back, 1);
}

#[test]
fn another_microphone_stands_in_soon_for_one_that_hangs() {
    let mut recording = headset_and_desk(Device::Hangs);
    let waited = recording.time_until("Desk");
    assert!(waited <= 3_000, "{waited} ms");
}

#[test]
fn a_dead_driver_does_not_collect_threads() {
    let mut recording = Recording::with("Headset");
    recording.windows.unplug("Headset");
    recording.windows.plug_in("Headset", Device::Hangs);
    for _ in 0..2_400 {
        let now = recording.now;
        recording
            .recovery
            .poll(&mut recording.microphone, recording.origin, now);
        recording.now += Duration::from_millis(250);
        std::thread::sleep(Duration::from_micros(200));
    }
    let hanging = recording.windows.windows().hanging;
    assert!(hanging <= 16, "{hanging} threads hang after 10 minutes");
}

#[test]
fn the_recording_does_not_wait_for_the_name_of_the_default_device() {
    let mut recording = Recording::with("Headset");
    recording.windows.windows().slow_default = Duration::from_millis(400);
    let started = Instant::now();
    recording.now += ROUTE_CHECK;
    let now = recording.now;
    recording
        .recovery
        .poll(&mut recording.microphone, recording.origin, now);
    assert!(started.elapsed() < Duration::from_millis(100));
}

#[test]
fn a_late_answer_of_an_old_attempt_is_closed_and_replaces_nothing() {
    struct Closed(u32, Arc<Mutex<Vec<u32>>>);
    impl Drop for Closed {
        fn drop(&mut self) {
            self.1.lock().unwrap().push(self.0);
        }
    }
    let closed = Arc::new(Mutex::new(Vec::new()));
    let answer = Arc::new(AtomicBool::new(false));
    let mut opening = BackgroundOpen::new();
    let open = |failures: u32| {
        let (closed, answer) = (Arc::clone(&closed), Arc::clone(&answer));
        move || {
            while failures == 0 && !answer.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(Closed(failures, closed))
        }
    };
    let mut now = Instant::now();
    assert!(opening.poll(now, Some(RETRY), open).is_none());
    now += HANGS;
    assert!(matches!(opening.poll(now, Some(RETRY), open), Some(Err(_))));
    now += RETRY;
    let second = loop {
        if let Some(result) = opening.poll(now, Some(RETRY), open) {
            break result.unwrap();
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(second.0, 1);
    answer.store(true, Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(5);
    while closed.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the old stream stays open");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(*closed.lock().unwrap(), [0]);
    assert!(opening.poll(now, None, open).is_none());
}

#[test]
fn a_loss_while_a_move_is_under_way_is_recovered() {
    let mut recording = Recording::with("Desk");
    recording.windows.plug_in("Headset", Device::Works);
    // The move is noticed, and the old microphone dies before it ends.
    recording.now += ROUTE_CHECK;
    let now = recording.now;
    recording
        .recovery
        .poll(&mut recording.microphone, recording.origin, now);
    recording.windows.windows().streams[0]
        .1
        .store(false, Ordering::Relaxed);
    assert!(recording.time_until("Headset") <= 1_000);
}

/// Nothing arrives while the computer sleeps, and that is no fault of the microphone.
#[test]
fn a_microphone_with_no_packet_since_before_the_sleep_is_kept() {
    let mut recording = Recording::with("Headset");
    recording.microphone.as_mut().unwrap().silent = true;
    recording.run(100);
    recording.now += Duration::from_secs(3_600);
    recording.step();
    assert_eq!(recording.name(), Some("Headset"));
}

/// The first audio of some headsets comes after four seconds.
#[test]
fn a_slow_headset_is_recorded_with_and_without_another_microphone() {
    for desk in [false, true] {
        let mut recording = headset_and_desk(Device::Slow);
        if !desk {
            recording.windows.windows().devices.remove("Desk");
        }
        recording.run(4_000);
        assert_eq!(recording.name(), desk.then_some("Desk"));
        let answers = Arc::clone(&recording.windows.windows().slow_answers);
        answers.store(true, Ordering::Relaxed);
        let waited = recording.time_until("Headset");
        assert!(waited <= 3_000, "{waited} ms, desk: {desk}");
    }
}

/// A headset that failed again and again gets few attempts. A new one starts afresh.
#[test]
fn a_new_headset_does_not_pay_for_the_faults_of_the_old_one() {
    let mut recording = headset_and_desk(Device::Dies);
    recording.run(60_000);
    recording.windows.plug_in("New headset", Device::Works);
    let waited = recording.time_until("New headset");
    assert!(waited <= 3_000, "{waited} ms");
}

/// A microphone that works for a moment each time is worse than one that works.
#[test]
fn a_headset_that_dies_after_two_seconds_is_not_taken_again_and_again() {
    let mut recording = headset_and_desk(Device::Works);
    let (mut on_desk, mut headset_steps) = (0, 0);
    for _ in 0..2_400 {
        recording.step();
        on_desk += u32::from(recording.name() == Some("Desk"));
        let on_headset = recording.name() == Some("Headset");
        headset_steps = if on_headset { headset_steps + 1 } else { 0 };
        if headset_steps == 40 {
            let microphone = recording.microphone.as_ref().unwrap();
            microphone.alive.store(false, Ordering::Relaxed);
        }
    }
    assert!(
        on_desk > 1_500,
        "{on_desk} of 2400 steps on the desk microphone"
    );
}

#[test]
fn the_lost_part_begins_at_the_last_audio() {
    let mut recording = Recording::with("Headset");
    recording.run(6_000);
    recording.microphone.as_mut().unwrap().silent = true;
    let before = Local::now();
    while recording.recovery.lost_since.is_none() {
        recording.step();
    }
    let late = before - recording.recovery.lost_since.unwrap();
    // The fake clock ran for two seconds, and the real one hardly at all.
    let late = late.num_milliseconds();
    assert!((1_500..=2_100).contains(&late), "{late} ms");
}

/// Audio from before the computer slept has no place in the recording after it.
#[test]
fn a_microphone_that_opened_before_the_sleep_is_opened_again() {
    let mut recording = headset_and_desk(Device::Slow);
    recording.windows.windows().devices.remove("Desk");
    recording.run(500);
    recording.now += Duration::from_secs(3_600);
    recording.origin += Duration::from_secs(3_600);
    let answers = Arc::clone(&recording.windows.windows().slow_answers);
    answers.store(true, Ordering::Relaxed);
    recording.time_until("Headset");
    assert!(recording.windows.windows().streams.len() > 2);
}

/// Nothing at all is recorded while the computer sleeps, so that is no lost part.
#[test]
fn a_lost_part_does_not_hold_the_time_of_sleep() {
    let mut recording = Recording::with("Headset");
    recording.windows.unplug("Headset");
    recording.run(500);
    let hour = chrono::Duration::hours(1);
    recording.recovery.lost_since = recording.recovery.lost_since.map(|since| since - hour);
    recording.recovery.awake_at -= hour;
    let woke = Local::now();
    recording.step();
    assert!(recording.recovery.lost_since.unwrap() >= woke);
    recording.windows.plug_in("Headset", Device::Works);
    recording.time_until("Headset");
    assert_eq!(recording.recovery.lost_since, None);
}

/// It would place its audio by its own pause, which is longer than the one of the call.
#[test]
fn a_microphone_that_survives_the_sleep_joins_again_by_the_clock() {
    let mut recording = Recording::with("Headset");
    recording.now += Duration::from_secs(3_600);
    recording.origin += Duration::from_secs(3_600);
    recording.step();
    assert_eq!(recording.name(), None);
    recording.time_until("Headset");
    assert_eq!(recording.windows.windows().streams.len(), 2);
}

/// A microphone that works is no warning.
#[test]
fn a_microphone_that_is_taken_is_logged_as_information() {
    Recording::with("Headset of the log test");
    let log = std::fs::read_to_string(crate::logging::log_path()).unwrap();
    let mut entries = log
        .lines()
        .filter(|line| line.contains("Headset of the log test"))
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok());
    assert_eq!(entries.next().unwrap()["level"], "info");
}
