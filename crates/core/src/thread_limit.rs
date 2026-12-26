//! Limits the threads for calls that can hang inside the operating system.
//!
//! To open an audio device can take seconds with a Bluetooth headset, and with a broken
//! driver it never ends. So each attempt runs on a thread of its own, and the next one
//! does not wait for it. A thread that hangs cannot be stopped, so their number has a
//! limit.

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many threads may run at once for one purpose. With all of them hanging, one
/// more may start now and then, because the device can work again. The pause before
/// that doubles each time.
pub(crate) struct ThreadLimit {
    /// Each thread has a copy, so this counts them.
    threads: Arc<()>,
    started: Option<Instant>,
    pause: Duration,
}

impl ThreadLimit {
    const FREE: usize = 4;
    const FIRST_PAUSE: Duration = Duration::from_secs(5);
    const LONGEST_PAUSE: Duration = Duration::from_secs(60);

    pub(crate) fn new() -> Self {
        Self {
            threads: Arc::new(()),
            started: None,
            pause: Self::FIRST_PAUSE,
        }
    }

    /// The next thread may start at once. Call this when another device is there.
    pub(crate) fn forgive(&mut self) {
        self.started = None;
        self.pause = Self::FIRST_PAUSE;
    }

    pub(crate) fn is_full(&self) -> bool {
        Arc::strong_count(&self.threads) > Self::FREE
    }

    /// Give the result to the new thread, which keeps it until it ends. `None` when no
    /// thread may start now.
    pub(crate) fn permit(&mut self, now: Instant) -> Option<Arc<()>> {
        if !self.is_full() {
            self.pause = Self::FIRST_PAUSE;
        } else {
            let waited = |started| now.saturating_duration_since(started) >= self.pause;
            if !self.started.is_none_or(waited) {
                return None;
            }
            self.pause = (self.pause * 2).min(Self::LONGEST_PAUSE);
        }
        self.started = Some(now);
        Some(Arc::clone(&self.threads))
    }

    /// Closes a device on a thread of its own, because that can take long as well. The
    /// thread counts, so with too many of them no more devices are opened. It must not
    /// wait for a permit, because an open device can keep another one from working.
    pub(crate) fn close<T: Send + 'static>(&self, resource: T) {
        let permit = Arc::clone(&self.threads);
        let resource = ManuallyDrop::new(resource);
        let spawned = std::thread::Builder::new()
            .name("minutes-audio-close".into())
            .spawn(move || {
                let _permit = permit;
                drop(ManuallyDrop::into_inner(resource));
            });
        if let Err(error) = spawned {
            // The device stays open. To close it here could stop the recording.
            tracing::warn!(%error, "no thread to close an audio device");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_limit_opens_now_and_then_and_a_new_device_at_once() {
        let start = Instant::now();
        let mut limit = ThreadLimit::new();
        let mut hanging = Vec::new();
        let mut times = Vec::new();
        for second in 0..600 {
            let now = start + Duration::from_secs(second);
            if let Some(permit) = limit.permit(now) {
                hanging.push(permit);
                times.push(second);
            }
        }
        let every_minute = (138..600).step_by(60);
        let expected: Vec<_> = [0, 1, 2, 3, 8, 18, 38, 78]
            .into_iter()
            .chain(every_minute)
            .collect();
        assert_eq!(times, expected);
        limit.forgive();
        assert!(limit.permit(start + Duration::from_secs(601)).is_some());
        // The threads ended, so the device works again.
        hanging.clear();
        for _ in 0..3 {
            assert!(limit.permit(start + Duration::from_secs(602)).is_some());
        }
    }
}
