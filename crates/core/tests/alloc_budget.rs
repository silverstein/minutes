//! Zero-allocation budget guards for Minutes real-time hot paths.
//!
//! Inspired by Blood's `@budget(max_heap_allocs: 0)` test wrappers: installs a
//! thread-isolated counting `#[global_allocator]` so integration tests can
//! prove that realtime audio callbacks and lock-free partial-lane operations
//! perform strictly zero heap allocations after warmup.

use minutes_core::live_partials::{
    channel, LivePartialEvent, PartialPublishOutcome, SupersessionReason,
};
use minutes_core::test_support::{OverloadBudgetHarness, ResamplerBudgetHarness};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

struct BudgetAllocator;

static COUNTING_ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static REALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static BUDGET_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static IN_MEASURED_SCOPE: Cell<bool> = const { Cell::new(false) };
}

fn should_count_this_thread() -> bool {
    COUNTING_ENABLED.load(Ordering::Relaxed)
        && IN_MEASURED_SCOPE.try_with(Cell::get).unwrap_or(false)
}

unsafe impl GlobalAlloc for BudgetAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if should_count_this_thread() {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if should_count_this_thread() {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if should_count_this_thread() {
            REALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: BudgetAllocator = BudgetAllocator;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AllocReport {
    allocs: usize,
    reallocs: usize,
    bytes: usize,
}

impl AllocReport {
    fn total_ops(self) -> usize {
        self.allocs + self.reallocs
    }
}

fn measure_allocs<T>(f: impl FnOnce() -> T) -> (T, AllocReport) {
    let _guard = BUDGET_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    IN_MEASURED_SCOPE.with(|flag| flag.set(true));
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    REALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    COUNTING_ENABLED.store(true, Ordering::SeqCst);

    let result = f();

    COUNTING_ENABLED.store(false, Ordering::SeqCst);
    IN_MEASURED_SCOPE.with(|flag| flag.set(false));

    let report = AllocReport {
        allocs: ALLOC_COUNT.load(Ordering::SeqCst),
        reallocs: REALLOC_COUNT.load(Ordering::SeqCst),
        bytes: ALLOC_BYTES.load(Ordering::SeqCst),
    };
    (result, report)
}

fn assert_zero_allocs<T>(label: &str, f: impl FnOnce() -> T) -> T {
    let (result, report) = measure_allocs(f);
    assert_eq!(
        report.total_ops(),
        0,
        "zero-allocation budget violated in '{label}': {} allocs, {} reallocs ({} bytes)",
        report.allocs,
        report.reallocs,
        report.bytes
    );
    result
}

#[test]
fn budget_guard_catches_real_heap_allocations() {
    let (_, report) = measure_allocs(|| {
        let v: Vec<u8> = Vec::with_capacity(64);
        std::hint::black_box(v)
    });
    assert!(
        report.allocs >= 1 && report.bytes >= 64,
        "counting allocator must observe real heap allocations, saw {report:?}"
    );
}

#[test]
fn audio_resampler_callback_performs_zero_heap_allocations() {
    let chunk = [0.25_f32; 512];
    for rate in [16_000_u32, 44_100_u32, 48_000_u32] {
        let mut harness = ResamplerBudgetHarness::new(rate);
        let emitted = assert_zero_allocs(&format!("resampler_{rate}hz_steady_state"), || {
            let mut total = 0usize;
            for _ in 0..64 {
                total += harness.process_mono_chunk(&chunk);
            }
            total
        });
        assert!(emitted > 0, "expected resampled output at {rate} Hz");
    }
}

#[test]
fn coreaudio_xrun_overload_callback_performs_zero_heap_allocations() {
    let harness = OverloadBudgetHarness::new();
    assert_zero_allocs("coreaudio_xrun_callback", || {
        for _ in 0..1000 {
            harness.record_xrun();
        }
    });
    assert_eq!(harness.xrun_count(), 1000);
    assert!(!harness.is_fatal());
}

#[test]
fn live_partial_control_and_saturation_paths_perform_zero_heap_allocations() {
    let (mut publisher, mut subscriber) = channel(9, 1);
    let now = Instant::now();

    // Fill the single-slot ring once before entering the steady-state budget region.
    publisher.begin_utterance(now);
    assert_eq!(
        publisher.try_publish_for_snapshot("initial".into(), 10, now),
        PartialPublishOutcome::Published
    );

    // Pre-allocate empty owned strings (capacity 0, no heap buffer) to test the
    // channel's own saturated-ring drop path without caller string allocation.
    let mut dropped_count = 0usize;
    assert_zero_allocs("live_partial_saturated_drop_path", || {
        for i in 0..256_u64 {
            let outcome = publisher.try_publish_for_snapshot(String::new(), i * 10, now);
            if outcome == PartialPublishOutcome::DroppedFull {
                dropped_count += 1;
            }
        }
    });
    assert_eq!(dropped_count, 256);

    // Control watermark publication and consumer freshness checks must never allocate.
    assert_zero_allocs("live_partial_supersede_and_freshness", || {
        publisher.supersede_current(SupersessionReason::Finalized);
        publisher.begin_utterance(now);
        let snapshot = subscriber.freshness_snapshot();
        let _ = snapshot.latest_identity();
        let _ = subscriber.is_identity_current(9, 1, 1);
        let _ = subscriber.latest_identity();
    });

    // Receiving the supersession signal and polling an empty ring must never allocate.
    let event = assert_zero_allocs("live_partial_recv_superseded_and_empty", || {
        let first = subscriber.try_recv();
        let second = subscriber.try_recv();
        (first, second)
    });
    assert!(matches!(
        event.0,
        Some(LivePartialEvent::Superseded(sig))
            if sig.session_epoch == 9 && sig.through_utterance_sequence == 1
    ));
    assert!(event.1.is_none());
}

#[cfg(feature = "streaming")]
#[test]
fn silero_vad_smoothing_performs_zero_heap_allocations() {
    use minutes_core::silero_smoothing::{should_reset_quiet_state, Smoothing, SmoothingParams};

    let mut smoother = Smoothing::new(SmoothingParams::whisper_silero_defaults());
    let mut quiet_windows = 0usize;
    let probs = [
        0.0_f32,
        0.1,
        0.85,
        0.92,
        0.95,
        0.90,
        0.88,
        0.12,
        0.02,
        f32::NAN,
        f32::INFINITY,
        0.0,
    ];

    let speaking_frames = assert_zero_allocs("silero_smoothing_steady_state", || {
        let mut speaking = 0usize;
        for _ in 0..64 {
            for &prob in &probs {
                let decision = smoother.feed(prob);
                if decision.speaking {
                    speaking += 1;
                }
                let _ = should_reset_quiet_state(smoother.is_triggered(), &mut quiet_windows);
            }
        }
        speaking
    });
    assert!(
        speaking_frames > 0,
        "expected validated speech frames during smoothing budget check"
    );
}

#[test]
fn silence_detectors_perform_zero_heap_allocations() {
    use minutes_core::mic_silence::{MicLevelSample, MicSilenceDetector};
    use minutes_core::remote_silence::{LevelSample, RemoteSilenceDetector};
    use std::time::Duration;

    let start = Instant::now();
    let mut remote = RemoteSilenceDetector::default();
    let mut mic = MicSilenceDetector::default();

    assert_zero_allocs("remote_and_mic_silence_detectors_steady_state", || {
        for tick in 0..1000_u64 {
            let now = start + Duration::from_millis(tick * 100);
            let _ = remote.observe(
                now,
                Some(LevelSample {
                    mic_level: if tick % 10 < 6 { 35 } else { 0 },
                    system_level: if tick > 700 { 30 } else { 0 },
                }),
            );
            let _ = mic.observe(
                now,
                MicLevelSample {
                    mic_level: if tick > 600 { 25 } else { 0 },
                    mic_muted: false,
                    remote_audio_active: tick > 700,
                },
            );
        }
    });
    assert!(!remote.is_alerting());
    assert!(!mic.is_alerting());
}
