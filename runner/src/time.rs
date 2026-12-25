//! Local dates and times without a zone, as meeting-assistant writes them in file names and `since` holds them.

use std::fmt;

use crate::error::{Error, Result};

/// Ordered by time: the fields compare from the year down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl LocalTime {
    /// None when a field is out of range, such as on 2026-02-30.
    pub fn new(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> Option<LocalTime> {
        let valid = (1..=12).contains(&month)
            && (1..=days_in_month(year, month)).contains(&day)
            && hour < 24
            && minute < 60
            && second < 60;
        valid.then_some(LocalTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
        })
    }

    /// Parses what Python's `datetime.isoformat` writes for a local time: `YYYY-MM-DD`, optionally followed by
    /// `T` or a space and `HH`, `HH:MM`, `HH:MM:SS` or `HH:MM:SS.ffffff`. Fractions of a second are dropped.
    /// A time with a zone is refused, because it is compared with the local times in file names.
    pub fn parse_iso(text: &str) -> Option<LocalTime> {
        let (date, time) = match text.split_once(['T', ' ']) {
            Some((date, time)) => (date, Some(time)),
            None => (text, None),
        };
        let [year, month, day] = three_numbers(date, '-', [4, 2, 2])?;
        let [hour, minute, second] = match time {
            Some(time) => clock(time)?,
            None => [0, 0, 0],
        };
        LocalTime::new(i32::try_from(year).ok()?, month, day, hour, minute, second)
    }

    /// `2026-11-29 20:54:50`, with the given separator between the date and the time.
    pub fn format(&self, separator: char) -> String {
        format!(
            "{:04}-{:02}-{:02}{separator}{:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

impl fmt::Display for LocalTime {
    /// The ISO form, as Python's `isoformat` writes it: `2026-11-29T20:54:50`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format('T'))
    }
}

/// `text` as three numbers of the given widths separated by `separator`, such as `2026-11-29`.
pub(crate) fn three_numbers(text: &str, separator: char, widths: [usize; 3]) -> Option<[u32; 3]> {
    let mut parts = text.split(separator);
    let mut numbers = [0; 3];
    for (number, width) in numbers.iter_mut().zip(widths) {
        let part = parts.next()?;
        if part.len() != width || !digits_only(part) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

/// `HH`, `HH:MM`, `HH:MM:SS` or `HH:MM:SS.fff[fff]`.
fn clock(text: &str) -> Option<[u32; 3]> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (text, None),
    };
    if fraction.is_some_and(|f| (f.len() != 3 && f.len() != 6) || !digits_only(f)) {
        return None;
    }
    let parts: Vec<&str> = whole.split(':').collect();
    if parts.len() > 3
        || (fraction.is_some() && parts.len() != 3)
        || parts.iter().any(|part| part.len() != 2 || !digits_only(part))
    {
        return None;
    }
    let mut numbers = [0; 3];
    for (number, part) in numbers.iter_mut().zip(&parts) {
        *number = part.parse().ok()?;
    }
    Some(numbers)
}

fn digits_only(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month = i64::from(month);
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = shifted_month + if shifted_month < 10 { 3 } else { -9 };
    let year = year + if month <= 2 { 1 } else { 0 };
    (year, month as u32, day as u32)
}

/// The UTC epoch second of a civil time, in the proleptic Gregorian calendar.
pub(crate) fn utc_epoch(local: LocalTime) -> i64 {
    days_from_civil(local.year, local.month, local.day) * 86_400
        + i64::from(local.hour) * 3_600
        + i64::from(local.minute) * 60
        + i64::from(local.second)
}

pub(crate) fn parse_timestamp(text: &str) -> Option<i64> {
    let text = text.as_bytes();
    let whole = std::str::from_utf8(text.get(..19)?).ok()?;
    let local = LocalTime::parse_iso(whole)?;
    let mut rest = std::str::from_utf8(text.get(19..)?).ok()?;
    let mut millis = 0i64;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        for (position, digit) in fraction.bytes().take(digits.min(3)).enumerate() {
            millis += i64::from(digit - b'0') * 10_i64.pow(2 - position as u32);
        }
        rest = &fraction[digits..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ => {
            let (sign, rest) = match rest.as_bytes().first()? {
                b'+' => (1, rest.get(1..)?),
                b'-' => (-1, rest.get(1..)?),
                _ => return None,
            };
            let (hour, minute) = rest.split_once(':')?;
            if hour.len() != 2
                || minute.len() != 2
                || !hour.bytes().chain(minute.bytes()).all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            let (hour, minute): (i64, i64) = (hour.parse().ok()?, minute.parse().ok()?);
            if hour >= 24 || minute >= 60 {
                return None;
            }
            sign * (hour * 3600 + minute * 60)
        }
    };
    let seconds = utc_epoch(local).checked_sub(offset)?;
    seconds.checked_mul(1000)?.checked_add(millis)
}

pub(crate) fn timestamp(millis: i64) -> Result<String> {
    let seconds = millis.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let year = i32::try_from(year).map_err(|_| Error::new("recording timestamp is out of range"))?;
    let date = LocalTime::new(
        year,
        month,
        day,
        (of_day / 3_600) as u32,
        (of_day % 3_600 / 60) as u32,
        (of_day % 60) as u32,
    )
    .ok_or_else(|| Error::new("invalid recording timestamp"))?;
    Ok(format!("{date}.{:03}Z", millis.rem_euclid(1000)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> LocalTime {
        LocalTime::new(year, month, day, hour, minute, second).unwrap()
    }

    #[test]
    fn the_iso_forms_python_writes_are_read() {
        assert_eq!(
            LocalTime::parse_iso("2026-11-29T20:54:50"),
            Some(at(2026, 11, 29, 20, 54, 50))
        );
        assert_eq!(
            LocalTime::parse_iso("2026-11-29 20:54"),
            Some(at(2026, 11, 29, 20, 54, 0))
        );
        assert_eq!(LocalTime::parse_iso("2026-11-29T20"), Some(at(2026, 11, 29, 20, 0, 0)));
        assert_eq!(LocalTime::parse_iso("2026-11-29"), Some(at(2026, 11, 29, 0, 0, 0)));
        assert_eq!(
            LocalTime::parse_iso("2026-11-29T20:54:50.123456"),
            Some(at(2026, 11, 29, 20, 54, 50))
        );
    }

    #[test]
    fn a_zone_or_an_impossible_date_is_refused() {
        for text in [
            "2026-11-29T20:54:50+09:00",
            "2026-11-29T20:54:50Z",
            "2026-02-30",
            "2026-13-01",
            "29/11/2026",
        ] {
            assert_eq!(LocalTime::parse_iso(text), None, "{text}");
        }
    }

    #[test]
    fn times_order_by_date_then_time_and_print_as_iso() {
        assert!(at(2026, 11, 29, 9, 0, 0) < at(2026, 11, 29, 10, 0, 0));
        assert!(at(2026, 11, 28, 23, 0, 0) < at(2026, 11, 29, 0, 0, 0));
        assert_eq!(at(2026, 1, 2, 3, 4, 5).to_string(), "2026-01-02T03:04:05");
        assert_eq!(at(2024, 2, 29, 0, 0, 0).day, 29);
    }
    #[test]
    fn civil_dates_convert_to_epoch_seconds() {
        assert_eq!(utc_epoch(at(1970, 1, 1, 0, 0, 0)), 0);
        assert_eq!(utc_epoch(at(1969, 12, 31, 23, 59, 59)), -1);
        assert_eq!(utc_epoch(at(1900, 1, 1, 0, 0, 0)), -2_208_988_800);
        assert_eq!(utc_epoch(at(2000, 1, 1, 0, 0, 0)), 946_684_800);
        assert_eq!(utc_epoch(at(2000, 2, 29, 0, 0, 0)), 951_782_400);
        assert_eq!(utc_epoch(at(2026, 1, 2, 10, 0, 0)), 1_767_348_000);
        assert_eq!(utc_epoch(at(2400, 2, 29, 0, 0, 0)), 13_574_563_200);
    }

    #[test]
    fn leap_centuries_follow_the_gregorian_rule() {
        assert!(LocalTime::new(1900, 2, 29, 0, 0, 0).is_none());
        assert!(LocalTime::new(2000, 2, 29, 0, 0, 0).is_some());
        assert!(LocalTime::new(2100, 2, 29, 0, 0, 0).is_none());
        assert!(LocalTime::new(2400, 2, 29, 0, 0, 0).is_some());
        assert_eq!(utc_epoch(at(1900, 3, 1, 0, 0, 0)), -2_203_891_200);
        assert_eq!(utc_epoch(at(2100, 3, 1, 0, 0, 0)), 4_107_542_400);
        assert_eq!(
            timestamp(utc_epoch(at(2000, 2, 29, 0, 0, 0)) * 1000).unwrap(),
            "2000-02-29T00:00:00.000Z"
        );
        assert_eq!(
            timestamp(utc_epoch(at(2100, 3, 1, 0, 0, 0)) * 1000).unwrap(),
            "2100-03-01T00:00:00.000Z"
        );
    }

    #[test]
    fn timestamps_keep_three_fractional_digits_and_handle_negative_subsecond_values() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_timestamp("2026-01-02T10:00:00Z"), Some(1_767_348_000_000));
        assert_eq!(parse_timestamp("1970-01-01T00:00:00.5Z"), Some(500));
        assert_eq!(parse_timestamp("1970-01-01T00:00:00.05Z"), Some(50));
        assert_eq!(parse_timestamp("1970-01-01T00:00:00.12Z"), Some(120));
        assert_eq!(parse_timestamp("1970-01-01T00:00:00.005Z"), Some(5));
        assert_eq!(parse_timestamp("1970-01-01T00:00:00.123456Z"), Some(123));
        assert_eq!(parse_timestamp("1969-12-31T23:59:59.999Z"), Some(-1));
        assert_eq!(parse_timestamp("1969-12-31T23:59:58.999Z"), Some(-1001));
        assert_eq!(parse_timestamp("1969-12-31T23:59:59.1239Z"), Some(-877));
        assert_eq!(timestamp(0).unwrap(), "1970-01-01T00:00:00.000Z");
        assert_eq!(timestamp(-1).unwrap(), "1969-12-31T23:59:59.999Z");
        assert_eq!(timestamp(-1000).unwrap(), "1969-12-31T23:59:59.000Z");
        assert_eq!(timestamp(-1001).unwrap(), "1969-12-31T23:59:58.999Z");
        assert_eq!(timestamp(1_767_348_000_123).unwrap(), "2026-01-02T10:00:00.123Z");
    }

    #[test]
    fn offsets_roll_across_the_turn_of_a_year() {
        let tokyo = parse_timestamp("2026-01-01T00:30:00+09:00").unwrap();
        let utc = parse_timestamp("2025-12-31T15:30:00Z").unwrap();
        assert_eq!(tokyo, utc);
        assert_eq!(timestamp(tokyo).unwrap(), "2025-12-31T15:30:00.000Z");
        let west = parse_timestamp("2025-12-31T23:30:00-02:00").unwrap();
        assert_eq!(west, parse_timestamp("2026-01-01T01:30:00Z").unwrap());
        assert_eq!(timestamp(west).unwrap(), "2026-01-01T01:30:00.000Z");
        assert_eq!(
            parse_timestamp("2026-11-29T20:54:50.123+09:00"),
            parse_timestamp("2026-11-29T11:54:50.123Z")
        );
    }

    #[test]
    fn the_fixture_start_plus_its_duration_has_the_expected_end() {
        let start = parse_timestamp("2026-01-02T10:00:00Z").unwrap();
        let end = start.checked_add(360_000).unwrap();
        assert_eq!(timestamp(start).unwrap(), "2026-01-02T10:00:00.000Z");
        assert_eq!(timestamp(end).unwrap(), "2026-01-02T10:06:00.000Z");
    }

    #[test]
    fn malformed_timestamps_are_refused() {
        for text in [
            "2026-01-02T10:00:00",
            "2026-01-02T10:00:00.Z",
            "2026-01-02T10:00:00+24:00",
            "2026-01-02T10:00:00+09:60",
        ] {
            assert_eq!(parse_timestamp(text), None, "{text}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn civil_conversion_agrees_with_libc_over_a_wide_range_of_days() {
        for days in -600_000i64..=600_000 {
            let (year, month, day) = civil_from_days(days);
            let year = i32::try_from(year).unwrap();
            let local = LocalTime::new(year, month, day, 0, 0, 0).unwrap();
            assert_eq!(utc_epoch(local), days * 86_400, "{year}-{month}-{day}");
            if year >= 1900 {
                // Apple's timegm returns -1 for every year before 1900, so compare it only from 1900 on.
                let mut tm: libc::tm = unsafe { std::mem::zeroed() };
                tm.tm_year = year - 1900;
                tm.tm_mon = month as i32 - 1;
                tm.tm_mday = day as i32;
                // SAFETY: timegm updates only tm and libc's time-zone state.
                let epoch = unsafe { libc::timegm(&mut tm) };
                assert_eq!(epoch, days * 86_400, "{year}-{month}-{day}");
            }
            let seconds = days * 86_400;
            let mut back: libc::tm = unsafe { std::mem::zeroed() };
            // SAFETY: gmtime_r writes only into back.
            let converted = unsafe { libc::gmtime_r(&seconds, &mut back) };
            assert!(!converted.is_null());
            assert_eq!(
                (back.tm_year + 1900, (back.tm_mon + 1) as u32, back.tm_mday as u32),
                (year, month, day)
            );
        }
    }
}
