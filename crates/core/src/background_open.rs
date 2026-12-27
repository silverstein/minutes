//! Runs calls that can hang inside the operating system, one thread for each.
//!
//! To open an audio device, or only to ask for its name, can take seconds with a
//! Bluetooth headset, and with a broken driver it never ends. The recording must not
//! wait for that, and neither may the next attempt.

use crate::error::CaptureError;
use crate::thread_limit::ThreadLimit;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// After this time the next attempt starts beside the one that still runs. The late
/// one can still win while nothing else works.
pub(crate) const HANGS: Duration = Duration::from_millis(1_200);

/// The other device to open in this attempt, as an index that wraps around, or
/// `None` for the wanted device. The wanted one can need a moment to settle, so it
/// gets the first `patience` attempts, and then every second one.
pub(crate) fn stand_in(attempt: u32, patience: u32) -> Option<usize> {
    let late = attempt.checked_sub(patience)?;
    (late % 2 == 0).then_some(late as usize / 2)
}

/// Repeats a call until it works. Each attempt runs on a new thread.
pub(crate) struct BackgroundOpen<T: Send + 'static> {
    running: Vec<Attempt<T>>,
    limit: ThreadLimit,
    ended: Option<Instant>,
    failures: u32,
}

struct Attempt<T> {
    thread: JoinHandle<Result<T, CaptureError>>,
    since: Instant,
    /// It counts as a failure already.
    late: bool,
}

impl<T: Send + 'static> BackgroundOpen<T> {
    pub(crate) fn new() -> Self {
        Self {
            running: Vec::new(),
            limit: ThreadLimit::new(),
            ended: None,
            failures: 0,
        }
    }

    /// The next attempt is due now, and it counts as the first one.
    pub(crate) fn start_over(&mut self) {
        self.ended = None;
        self.failures = 0;
        self.limit.forgive();
    }

    /// What an attempt opened did not last, so it was a failure as well. The next one
    /// waits for the pause and gets this number of failures.
    pub(crate) fn failed_with(&mut self, failures: u32, now: Instant) {
        self.ended = Some(now);
        self.failures = failures;
    }

    pub(crate) fn failures(&self) -> u32 {
        self.failures
    }

    /// See `ThreadLimit::close`.
    pub(crate) fn close<U: Send + 'static>(&self, resource: U) {
        self.limit.close(resource);
    }

    /// An attempt can have an open device already, and nobody has taken it yet.
    fn close_attempts(&mut self) {
        let done = |attempt: &Attempt<T>| attempt.thread.is_finished();
        if self.running.iter().any(done) {
            self.limit.close(std::mem::take(&mut self.running));
        }
        self.running.clear();
    }

    /// Returns the result of a finished attempt. Starts the next one when `retry` is
    /// set and has passed. `open` gets the number of failures before this attempt.
    ///
    /// The failures are kept after a success, because it may not last. The caller says
    /// with `start_over` that it did.
    pub(crate) fn poll<F>(
        &mut self,
        now: Instant,
        retry: Option<Duration>,
        open: impl FnOnce(u32) -> F,
    ) -> Option<Result<T, CaptureError>>
    where
        F: FnOnce() -> Result<T, CaptureError> + Send + 'static,
    {
        let done = |attempt: &Attempt<T>| attempt.thread.is_finished();
        if let Some(index) = self.running.iter().position(done) {
            let attempt = self.running.swap_remove(index);
            let result = attempt.thread.join().unwrap_or_else(|_| {
                Err(CaptureError::Io(std::io::Error::other(
                    "the audio driver failed unexpectedly",
                )))
            });
            if result.is_ok() {
                // Nobody waits for the others. Each one closes what it still opens.
                self.close_attempts();
                self.ended = Some(now);
            } else if !attempt.late {
                self.failed_with(self.failures + 1, now);
            }
            return Some(result);
        }

        let hangs = |attempt: &&mut Attempt<T>| {
            !attempt.late && now.saturating_duration_since(attempt.since) >= HANGS
        };
        if let Some(attempt) = self.running.iter_mut().find(hangs) {
            attempt.late = true;
            self.failed_with(self.failures + 1, now);
            let error = std::io::Error::other("the audio driver does not answer");
            return Some(Err(CaptureError::Io(error)));
        }

        let ended = self.ended;
        let due = |retry| ended.is_none_or(|at| now.saturating_duration_since(at) >= retry);
        if !retry.is_some_and(due) || self.running.iter().any(|attempt| !attempt.late) {
            return None;
        }
        let permit = self.limit.permit(now)?;
        let open = open(self.failures);
        let spawned = std::thread::Builder::new()
            .name("minutes-audio-open".into())
            .spawn(move || {
                let _permit = permit;
                open()
            });
        match spawned {
            Ok(thread) => {
                self.running.push(Attempt {
                    thread,
                    since: now,
                    late: false,
                });
                None
            }
            Err(error) => {
                self.failed_with(self.failures + 1, now);
                Some(Err(CaptureError::Io(error)))
            }
        }
    }

    /// Whether an attempt runs that is not late yet.
    #[cfg(test)]
    pub(crate) fn is_busy(&self) -> bool {
        let mut running = self.running.iter();
        running.any(|attempt| !attempt.late && !attempt.thread.is_finished())
    }
}

impl<T: Send + 'static> Drop for BackgroundOpen<T> {
    fn drop(&mut self) {
        self.close_attempts();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_start_forgets_the_failures_and_the_pause() {
        let mut opening = BackgroundOpen::<u32>::new();
        let now = Instant::now();
        let retry = Some(Duration::from_secs(60));
        opening.failed_with(7, now);
        let poll = |opening: &mut BackgroundOpen<u32>| {
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                let result = opening.poll(now, retry, |failures| move || Ok(failures));
                if let Some(result) = result {
                    return result.ok();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            None
        };
        assert_eq!(poll(&mut opening), None, "the pause is not over");
        opening.start_over();
        assert_eq!(poll(&mut opening), Some(0));
    }
}
