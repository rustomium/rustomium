//! Time zones: the host's local time zone, IANA identifier handling and
//! UTC offsets (shared by `Date`, `Intl.DateTimeFormat` and `Temporal.Now`).
//!
//! The local time zone is, in order: the embedder override
//! ([`set_default_time_zone`], used e.g. by the test262 runner to stay
//! deterministic), the `TZ` environment variable, the operating system's
//! zone (via `iana-time-zone`), and finally `UTC`.
//!
//! Named (IANA) zones need the time zone database bundled with `temporal_rs`
//! (Cargo features `temporal` or `intl`). Without it only `UTC` and offset
//! zones (`+05:30`) are known, so the local time zone is `UTC` unless the
//! embedder or `TZ` selects an offset zone.

use std::sync::{OnceLock, RwLock};

#[cfg(feature = "intl")]
use icu_time::zone::iana::IanaParserExtended;
#[cfg(any(feature = "intl", feature = "temporal"))]
use temporal_rs::{TimeZone, ZonedDateTime};

static OVERRIDE: RwLock<Option<String>> = RwLock::new(None);
static HOST: OnceLock<String> = OnceLock::new();

/// Forces the local time zone (process-wide); `None` restores detection.
pub fn set_default_time_zone(tz: Option<&str>) {
    let v = tz.and_then(|t| available_named_time_zone(t).or_else(|| offset_zone_name(t)));
    if let Ok(mut g) = OVERRIDE.write() {
        *g = v;
    }
}

/// The IANA identifier (or `UTC`) of the local time zone.
pub(crate) fn local_time_zone() -> String {
    if let Ok(g) = OVERRIDE.read()
        && let Some(v) = g.as_ref()
    {
        return v.clone();
    }
    HOST.get_or_init(detect_host_time_zone).clone()
}

fn detect_host_time_zone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim().trim_start_matches(':');
        if let Some(name) = available_named_time_zone(tz) {
            return name;
        }
        // POSIX-style `TZ=/usr/share/zoneinfo/Europe/Paris`.
        if let Some(i) = tz.find("zoneinfo/")
            && let Some(name) = available_named_time_zone(&tz[i + 9..])
        {
            return name;
        }
    }
    if let Ok(tz) = iana_time_zone::get_timezone()
        && let Some(name) = available_named_time_zone(&tz)
    {
        return name;
    }
    "UTC".to_string()
}

/// GetAvailableNamedTimeZoneIdentifier: the case-normalized identifier of
/// a named zone (links are kept; `Etc/UTC`-style names become `UTC`).
#[cfg(feature = "intl")]
pub(crate) fn available_named_time_zone(name: &str) -> Option<String> {
    if name.is_empty() || !name.is_ascii() {
        return None;
    }
    if name.eq_ignore_ascii_case("UTC") {
        return Some("UTC".to_string());
    }
    let p = IanaParserExtended::new().parse(name);
    if p.time_zone == icu_time::TimeZone::UNKNOWN {
        return None;
    }
    // Only names that temporal_rs can also resolve.
    TimeZone::try_from_identifier_str(p.normalized).ok()?;
    Some(p.normalized.to_string())
}

/// GetAvailableNamedTimeZoneIdentifier without ICU4X: the identifier as
/// normalized by the `temporal_rs` time zone database.
#[cfg(all(feature = "temporal", not(feature = "intl")))]
pub(crate) fn available_named_time_zone(name: &str) -> Option<String> {
    if name.is_empty() || !name.is_ascii() || parse_offset_minutes(name).is_some() {
        return None;
    }
    if name.eq_ignore_ascii_case("UTC") {
        return Some("UTC".to_string());
    }
    TimeZone::try_from_identifier_str(name)
        .ok()?
        .identifier()
        .ok()
}

/// Without a time zone database only `UTC` is a named zone.
#[cfg(not(any(feature = "intl", feature = "temporal")))]
pub(crate) fn available_named_time_zone(name: &str) -> Option<String> {
    name.eq_ignore_ascii_case("UTC").then(|| "UTC".to_string())
}

/// The primary (link-resolved) identifier of a named zone.
#[cfg(feature = "intl")]
pub(crate) fn primary_time_zone(name: &str) -> String {
    let n = available_named_time_zone(name).unwrap_or_else(|| name.to_string());
    if n == "UTC" {
        return n;
    }
    let p = IanaParserExtended::new().parse(&n);
    let c = p.canonical.to_string();
    if c == "Etc/UTC" || c == "Etc/GMT" {
        "UTC".to_string()
    } else {
        c
    }
}

/// Parses an offset time zone (`±HH`, `±HHMM`, `±HH:MM`) to minutes.
pub(crate) fn parse_offset_minutes(s: &str) -> Option<i32> {
    let b = s.as_bytes();
    let sign = match b.first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let rest = &s[1..];
    let digits: String = rest.chars().filter(|c| *c != ':').collect();
    if !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (h, m) = match (rest.len(), digits.len()) {
        (2, 2) => (digits.parse::<i32>().ok()?, 0),
        (4, 4) => (
            digits[..2].parse::<i32>().ok()?,
            digits[2..].parse::<i32>().ok()?,
        ),
        (5, 4) if rest.as_bytes()[2] == b':' => (
            digits[..2].parse::<i32>().ok()?,
            digits[2..].parse::<i32>().ok()?,
        ),
        _ => return None,
    };
    if h > 23 || m > 59 {
        return None;
    }
    Some(sign * (h * 60 + m))
}

/// The normalized `±HH:MM` form of an offset zone.
pub(crate) fn offset_zone_name(s: &str) -> Option<String> {
    let m = parse_offset_minutes(s)?;
    Some(format_offset(m))
}

/// `±HH:MM` for an offset in minutes.
pub(crate) fn format_offset(m: i32) -> String {
    let sign = if m < 0 { '-' } else { '+' };
    let a = m.abs();
    format!("{sign}{:02}:{:02}", a / 60, a % 60)
}

/// The UTC offset (ms) of zone `tz` at epoch milliseconds `t`.
pub(crate) fn offset_ms(tz: &str, t: f64) -> f64 {
    if tz == "UTC" || !t.is_finite() {
        return 0.0;
    }
    if let Some(m) = parse_offset_minutes(tz) {
        return f64::from(m) * 60_000.0;
    }
    named_offset_ms(tz, t)
}

#[cfg(not(any(feature = "intl", feature = "temporal")))]
fn named_offset_ms(_tz: &str, _t: f64) -> f64 {
    0.0
}

/// The offsets [`named_offset_ms`] computed last, per thread: a zone lookup
/// in the time zone database takes a few hundred nanoseconds, and `Date`'s
/// local getters ask for the offset of the same few instants again and
/// again (every getter of a date, and up to five lookups per local time).
#[cfg(any(feature = "intl", feature = "temporal"))]
struct OffsetCache {
    tz: String,
    /// Direct-mapped: (time value bits, offset ms).
    slots: [(u64, f64); OFFSET_CACHE_SLOTS],
}

#[cfg(any(feature = "intl", feature = "temporal"))]
const OFFSET_CACHE_SLOTS: usize = 64;

#[cfg(any(feature = "intl", feature = "temporal"))]
thread_local! {
    static OFFSET_CACHE: std::cell::RefCell<OffsetCache> = const {
        std::cell::RefCell::new(OffsetCache {
            tz: String::new(),
            // NaN bits never match a key (offsets are only asked for finite times).
            slots: [(f64::NAN.to_bits(), 0.0); OFFSET_CACHE_SLOTS],
        })
    };
}

#[cfg(any(feature = "intl", feature = "temporal"))]
fn named_offset_ms(tz: &str, t: f64) -> f64 {
    let key = t.to_bits();
    let slot = {
        let h = key ^ (key >> 29) ^ (key >> 41);
        (h as usize) % OFFSET_CACHE_SLOTS
    };
    let cached = OFFSET_CACHE.with(|c| {
        let c = c.borrow();
        (c.tz == tz && c.slots[slot].0 == key).then_some(c.slots[slot].1)
    });
    if let Some(v) = cached {
        return v;
    }
    let v = named_offset_ms_uncached(tz, t);
    OFFSET_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.tz != tz {
            c.tz = tz.to_owned();
            c.slots = [(f64::NAN.to_bits(), 0.0); OFFSET_CACHE_SLOTS];
        }
        c.slots[slot] = (key, v);
    });
    v
}

#[cfg(any(feature = "intl", feature = "temporal"))]
fn named_offset_ms_uncached(tz: &str, t: f64) -> f64 {
    let Ok(zone) = TimeZone::try_from_identifier_str(tz) else {
        return 0.0;
    };
    let ns = (t as i128) * 1_000_000;
    match ZonedDateTime::try_new_iso(ns, zone) {
        Ok(z) => (z.offset_nanoseconds() / 1_000_000) as f64,
        Err(_) => 0.0,
    }
}

/// LocalTZA(t, false): the offset to subtract from a local time value.
pub(crate) fn offset_for_local_ms(tz: &str, local: f64) -> f64 {
    if tz == "UTC" || !local.is_finite() {
        return 0.0;
    }
    // Pick the earlier of the candidate instants for ambiguous times and
    // shift forward through gaps (ECMA-262 §21.4.1.25 note).
    let o1 = offset_ms(tz, local);
    let o2 = offset_ms(tz, local - o1);
    if o1 == o2 {
        let before = offset_ms(tz, local - o1 - 3_600_000.0);
        if before != o1 && offset_ms(tz, local - before) == before {
            return before.max(o1);
        }
        return o1;
    }
    let o3 = offset_ms(tz, local - o2);
    if o3 == o2 { o2 } else { o1.max(o2) }
}

/// Every canonical IANA zone (sorted), for `Intl.supportedValuesOf`.
#[cfg(feature = "intl")]
pub(crate) fn available_time_zones() -> Vec<String> {
    let mut v: Vec<String> = IanaParserExtended::new()
        .iter()
        .map(|t| t.canonical.to_string())
        .filter(|s| s != "Etc/Unknown" && s != "Etc/UTC" && s != "Etc/GMT")
        .filter(|s| TimeZone::try_from_identifier_str(s).is_ok())
        .collect();
    v.push("UTC".to_string());
    v.sort();
    v.dedup();
    v
}

/// Canonical zones of a region (`Intl.Locale.prototype.getTimeZones`).
#[cfg(feature = "intl")]
pub(crate) fn time_zones_for_region(region: &str) -> Vec<String> {
    let prefix = region.to_ascii_lowercase();
    let mut v: Vec<String> = IanaParserExtended::new()
        .iter()
        .filter(|t| {
            let id = t.time_zone.as_str();
            id.len() >= 5 && id.starts_with(&prefix)
        })
        .map(|t| t.canonical.to_string())
        .filter(|s| !s.starts_with("Etc/"))
        .collect();
    v.sort();
    v.dedup();
    v
}

#[cfg(all(test, feature = "intl"))]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(
            available_named_time_zone("america/new_york").as_deref(),
            Some("America/New_York")
        );
        assert_eq!(
            available_named_time_zone("Etc/GMT").as_deref(),
            Some("Etc/GMT")
        );
        assert_eq!(available_named_time_zone("utc").as_deref(), Some("UTC"));
        assert_eq!(available_named_time_zone("Mars/Base"), None);
        assert_eq!(offset_zone_name("+0530").as_deref(), Some("+05:30"));
        assert_eq!(offset_zone_name("+05:3"), None);
    }

    #[test]
    fn offsets() {
        // 2020-07-01T00:00:00Z: New York is on EDT (UTC-4).
        assert_eq!(
            offset_ms("America/New_York", 1_593_561_600_000.0),
            -14_400_000.0
        );
        assert_eq!(offset_ms("UTC", 0.0), 0.0);
        // The per-thread cache answers for the zone it was filled for only.
        let t = 1_593_561_600_000.0;
        for _ in 0..2 {
            assert_eq!(offset_ms("America/New_York", t), -14_400_000.0);
            assert_eq!(offset_ms("Europe/Paris", t), 7_200_000.0);
            assert_eq!(
                offset_ms("Europe/Paris", t - 86_400_000.0 * 182.0),
                3_600_000.0
            );
        }
        assert!(!available_time_zones().is_empty());
        assert!(time_zones_for_region("US").contains(&"America/New_York".to_string()));
    }
}
