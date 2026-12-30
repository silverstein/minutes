//! A decoder may finish after Escape has been pressed. Check both sides of
//! that blocking work before allowing its result to reach an output consumer.
//! This discards pending text; it cannot undo output already committed.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Monotonic session generation counter so every async completion carries its
/// originating session identity (RFC 0011 Section 5.2, Astra P0-2).
static NEXT_SESSION_GEN: AtomicU64 = AtomicU64::new(1);

/// Session lifecycle states enforcing an atomic boundary between cancellation
/// and delivery commitment (RFC 0011 Section 5.2, Astra P0-2).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    Capturing,
    Finalizing,
    ReadyToCommit,
    Committing,
    Delivered,
    Cancelled,
}

/// Per-session cancellation and delivery gate.
///
/// Allocates a fresh monotonic `session_gen` BEFORE a session is published so
/// late Escape presses from an earlier session can never overwrite or corrupt
/// a newer one. Any cancellation arriving prior to `try_begin_commit()` wins
/// atomically and blocks clipboard/insertion/history/hook/WAV-retirement work.
#[allow(dead_code)]
pub struct SessionDeliveryGate {
    session_gen: u64,
    phase: Mutex<SessionPhase>,
    external_cancel: Option<Arc<AtomicBool>>,
}

#[allow(dead_code)]
impl SessionDeliveryGate {
    pub fn new(external_cancel: Option<Arc<AtomicBool>>) -> Self {
        let initial = if requested(external_cancel.as_deref()) {
            SessionPhase::Cancelled
        } else {
            SessionPhase::Capturing
        };
        Self {
            session_gen: NEXT_SESSION_GEN.fetch_add(1, Ordering::Relaxed),
            phase: Mutex::new(initial),
            external_cancel,
        }
    }

    pub fn session_gen(&self) -> u64 {
        self.session_gen
    }

    pub fn phase(&self) -> SessionPhase {
        let mut guard = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if !matches!(*guard, SessionPhase::Committing | SessionPhase::Delivered)
            && requested(self.external_cancel.as_deref())
        {
            *guard = SessionPhase::Cancelled;
        }
        *guard
    }

    pub fn is_cancelled(&self) -> bool {
        self.phase() == SessionPhase::Cancelled
    }

    /// Atomically cancel the session if it has not yet entered `Committing`.
    /// Returns `true` if cancellation won, `false` if output was already
    /// committing or delivered (already-committed output cannot be recalled).
    pub fn cancel(&self) -> bool {
        let mut guard = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        match *guard {
            SessionPhase::Capturing | SessionPhase::Finalizing | SessionPhase::ReadyToCommit => {
                *guard = SessionPhase::Cancelled;
                if let Some(flag) = &self.external_cancel {
                    flag.store(true, Ordering::Release);
                }
                true
            }
            SessionPhase::Cancelled => true,
            SessionPhase::Committing | SessionPhase::Delivered => false,
        }
    }

    pub fn begin_finalizing(&self) -> bool {
        let mut guard = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if requested(self.external_cancel.as_deref()) {
            *guard = SessionPhase::Cancelled;
            return false;
        }
        match *guard {
            SessionPhase::Capturing | SessionPhase::Finalizing => {
                *guard = SessionPhase::Finalizing;
                true
            }
            SessionPhase::ReadyToCommit => true,
            SessionPhase::Committing | SessionPhase::Delivered | SessionPhase::Cancelled => false,
        }
    }

    pub fn mark_ready_to_commit(&self) -> bool {
        let mut guard = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if requested(self.external_cancel.as_deref()) {
            *guard = SessionPhase::Cancelled;
            return false;
        }
        match *guard {
            SessionPhase::Capturing | SessionPhase::Finalizing | SessionPhase::ReadyToCommit => {
                *guard = SessionPhase::ReadyToCommit;
                true
            }
            SessionPhase::Committing | SessionPhase::Delivered | SessionPhase::Cancelled => false,
        }
    }

    /// Single atomic decision point between accepting finalized text and
    /// committing irreversible side effects (paste, clipboard, history, hooks,
    /// recovery WAV retirement).
    pub fn try_begin_commit(&self) -> bool {
        let mut guard = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if requested(self.external_cancel.as_deref()) {
            *guard = SessionPhase::Cancelled;
            return false;
        }
        match *guard {
            SessionPhase::Capturing | SessionPhase::Finalizing | SessionPhase::ReadyToCommit => {
                *guard = SessionPhase::Committing;
                true
            }
            SessionPhase::Committing | SessionPhase::Delivered | SessionPhase::Cancelled => false,
        }
    }

    pub fn mark_delivered(&self) {
        let mut guard = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if *guard == SessionPhase::Committing {
            *guard = SessionPhase::Delivered;
        }
    }
}

pub(super) fn requested(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

pub(super) fn decode_unless_cancelled<T>(
    cancel: Option<&AtomicBool>,
    decode: impl FnOnce() -> T,
) -> Option<T> {
    if requested(cancel) {
        return None;
    }
    let result = decode();
    if requested(cancel) {
        None
    } else {
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn cancelled_session_does_not_start_decode() {
        let cancel = AtomicBool::new(true);
        assert_eq!(
            decode_unless_cancelled(Some(&cancel), || panic!("decode started")),
            None::<()>
        );
    }

    #[test]
    fn cancellation_while_decode_is_blocked_discards_its_result() {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (started_tx, started_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            decode_unless_cancelled(Some(worker_cancel.as_ref()), || {
                started_tx.send(()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                "text that must not be delivered"
            })
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        cancel.store(true, Ordering::Release);
        resume_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), None);
    }

    #[test]
    fn uncancelled_decode_keeps_its_result() {
        let cancel = AtomicBool::new(false);
        assert_eq!(
            decode_unless_cancelled(Some(&cancel), || "kept"),
            Some("kept")
        );
    }

    #[test]
    fn callers_without_cancellation_keep_existing_behavior() {
        assert_eq!(decode_unless_cancelled(None, || "kept"), Some("kept"));
        assert!(!requested(None));
    }

    #[test]
    fn delivery_gate_cancel_wins_before_commit_and_loses_after() {
        // Cancel during Capturing.
        let gate = SessionDeliveryGate::new(None);
        assert!(gate.cancel());
        assert!(gate.is_cancelled());
        assert!(!gate.begin_finalizing());
        assert!(!gate.try_begin_commit());

        // Cancel via external flag right after ReadyToCommit, before try_begin_commit.
        let ext = Arc::new(AtomicBool::new(false));
        let gate = SessionDeliveryGate::new(Some(Arc::clone(&ext)));
        assert!(gate.begin_finalizing());
        assert!(gate.mark_ready_to_commit());
        ext.store(true, Ordering::Release);
        assert!(!gate.try_begin_commit());
        assert_eq!(gate.phase(), SessionPhase::Cancelled);

        // Once Committing starts, cancel returns false (cannot recall output).
        let ext2 = Arc::new(AtomicBool::new(false));
        let gate = SessionDeliveryGate::new(Some(Arc::clone(&ext2)));
        assert!(gate.begin_finalizing());
        assert!(gate.try_begin_commit());
        assert!(!gate.cancel());
        assert_eq!(gate.phase(), SessionPhase::Committing);
        gate.mark_delivered();
        assert_eq!(gate.phase(), SessionPhase::Delivered);
        assert!(!gate.is_cancelled());
    }

    #[test]
    fn delivery_gate_assigns_monotonic_session_generations() {
        let g1 = SessionDeliveryGate::new(None);
        let g2 = SessionDeliveryGate::new(None);
        assert!(g2.session_gen() > g1.session_gen());
    }
}
