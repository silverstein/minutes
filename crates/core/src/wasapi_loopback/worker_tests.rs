use super::*;
use crate::streaming::AudioChunk;
use crossbeam_channel::{bounded, unbounded, Receiver};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(8);

/// What the fake Windows does with each request to open a stream.
#[derive(Clone)]
enum Answer {
    Device(&'static str),
    NoDevice,
    Error,
    Hang,
    /// Opens after this time.
    Slow(&'static str, Duration),
    /// Another device than the one to follow.
    StandIn(&'static str),
    /// RPC_E_CHANGED_MODE on the thread that got this answer first, always.
    BadThread(&'static str),
}

struct FakeSource {
    answers: Vec<Answer>,
    opened: Sender<(StreamId, Sender<LoopbackEvent>)>,
    closed: Sender<StreamId>,
    bad_thread: Arc<OnceLock<ThreadId>>,
    attempts: Arc<AtomicUsize>,
    /// Another device is there now.
    appeared: Arc<AtomicBool>,
}

/// Reports its name when it is dropped.
struct FakeStream {
    stream: StreamId,
    closed: Sender<StreamId>,
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        let _ = self.closed.send(self.stream);
    }
}

impl LoopbackSource for FakeSource {
    type Stream = FakeStream;

    fn open(
        &mut self,
        stream: StreamId,
        _failures: u32,
        events: Sender<LoopbackEvent>,
    ) -> Result<(FakeStream, String), OpenError> {
        let index = (stream.generation as usize - 1).min(self.answers.len() - 1);
        let here = std::thread::current().id();
        self.attempts.fetch_add(1, Ordering::Relaxed);
        let answer = self.answers[index].clone();
        match answer {
            Answer::Slow(_, time) => std::thread::sleep(time),
            Answer::StandIn(_) => events.send(LoopbackEvent::StandsIn { stream }).unwrap(),
            _ => {}
        }
        match answer {
            Answer::BadThread(_) if *self.bad_thread.get_or_init(|| here) == here => {
                let reason = "Cannot change thread mode after it is set.";
                Err(OpenError::Failed(reason.into()))
            }
            Answer::Device(name)
            | Answer::BadThread(name)
            | Answer::Slow(name, _)
            | Answer::StandIn(name) => {
                self.opened.send((stream, events)).unwrap();
                let closed = self.closed.clone();
                Ok((FakeStream { stream, closed }, name.into()))
            }
            Answer::NoDevice => Err(OpenError::NoOutputDevice),
            Answer::Error => Err(OpenError::Failed("refused".into())),
            Answer::Hang => loop {
                std::thread::sleep(PATIENCE);
            },
        }
    }

    fn followed(&mut self) -> Option<String> {
        let appeared = self.appeared.load(Ordering::Relaxed);
        appeared.then(|| "New device".into())
    }

    fn is_current(&mut self, _stream: &mut FakeStream) -> bool {
        true
    }
}

struct Fixture {
    origin: Instant,
    capture: Result<LoopbackCapture, OpenError>,
    chunks: Receiver<AudioChunk>,
    opened: Receiver<(StreamId, Sender<LoopbackEvent>)>,
    closed: Receiver<StreamId>,
    notices: Arc<Mutex<Vec<Notice>>>,
    /// To open a device of either role.
    attempts: Arc<AtomicUsize>,
    appeared: Arc<AtomicBool>,
}

fn start(answers: Vec<Answer>, missing: MissingDevice) -> Fixture {
    start_both(answers, vec![Answer::NoDevice], missing)
}

fn start_both(
    answers: Vec<Answer>,
    communications: Vec<Answer>,
    missing: MissingDevice,
) -> Fixture {
    let (sink, chunks) = bounded(64);
    let (opened_tx, opened) = unbounded();
    let (closed_tx, closed) = unbounded();
    let notices = Arc::new(Mutex::new(Vec::new()));
    let heard = Arc::clone(&notices);
    let bad_thread = Arc::default();
    let attempts = Arc::new(AtomicUsize::new(0));
    let appeared = Arc::new(AtomicBool::new(false));
    let (count, there) = (Arc::clone(&attempts), Arc::clone(&appeared));
    let source = move |role| FakeSource {
        answers: match role {
            Role::Default => answers.clone(),
            Role::Communications => communications.clone(),
        },
        opened: opened_tx.clone(),
        closed: closed_tx.clone(),
        bad_thread: Arc::clone(&bad_thread),
        attempts: Arc::clone(&count),
        appeared: Arc::clone(&there),
    };
    let origin = Instant::now();
    let capture = LoopbackCapture::start(source, sink, origin, missing, move |notice| {
        heard.lock().unwrap().push(notice.clone());
    });
    Fixture {
        origin,
        capture,
        chunks,
        opened,
        closed,
        notices,
        attempts,
        appeared,
    }
}

/// The first stream that opened reports `errors` errors.
fn fail_the_first_stream(opened: &Receiver<(StreamId, Sender<LoopbackEvent>)>, errors: usize) {
    let (stream, events) = opened.recv_timeout(PATIENCE).unwrap();
    for _ in 0..errors {
        let reason = "changed".into();
        events
            .send(LoopbackEvent::StreamFailed { stream, reason })
            .unwrap();
    }
}

fn default(generation: u64) -> StreamId {
    let role = Role::Default;
    StreamId { role, generation }
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_idle_device_gives_silent_chunks_until_the_capture_is_dropped() {
    let fixture = start(vec![Answer::Device("Speakers")], MissingDevice::Refuse);
    let capture = fixture.capture.unwrap();
    assert_eq!(capture.device().as_deref(), Some("Speakers"));
    for index in 0..3 {
        let chunk = fixture.chunks.recv_timeout(PATIENCE).unwrap();
        assert_eq!((chunk.index, chunk.rms), (index, 0.0));
    }
    assert_eq!(capture.origin(), fixture.origin);
    assert!(!capture.is_lost());
    drop(capture);
    assert_eq!(fixture.closed.recv_timeout(PATIENCE), Ok(default(1)));
    // The mixer drains the retired channel. Nothing may arrive after that.
    while fixture.chunks.try_recv().is_ok() {}
    assert!(fixture.chunks.recv_timeout(PATIENCE).is_err());
}

#[test]
fn a_failed_stream_is_replaced_and_the_device_name_follows() {
    let answers = vec![Answer::Device("Speakers"), Answer::Device("Headphones")];
    let fixture = start(answers, MissingDevice::Refuse);
    let capture = fixture.capture.unwrap();
    fail_the_first_stream(&fixture.opened, 2);
    wait_until("the new device", || {
        capture.device().as_deref() == Some("Headphones")
    });
    assert_eq!(fixture.closed.recv_timeout(PATIENCE), Ok(default(1)));
    assert_eq!(fixture.opened.recv_timeout(PATIENCE).unwrap().0, default(2));
    std::thread::sleep(Duration::from_millis(200));
    assert!(fixture.opened.is_empty(), "one change, one new stream");
    assert_eq!(fixture.notices.lock().unwrap().len(), 2);
    assert!(!capture.is_lost());
}

#[test]
fn an_error_that_belongs_to_one_thread_does_not_last() {
    let answers = vec![Answer::Device("Speakers"), Answer::BadThread("Headphones")];
    let fixture = start(answers, MissingDevice::Refuse);
    let capture = fixture.capture.unwrap();
    fail_the_first_stream(&fixture.opened, 1);
    wait_until("the new device", || {
        capture.device().as_deref() == Some("Headphones")
    });
}

#[test]
fn an_open_call_that_hangs_does_not_stop_the_next_one() {
    let answers = vec![
        Answer::Device("Speakers"),
        Answer::Hang,
        Answer::Device("Headphones"),
    ];
    let fixture = start(answers, MissingDevice::Refuse);
    let capture = fixture.capture.unwrap();
    fail_the_first_stream(&fixture.opened, 1);
    wait_until("the new device", || {
        capture.device().as_deref() == Some("Headphones")
    });
}

#[test]
fn a_slow_device_takes_over_from_the_one_that_stands_in() {
    let answers = vec![
        Answer::Device("Speakers"),
        Answer::Slow("Headphones", Duration::from_millis(3_500)),
        Answer::StandIn("Monitor"),
    ];
    let fixture = start(answers, MissingDevice::Refuse);
    let capture = fixture.capture.unwrap();
    fail_the_first_stream(&fixture.opened, 1);
    for device in ["Monitor", "Headphones"] {
        wait_until(device, || capture.device().as_deref() == Some(device));
    }
    assert_eq!(fixture.closed.recv_timeout(PATIENCE), Ok(default(1)));
    assert_eq!(fixture.closed.recv_timeout(PATIENCE), Ok(default(3)));
    std::thread::sleep(Duration::from_millis(500));
    assert!(fixture.closed.is_empty(), "the slow one stays open");
    assert_eq!(capture.device().as_deref(), Some("Headphones"));
}

#[test]
fn a_slow_device_that_nobody_wants_any_more_is_closed() {
    let answers = vec![
        Answer::Device("Speakers"),
        Answer::Slow("Headphones", Duration::from_millis(3_000)),
        Answer::Device("Speakers"),
    ];
    let fixture = start(answers, MissingDevice::Refuse);
    let _capture = fixture.capture.unwrap();
    fail_the_first_stream(&fixture.opened, 1);
    for generation in [1, 2] {
        let closed = fixture.closed.recv_timeout(PATIENCE);
        assert_eq!(closed, Ok(default(generation)));
    }
}

#[test]
fn stopping_does_not_wait_for_an_open_call_that_hangs() {
    let answers = vec![Answer::Device("Speakers"), Answer::Hang];
    let fixture = start(answers, MissingDevice::Refuse);
    let capture = fixture.capture.unwrap();
    fail_the_first_stream(&fixture.opened, 1);
    // Silence keeps flowing while Windows does not answer.
    wait_until("ten chunks", || fixture.chunks.len() >= 10);
    let stopping = Instant::now();
    drop(capture);
    assert!(stopping.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_start_with_no_output_device_fails_unless_the_caller_can_wait() {
    let refused = start(vec![Answer::NoDevice], MissingDevice::Refuse);
    assert_eq!(refused.capture.err(), Some(OpenError::NoOutputDevice));

    let waiting = start(vec![Answer::NoDevice], MissingDevice::WaitForOne);
    let capture = waiting.capture.unwrap();
    assert_eq!(capture.device(), None);
    waiting.chunks.recv_timeout(PATIENCE).unwrap();
    assert!(!capture.is_lost());
    assert_eq!(*waiting.notices.lock().unwrap(), [Notice::NoOutputDevice]);
}

#[test]
fn a_start_that_keeps_failing_returns_the_reason() {
    let started = Instant::now();
    let fixture = start(vec![Answer::Error], MissingDevice::Refuse);
    assert_eq!(
        fixture.capture.err(),
        Some(OpenError::Failed("refused".into()))
    );
    assert!(started.elapsed() < Duration::from_secs(8));
}

#[test]
fn a_communications_device_that_hangs_does_not_delay_the_default() {
    let answers = vec![Answer::Device("Speakers"), Answer::Device("Headphones")];
    let fixture = start_both(answers, vec![Answer::Hang], MissingDevice::Refuse);
    let capture = fixture.capture.unwrap();
    fail_the_first_stream(&fixture.opened, 1);
    wait_until("the new default", || {
        capture.device().as_deref() == Some("Headphones")
    });
    wait_until("ten chunks", || fixture.chunks.len() >= 10);
    assert!(!capture.is_lost());
}

#[test]
fn a_second_device_for_calls_is_opened_beside_the_default() {
    let answers = vec![Answer::Device("Speakers")];
    let communications = vec![Answer::Device("Headset")];
    let fixture = start_both(answers, communications, MissingDevice::Refuse);
    let capture = fixture.capture.unwrap();
    wait_until("both devices", || {
        capture.device().as_deref() == Some("Speakers + Headset")
    });
    fixture.chunks.recv_timeout(PATIENCE).unwrap();
}

#[test]
fn a_restart_during_a_recording_never_waits_and_never_ends_it() {
    for answer in [Answer::Error, Answer::Hang, Answer::NoDevice] {
        let started = Instant::now();
        let fixture = start(vec![answer], MissingDevice::WaitForOne);
        let capture = fixture.capture.unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        wait_until("silence", || fixture.chunks.len() >= 5);
        assert!(!capture.is_lost());
    }
}

/// Most computers have no device of their own for calls, in the whole recording.
#[test]
fn a_device_that_is_not_there_is_not_opened_again_and_again() {
    let answers = vec![Answer::Device("Speakers")];
    let communications = vec![Answer::NoDevice, Answer::Device("Headset")];
    let fixture = start_both(answers, communications, MissingDevice::Refuse);
    let capture = fixture.capture.unwrap();
    std::thread::sleep(Duration::from_millis(1_800));
    assert_eq!(fixture.attempts.load(Ordering::Relaxed), 2, "one per role");
    fixture.appeared.store(true, Ordering::Relaxed);
    let appeared = Instant::now();
    wait_until("the new device", || {
        capture.device().as_deref() == Some("Speakers + Headset")
    });
    assert!(appeared.elapsed() < Duration::from_secs(1));
}

struct Follows(&'static str);

impl LoopbackSource for Follows {
    type Stream = ();

    fn open(
        &mut self,
        _: StreamId,
        _: u32,
        _: Sender<LoopbackEvent>,
    ) -> Result<((), String), OpenError> {
        Err(OpenError::NoOutputDevice)
    }

    fn followed(&mut self) -> Option<String> {
        Some(self.0.into())
    }

    fn is_current(&mut self, _: &mut ()) -> bool {
        true
    }
}

/// All threads hang in a dead device, and then the user takes another one.
#[test]
fn another_device_does_not_wait_for_the_threads_that_hang() {
    let mut role = RoleOpener::new();
    let mut now = Instant::now();
    let mut hanging = Vec::new();
    while let Some(permit) = role.limit.permit(now) {
        hanging.push(permit);
    }
    for (followed, allowed) in [("Old", false), ("Old", false), ("New", true)] {
        now += DEVICE_QUESTION;
        for _ in 0..200 {
            role.look_for_a_new_device(now, || Follows(followed));
            std::thread::sleep(Duration::from_millis(1));
        }
        let permit = role.limit.permit(now);
        assert_eq!(permit.is_some(), allowed, "{followed}");
    }
}
