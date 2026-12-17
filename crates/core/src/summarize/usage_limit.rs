//! Agent output can include the entire prompt. Extract only a known diagnostic
//! and a validated timestamp, never the line containing the provider error.
use chrono::{DateTime, Duration, FixedOffset, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct AgentUsageLimit {
    pub retry_at: Option<DateTime<FixedOffset>>,
}

impl std::fmt::Display for AgentUsageLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "The summary agent reached its usage limit.")?;
        if let Some(at) = self.retry_at {
            write!(
                f,
                " The limit resets at {}.",
                at.format("%Y-%m-%d %H:%M %:z")
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for AgentUsageLimit {}

pub(super) fn detect(stdout: &[u8], stderr: &[u8], now: DateTime<Utc>) -> Option<AgentUsageLimit> {
    static LIMIT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:error: *)?(?:",
            r"you['’]ve hit your (?:5-hour|session|weekly|usage) limit\b|",
            r"out of usage credits\b|(?:api error: *|http )429\b|429 too many requests\b|",
            r"rate[ _-]limit(?:ed| exceeded|_error)\b|usage limit (?:reached|exceeded)\b)"
        ))
        .unwrap()
    });
    static RESET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\bresets +([0-9]{1,2}(?::[0-9]{2})? *(?:am|pm)) +\(([A-Za-z0-9_+/-]{1,64})\)",
        )
        .unwrap()
    });

    let mut limited = false;
    for bytes in [stdout, stderr] {
        for raw in bytes
            .split(|b| *b == b'\n')
            .filter(|line| line.len() <= 1024)
        {
            let Ok(line) = std::str::from_utf8(raw) else {
                continue;
            };
            let line = line.trim();
            if !LIMIT.is_match(line) {
                continue;
            }
            limited = true;
            // A time without a date is only usable within this known window.
            if !line.to_ascii_lowercase().contains("5-hour limit") {
                continue;
            }
            if let Some(at) = RESET
                .captures(line)
                .and_then(|c| reset_time(&c[1], &c[2], now))
            {
                return Some(AgentUsageLimit { retry_at: Some(at) });
            }
        }
    }
    limited.then_some(AgentUsageLimit { retry_at: None })
}

fn reset_time(clock: &str, zone: &str, now: DateTime<Utc>) -> Option<DateTime<FixedOffset>> {
    let zone = zone.parse::<Tz>().ok()?;
    let mut clock = clock.replace(' ', "");
    if !clock.contains(':') {
        clock.insert_str(clock.len() - 2, ":00");
    }
    let time = NaiveTime::parse_from_str(&clock, "%I:%M%p").ok()?;
    let local = now.with_timezone(&zone);
    let mut date = local.date_naive();
    if time < local.time() {
        date = date.succ_opt()?;
    }
    // Never resolve ambiguous or nonexistent local times across DST transitions.
    let reset = zone.from_local_datetime(&date.and_time(time)).single()?;
    (reset > now && reset <= now + Duration::hours(5)).then(|| reset.fixed_offset())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_limit_accepts_either_stream_and_normalizes_the_clock() {
        let now = "2026-08-05T21:38:39Z".parse().unwrap();
        let message = "You've hit your 5-hour limit · resets 2:40pm (America/Los_Angeles) · out of usage credits".as_bytes();
        for (out, err) in [(message, b"".as_slice()), (b"".as_slice(), message)] {
            let limit = detect(out, err, now).unwrap();
            assert_eq!(
                limit.retry_at.unwrap().to_rfc3339(),
                "2026-08-05T14:40:00-07:00"
            );
        }
        let midnight = detect(
            b"You've hit your 5-hour limit - resets 12am (UTC)",
            b"",
            now,
        )
        .unwrap();
        assert_eq!(
            midnight.retry_at.unwrap().to_rfc3339(),
            "2026-08-06T00:00:00+00:00"
        );
    }

    #[test]
    fn usage_limit_does_not_guess_a_reset_or_echo_untrusted_text() {
        let now = "2026-11-01T07:00:00Z".parse().unwrap();
        for error in [
            "You've hit your 5-hour limit - resets 1:30am (America/Los_Angeles)", // DST fold
            "You've hit your 5-hour limit - resets 8am (Unknown/Private)",
            "You've hit your 5-hour limit - resets 8pm (UTC)",
            "You've hit your weekly limit - resets 8am (UTC)",
            "API Error: 429 private transcript",
            "out of usage credits",
        ] {
            let limit = detect(b"", error.as_bytes(), now).unwrap();
            assert!(limit.retry_at.is_none());
            assert_eq!(
                limit.to_string(),
                "The summary agent reached its usage limit."
            );
        }
        assert!(detect(b"Meeting: model error at 429 words", b"bad request", now).is_none());
    }
}
