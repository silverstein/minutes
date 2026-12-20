//! Word-level timings for transcript segments (#1413).
//!
//! Whisper computes a time span for every token (`set_token_timestamps`).
//! [`words_from_tokens`] groups those tokens into words; the whisper caller
//! puts them on [`crate::transcribe::TranscriptSegment::words`].
//!
//! Clock: whisper-rs `WhisperState::full` calls `whisper_full_with_state`,
//! which does not apply whisper.cpp's integrated VAD (only `whisper_full`
//! and `whisper_full_parallel` do). So token times are on the clock of the
//! samples passed in, the same clock as segment times. If that ever changes,
//! token times would be on VAD-compressed audio while segment times are not;
//! the caller checks every segment's last token against the segment end and
//! drops the words of a call on any mismatch.
//!
//! Token times between whisper's timestamp anchors are interpolated by
//! whisper.cpp in proportion to token length, so a word time is an estimate,
//! not an alignment. Attribution must treat it that way.

use serde::{Deserialize, Serialize};

/// One word and its span, in seconds on the same clock as its segment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WordTiming {
    /// Start in seconds.
    pub start: f64,
    /// End in seconds.
    pub end: f64,
    /// The word as it appears in the segment text, without surrounding spaces.
    pub text: String,
}

/// A decoded token: raw bytes and its span in centiseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawToken {
    pub bytes: Vec<u8>,
    pub t0: i64,
    pub t1: i64,
}

/// A decoded token paired with its model probability (`0.0..=1.0`).
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredToken {
    pub bytes: Vec<u8>,
    pub prob: f32,
}

/// Group scored tokens into words and return `(min_word_prob, low_confidence_words)`.
///
/// Each word's probability is the conservative minimum finite token probability
/// across its subword pieces (so one garbled syllable inside a proper name flags
/// the whole word). Pure-punctuation tokens are ignored.
pub fn segment_word_confidence(
    tokens: &[ScoredToken],
    prob_threshold: f32,
) -> (Option<f32>, Vec<(String, f32)>) {
    let mut words: Vec<(Vec<u8>, Option<f32>)> = Vec::new();
    for token in tokens {
        if token.bytes.is_empty() {
            continue;
        }
        let token_has_alnum = std::str::from_utf8(&token.bytes)
            .map(|s| s.chars().any(|c| c.is_alphanumeric()))
            .unwrap_or(true);
        let prob = (token_has_alnum && token.prob.is_finite() && (0.0..=1.0).contains(&token.prob))
            .then_some(token.prob);
        let starts_word = token.bytes[0] == b' ' || words.is_empty();
        if starts_word {
            words.push((token.bytes.clone(), prob));
        } else if let Some(word) = words.last_mut() {
            word.0.extend_from_slice(&token.bytes);
            word.1 = match (word.1, prob) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        }
    }

    let mut min_prob: Option<f32> = None;
    let mut low_words = Vec::new();
    for (bytes, prob) in words {
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        if text.is_empty() || !text.chars().any(|c| c.is_alphanumeric()) {
            continue;
        }
        if let Some(p) = prob {
            min_prob = Some(match min_prob {
                Some(prev) => prev.min(p),
                None => p,
            });
            if p < prob_threshold {
                low_words.push((text, p));
            }
        }
    }
    (min_prob, low_words)
}

/// Group text tokens into words. A token whose text starts with a space
/// begins a new word. Bytes are joined before decoding, because whisper can
/// split one UTF-8 character across tokens.
/// Pass only text tokens (ids below `token_eot`).
pub fn words_from_tokens(tokens: &[RawToken]) -> Vec<(i64, i64, String)> {
    let mut words: Vec<(i64, i64, Vec<u8>)> = Vec::new();
    for token in tokens {
        if token.bytes.is_empty() {
            continue;
        }
        let starts_word = token.bytes[0] == b' ' || words.is_empty();
        if starts_word {
            words.push((token.t0, token.t1, token.bytes.clone()));
        } else if let Some(word) = words.last_mut() {
            word.1 = token.t1;
            word.2.extend_from_slice(&token.bytes);
        }
    }
    words
        .into_iter()
        .filter_map(|(t0, t1, bytes)| {
            let text = String::from_utf8_lossy(&bytes).trim().to_string();
            (!text.is_empty()).then_some((t0, t1.max(t0), text))
        })
        .collect()
}

/// Group subword tokens with floating-point timestamps (and optional durations,
/// as emitted by Parakeet TDT via sherpa-onnx) into whitespace-delimited words
/// on the full audio clock.
///
/// Tokens beginning with SentencePiece `▁` (`\u{2581}`) or an ASCII space start
/// a new word. Special control tokens (`<|...|>` / `<unk>` / `<pad>`) are
/// ignored. Every returned word is clamped to `[offset_secs, offset_secs +
/// window_duration_secs]`. Callers should still verify [`words_match_text`]
/// against the segment's decoded text before trusting the timings.
pub fn words_from_timed_tokens(
    tokens: &[String],
    timestamps: &[f32],
    durations: &[f32],
    offset_secs: f64,
    window_duration_secs: f64,
) -> Vec<WordTiming> {
    if tokens.is_empty() || tokens.len() != timestamps.len() {
        return Vec::new();
    }
    let window_end = offset_secs + window_duration_secs.max(0.0);
    let has_durations = durations.len() == tokens.len();

    // Precompute cleaned token bounds on the full audio clock.
    let mut cleaned: Vec<(f64, f64, bool, String)> = Vec::with_capacity(tokens.len());
    for i in 0..tokens.len() {
        let raw = tokens[i].as_str();
        if raw.is_empty()
            || (raw.starts_with("<|") && raw.ends_with("|>"))
            || matches!(raw, "<unk>" | "<pad>" | "<blk>")
        {
            continue;
        }
        let ts = timestamps[i];
        if !ts.is_finite() {
            return Vec::new();
        }
        let start = (offset_secs + ts.max(0.0) as f64).clamp(offset_secs, window_end);
        let next_start = timestamps
            .get(i + 1)
            .copied()
            .filter(|next| next.is_finite())
            .map(|next| (offset_secs + next.max(0.0) as f64).clamp(start, window_end));
        let end = if has_durations && durations[i].is_finite() && durations[i] > 0.0 {
            let dur_end = (start + durations[i] as f64).clamp(start, window_end);
            match next_start {
                Some(ns) if ns > start => dur_end.min(ns.max(start)),
                _ => dur_end,
            }
        } else {
            next_start.unwrap_or(window_end)
        };

        let starts_word = raw.starts_with(' ') || raw.starts_with('\u{2581}');
        let piece = raw.replace('\u{2581}', " ");
        cleaned.push((start, end.max(start), starts_word, piece));
    }

    let mut words: Vec<(f64, f64, String)> = Vec::new();
    let mut pending_word_break = false;
    for (start, end, starts_word, piece) in cleaned {
        let piece_trimmed = piece.trim();
        if piece_trimmed.is_empty() {
            // Standalone whitespace tokens (e.g. Parakeet's `" "` before digits
            // or currency symbols) mark a word boundary for the next token.
            pending_word_break = true;
            continue;
        }
        if starts_word || pending_word_break || words.is_empty() {
            words.push((start, end, piece_trimmed.to_string()));
        } else if let Some(last) = words.last_mut() {
            last.1 = last.1.max(end);
            last.2.push_str(piece.trim_start());
        }
        pending_word_break = false;
    }

    words
        .into_iter()
        .filter_map(|(start, end, text)| {
            let text = text.trim().to_string();
            (!text.is_empty()).then_some(WordTiming {
                start,
                end: end.max(start),
                text,
            })
        })
        .collect()
}

/// Reconcile word timings with `text` when an ASR post-processor collapsed a
/// space between adjacent tokens (for example sherpa-onnx turning `"at"` +
/// `"$29"` into `"at$29"` in `result->text`).
///
/// Only merges adjacent words whose exact concatenation matches the target
/// whitespace token in `text`. Never alters any character; returns an empty vec
/// (fail-closed) if any character diverges.
pub fn reconcile_words_with_text(words: Vec<WordTiming>, text: &str) -> Vec<WordTiming> {
    if words.is_empty() {
        return Vec::new();
    }
    if words_match_text(&words, text) {
        return words;
    }
    let mut out = Vec::new();
    let mut idx = 0usize;
    for target in text.split_whitespace() {
        if idx >= words.len() {
            return Vec::new();
        }
        if words[idx].text == target {
            out.push(words[idx].clone());
            idx += 1;
            continue;
        }
        let start = words[idx].start;
        let mut end = words[idx].end;
        let mut combined = words[idx].text.clone();
        idx += 1;
        while combined.len() < target.len() && target.starts_with(&combined) && idx < words.len() {
            end = end.max(words[idx].end);
            combined.push_str(&words[idx].text);
            idx += 1;
        }
        if combined != target {
            return Vec::new();
        }
        out.push(WordTiming {
            start,
            end: end.max(start),
            text: combined,
        });
    }
    if idx == words.len() && words_match_text(&out, text) {
        out
    } else {
        Vec::new()
    }
}

/// Whether `words`, joined by single spaces, are the whitespace tokens of
/// `text`. Word timings are only trusted for a segment when this holds.
pub fn words_match_text(words: &[WordTiming], text: &str) -> bool {
    let mut tokens = text.split_whitespace();
    for word in words {
        for part in word.text.split_whitespace() {
            if tokens.next() != Some(part) {
                return false;
            }
        }
    }
    tokens.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(text: &str, t0: i64, t1: i64) -> RawToken {
        RawToken {
            bytes: text.as_bytes().to_vec(),
            t0,
            t1,
        }
    }

    #[test]
    fn words_join_subword_tokens_and_keep_outer_times() {
        let words = words_from_tokens(&[
            token(" Hello", 0, 40),
            token(" every", 40, 70),
            token("one", 70, 95),
            token(",", 95, 96),
            token(" thanks", 110, 150),
        ]);
        assert_eq!(
            words,
            vec![
                (0, 40, "Hello".to_string()),
                (40, 96, "everyone,".to_string()),
                (110, 150, "thanks".to_string()),
            ]
        );
    }

    #[test]
    fn words_join_bytes_before_decoding_split_characters() {
        // "é" is 0xC3 0xA9; whisper can emit it as two tokens.
        let words = words_from_tokens(&[
            RawToken {
                bytes: vec![b' ', b'c', b'a', b'f', 0xC3],
                t0: 0,
                t1: 20,
            },
            RawToken {
                bytes: vec![0xA9],
                t0: 20,
                t1: 30,
            },
        ]);
        assert_eq!(words, vec![(0, 30, "café".to_string())]);
    }

    #[test]
    fn first_token_without_leading_space_still_starts_a_word() {
        let words = words_from_tokens(&[token("Hi", 5, 10), token(" there", 10, 20)]);
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].2, "Hi");
    }

    #[test]
    fn words_match_text_requires_identical_tokens() {
        let words = vec![
            WordTiming {
                start: 0.0,
                end: 0.4,
                text: "Hello".into(),
            },
            WordTiming {
                start: 0.4,
                end: 0.9,
                text: "everyone,".into(),
            },
        ];
        assert!(words_match_text(&words, "Hello everyone,"));
        assert!(words_match_text(&words, "  Hello   everyone, "));
        assert!(!words_match_text(&words, "Hello everyone"));
        assert!(!words_match_text(&words, "Hello everyone, again"));
        assert!(!words_match_text(&words[..1], "Hello everyone,"));
    }

    #[test]
    fn words_from_timed_tokens_handles_parakeet_space_tokens_and_offsets() {
        let tokens: Vec<String> = vec![
            "▁ask",
            "▁for",
            " ",
            "1",
            "5",
            "%",
            "<|endoftext|>",
            "▁off",
            "?",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let timestamps = vec![0.10, 0.30, 0.50, 0.52, 0.60, 0.70, 0.75, 0.80, 1.00];
        let durations = vec![0.15, 0.18, 0.02, 0.08, 0.08, 0.05, 0.0, 0.18, 0.05];

        let words = words_from_timed_tokens(&tokens, &timestamps, &durations, 10.0, 2.0);
        let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, vec!["ask", "for", "15%", "off?"]);
        assert!((words[0].start - 10.10).abs() < 1e-3);
        assert!((words[0].end - 10.25).abs() < 1e-3);
        assert!((words[2].start - 10.52).abs() < 1e-3);
        assert!((words[2].end - 10.75).abs() < 1e-3);
        assert!(words_match_text(&words, "ask for 15% off?"));
    }

    #[test]
    fn reconcile_words_with_text_merges_collapsed_currency_and_fails_closed() {
        let words = vec![
            WordTiming {
                start: 1.0,
                end: 1.2,
                text: "at".into(),
            },
            WordTiming {
                start: 1.2,
                end: 1.8,
                text: "$29".into(),
            },
            WordTiming {
                start: 1.9,
                end: 2.1,
                text: "now.".into(),
            },
        ];

        let reconciled = reconcile_words_with_text(words.clone(), "at$29 now.");
        assert_eq!(reconciled.len(), 2);
        assert_eq!(reconciled[0].text, "at$29");
        assert!((reconciled[0].start - 1.0).abs() < 1e-6);
        assert!((reconciled[0].end - 1.8).abs() < 1e-6);
        assert_eq!(reconciled[1].text, "now.");

        // Genuine text divergence must fail closed rather than mutating text.
        assert!(reconcile_words_with_text(words, "at $30 now.").is_empty());
    }

    #[test]
    fn segment_word_confidence_takes_min_subword_prob_and_ignores_punctuation() {
        let tokens = vec![
            ScoredToken {
                bytes: b" Send".to_vec(),
                prob: 0.94,
            },
            ScoredToken {
                bytes: b" Meri".to_vec(),
                prob: 0.82,
            },
            ScoredToken {
                bytes: b"dian".to_vec(),
                prob: 0.41,
            },
            ScoredToken {
                bytes: b",".to_vec(),
                prob: 0.12,
            },
            ScoredToken {
                bytes: b" Labs".to_vec(),
                prob: 0.88,
            },
        ];
        let (min_prob, low) = segment_word_confidence(&tokens, 0.65);
        // Trailing comma token's low prob (0.12) must not drag down "Meridian" (0.41).
        assert!((min_prob.unwrap() - 0.41).abs() < 1e-6);
        assert_eq!(low.len(), 1);
        assert_eq!(low[0].0, "Meridian,");
        assert!((low[0].1 - 0.41).abs() < 1e-6);

        // Standalone punctuation token is skipped.
        let tokens_sep = vec![
            ScoredToken {
                bytes: b" Hello".to_vec(),
                prob: 0.95,
            },
            ScoredToken {
                bytes: b" ...".to_vec(),
                prob: 0.05,
            },
            ScoredToken {
                bytes: b" Sarah".to_vec(),
                prob: 0.52,
            },
        ];
        let (min_prob2, low2) = segment_word_confidence(&tokens_sep, 0.65);
        assert!((min_prob2.unwrap() - 0.52).abs() < 1e-6);
        assert_eq!(low2, vec![("Sarah".into(), 0.52)]);
    }
}
