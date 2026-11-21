//! Numbers of the date and time input types (HTML §4.10.5.1.7–11): the
//! conversions between their strings and numbers (`valueAsNumber`), and
//! their default steps, step scale factors and step bases.

use crate::types::InputType;
use crate::value::{is_valid_date, is_valid_month, is_valid_time, is_valid_week};

const DAY_MS: f64 = 86_400_000.0;

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day number (inverse of [`days_from_civil`]).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn date_ms(s: &str) -> Option<f64> {
    if !is_valid_date(s) {
        return None;
    }
    let mut it = s.rsplitn(3, '-');
    let d: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let y: i64 = it.next()?.parse().ok()?;
    Some(days_from_civil(y, m, d) as f64 * DAY_MS)
}

fn time_ms(s: &str) -> Option<f64> {
    if !is_valid_time(s) {
        return None;
    }
    let mut it = s.split(':');
    let h: f64 = it.next()?.parse().ok()?;
    let m: f64 = it.next()?.parse().ok()?;
    let sec: f64 = it.next().map_or(Some(0.0), |x| x.parse().ok())?;
    Some(((h * 60.0 + m) * 60.0 + sec) * 1000.0)
}

/// The ISO week-day (Monday = 0) of a day number.
fn weekday(days: i64) -> i64 {
    (days + 3).rem_euclid(7)
}

/// The day number of the Monday of ISO week 1 of `year`.
fn week1_monday(year: i64) -> i64 {
    let jan4 = days_from_civil(year, 1, 4);
    jan4 - weekday(jan4)
}

fn weeks_in_year(year: i64) -> i64 {
    (week1_monday(year + 1) - week1_monday(year)) / 7
}

/// Parses the string of a date/time type into its number (ms since the
/// epoch, months since 1970-01 for `month`, ms since midnight for `time`).
pub fn parse(ty: InputType, s: &str) -> Option<f64> {
    match ty {
        InputType::Date => date_ms(s),
        InputType::Month => {
            if !is_valid_month(s) {
                return None;
            }
            let (y, m) = s.rsplit_once('-')?;
            let (y, m): (i64, i64) = (y.parse().ok()?, m.parse().ok()?);
            Some(((y - 1970) * 12 + m - 1) as f64)
        }
        InputType::Week => {
            if !is_valid_week(s) {
                return None;
            }
            let (y, w) = s.rsplit_once("-W")?;
            let (y, w): (i64, i64) = (y.parse().ok()?, w.parse().ok()?);
            if w > weeks_in_year(y) {
                return None;
            }
            Some((week1_monday(y) + (w - 1) * 7) as f64 * DAY_MS)
        }
        InputType::Time => time_ms(s),
        InputType::DatetimeLocal => {
            let s = s.replacen(' ', "T", 1);
            let (d, t) = s.split_once('T')?;
            Some(date_ms(d)? + time_ms(t)?)
        }
        _ => None,
    }
}

fn two(n: i64) -> String {
    format!("{n:02}")
}

fn year(y: i64) -> String {
    format!("{y:04}")
}

fn time_string(ms: f64) -> String {
    let total = ms.rem_euclid(DAY_MS).round() as i64;
    let (h, rest) = (total / 3_600_000, total % 3_600_000);
    let (m, rest) = (rest / 60_000, rest % 60_000);
    let (s, milli) = (rest / 1000, rest % 1000);
    let mut out = format!("{}:{}", two(h), two(m));
    if s != 0 || milli != 0 {
        out.push(':');
        out.push_str(&two(s));
        if milli != 0 {
            let f = format!("{milli:03}");
            out.push('.');
            out.push_str(f.trim_end_matches('0'));
        }
    }
    out
}

/// Serializes a number of a date/time type back into its string.
pub fn serialize(ty: InputType, v: f64) -> Option<String> {
    if !v.is_finite() {
        return None;
    }
    Some(match ty {
        InputType::Date => {
            let (y, m, d) = civil_from_days((v / DAY_MS).floor() as i64);
            if y < 1 {
                return None;
            }
            format!("{}-{}-{}", year(y), two(m), two(d))
        }
        InputType::Month => {
            let months = v.floor() as i64;
            let y = 1970 + months.div_euclid(12);
            if y < 1 {
                return None;
            }
            format!("{}-{}", year(y), two(months.rem_euclid(12) + 1))
        }
        InputType::Week => {
            let days = (v / DAY_MS).floor() as i64;
            let monday = days - weekday(days);
            let (cy, _, _) = civil_from_days(monday + 3);
            let w = (monday - week1_monday(cy)) / 7 + 1;
            if cy < 1 {
                return None;
            }
            format!("{}-W{}", year(cy), two(w))
        }
        InputType::Time => time_string(v),
        InputType::DatetimeLocal => {
            let days = (v / DAY_MS).floor();
            let (y, m, d) = civil_from_days(days as i64);
            if y < 1 {
                return None;
            }
            format!(
                "{}-{}-{}T{}",
                year(y),
                two(m),
                two(d),
                time_string(v - days * DAY_MS)
            )
        }
        _ => return None,
    })
}

/// Whether `ty` is a date/time type with a numeric value.
pub fn is_datetime(ty: InputType) -> bool {
    matches!(
        ty,
        InputType::Date
            | InputType::Month
            | InputType::Week
            | InputType::Time
            | InputType::DatetimeLocal
    )
}

/// The default step, the step scale factor (what one unit of the `step`
/// attribute is worth) and the default step base of a date/time type.
pub fn step_params(ty: InputType) -> (f64, f64, f64) {
    match ty {
        InputType::Date => (1.0, DAY_MS, 0.0),
        InputType::Month => (1.0, 1.0, 0.0),
        InputType::Week => (1.0, 7.0 * DAY_MS, -259_200_000.0),
        InputType::Time | InputType::DatetimeLocal => (60.0, 1000.0, 0.0),
        _ => (1.0, 1.0, 0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        assert_eq!(
            parse(InputType::Date, "2019-12-10"),
            Some(1_575_936_000_000.0)
        );
        assert_eq!(
            serialize(InputType::Date, 1_575_936_000_000.0).as_deref(),
            Some("2019-12-10")
        );
        assert_eq!(parse(InputType::Month, "1970-03"), Some(2.0));
        assert_eq!(serialize(InputType::Month, 2.0).as_deref(), Some("1970-03"));
        assert_eq!(parse(InputType::Week, "1970-W01"), Some(-259_200_000.0));
        assert_eq!(
            serialize(InputType::Week, -259_200_000.0).as_deref(),
            Some("1970-W01")
        );
        assert_eq!(parse(InputType::Week, "2021-W53"), None);
        assert!(parse(InputType::Week, "2020-W53").is_some());
        assert_eq!(parse(InputType::Time, "01:02:03.5"), Some(3_723_500.0));
        assert_eq!(
            serialize(InputType::Time, 3_723_500.0).as_deref(),
            Some("01:02:03.5")
        );
        assert_eq!(
            serialize(InputType::Time, 3_720_000.0).as_deref(),
            Some("01:02")
        );
        assert_eq!(
            parse(InputType::DatetimeLocal, "1970-01-02T00:00"),
            Some(86_400_000.0)
        );
        assert_eq!(
            serialize(InputType::DatetimeLocal, 86_460_000.0).as_deref(),
            Some("1970-01-02T00:01")
        );
    }
}
