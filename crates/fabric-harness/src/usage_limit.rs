//! Whether a turn failed because its account met a usage limit, read from
//! the failure an agent printed.
//!
//! Invariant: a failure counts only when it starts with a whole message an
//! agent is known to print for an account that has nothing left. A server
//! throttle, a limit of one model, and text that merely names a limit are
//! ordinary failures. A reset time counts only when it can be read
//! without guessing a time zone; Codex prints local time and names no zone,
//! so its messages never give one.

use fabric_core::harness::HarnessKind;
use fabric_core::time::{civil, day_start};

/// A usage limit an agent reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageLimit {
    /// When it resets, Unix milliseconds, when the message says so in a form
    /// that reads safely.
    pub resets_ms: Option<u64>,
}

/// The longest wait a message may ask for: a weekly window and a day.
const MAX_WAIT_MS: u64 = 8 * DAY_MS;
const DAY_MS: u64 = 86_400_000;
const HOUR_MS: u64 = 3_600_000;

/// What Claude Code prints when the account is out, whatever the model
/// (code.claude.com/docs/en/errors, read 2026-12-27). The Opus and Sonnet
/// limits are left out: another model still runs.
const CLAUDE: [&str; 14] = [
    "You've hit your limit",
    "You've hit your session limit",
    "You've hit your weekly limit",
    "You've hit your usage limit",
    "You've hit your individual usage limit",
    "You've hit your monthly spend limit",
    "You've hit your individual spend limit",
    "You've hit your org's monthly spend limit",
    "You've hit your channel's monthly spend limit",
    "You've hit your team's shared budget",
    "Claude AI usage limit reached",
    "Credit balance is too low",
    "Credit balance too low",
    "spend limit reached",
];

/// What Codex prints for the same (openai/codex, codex-rs/protocol/src/
/// error.rs, read 2026-12-27). "You've hit your usage limit for NAME." is a
/// limit of one model and does not match: a full stop ends the message.
const CODEX: [&str; 5] = [
    "You've hit your usage limit.",
    "Quota exceeded. Check your plan and billing details.",
    "Your workspace is out of credits.",
    "You hit your spend cap set in your workspace.",
    "You hit your spend cap set by the owner of your workspace.",
];

impl UsageLimit {
    /// The limit `failure`, the text of a failed turn of `kind`, reports at
    /// `now_ms`; `None` for any other failure.
    #[must_use]
    pub fn read(kind: &HarnessKind, failure: &str, now_ms: u64) -> Option<Self> {
        let text = failure.trim().replace('\u{2019}', "'");
        match kind {
            HarnessKind::Codex => CODEX
                .iter()
                .any(|known| text.starts_with(known))
                .then_some(Self { resets_ms: None }),
            HarnessKind::ClaudeCode => {
                let rest = CLAUDE.iter().find_map(|known| {
                    let rest = text.strip_prefix(known)?;
                    let whole = rest.is_empty()
                        || rest.starts_with(" \u{b7} ")
                        || rest.starts_with('|')
                        || rest.starts_with('\n');
                    whole.then_some(rest)
                })?;
                let resets_ms = claude_reset(rest, now_ms)
                    .filter(|at| *at > now_ms && *at - now_ms <= MAX_WAIT_MS);
                Some(Self { resets_ms })
            }
            _ => None,
        }
    }
}

/// The reset time after a Claude Code message: `|<Unix seconds>`, or
/// `resets 11am (UTC)` and `resets Feb 4, 12:30pm (UTC)`. A time in another
/// zone, or in none, is not read.
fn claude_reset(rest: &str, now_ms: u64) -> Option<u64> {
    if let Some(seconds) = rest.strip_prefix('|') {
        return seconds.trim().parse::<u64>().ok()?.checked_mul(1000);
    }
    let (_, after) = rest.split_once("resets ")?;
    let (when, _) = after.split_once(" (UTC)")?;
    let (year, month, _) = civil(now_ms);
    if let Some((date, time)) = when.split_once(", ") {
        let (name, day) = date.split_once(' ')?;
        let named = 1 + i64::try_from(MONTHS.iter().position(|m| *m == name)?).ok()?;
        // A date in an earlier month is one of next year.
        let year = year + i64::from(named < month);
        return Some(day_start(year, named, day.parse().ok()?)? + clock(time)?);
    }
    let today = now_ms - now_ms % DAY_MS + clock(when)?;
    // A time that just passed is the reset itself, not tomorrow's.
    let next = if today > now_ms {
        today
    } else {
        today + DAY_MS
    };
    (next - now_ms <= DAY_MS - HOUR_MS).then_some(next)
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `11am` or `3:45pm` as milliseconds into the day.
fn clock(text: &str) -> Option<u64> {
    let (time, noon) = match text.strip_suffix("am") {
        Some(time) => (time, 0),
        None => (text.strip_suffix("pm")?, 12),
    };
    let (hour, minute) = time.split_once(':').unwrap_or((time, "0"));
    let (hour, minute): (u64, u64) = (hour.parse().ok()?, minute.parse().ok()?);
    ((1..=12).contains(&hour) && minute < 60)
        .then_some((hour % 12 + noon) * HOUR_MS + minute * 60_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabric_core::time::parse_iso_utc;

    fn at(text: &str) -> u64 {
        parse_iso_utc(text).unwrap()
    }

    fn read(kind: &HarnessKind, text: &str) -> Option<UsageLimit> {
        UsageLimit::read(kind, text, at("2026-12-27T09:30:00.000Z"))
    }

    const fn until(resets_ms: Option<u64>) -> UsageLimit {
        UsageLimit { resets_ms }
    }

    #[test]
    fn a_message_of_an_empty_account_is_a_limit() {
        for text in [
            "You\u{2019}ve hit your usage limit. Try again later.",
            "You\u{2019}ve hit your usage limit. Try again at 3:45 PM.",
            "You\u{2019}ve hit your usage limit. Upgrade to Plus to continue using Codex (https://chatgpt.com/explore/plus), or try again at Dec 29th, 2026 9:00 AM.",
            "Quota exceeded. Check your plan and billing details.",
            "Your workspace is out of credits. Add credits to continue.",
            "You hit your spend cap set in your workspace. Increase your spend cap to continue.",
        ] {
            assert_eq!(read(&HarnessKind::Codex, text), Some(until(None)), "{text}");
        }
        for text in [
            "You've hit your session limit \u{b7} resets 3:45pm",
            "You've hit your weekly limit \u{b7} resets Mon 12:00am",
            "You've hit your limit \u{b7} resets 4pm (Asia/Kuala_Lumpur)",
            "You've hit your monthly spend limit \u{b7} raise it at https://claude.ai/settings/usage",
            "Credit balance is too low",
            "Credit balance too low \u{b7} Add funds: https://platform.claude.com/settings/billing",
            "spend limit reached \u{b7} resets Dec 1",
        ] {
            assert_eq!(
                read(&HarnessKind::ClaudeCode, text),
                Some(until(None)),
                "{text}"
            );
        }
    }

    #[test]
    fn any_other_failure_is_ordinary() {
        for text in [
            "You\u{2019}ve hit your usage limit for codex_other. Switch to another model now, or try again later.",
            "exceeded retry limit, last status: 429 Too Many Requests",
            "Selected model is at capacity. Please try a different model.",
            "The test says: You've hit your usage limit.",
            "the turn failed",
            "",
        ] {
            assert_eq!(read(&HarnessKind::Codex, text), None, "{text}");
        }
        for text in [
            "You've hit your Opus limit \u{b7} resets 3:45pm",
            "You've hit your Sonnet limit \u{b7} resets 3:45pm",
            "You've hit your limit of patience",
            "API Error: Server is temporarily limiting requests (not your usage limit)",
            "API Error: Request rejected (429)",
            "Context limit reached \u{b7} /compact or /clear to continue",
            "You've used 85% of your session limit \u{b7} resets 3:45pm",
        ] {
            assert_eq!(read(&HarnessKind::ClaudeCode, text), None, "{text}");
        }
        assert_eq!(read(&HarnessKind::Pi, "You've hit your limit"), None);
    }

    #[test]
    fn only_a_reset_time_that_reads_safely_is_used() {
        for (text, expected) in [
            ("11am (UTC)", Some("2026-12-27T11:00:00.000Z")),
            ("3:45pm (UTC)", Some("2026-12-27T15:45:00.000Z")),
            ("12am (UTC)", Some("2026-12-28T00:00:00.000Z")),
            ("Jan 2, 12:30pm (UTC)", Some("2027-01-02T12:30:00.000Z")),
            // The reset that just passed, a day too far, and nonsense.
            ("9:30am (UTC)", None),
            ("9:15am (UTC)", None),
            ("Feb 4, 12pm (UTC)", None),
            ("Dec 1, 12pm (UTC)", None),
            ("Feb 30, 12pm (UTC)", None),
            ("13pm (UTC)", None),
            ("soon (UTC)", None),
            ("11am (Europe/Warsaw)", None),
        ] {
            let text = format!("You've hit your limit \u{b7} resets {text}");
            assert_eq!(
                read(&HarnessKind::ClaudeCode, &text),
                Some(until(expected.map(at))),
                "{text}"
            );
        }
        let seconds = |at_ms: u64| format!("Claude AI usage limit reached|{}", at_ms / 1000);
        let soon = at("2026-12-27T14:00:00.000Z");
        let claude = HarnessKind::ClaudeCode;
        assert_eq!(read(&claude, &seconds(soon)), Some(until(Some(soon))));
        assert_eq!(
            read(&claude, &seconds(soon + 9 * DAY_MS)),
            Some(until(None))
        );
        assert_eq!(
            read(&claude, "Claude AI usage limit reached|0"),
            Some(until(None))
        );
        assert_eq!(
            read(
                &claude,
                &format!("Claude AI usage limit reached|{}", u64::MAX)
            ),
            Some(until(None))
        );
    }
}
