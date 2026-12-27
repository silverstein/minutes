use std::collections::VecDeque;

// ──────────────────────────────────────────────────────────────
// Voice Activity Detection (VAD).
//
//   samples + rms ──▶ VadEngine::process() ──▶ VadResult
//
// `VadEngine` is the engine-agnostic trait. Concrete impls in this
// crate today: energy (here) and whisper-Silero (in `live_transcript`).
// Callers hold a `Box<dyn VadEngine>` or one of the concrete types.
//
// The energy impl below is also reused directly via its inherent
// `process(rms)` API (Prompter, dictation) — keep that signature stable.
// ──────────────────────────────────────────────────────────────

/// VAD output for each audio chunk.
#[derive(Debug, Clone, Copy)]
pub struct VadResult {
    /// Whether speech is detected.
    pub speaking: bool,
    /// Milliseconds of continuous silence (0 when speaking).
    pub silence_ms: u64,
    /// Current RMS energy level.
    pub energy: f32,
    /// Adaptive noise floor estimate.
    pub noise_floor: f32,
}

/// Engine-agnostic VAD trait.
///
/// Implementations absorb their own transient errors per call and
/// return a `VadResult`; sticky failures (e.g. a model context the
/// engine cannot recover) must surface via `is_healthy() == false` so
/// the composite dispatcher (`RecordingSidecarVad`) can swap to a
/// healthier engine. Returning silence frames forever from a broken
/// engine without flipping `is_healthy` would silently truncate
/// recordings.
///
/// ## Caller contract
///
/// Callers using trait dispatch MUST check [`is_healthy`] immediately
/// after every [`process`] call and replace the engine when it flips
/// to `false`. A failed engine returns a silence-frame `VadResult`,
/// and one such frame can leak through before the dispatcher swaps —
/// downstream utterance-finalization logic must not act on a single
/// post-failure silence frame as if it were authoritative.
///
/// ## Reset is not a recovery primitive
///
/// [`reset`] clears reusable per-utterance state (buffers, accumulated
/// silence durations, adaptive noise floors) on a *healthy* engine.
/// It does NOT clear sticky failure state. A failed engine must be
/// replaced via dispatcher fallback, not "fixed" by calling reset.
///
/// [`is_healthy`]: VadEngine::is_healthy
/// [`process`]: VadEngine::process
/// [`reset`]: VadEngine::reset
pub trait VadEngine: Send {
    /// Process the next audio window.
    ///
    /// `samples` is the new-since-last-call audio at 16 kHz mono f32.
    /// Engines that only need RMS (energy) ignore the slice; engines
    /// that run a model on raw samples consume it.
    ///
    /// On internal failure, implementations return a silence-frame
    /// `VadResult` and surface the failure via `is_healthy() == false`
    /// on the next call. Callers must check `is_healthy` after every
    /// `process` call before treating the result as authoritative.
    fn process(&mut self, samples: &[f32], rms: f32) -> VadResult;

    /// Stable name used for logs and metrics. One of: `"energy"`,
    /// `"whisper-silero"`, `"ort-silero"`.
    fn name(&self) -> &'static str;

    /// Whether the engine is in a usable state. Defaults to `true`.
    /// An engine that hit a sticky failure (model context corrupted,
    /// inference repeatedly erroring, etc.) must override this to
    /// return `false`. Once `false`, it stays `false` for the life of
    /// the engine — `reset` does not flip it back. The dispatcher's
    /// job is to replace the engine, not revive it.
    fn is_healthy(&self) -> bool {
        true
    }

    /// Reset reusable per-utterance state. Default is a no-op; engines
    /// with LSTM hidden state (Silero) or adaptive thresholds (energy)
    /// override to zero state and clear adaptive estimates.
    ///
    /// **Reset does NOT recover a failed engine.** Implementations
    /// must leave any sticky `is_healthy() == false` state intact.
    /// Calling `reset` on an unhealthy engine is a no-op for the
    /// failure flag, by design — failed engines are replaced, not
    /// rebooted.
    fn reset(&mut self) {}
}

/// Energy-based VAD with adaptive threshold. The original VAD impl;
/// suitable for Prompter, dictation fallback, and as the
/// `RecordingSidecarVad` floor.
pub struct Vad {
    noise_floor: f32,
    multiplier: f32,
    is_speaking: bool,
    hangover_chunks: u32,
    hangover_remaining: u32,
    silence_ms: u64,
    chunk_ms: u64,
    adapt_rate: f32,
}

impl Vad {
    /// Create a new VAD with sensible defaults.
    pub fn new() -> Self {
        Self {
            noise_floor: 0.001,
            multiplier: 4.0,
            is_speaking: false,
            hangover_chunks: 5, // 500ms hangover
            hangover_remaining: 0,
            silence_ms: 0,
            chunk_ms: 100,
            adapt_rate: 0.02,
        }
    }

    /// Process one audio chunk's RMS energy and return the VAD result.
    pub fn process(&mut self, rms: f32) -> VadResult {
        let threshold = self.noise_floor * self.multiplier;

        if rms > threshold {
            self.is_speaking = true;
            self.hangover_remaining = self.hangover_chunks;
            self.silence_ms = 0;
        } else if self.hangover_remaining > 0 {
            self.hangover_remaining -= 1;
            self.silence_ms = 0;
        } else {
            self.is_speaking = false;
            self.silence_ms += self.chunk_ms;

            // Adapt noise floor during confirmed silence
            if rms > self.noise_floor {
                self.noise_floor += (rms - self.noise_floor) * self.adapt_rate;
            } else {
                self.noise_floor += (rms - self.noise_floor) * (self.adapt_rate * 3.0);
            }
            self.noise_floor = self.noise_floor.clamp(0.0001, 0.02);
        }

        VadResult {
            speaking: self.is_speaking,
            silence_ms: self.silence_ms,
            energy: rms,
            noise_floor: self.noise_floor,
        }
    }

    /// Reset VAD state.
    pub fn reset(&mut self) {
        self.noise_floor = 0.001;
        self.is_speaking = false;
        self.hangover_remaining = 0;
        self.silence_ms = 0;
    }
}

impl Default for Vad {
    fn default() -> Self {
        Self::new()
    }
}

impl VadEngine for Vad {
    /// Energy VAD ignores the sample slice — adaptive threshold runs
    /// on RMS only. Forwards to the inherent `process(rms)` to keep
    /// the existing per-chunk semantics identical.
    fn process(&mut self, _samples: &[f32], rms: f32) -> VadResult {
        Vad::process(self, rms)
    }

    fn name(&self) -> &'static str {
        "energy"
    }

    fn reset(&mut self) {
        Vad::reset(self);
    }
}

/// Default pre-roll duration (ms) retained before speech onset so soft
/// leading consonants and first syllables are not clipped by VAD latency.
pub const DEFAULT_PRE_ROLL_MS: u64 = 400;

/// Default pre-roll capacity in 16 kHz mono samples (`DEFAULT_PRE_ROLL_MS`).
pub const DEFAULT_PRE_ROLL_SAMPLES: usize = (DEFAULT_PRE_ROLL_MS as usize) * 16;

/// Bounded ring buffer of recent non-speech 16 kHz audio samples.
///
/// While VAD reports silence, callers push each audio chunk into the
/// pre-roll buffer. When VAD transitions from silence to speech, the
/// caller drains the buffer via [`take`](Self::take) and prepends those
/// samples to the new utterance.
#[derive(Debug, Clone)]
pub struct AudioPreRollBuffer {
    samples: VecDeque<f32>,
    capacity_samples: usize,
}

impl AudioPreRollBuffer {
    /// Create a bounded pre-roll buffer holding at most `capacity_samples`.
    pub fn new(capacity_samples: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity_samples),
            capacity_samples,
        }
    }

    /// Append recent audio samples, evicting the oldest samples when the
    /// buffer exceeds `capacity_samples`.
    pub fn push(&mut self, samples: &[f32]) {
        if self.capacity_samples == 0 || samples.is_empty() {
            return;
        }
        if samples.len() >= self.capacity_samples {
            self.samples.clear();
            let start = samples.len() - self.capacity_samples;
            self.samples.extend(samples[start..].iter().copied());
            return;
        }
        let overflow = self
            .samples
            .len()
            .saturating_add(samples.len())
            .saturating_sub(self.capacity_samples);
        if overflow > 0 {
            self.samples.drain(..overflow);
        }
        self.samples.extend(samples.iter().copied());
    }

    /// Drain and return all buffered pre-roll samples in chronological order.
    pub fn take(&mut self) -> Vec<f32> {
        self.samples.drain(..).collect()
    }

    /// Drop any buffered pre-roll samples (for example after finalizing an
    /// utterance, rolling over a max-length utterance, cancelling, or
    /// reconnecting an audio device).
    pub fn clear(&mut self) {
        self.samples.clear();
    }

    /// Number of currently buffered samples.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Whether the buffer currently holds no samples.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Maximum number of samples retained.
    pub fn capacity(&self) -> usize {
        self.capacity_samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_stays_silent() {
        let mut vad = Vad::new();
        for _ in 0..20 {
            let r = vad.process(0.0005);
            assert!(!r.speaking);
        }
        assert!(vad.process(0.0005).silence_ms > 0);
    }

    #[test]
    fn speech_detected() {
        let mut vad = Vad::new();
        for _ in 0..10 {
            vad.process(0.0005);
        }
        let r = vad.process(0.05);
        assert!(r.speaking);
        assert_eq!(r.silence_ms, 0);
    }

    #[test]
    fn hangover_prevents_flapping() {
        let mut vad = Vad::new();
        for _ in 0..10 {
            vad.process(0.0005);
        }
        vad.process(0.05);
        assert!(vad.is_speaking);
        // Brief silence — hangover keeps speaking
        let r = vad.process(0.0005);
        assert!(r.speaking);
        // After hangover expires
        for _ in 0..6 {
            vad.process(0.0005);
        }
        assert!(!vad.process(0.0005).speaking);
    }

    /// A minimal `VadEngine` impl that overrides only `process` and
    /// `name`, used to verify that the trait's `is_healthy` and
    /// `reset` defaults behave as documented.
    struct MinimalEngine;
    impl VadEngine for MinimalEngine {
        fn process(&mut self, _samples: &[f32], rms: f32) -> VadResult {
            VadResult {
                speaking: false,
                silence_ms: 0,
                energy: rms,
                noise_floor: 0.0,
            }
        }
        fn name(&self) -> &'static str {
            "minimal"
        }
    }

    #[test]
    fn trait_defaults_are_healthy_and_no_op_reset() {
        let mut engine = MinimalEngine;
        assert!(engine.is_healthy(), "default is_healthy must be true");
        engine.reset(); // must not panic
        assert!(
            engine.is_healthy(),
            "default reset must not change is_healthy"
        );
    }

    #[test]
    fn energy_engine_reset_via_trait_clears_state() {
        // Ramp the noise floor up via repeated mid-energy samples,
        // then reset via the trait method and confirm the noise floor
        // returns to its initial value. Drift between the trait's
        // `reset` and the inherent `reset` would mean the dispatcher
        // could not reliably re-initialize an engine via trait
        // dispatch in commit 2.
        let mut vad = Vad::new();
        let initial = vad.noise_floor;
        // 0.003 sits below the 0.004 speech threshold (noise_floor *
        // multiplier = 0.001 * 4.0), so the VAD stays in silence and
        // the noise floor adapts upward.
        for _ in 0..200 {
            vad.process(0.003);
        }
        assert!(vad.noise_floor > initial);
        <Vad as VadEngine>::reset(&mut vad);
        assert!(
            (vad.noise_floor - initial).abs() < f32::EPSILON,
            "trait reset must restore noise_floor to initial"
        );
        assert!(<Vad as VadEngine>::is_healthy(&vad));
    }

    #[test]
    fn energy_engine_trait_matches_inherent_process() {
        // The trait impl must produce identical decisions to the
        // inherent `process(rms)`, since dictation/Prompter still call
        // the inherent path. Drift between the two would silently
        // diverge VAD behavior depending on call site.
        let rms_sequence = [0.0005_f32, 0.0005, 0.05, 0.05, 0.0005];
        let mut inherent = Vad::new();
        let mut via_trait = Vad::new();
        for &rms in &rms_sequence {
            let a = inherent.process(rms);
            let b = <Vad as VadEngine>::process(&mut via_trait, &[], rms);
            assert_eq!(a.speaking, b.speaking);
            assert_eq!(a.silence_ms, b.silence_ms);
            assert_eq!(a.energy, b.energy);
        }
        assert_eq!(<Vad as VadEngine>::name(&via_trait), "energy");
    }

    #[test]
    fn noise_floor_adapts() {
        let mut vad = Vad::new();
        let initial = vad.noise_floor;
        for _ in 0..100 {
            vad.process(0.003);
        }
        assert!(vad.noise_floor > initial);
    }

    #[test]
    fn pre_roll_buffer_retains_latest_samples_in_fifo_order() {
        let mut buf = AudioPreRollBuffer::new(6);
        assert!(buf.is_empty());
        assert_eq!(buf.capacity(), 6);

        buf.push(&[1.0, 2.0, 3.0]);
        buf.push(&[4.0, 5.0]);
        assert_eq!(buf.len(), 5);

        // Overflow trims oldest samples while preserving chronological order.
        buf.push(&[6.0, 7.0, 8.0]);
        assert_eq!(buf.len(), 6);
        assert_eq!(buf.take(), vec![3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
        assert!(buf.is_empty());
    }

    #[test]
    fn pre_roll_buffer_handles_oversized_chunk_zero_capacity_and_clear() {
        let mut zero = AudioPreRollBuffer::new(0);
        zero.push(&[1.0, 2.0]);
        assert!(zero.is_empty());
        assert!(zero.take().is_empty());

        let mut buf = AudioPreRollBuffer::new(4);
        buf.push(&[0.1, 0.2]);
        buf.push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        assert_eq!(buf.len(), 4);
        assert_eq!(buf.take(), vec![3.0, 4.0, 5.0, 6.0]);

        buf.push(&[9.0, 10.0]);
        buf.clear();
        assert!(buf.is_empty());
        assert!(buf.take().is_empty());
    }

    #[test]
    fn pre_roll_buffer_preserves_soft_onset_without_leaking_between_utterances() {
        let mut vad = Vad::new();
        let mut pre_roll = AudioPreRollBuffer::new(DEFAULT_PRE_ROLL_SAMPLES);
        let mut was_speaking = false;
        let mut captured_utterances: Vec<Vec<f32>> = Vec::new();
        let mut current_utterance: Vec<f32> = Vec::new();

        // Feed chunks representing:
        // - 5 quiet chunks (marker 0.0..4.0), last 4 fit in the 400 ms pre-roll
        // - 2 loud chunks (marker 10.0, 11.0)
        // - 7 quiet chunks to expire 500 ms hangover and finalize utterance 1
        // - 2 quiet chunks before utterance 2 (marker 20.0, 21.0)
        // - 1 loud chunk (marker 30.0)
        let chunks: Vec<(f32, Vec<f32>)> = vec![
            (0.0005, vec![0.0; 1600]),
            (0.0005, vec![1.0; 1600]),
            (0.0005, vec![2.0; 1600]),
            (0.0005, vec![3.0; 1600]),
            (0.0005, vec![4.0; 1600]),
            (0.05, vec![10.0; 1600]),
            (0.05, vec![11.0; 1600]),
            (0.0005, vec![12.0; 1600]), // hangover 1
            (0.0005, vec![13.0; 1600]), // hangover 2
            (0.0005, vec![14.0; 1600]), // hangover 3
            (0.0005, vec![15.0; 1600]), // hangover 4
            (0.0005, vec![16.0; 1600]), // hangover 5
            (0.0005, vec![17.0; 1600]), // finalize chunk (must not leak)
            (0.0005, vec![20.0; 1600]), // pre-roll for utterance 2
            (0.0005, vec![21.0; 1600]), // pre-roll for utterance 2
            (0.05, vec![30.0; 1600]),   // utterance 2 onset
        ];

        for (rms, samples) in chunks {
            let res = vad.process(rms);
            if res.speaking {
                if !was_speaking {
                    current_utterance.extend(pre_roll.take());
                }
                was_speaking = true;
                current_utterance.extend_from_slice(&samples);
            } else if was_speaking && !current_utterance.is_empty() {
                captured_utterances.push(std::mem::take(&mut current_utterance));
                pre_roll.clear();
                was_speaking = false;
            } else {
                pre_roll.push(&samples);
            }
        }
        if !current_utterance.is_empty() {
            captured_utterances.push(current_utterance);
        }

        assert_eq!(captured_utterances.len(), 2);
        // Utterance 1 starts with the 4 most recent pre-roll chunks (1..=4),
        // dropping chunk 0 beyond 400 ms, followed by speech + hangover chunks.
        let u1_markers: Vec<f32> = captured_utterances[0]
            .chunks_exact(1600)
            .map(|c| c[0])
            .collect();
        assert_eq!(
            u1_markers,
            vec![1.0, 2.0, 3.0, 4.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0]
        );

        // Utterance 2 starts cleanly with chunks 20, 21 and speech chunk 30,
        // with zero leakage from utterance 1 or its finalize chunk (17).
        let u2_markers: Vec<f32> = captured_utterances[1]
            .chunks_exact(1600)
            .map(|c| c[0])
            .collect();
        assert_eq!(u2_markers, vec![20.0, 21.0, 30.0]);
    }
}
