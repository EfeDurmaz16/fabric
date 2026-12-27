//! UTC times as text, for a message or a report.
//!
//! Invariant: a time is Unix milliseconds everywhere else; this module
//! only prints one and reads back what it printed, in UTC and in the
//! proleptic Gregorian calendar, so it needs no time zone data.

const DAY_MS: u64 = 86_400_000;

/// Milliseconds since the Unix epoch as an ISO 8601 time in UTC, such as
/// `2026-11-08T09:30:00.250Z`.
#[must_use]
pub fn iso_utc(ms: u64) -> String {
    let (year, month, day) = civil(ms);
    let rest = ms % DAY_MS / 1000;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        ms % 1000
    )
}

/// The time `text` names in the form [`iso_utc`] prints; `None` for any
/// other text.
#[must_use]
pub fn parse_iso_utc(text: &str) -> Option<u64> {
    let number = |from: usize, to: usize| text.get(from..to)?.parse::<u32>().ok();
    let day = day_start(
        i64::from(number(0, 4)?),
        number(5, 7)?.into(),
        number(8, 10)?.into(),
    )?;
    let seconds = number(11, 13)? * 3600 + number(14, 16)? * 60 + number(17, 19)?;
    let ms = day.checked_add(u64::from(seconds) * 1000 + u64::from(number(20, 23)?))?;
    (iso_utc(ms) == text).then_some(ms)
}

/// The year, month and day in UTC that `ms` falls on.
#[must_use]
pub fn civil(ms: u64) -> (i64, i64, i64) {
    // Howard Hinnant's days-to-civil, for the proleptic Gregorian calendar.
    let z = i64::try_from(ms / DAY_MS).unwrap_or(i64::MAX) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// The first millisecond in UTC of a day; `None` when there is no such day
/// or it is before 1970.
#[must_use]
pub fn day_start(year: i64, month: i64, day: i64) -> Option<u64> {
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // The inverse of `civil`, by the same author.
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let ms = u64::try_from(era * 146_097 + doe - 719_468).ok()? * DAY_MS;
    // The 31st of a shorter month is a day of the next one.
    (civil(ms) == (year, month, day)).then_some(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_prints_in_utc_and_reads_back() {
        for (ms, text) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (1_794_151_814_167, "2026-11-08T15:30:14.167Z"),
            (951_782_400_000, "2000-02-29T00:00:00.000Z"),
        ] {
            assert_eq!(iso_utc(ms), text);
            assert_eq!(parse_iso_utc(text), Some(ms));
        }
        for bad in [
            "",
            "2026-02-30T00:00:00.000Z",
            "2026-11-08T24:00:00.000Z",
            "2026-11-08T15:30:14.167",
            "2026-11-08T15:30:14.167Z and more",
            "2026-11-08 15:30:14.167Z",
            "+026-11-08T15:30:14.167Z",
        ] {
            assert_eq!(parse_iso_utc(bad), None, "{bad}");
        }
        assert_eq!(day_start(2027, 2, 29), None);
        assert_eq!(day_start(1969, 12, 31), None);
    }
}
