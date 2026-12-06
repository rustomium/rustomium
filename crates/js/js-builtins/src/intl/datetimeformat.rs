//! `Intl.DateTimeFormat` (ECMA-402 §11) and `Date.prototype.toLocale*String`.
//!
//! Component bags are mapped onto ICU4X semantic field sets
//! (`FieldSetBuilder`), so widths follow CLDR's semantic skeletons; the
//! resolved options report the requested components.

use icu_calendar::{Date, Iso};
use icu_datetime::fieldsets::builder::{DateFields, FieldSetBuilder, ZoneStyle};
use icu_datetime::fieldsets::enums::CompositeFieldSet;
use icu_datetime::options::{Length, SubsecondDigits, TimePrecision, YearStyle};
use icu_datetime::{DateTimeFormatter, DateTimeFormatterPreferences};
use icu_locale::Locale;
use icu_locale::extensions::unicode::{Key, Value as UValue};
use icu_time::zone::{UtcOffset, ZoneNameTimestamp};
use icu_time::{Time, TimeZone, ZonedDateTime};
use oxide_js_vm::{CallCtx, HostClass, JsResult, ObjRef, ObjectKind, PropertyKey, Value, Vm};

use super::numberformat::{FmtPart, join_parts};
use super::{
    alloc_intl, canonicalize_locale_list, coerce_options_to_object, data_of, get_bool_option,
    get_number_option, get_raw, get_string_option, get_type_option, host_slot, is_numbering_system,
    make_service, put, put_str, resolve_locale, set_host_slot, this_data, tz,
};

pub(crate) static CLASS: HostClass = HostClass {
    name: "Intl.DateTimeFormat",
    parent: None,
    exotic: None,
};

const PROTO: &str = "Intl.DateTimeFormat.prototype";

/// Which components a formatting request requires (ToDateTimeOptions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Required {
    Date,
    Time,
    Any,
}

/// Which defaults apply when no component is requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Defaults {
    Date,
    Time,
    All,
}

/// The date-time components of a format (Table 16).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Components {
    weekday: Option<String>,
    era: Option<String>,
    year: Option<String>,
    month: Option<String>,
    day: Option<String>,
    day_period: Option<String>,
    hour: Option<String>,
    minute: Option<String>,
    second: Option<String>,
    fsd: Option<u8>,
    tzn: Option<String>,
}

impl Components {
    fn has_date(&self) -> bool {
        self.weekday.is_some()
            || self.era.is_some()
            || self.year.is_some()
            || self.month.is_some()
            || self.day.is_some()
    }

    fn has_time(&self) -> bool {
        self.day_period.is_some()
            || self.hour.is_some()
            || self.minute.is_some()
            || self.second.is_some()
            || self.fsd.is_some()
    }

    fn is_empty(&self) -> bool {
        !self.has_date() && !self.has_time() && self.tzn.is_none()
    }
}

/// The resolved state of a date-time format.
#[derive(Debug)]
pub(crate) struct DateTimeFormatData {
    locale: String,
    data_locale: Locale,
    calendar: String,
    numbering_system: String,
    time_zone: String,
    hour_cycle: Option<String>,
    comps: Components,
    date_style: Option<String>,
    time_style: Option<String>,
    /// Whether the components were filled in by ToDateTimeOptions defaults.
    defaulted: bool,
}

/// Local calendar fields of an instant (proleptic Gregorian / ISO).
#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalFields {
    pub(crate) year: i32,
    pub(crate) month: u8,
    pub(crate) day: u8,
    pub(crate) hour: u8,
    pub(crate) minute: u8,
    pub(crate) second: u8,
    pub(crate) nanosecond: u32,
}

/// `(year, month, day)` of `days` since the epoch.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The local fields of epoch milliseconds `local_ms` (already offset).
pub(crate) fn local_fields(local_ms: f64) -> LocalFields {
    let day = (local_ms / 86_400_000.0).floor();
    let within = (local_ms - day * 86_400_000.0) as i64;
    let (y, m, d) = civil_from_days(day as i64);
    LocalFields {
        year: y as i32,
        month: m as u8,
        day: d as u8,
        hour: (within / 3_600_000) as u8,
        minute: (within / 60_000 % 60) as u8,
        second: (within / 1000 % 60) as u8,
        nanosecond: (within % 1000) as u32 * 1_000_000,
    }
}

fn set_kw(loc: &mut Locale, k: &str, v: &str) {
    if let (Ok(k), Ok(v)) = (Key::try_from_str(k), UValue::try_from_str(v)) {
        loc.extensions.unicode.keywords.set(k, v);
    }
}

fn opt_eq(o: &Option<String>, v: &str) -> bool {
    o.as_deref() == Some(v)
}

impl DateTimeFormatData {
    /// The ICU4X preferences (calendar, numbering system, hour cycle).
    fn prefs(&self) -> DateTimeFormatterPreferences {
        let mut loc = self.data_locale.clone();
        set_kw(&mut loc, "ca", &self.calendar);
        set_kw(&mut loc, "nu", &self.numbering_system);
        if let Some(hc) = &self.hour_cycle {
            set_kw(&mut loc, "hc", if hc == "h24" { "h23" } else { hc });
        }
        (&loc).into()
    }

    /// The ICU4X field set for components `c` (or the styles).
    fn field_set(&self, c: &Components, with_zone: bool) -> Option<CompositeFieldSet> {
        let mut b = FieldSetBuilder::default();
        if self.date_style.is_some() || self.time_style.is_some() {
            if let Some(ds) = &self.date_style {
                let (mut fields, len) = match ds.as_str() {
                    "full" => (DateFields::YMDE, Length::Long),
                    "long" => (DateFields::YMD, Length::Long),
                    "medium" => (DateFields::YMD, Length::Medium),
                    _ => (DateFields::YMD, Length::Short),
                };
                // Temporal year-month / month-day values.
                if c.has_date() && c.day.is_none() && c.year.is_some() {
                    fields = DateFields::YM;
                } else if c.has_date() && c.year.is_none() && c.day.is_some() {
                    fields = DateFields::MD;
                }
                b.date_fields = Some(fields);
                b.length = Some(len);
            }
            if let Some(ts) = &self.time_style {
                b.time_precision = Some(if ts == "short" {
                    TimePrecision::Minute
                } else {
                    TimePrecision::Second
                });
                if with_zone {
                    match ts.as_str() {
                        "full" => b.zone_style = Some(ZoneStyle::SpecificLong),
                        "long" => b.zone_style = Some(ZoneStyle::SpecificShort),
                        _ => {}
                    }
                }
                if b.length.is_none() {
                    b.length = Some(match ts.as_str() {
                        "full" | "long" => Length::Long,
                        "medium" => Length::Medium,
                        _ => Length::Short,
                    });
                }
            }
            if b.date_fields.is_none() && b.time_precision.is_none() {
                return None;
            }
            return b.build_composite().ok();
        }
        // Date fields.
        let e = c.weekday.is_some();
        let y = c.year.is_some() || c.era.is_some();
        let m = c.month.is_some();
        let d = c.day.is_some();
        b.date_fields = match (y, m, d, e) {
            (false, false, false, false) => None,
            (true, false, false, false) => Some(DateFields::Y),
            (false, true, false, false) => Some(DateFields::M),
            (true, true, false, false) => Some(DateFields::YM),
            (false, false, true, false) => Some(DateFields::D),
            (false, true, true, false) => Some(DateFields::MD),
            (true, _, true, false) => Some(DateFields::YMD),
            (false, false, false, true) => Some(DateFields::E),
            (false, false, true, true) => Some(DateFields::DE),
            (false, true, _, true) => Some(DateFields::MDE),
            (true, _, _, true) => Some(DateFields::YMDE),
        };
        let long = opt_eq(&c.month, "long") || opt_eq(&c.weekday, "long") || opt_eq(&c.era, "long");
        let medium = opt_eq(&c.month, "short")
            || opt_eq(&c.month, "narrow")
            || opt_eq(&c.weekday, "short")
            || opt_eq(&c.weekday, "narrow");
        b.length = Some(if long {
            Length::Long
        } else if medium {
            Length::Medium
        } else if c.month.is_some() || c.day.is_some() {
            Length::Short
        } else {
            Length::Medium
        });
        if c.era.is_some() {
            b.year_style = Some(YearStyle::WithEra);
        } else if opt_eq(&c.year, "numeric") && b.length == Some(Length::Short) {
            b.year_style = Some(YearStyle::Full);
        }
        // Time fields.
        if c.has_time() {
            b.time_precision = Some(if let Some(f) = c.fsd {
                TimePrecision::Subsecond(match f {
                    1 => SubsecondDigits::S1,
                    2 => SubsecondDigits::S2,
                    _ => SubsecondDigits::S3,
                })
            } else if c.second.is_some() {
                TimePrecision::Second
            } else if c.minute.is_some() {
                TimePrecision::Minute
            } else {
                TimePrecision::Hour
            });
        }
        if with_zone && let Some(z) = &c.tzn {
            b.zone_style = Some(match z.as_str() {
                "long" => ZoneStyle::SpecificLong,
                "shortOffset" => ZoneStyle::LocalizedOffsetShort,
                "longOffset" => ZoneStyle::LocalizedOffsetLong,
                "shortGeneric" => ZoneStyle::GenericShort,
                "longGeneric" => ZoneStyle::GenericLong,
                _ => ZoneStyle::SpecificShort,
            });
        }
        if b.date_fields.is_none() && b.time_precision.is_none() && b.zone_style.is_none() {
            return None;
        }
        b.build_composite().ok()
    }

    /// The ICU4X zoned input for local fields.
    fn zoned_input(
        &self,
        f: &LocalFields,
        zone: Option<(i32, i64)>,
    ) -> Option<ZonedDateTime<Iso, icu_time::TimeZoneInfo<icu_time::zone::models::AtTime>>> {
        let date = Date::try_new_iso(f.year, f.month, f.day).ok()?;
        let time = Time::try_new(f.hour, f.minute, f.second, f.nanosecond).ok()?;
        let (off, epoch) = zone.unwrap_or((0, 0));
        let tzid = if self.time_zone == "UTC" {
            TimeZone::from_iana_id("Etc/UTC")
        } else if tz::parse_offset_minutes(&self.time_zone).is_some() {
            TimeZone::UNKNOWN
        } else {
            TimeZone::from_iana_id(&self.time_zone)
        };
        let zinfo = tzid
            .with_offset(UtcOffset::try_from_seconds(off).ok())
            .with_zone_name_timestamp(ZoneNameTimestamp::from_epoch_seconds(epoch));
        Some(ZonedDateTime {
            date,
            time,
            zone: zinfo,
        })
    }

    /// Formats a range of local fields with ICU4X's range formatter.
    fn format_range_fields(
        &self,
        fa: &LocalFields,
        fb: &LocalFields,
        c: &Components,
        za: Option<(i32, i64)>,
        zb: Option<(i32, i64)>,
    ) -> Option<Vec<(&'static str, String, &'static str)>> {
        // Range patterns are only linked for the Gregorian calendar (the
        // per-calendar range data would add ~1.3 MB); other calendars use
        // the generic fallback.
        if !matches!(self.calendar.as_str(), "gregory" | "iso8601") {
            return None;
        }
        let fs = self.field_set(c, za.is_some())?;
        let rf = icu_datetime::range::FixedCalendarDateRangeFormatter::<
            icu_calendar::Gregorian,
            CompositeFieldSet,
        >::try_new(self.prefs(), fs)
        .ok()?;
        let greg = |z: ZonedDateTime<
            Iso,
            icu_time::TimeZoneInfo<icu_time::zone::models::AtTime>,
        >| ZonedDateTime {
            date: z.date.to_calendar(icu_calendar::Gregorian),
            time: z.time,
            zone: z.zone,
        };
        let a = greg(self.zoned_input(fa, za)?);
        // Same zone-name timestamp for both ends, otherwise ICU4X treats the
        // zones as different and never collapses fields.
        let zb = match (za, zb) {
            (Some((_, ea)), Some((ob, _))) => Some((ob, ea)),
            _ => zb,
        };
        let b = greg(self.zoned_input(fb, zb)?);
        let mut sink = DtSink::default();
        let _ = writeable::Writeable::write_to_parts(&rf.format(&a, &b), &mut sink);
        let mut out: Vec<(&'static str, String, &'static str)> = Vec::new();
        for (i, ch) in sink.s.char_indices() {
            let inside = |s: &usize, e: &usize| *s <= i && i < *e;
            let field = sink
                .spans
                .iter()
                .find(|(s, e, c, v)| {
                    inside(s, e) && *c == "datetime" && !matches!(*v, "startRange" | "endRange")
                })
                .map(|(_, _, _, v)| *v);
            let inner = sink
                .spans
                .iter()
                .find(|(s, e, c, _)| inside(s, e) && *c != "datetime")
                .map(|(_, _, _, v)| *v);
            let source = sink
                .spans
                .iter()
                .find(|(s, e, _, v)| inside(s, e) && matches!(*v, "startRange" | "endRange"))
                .map_or("shared", |(_, _, _, v)| *v);
            let ty: &'static str = match (field, inner) {
                (Some("second"), Some("fraction")) => "fractionalSecond",
                (Some("second"), Some("decimal")) => "literal",
                (Some(f), _) => f,
                (None, _) => "literal",
            };
            match out.last_mut() {
                Some((t, v, s)) if *t == ty && *s == source => v.push(ch),
                _ => out.push((ty, ch.to_string(), source)),
            }
        }
        // Apply the same post-processing as single dates, per source.
        let mut result = Vec::new();
        let mut i = 0;
        while i < out.len() {
            let src = out[i].2;
            let mut group: Vec<FmtPart> = Vec::new();
            while i < out.len() && out[i].2 == src {
                group.push((out[i].0, out[i].1.clone()));
                i += 1;
            }
            let f = if src == "endRange" { fb } else { fa };
            let fixed = if src == "shared" && group.iter().all(|(t, _)| *t == "literal") {
                group
            } else {
                self.fix_parts(group, c, f)
            };
            result.extend(fixed.into_iter().map(|(t, v)| (t, v, src)));
        }
        mark_shared_affixes(&mut result);
        Some(result)
    }

    /// Formats local fields with components `c`; `zone` = (offset seconds,
    /// epoch seconds) when the instant is known.
    fn format_fields(
        &self,
        f: &LocalFields,
        c: &Components,
        zone: Option<(i32, i64)>,
    ) -> Vec<FmtPart> {
        // ICU4X dates are limited to about ±9999 years: format extreme
        // Gregorian years through an equivalent year of the 400-year cycle
        // (same weekdays and leap years) and patch the year back.
        if !(-9000..=9000).contains(&f.year)
            && matches!(self.calendar.as_str(), "gregory" | "iso8601")
        {
            let proxy_year = if f.year > 0 {
                2000 + (f.year - 2000).rem_euclid(400)
            } else {
                f.year.rem_euclid(400) - 400
            };
            let shift = f.year - proxy_year;
            let mut proxy = *f;
            proxy.year = proxy_year;
            let parts = self.format_fields(&proxy, c, zone.map(|(o, _)| (o, 0)));
            return parts
                .into_iter()
                .map(|(t, v)| {
                    if t == "year" || t == "relatedYear" {
                        let digits: String = v.chars().filter(char::is_ascii_digit).collect();
                        if let Ok(p) = digits.parse::<i64>() {
                            let real = if proxy.year <= 0 {
                                p - i64::from(shift)
                            } else {
                                p + i64::from(shift)
                            };
                            let real = if real < 0 && c.era.is_none() {
                                format!("-{}", -real)
                            } else {
                                real.abs().to_string()
                            };
                            return (t, real);
                        }
                    }
                    (t, v)
                })
                .collect();
        }
        let Some(fs) = self.field_set(c, zone.is_some()) else {
            return Vec::new();
        };
        let Ok(dtf) = DateTimeFormatter::try_new(self.prefs(), fs) else {
            return vec![(
                "literal",
                format!("{:04}-{:02}-{:02}", f.year, f.month, f.day),
            )];
        };
        let Ok(date) = Date::try_new_iso(f.year, f.month, f.day) else {
            return Vec::new();
        };
        let Ok(time) = Time::try_new(f.hour, f.minute, f.second, f.nanosecond) else {
            return Vec::new();
        };
        let (off, epoch) = zone.unwrap_or((0, 0));
        let tzid = if self.time_zone == "UTC" {
            TimeZone::from_iana_id("Etc/UTC")
        } else if tz::parse_offset_minutes(&self.time_zone).is_some() {
            TimeZone::UNKNOWN
        } else {
            TimeZone::from_iana_id(&self.time_zone)
        };
        let zinfo = tzid
            .with_offset(UtcOffset::try_from_seconds(off).ok())
            .with_zone_name_timestamp(ZoneNameTimestamp::from_epoch_seconds(epoch));
        let zdt: ZonedDateTime<Iso, _> = ZonedDateTime {
            date,
            time,
            zone: zinfo,
        };
        let parts = datetime_parts(&dtf.format(&zdt));
        self.fix_parts(parts, c, f)
    }

    /// Post-processes ICU4X parts (fractional seconds, h24, components the
    /// semantic skeletons force in, flexible day periods).
    fn fix_parts(&self, parts: Vec<FmtPart>, c: &Components, f: &LocalFields) -> Vec<FmtPart> {
        let mut parts = parts;
        let styled = self.date_style.is_some() || self.time_style.is_some();
        if !styled && c.hour.is_none() && (c.minute.is_some() || c.second.is_some()) {
            // Minute/second without hour: drop the hour and day period.
            let mut v: Vec<FmtPart> = Vec::new();
            let mut i = 0;
            while i < parts.len() {
                let t = parts[i].0;
                if t == "hour" {
                    i += 1;
                    if i < parts.len() && parts[i].0 == "literal" {
                        i += 1;
                    }
                    continue;
                }
                if t == "dayPeriod" {
                    if v.last().is_some_and(|p| p.0 == "literal") {
                        v.pop();
                    }
                    i += 1;
                    continue;
                }
                v.push(parts[i].clone());
                i += 1;
            }
            parts = v;
        }
        if let Some(dp) = &c.day_period
            && self.data_locale.id.language.as_str() == "en"
        {
            let name = flexible_day_period(f.hour, f.minute, dp);
            if c.hour.is_none() && !c.has_date() && c.minute.is_none() && c.second.is_none() {
                return vec![("dayPeriod", name.to_string())];
            }
            let n = parts.len();
            for i in 0..n {
                if parts[i].0 == "dayPeriod" {
                    parts[i].1 = name.to_string();
                    if i > 0 && parts[i - 1].0 == "literal" && parts[i - 1].1.trim().is_empty() {
                        parts[i - 1].1 = " ".to_string();
                    }
                }
            }
        }
        let mut out: Vec<FmtPart> = Vec::with_capacity(parts.len());
        for (t, v) in parts {
            if t == "second" && c.fsd.is_some() {
                // "47.123" → second "47", literal ".", fractionalSecond "123".
                if let Some(i) = v.find(|ch: char| !ch.is_numeric()) {
                    let sep_len = v[i..].chars().next().map_or(1, char::len_utf8);
                    out.push(("second", v[..i].to_string()));
                    out.push(("literal", v[i..i + sep_len].to_string()));
                    out.push(("fractionalSecond", v[i + sep_len..].to_string()));
                    continue;
                }
            }
            if t == "hour" && self.hour_cycle.as_deref() == Some("h24") && (v == "0" || v == "00") {
                out.push(("hour", "24".to_string()));
                continue;
            }
            out.push((t, v));
        }
        out
    }

    /// FormatDateTime on a time value (already TimeClip'd and finite).
    pub(crate) fn format_time_value(&self, t: f64) -> Vec<FmtPart> {
        let off = tz::offset_ms(&self.time_zone, t);
        let f = local_fields(t + off);
        let epoch_s = (t / 1000.0).floor() as i64;
        self.format_fields(&f, &self.comps, Some(((off / 1000.0) as i32, epoch_s)))
    }
}

/// Fields that appear only once around a collapsed range ("Jan 3 – 5")
/// are shared: relabels leading start-range fields absent from the end
/// range, and trailing end-range fields absent from the start range.
fn mark_shared_affixes(parts: &mut [(&'static str, String, &'static str)]) {
    let types = |src: &str, parts: &[(&'static str, String, &'static str)]| -> Vec<&'static str> {
        parts
            .iter()
            .filter(|(t, _, s)| *s == src && *t != "literal")
            .map(|(t, _, _)| *t)
            .collect()
    };
    let start_types = types("startRange", parts);
    let end_types = types("endRange", parts);
    // Literals between the two ranges (the separator) are shared.
    let last_start = parts
        .iter()
        .rposition(|(t, _, s)| *s == "startRange" && *t != "literal");
    let first_end = parts
        .iter()
        .position(|(t, _, s)| *s == "endRange" && *t != "literal");
    for (i, p) in parts.iter_mut().enumerate() {
        let after_start = last_start.is_none_or(|l| i > l);
        let before_end = first_end.is_none_or(|f| i < f);
        if p.0 == "literal" && p.2 != "shared" && after_start && before_end {
            p.2 = "shared";
        }
    }
    for p in parts.iter_mut() {
        if p.2 != "startRange" {
            continue;
        }
        if p.0 != "literal" && end_types.contains(&p.0) {
            break;
        }
        p.2 = "shared";
    }
    for p in parts.iter_mut().rev() {
        if p.2 != "endRange" {
            continue;
        }
        if p.0 != "literal" && start_types.contains(&p.0) {
            break;
        }
        p.2 = "shared";
    }
}

/// English flexible day periods (CLDR `B` patterns).
fn flexible_day_period(hour: u8, minute: u8, width: &str) -> &'static str {
    match hour {
        12 if minute == 0 => {
            if width == "narrow" {
                "n"
            } else {
                "noon"
            }
        }
        6..=11 => "in the morning",
        12..=17 => "in the afternoon",
        18..=20 => "in the evening",
        _ => "at night",
    }
}

#[derive(Default)]
struct DtSink {
    s: String,
    spans: Vec<(usize, usize, &'static str, &'static str)>,
}

impl std::fmt::Write for DtSink {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.s.push_str(s);
        Ok(())
    }
}

impl writeable::PartsWrite for DtSink {
    type SubPartsWrite = DtSink;
    fn with_part(
        &mut self,
        part: writeable::Part,
        mut f: impl FnMut(&mut Self::SubPartsWrite) -> std::fmt::Result,
    ) -> std::fmt::Result {
        let start = self.s.len();
        f(self)?;
        self.spans
            .push((start, self.s.len(), part.category, part.value));
        Ok(())
    }
}

/// Labels ICU4X datetime output with ECMA-402 part types: the innermost
/// `datetime` field wins; decimal sub-parts of seconds become
/// `fractionalSecond` / literal.
fn datetime_parts(w: &impl writeable::Writeable) -> Vec<FmtPart> {
    let mut sink = DtSink::default();
    let _ = w.write_to_parts(&mut sink);
    let mut out: Vec<FmtPart> = Vec::new();
    for (i, ch) in sink.s.char_indices() {
        let field = sink
            .spans
            .iter()
            .find(|(s, e, c, _)| *s <= i && i < *e && *c == "datetime")
            .map(|(_, _, _, v)| *v);
        let inner = sink
            .spans
            .iter()
            .find(|(s, e, c, _)| *s <= i && i < *e && *c != "datetime")
            .map(|(_, _, _, v)| *v);
        let ty: &'static str = match (field, inner) {
            (Some("second"), Some("fraction")) => "fractionalSecond",
            (Some("second"), Some("decimal")) => "literal",
            (Some(f), _) => f,
            (None, _) => "literal",
        };
        match out.last_mut() {
            Some((t, v)) if *t == ty => v.push(ch),
            _ => out.push((ty, ch.to_string())),
        }
    }
    out
}

pub(super) fn init(vm: &mut Vm, intl: ObjRef) {
    let (c, proto) = make_service(vm, intl, "DateTimeFormat", 0, construct, PROTO);
    vm.intrinsics_mut().extra.insert("Intl.DateTimeFormat", c);
    vm.define_getter(proto, "format", format_getter, None);
    vm.define_method(proto, "formatToParts", 1, |vm, c| {
        let d = this_data::<DateTimeFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.DateTimeFormat.prototype.formatToParts",
        )?;
        let parts = format_value(vm, &d, &c.arg(0))?;
        Ok(parts_array(vm, &parts, None))
    });
    vm.define_method(proto, "formatRange", 2, |vm, c| {
        let d = this_data::<DateTimeFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.DateTimeFormat.prototype.formatRange",
        )?;
        let parts = format_range(vm, &d, &c.arg(0), &c.arg(1))?;
        let s: String = parts.iter().map(|(_, v, _)| v.as_str()).collect();
        Ok(Value::str(&s))
    });
    vm.define_method(proto, "formatRangeToParts", 2, |vm, c| {
        let d = this_data::<DateTimeFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.DateTimeFormat.prototype.formatRangeToParts",
        )?;
        let parts = format_range(vm, &d, &c.arg(0), &c.arg(1))?;
        let mut vals = Vec::new();
        for (t, v, s) in parts {
            let o = vm.new_object();
            put_str(vm, o, "type", t);
            put_str(vm, o, "value", &v);
            put_str(vm, o, "source", s);
            vals.push(Value::Object(o));
        }
        Ok(Value::Object(vm.new_array(vals)))
    });
    vm.define_method(proto, "resolvedOptions", 0, |vm, c| {
        let this = unwrap_dtf(vm, &c.this)?;
        let d = this_data::<DateTimeFormatData>(
            vm,
            &this,
            &CLASS,
            "Intl.DateTimeFormat.prototype.resolvedOptions",
        )?;
        let o = vm.new_object();
        put_str(vm, o, "locale", &d.locale);
        put_str(vm, o, "calendar", &d.calendar);
        put_str(vm, o, "numberingSystem", &d.numbering_system);
        put_str(vm, o, "timeZone", &d.time_zone);
        if let Some(hc) = &d.hour_cycle {
            put_str(vm, o, "hourCycle", hc);
            put(vm, o, "hour12", Value::Bool(hc == "h11" || hc == "h12"));
        }
        if d.date_style.is_none() && d.time_style.is_none() {
            let c = &d.comps;
            let mut minute = c.minute.clone();
            let mut second = c.second.clone();
            if c.hour.is_some() && minute.is_some() {
                minute = Some("2-digit".to_string());
            }
            if minute.is_some() && second.is_some() {
                second = Some("2-digit".to_string());
            }
            for (name, v) in [
                ("weekday", &c.weekday),
                ("era", &c.era),
                ("year", &c.year),
                ("month", &c.month),
                ("day", &c.day),
                ("dayPeriod", &c.day_period),
                ("hour", &c.hour),
                ("minute", &minute),
                ("second", &second),
            ] {
                if let Some(v) = v {
                    put_str(vm, o, name, v);
                }
            }
            if let Some(f) = c.fsd {
                put(vm, o, "fractionalSecondDigits", Value::Number(f64::from(f)));
            }
            if let Some(z) = &c.tzn {
                put_str(vm, o, "timeZoneName", z);
            }
        }
        if let Some(s) = &d.date_style {
            put_str(vm, o, "dateStyle", s);
        }
        if let Some(s) = &d.time_style {
            put_str(vm, o, "timeStyle", s);
        }
        Ok(Value::Object(o))
    });
}

fn parts_array(vm: &mut Vm, parts: &[FmtPart], _src: Option<&str>) -> Value {
    let mut vals = Vec::with_capacity(parts.len());
    for (t, v) in parts {
        let o = vm.new_object();
        put_str(vm, o, "type", t);
        put_str(vm, o, "value", v);
        vals.push(Value::Object(o));
    }
    Value::Object(vm.new_array(vals))
}

/// UnwrapDateTimeFormat (§11.5.6).
fn unwrap_dtf(vm: &mut Vm, this: &Value) -> JsResult<Value> {
    if data_of::<DateTimeFormatData>(vm, this, &CLASS).is_some() {
        return Ok(this.clone());
    }
    if let Value::Object(o) = this
        && let Some(c) = vm.intrinsic("Intl.DateTimeFormat")
        && vm.ordinary_has_instance(&Value::Object(c), this)?
    {
        let sym = super::fallback_symbol(vm);
        return vm.get(*o, &PropertyKey::Symbol(sym), this);
    }
    Ok(this.clone())
}

fn format_getter(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let this = unwrap_dtf(vm, &c.this)?;
    this_data::<DateTimeFormatData>(
        vm,
        &this,
        &CLASS,
        "get Intl.DateTimeFormat.prototype.format",
    )?;
    let Value::Object(o) = this else {
        return Err(vm.type_error("not a DateTimeFormat"));
    };
    if let Some(f) = host_slot(vm, o, 0)
        && !f.is_undefined()
    {
        return Ok(f);
    }
    let f = vm.new_native_closure(
        |vm, c| {
            let target = vm
                .native_slots(c.callee)
                .first()
                .cloned()
                .unwrap_or_default();
            let d = this_data::<DateTimeFormatData>(vm, &target, &CLASS, "format")?;
            let parts = format_value(vm, &d, &c.arg(0))?;
            Ok(Value::str(&join_parts(&parts)))
        },
        vec![Value::Object(o)],
        1,
    );
    set_host_slot(vm, o, 0, Value::Object(f));
    Ok(Value::Object(f))
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

fn time_clip(t: f64) -> Option<f64> {
    if !t.is_finite() || t.abs() > 8.64e15 {
        return None;
    }
    Some(t.trunc() + 0.0)
}

/// A value to format: a time value or Temporal fields.
enum Formattable {
    Time(f64),
    /// An Instant formatted with its own (date + time) defaults.
    Instant(f64, Box<Components>),
    Plain(Box<(LocalFields, Components, Option<String>, Option<String>)>),
}

/// HandleDateTimeValue / ToDateTimeFormattable.
fn to_formattable(vm: &mut Vm, d: &DateTimeFormatData, v: &Value) -> JsResult<Formattable> {
    if let Some(tag) = crate::temporal::temporal_tag(vm, v) {
        return temporal_formattable(vm, d, v, tag);
    }
    let t = if v.is_undefined() {
        now_ms()
    } else {
        vm.to_number(v)?
    };
    match time_clip(t) {
        Some(t) => Ok(Formattable::Time(t)),
        None => Err(vm.range_error("Invalid time value")),
    }
}

fn temporal_formattable(
    vm: &mut Vm,
    d: &DateTimeFormatData,
    v: &Value,
    tag: u32,
) -> JsResult<Formattable> {
    use crate::temporal as t;
    let slots = match v {
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::Slots(_, s) => s.to_vec(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let num = |i: usize| match slots.get(i) {
        Some(Value::Number(n)) => *n,
        _ => 0.0,
    };
    let cal = |i: usize| match slots.get(i) {
        Some(Value::String(s)) => s.to_rust_string(),
        _ => "iso8601".to_string(),
    };
    let check_cal = |vm: &mut Vm, c: &str, strict: bool| -> JsResult<()> {
        if c != "iso8601" && c != d.calendar || (strict && c != d.calendar) {
            return Err(vm.range_error(
                "Temporal object calendar does not match the DateTimeFormat calendar",
            ));
        }
        Ok(())
    };
    let defaulted_comps = Components {
        era: d.comps.era.clone(),
        ..Default::default()
    };
    let c = if d.defaulted {
        &defaulted_comps
    } else {
        &d.comps
    };
    let styles = d.date_style.is_some() || d.time_style.is_some();
    let ds = d.date_style.clone();
    let ts = d.time_style.clone();
    let lf = |y: f64, m: f64, dd: f64, h: f64, mi: f64, s: f64, ns: f64| LocalFields {
        year: y as i32,
        month: m as u8,
        day: dd as u8,
        hour: h as u8,
        minute: mi as u8,
        second: s as u8,
        nanosecond: ns as u32,
    };
    let date_only = |c: &Components, y: bool, m: bool, dd: bool, wd: bool| Components {
        weekday: if wd { c.weekday.clone() } else { None },
        era: if y { c.era.clone() } else { None },
        year: if y { c.year.clone() } else { None },
        month: if m { c.month.clone() } else { None },
        day: if dd { c.day.clone() } else { None },
        ..Default::default()
    };
    let time_only = |c: &Components| Components {
        day_period: c.day_period.clone(),
        hour: c.hour.clone(),
        minute: c.minute.clone(),
        second: c.second.clone(),
        fsd: c.fsd,
        ..Default::default()
    };
    let numeric = || Some("numeric".to_string());
    match tag {
        t::TAG_INSTANT => {
            let Some(Value::BigInt(b)) = slots.first() else {
                return Err(vm.type_error("invalid Instant"));
            };
            let ns: f64 = b.to_string_radix(10).parse().unwrap_or(0.0);
            let t = (ns / 1e6).floor();
            if d.defaulted && !styles {
                let comps = Components {
                    era: d.comps.era.clone(),
                    year: numeric(),
                    month: numeric(),
                    day: numeric(),
                    hour: numeric(),
                    minute: numeric(),
                    second: numeric(),
                    tzn: d.comps.tzn.clone(),
                    ..Default::default()
                };
                return Ok(Formattable::Instant(t, Box::new(comps)));
            }
            Ok(Formattable::Time(t))
        }
        t::TAG_ZONED => Err(vm.type_error(
            "Temporal.ZonedDateTime cannot be formatted with Intl.DateTimeFormat; use toLocaleString",
        )),
        t::TAG_DATE => {
            check_cal(vm, &cal(3), false)?;
            let mut comps = date_only(c, true, true, true, true);
            if styles {
                if d.date_style.is_none() {
                    return Err(vm.type_error("no date fields to format"));
                }
                comps = Components {
                    year: numeric(),
                    month: numeric(),
                    day: numeric(),
                    ..Default::default()
                };
                let f = lf(num(0), num(1), num(2), 12.0, 0.0, 0.0, 0.0);
                return Ok(Formattable::Plain(Box::new((f, comps, ds, None))));
            } else if comps.year.is_none()
                && comps.month.is_none()
                && comps.day.is_none()
                && comps.weekday.is_none()
            {
                if c.has_time() {
                    return Err(vm.type_error("Temporal.PlainDate does not overlap with the requested fields"));
                }
                comps.year = numeric();
                comps.month = numeric();
                comps.day = numeric();
            }
            Ok(Formattable::Plain(Box::new((
                lf(num(0), num(1), num(2), 12.0, 0.0, 0.0, 0.0),
                comps,
                None,
                None,
            ))))
        }
        t::TAG_DATETIME => {
            check_cal(vm, &cal(9), false)?;
            let mut comps = Components {
                tzn: None,
                ..c.clone()
            };
            if comps.era.is_some() && !comps.has_time() && comps.year.is_none() && comps.month.is_none() && comps.day.is_none() && comps.weekday.is_none() {
                comps.era = c.era.clone();
                comps.year = numeric();
                comps.month = numeric();
                comps.day = numeric();
                comps.hour = numeric();
                comps.minute = numeric();
                comps.second = numeric();
            }
            let ns = num(6) * 1e6 + num(7) * 1e3 + num(8);
            let f = lf(num(0), num(1), num(2), num(3), num(4), num(5), ns);
            if styles {
                comps = Components {
                    year: numeric(),
                    month: numeric(),
                    day: numeric(),
                    hour: numeric(),
                    minute: numeric(),
                    second: numeric(),
                    ..Default::default()
                };
                return Ok(Formattable::Plain(Box::new((f, comps, ds, ts))));
            } else if comps.is_empty() {
                comps.year = numeric();
                comps.month = numeric();
                comps.day = numeric();
                comps.hour = numeric();
                comps.minute = numeric();
                comps.second = numeric();
            }
            Ok(Formattable::Plain(Box::new((f, comps, None, None))))
        }
        t::TAG_TIME => {
            let mut comps = time_only(c);
            if styles {
                if d.time_style.is_none() {
                    return Err(vm.type_error("no time fields to format"));
                }
                comps = Components {
                    hour: numeric(),
                    minute: numeric(),
                    second: numeric(),
                    ..Default::default()
                };
                let ns = num(3) * 1e6 + num(4) * 1e3 + num(5);
                let f = lf(1970.0, 1.0, 1.0, num(0), num(1), num(2), ns);
                return Ok(Formattable::Plain(Box::new((f, comps, None, ts))));
            } else if comps.is_empty() {
                if c.weekday.is_some() || c.year.is_some() || c.month.is_some() || c.day.is_some() {
                    return Err(vm.type_error("Temporal.PlainTime does not overlap with the requested fields"));
                }
                comps.hour = numeric();
                comps.minute = numeric();
                comps.second = numeric();
            }
            let ns = num(3) * 1e6 + num(4) * 1e3 + num(5);
            Ok(Formattable::Plain(Box::new((
                lf(1970.0, 1.0, 1.0, num(0), num(1), num(2), ns),
                comps,
                None,
                None,
            ))))
        }
        t::TAG_YEARMONTH => {
            check_cal(vm, &cal(3), true)?;
            let mut comps = date_only(c, true, true, false, false);
            if styles {
                if d.date_style.is_none() {
                    return Err(vm.type_error("no date fields to format"));
                }
                comps = Components {
                    year: numeric(),
                    month: numeric(),
                    ..Default::default()
                };
                let f = lf(num(0), num(1), num(2), 12.0, 0.0, 0.0, 0.0);
                return Ok(Formattable::Plain(Box::new((f, comps, ds, None))));
            } else if comps.year.is_none() && comps.month.is_none() {
                if c.has_time() || c.day.is_some() || c.weekday.is_some() {
                    return Err(vm.type_error("Temporal.PlainYearMonth does not overlap with the requested fields"));
                }
                comps.year = numeric();
                comps.month = numeric();
            }
            Ok(Formattable::Plain(Box::new((
                lf(num(0), num(1), num(2), 12.0, 0.0, 0.0, 0.0),
                comps,
                None,
                None,
            ))))
        }
        _ => {
            // PlainMonthDay.
            check_cal(vm, &cal(3), true)?;
            let mut comps = date_only(c, false, true, true, false);
            if styles {
                if d.date_style.is_none() {
                    return Err(vm.type_error("no date fields to format"));
                }
                comps = Components {
                    month: numeric(),
                    day: numeric(),
                    ..Default::default()
                };
                let f = lf(num(0), num(1), num(2), 12.0, 0.0, 0.0, 0.0);
                return Ok(Formattable::Plain(Box::new((f, comps, ds, None))));
            } else if comps.is_empty() {
                if c.has_time() || c.year.is_some() || c.weekday.is_some() {
                    return Err(vm.type_error("Temporal.PlainMonthDay does not overlap with the requested fields"));
                }
                comps.month = numeric();
                comps.day = numeric();
            }
            Ok(Formattable::Plain(Box::new((
                lf(num(0), num(1), num(2), 12.0, 0.0, 0.0, 0.0),
                comps,
                None,
                None,
            ))))
        }
    }
}

fn format_formattable(d: &DateTimeFormatData, f: &Formattable) -> Vec<FmtPart> {
    match f {
        Formattable::Time(t) => d.format_time_value(*t),
        Formattable::Instant(t, comps) => {
            let tmp = DateTimeFormatData {
                locale: d.locale.clone(),
                data_locale: d.data_locale.clone(),
                calendar: d.calendar.clone(),
                numbering_system: d.numbering_system.clone(),
                time_zone: d.time_zone.clone(),
                hour_cycle: d.hour_cycle.clone().or_else(|| {
                    Some(super::locale::default_hour_cycle(&d.data_locale).to_string())
                }),
                comps: (**comps).clone(),
                date_style: None,
                time_style: None,
                defaulted: false,
            };
            tmp.format_time_value(*t)
        }
        Formattable::Plain(b) => {
            let (lf, comps, ds, ts) = &**b;
            let hour_cycle = if comps.hour.is_some() || ts.is_some() {
                d.hour_cycle
                    .clone()
                    .or_else(|| Some(super::locale::default_hour_cycle(&d.data_locale).to_string()))
            } else {
                None
            };
            let tmp = DateTimeFormatData {
                locale: d.locale.clone(),
                data_locale: d.data_locale.clone(),
                calendar: d.calendar.clone(),
                numbering_system: d.numbering_system.clone(),
                time_zone: d.time_zone.clone(),
                hour_cycle,
                comps: comps.clone(),
                date_style: ds.clone(),
                time_style: ts.clone(),
                defaulted: false,
            };
            tmp.format_fields(lf, comps, None)
        }
    }
}

fn format_value(vm: &mut Vm, d: &DateTimeFormatData, v: &Value) -> JsResult<Vec<FmtPart>> {
    let f = to_formattable(vm, d, v)?;
    Ok(format_formattable(d, &f))
}

/// PartitionDateTimeRangePattern (§11.5.9), simplified: identical
/// renderings collapse to one shared rendering, otherwise the two dates are
/// joined with an en dash.
fn format_range(
    vm: &mut Vm,
    d: &DateTimeFormatData,
    a: &Value,
    b: &Value,
) -> JsResult<Vec<(&'static str, String, &'static str)>> {
    if a.is_undefined() || b.is_undefined() {
        return Err(vm.type_error("startDate and endDate are required"));
    }
    // ToDateTimeFormattable on both arguments before comparing their kinds.
    let ta = crate::temporal::temporal_tag(vm, a);
    let na = if ta.is_none() {
        Value::Number(vm.to_number(a)?)
    } else {
        a.clone()
    };
    let tb = crate::temporal::temporal_tag(vm, b);
    let nb = if tb.is_none() {
        Value::Number(vm.to_number(b)?)
    } else {
        b.clone()
    };
    if ta != tb {
        return Err(vm.type_error("formatRange requires two values of the same type"));
    }
    let fa = to_formattable(vm, d, &na)?;
    let fb = to_formattable(vm, d, &nb)?;
    if let Some(r) = range_with_icu(d, &fa, &fb) {
        return Ok(r);
    }
    let pa = format_formattable(d, &fa);
    let pb = format_formattable(d, &fb);
    if pa == pb {
        return Ok(pa.into_iter().map(|(t, v)| (t, v, "shared")).collect());
    }
    // Same date, different times: share the date ("8/4/2021, 1 AM – 2 AM").
    let common = pa.iter().zip(&pb).take_while(|(x, y)| x == y).count();
    let time_types = [
        "hour",
        "minute",
        "second",
        "fractionalSecond",
        "dayPeriod",
        "literal",
    ];
    let date_in_prefix = pa[..common].iter().any(|(t, _)| *t == "day")
        && !pa[..common].iter().any(|(t, _)| *t == "hour");
    let rest_is_time = |p: &[FmtPart]| p[common..].iter().all(|(t, _)| time_types.contains(t));
    if date_in_prefix
        && common > 0
        && pa[common - 1].0 == "literal"
        && rest_is_time(&pa)
        && rest_is_time(&pb)
    {
        let mut out: Vec<(&'static str, String, &'static str)> = pa[..common]
            .iter()
            .map(|(t, v)| (*t, v.clone(), "shared"))
            .collect();
        out.extend(
            pa[common..]
                .iter()
                .map(|(t, v)| (*t, v.clone(), "startRange")),
        );
        out.push(("literal", " – ".to_string(), "shared"));
        out.extend(
            pb[common..]
                .iter()
                .map(|(t, v)| (*t, v.clone(), "endRange")),
        );
        return Ok(out);
    }
    let mut out: Vec<(&'static str, String, &'static str)> =
        pa.into_iter().map(|(t, v)| (t, v, "startRange")).collect();
    out.push(("literal", " – ".to_string(), "shared"));
    out.extend(pb.into_iter().map(|(t, v)| (t, v, "endRange")));
    Ok(out)
}

/// Whether a range rendering shows every field of the single rendering
/// (ICU4X range patterns may drop seconds or related years).
fn keeps_fields(single: &[FmtPart], range: &[(&'static str, String, &'static str)]) -> bool {
    single
        .iter()
        .filter(|(t, _)| *t != "literal")
        .all(|(t, _)| range.iter().any(|(rt, _, _)| rt == t))
}

/// FormatDateTimeRange through ICU4X when both ends are compatible.
fn range_with_icu(
    d: &DateTimeFormatData,
    fa: &Formattable,
    fb: &Formattable,
) -> Option<Vec<(&'static str, String, &'static str)>> {
    let single = |p: Vec<FmtPart>| p.into_iter().map(|(t, v)| (t, v, "shared")).collect();
    match (fa, fb) {
        (Formattable::Time(a), Formattable::Time(b)) => {
            let oa = tz::offset_ms(&d.time_zone, *a);
            let ob = tz::offset_ms(&d.time_zone, *b);
            let la = local_fields(a + oa);
            let lb = local_fields(b + ob);
            let pa = d.format_time_value(*a);
            let pb = d.format_time_value(*b);
            if pa == pb {
                return Some(single(pa));
            }
            let za = Some(((oa / 1000.0) as i32, (a / 1000.0).floor() as i64));
            let zb = Some(((ob / 1000.0) as i32, (b / 1000.0).floor() as i64));
            let r = d.format_range_fields(&la, &lb, &d.comps, za, zb)?;
            keeps_fields(&pa, &r).then_some(r)
        }
        (Formattable::Plain(pa), Formattable::Plain(pb)) => {
            let (la, ca, dsa, tsa) = &**pa;
            let lb = &pb.0;
            let hour_cycle = if ca.hour.is_some() || tsa.is_some() {
                d.hour_cycle
                    .clone()
                    .or_else(|| Some(super::locale::default_hour_cycle(&d.data_locale).to_string()))
            } else {
                None
            };
            let tmp = DateTimeFormatData {
                locale: d.locale.clone(),
                data_locale: d.data_locale.clone(),
                calendar: d.calendar.clone(),
                numbering_system: d.numbering_system.clone(),
                time_zone: d.time_zone.clone(),
                hour_cycle,
                comps: ca.clone(),
                date_style: dsa.clone(),
                time_style: tsa.clone(),
                defaulted: false,
            };
            let pa = tmp.format_fields(la, ca, None);
            let pb = tmp.format_fields(lb, ca, None);
            if pa == pb {
                return Some(single(pa));
            }
            let r = tmp.format_range_fields(la, lb, ca, None, None)?;
            keeps_fields(&pa, &r).then_some(r)
        }
        _ => None,
    }
}

fn key_data(key: &str, loc: &Locale) -> Vec<String> {
    match key {
        "ca" => {
            let region = super::locale::region_of(loc);
            let pref = super::locale::calendars_for_region(&region);
            let mut v = vec![pref.first().cloned().unwrap_or_else(|| "gregory".into())];
            for c in super::CALENDARS {
                if *c != v[0] {
                    v.push(c.to_string());
                }
            }
            v
        }
        "hc" => vec![
            String::new(),
            "h11".into(),
            "h12".into(),
            "h23".into(),
            "h24".into(),
        ],
        "nu" => {
            let mut v = vec![super::default_numbering_system(loc).to_string()];
            for (n, _) in super::NUMBERING_SYSTEMS {
                if *n != v[0] {
                    v.push(n.to_string());
                }
            }
            v
        }
        _ => Vec::new(),
    }
}

const COMPONENTS: &[(&str, &[&str])] = &[
    ("weekday", &["narrow", "short", "long"]),
    ("era", &["narrow", "short", "long"]),
    ("year", &["2-digit", "numeric"]),
    ("month", &["2-digit", "numeric", "narrow", "short", "long"]),
    ("day", &["2-digit", "numeric"]),
    ("dayPeriod", &["narrow", "short", "long"]),
    ("hour", &["2-digit", "numeric"]),
    ("minute", &["2-digit", "numeric"]),
    ("second", &["2-digit", "numeric"]),
];

/// CreateDateTimeFormat (§11.1.2).
pub(crate) fn create(
    vm: &mut Vm,
    locales: &Value,
    options: &Value,
    required: Required,
    defaults: Defaults,
) -> JsResult<DateTimeFormatData> {
    create_with_zone(vm, locales, options, required, defaults, None)
}

/// CreateDateTimeFormat with a `toLocaleStringTimeZone` (ZonedDateTime).
fn create_with_zone(
    vm: &mut Vm,
    locales: &Value,
    options: &Value,
    required: Required,
    defaults: Defaults,
    to_locale_zone: Option<String>,
) -> JsResult<DateTimeFormatData> {
    let requested = canonicalize_locale_list(vm, locales)?;
    let opts = coerce_options_to_object(vm, options)?;
    get_string_option(
        vm,
        opts,
        "localeMatcher",
        &["lookup", "best fit"],
        Some("best fit"),
    )?;
    let calendar = get_type_option(vm, opts, "calendar")?;
    let nu = get_type_option(vm, opts, "numberingSystem")?;
    let hour12 = get_bool_option(vm, opts, "hour12", None)?;
    let mut hour_cycle =
        get_string_option(vm, opts, "hourCycle", &["h11", "h12", "h23", "h24"], None)?;
    if hour12.is_some() {
        hour_cycle = None;
    }
    let calendar = calendar.map(|c| match c.as_str() {
        "islamicc" => "islamic-civil".to_string(),
        "ethiopic-amete-alem" => "ethioaa".to_string(),
        _ => c,
    });
    let nu = nu.filter(|n| is_numbering_system(n));
    // An explicit hour12 suppresses the -u-hc keyword.
    let hc_opt = if hour12.is_some() {
        Some(String::new())
    } else {
        hour_cycle.clone()
    };
    let r = resolve_locale(
        &requested,
        &["ca", "hc", "nu"],
        &[calendar, hc_opt, nu],
        key_data,
    );
    let mut locale = r.locale.clone();
    if hour12.is_some() {
        // Drop -u-hc from the resolved locale.
        if let Ok(mut l) = Locale::try_from_str(&locale) {
            if let Ok(k) = Key::try_from_str("hc") {
                l.extensions.unicode.keywords.remove(k);
            }
            locale = l.to_string();
        }
    }
    let calendar = r.value(0).unwrap_or("gregory").to_string();
    let r_hc = r.value(1).filter(|s| !s.is_empty()).map(str::to_string);
    let numbering_system = r.value(2).unwrap_or("latn").to_string();

    let tz_v = get_raw(vm, opts, "timeZone")?;
    let time_zone = if let Some(z) = to_locale_zone.clone() {
        if !tz_v.is_undefined() {
            return Err(vm.type_error(
                "time zone option not allowed for ZonedDateTime.prototype.toLocaleString",
            ));
        }
        z
    } else if tz_v.is_undefined() {
        tz::local_time_zone()
    } else {
        let s = vm.to_string(&tz_v)?.to_rust_string();
        if let Some(o) = tz::offset_zone_name(&s) {
            o
        } else if s.starts_with(['+', '-']) {
            return Err(vm.range_error(&format!("Invalid time zone specified: {s}")));
        } else {
            match tz::available_named_time_zone(&s) {
                Some(n) => n,
                None => return Err(vm.range_error(&format!("Invalid time zone specified: {s}"))),
            }
        }
    };

    let mut comps = Components::default();
    let mut explicit = false;
    for (name, values) in COMPONENTS {
        if *name == "dayPeriod" {
            // fractionalSecondDigits comes after second; dayPeriod is here.
        }
        let v = get_string_option(vm, opts, name, values, None)?;
        if v.is_some() {
            explicit = true;
        }
        match *name {
            "weekday" => comps.weekday = v,
            "era" => comps.era = v,
            "year" => comps.year = v,
            "month" => comps.month = v,
            "day" => comps.day = v,
            "dayPeriod" => comps.day_period = v,
            "hour" => comps.hour = v,
            "minute" => comps.minute = v,
            _ => comps.second = v,
        }
    }
    let fsd = get_number_option(vm, opts, "fractionalSecondDigits", 1.0, 3.0, None)?;
    if let Some(f) = fsd {
        comps.fsd = Some(f as u8);
        explicit = true;
    }
    comps.tzn = get_string_option(
        vm,
        opts,
        "timeZoneName",
        &[
            "short",
            "long",
            "shortOffset",
            "longOffset",
            "shortGeneric",
            "longGeneric",
        ],
        None,
    )?;
    if comps.tzn.is_some() {
        explicit = true;
    }
    get_string_option(
        vm,
        opts,
        "formatMatcher",
        &["basic", "best fit"],
        Some("best fit"),
    )?;
    let date_style = get_string_option(
        vm,
        opts,
        "dateStyle",
        &["full", "long", "medium", "short"],
        None,
    )?;
    let time_style = get_string_option(
        vm,
        opts,
        "timeStyle",
        &["full", "long", "medium", "short"],
        None,
    )?;
    let has_style = date_style.is_some() || time_style.is_some();
    if has_style {
        if explicit {
            return Err(vm.type_error(
                "dateStyle and timeStyle may not be used with other date-time components",
            ));
        }
        if required == Required::Date && time_style.is_some() {
            return Err(vm.type_error("Invalid option : timeStyle"));
        }
        if required == Required::Time && date_style.is_some() {
            return Err(vm.type_error("Invalid option : dateStyle"));
        }
    }
    let mut defaulted = false;
    if !has_style {
        let mut need_defaults = true;
        if matches!(required, Required::Date | Required::Any)
            && (comps.weekday.is_some()
                || comps.year.is_some()
                || comps.month.is_some()
                || comps.day.is_some())
        {
            need_defaults = false;
        }
        if matches!(required, Required::Time | Required::Any)
            && (comps.day_period.is_some()
                || comps.hour.is_some()
                || comps.minute.is_some()
                || comps.second.is_some()
                || comps.fsd.is_some())
        {
            need_defaults = false;
        }
        defaulted = need_defaults;
        if need_defaults && matches!(defaults, Defaults::Date | Defaults::All) {
            comps.year = Some("numeric".into());
            comps.month = Some("numeric".into());
            comps.day = Some("numeric".into());
        }
        if need_defaults && matches!(defaults, Defaults::Time | Defaults::All) {
            comps.hour = Some("numeric".into());
            comps.minute = Some("numeric".into());
            comps.second = Some("numeric".into());
        }
        if need_defaults && to_locale_zone.is_some() && comps.tzn.is_none() {
            comps.tzn = Some("short".into());
        }
    }
    let has_hour = comps.hour.is_some() || time_style.is_some();
    let hour_cycle = if has_hour {
        let default_hc = super::locale::default_hour_cycle(&r.data_locale);
        let hc = match hour12 {
            Some(true) => {
                if r.data_locale.id.language.as_str() == "ja" {
                    "h11".to_string()
                } else {
                    "h12".to_string()
                }
            }
            Some(false) => "h23".to_string(),
            None => r_hc.unwrap_or_else(|| default_hc.to_string()),
        };
        Some(hc)
    } else {
        None
    };
    Ok(DateTimeFormatData {
        locale,
        data_locale: r.data_locale,
        calendar,
        numbering_system,
        time_zone,
        hour_cycle,
        comps,
        date_style,
        time_style,
        defaulted,
    })
}

fn construct(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let nt = c.new_target.unwrap_or(c.callee);
    let d = create(vm, &c.arg(0), &c.arg(1), Required::Any, Defaults::Date)?;
    let o = alloc_intl(vm, Some(nt), PROTO, &CLASS, d)?;
    if c.new_target.is_none()
        && let Value::Object(this) = &c.this
        && let Some(ctor) = vm.intrinsic("Intl.DateTimeFormat")
        && vm.ordinary_has_instance(&Value::Object(ctor), &c.this)?
    {
        let sym = super::fallback_symbol(vm);
        let desc = oxide_js_vm::PropertyDescriptor::data(Value::Object(o), 0);
        vm.define_property_or_throw(*this, PropertyKey::Symbol(sym), desc)?;
        return Ok(c.this.clone());
    }
    Ok(Value::Object(o))
}

/// `Date.prototype.toLocaleString` / `toLocaleDateString` /
/// `toLocaleTimeString` (ECMA-402 §20.4).
pub(crate) fn date_to_locale_string(
    vm: &mut Vm,
    t: f64,
    locales: &Value,
    options: &Value,
    required: Required,
    defaults: Defaults,
) -> JsResult<Value> {
    if t.is_nan() {
        return Ok(Value::str("Invalid Date"));
    }
    let d = create(vm, locales, options, required, defaults)?;
    Ok(Value::str(&join_parts(&d.format_time_value(t))))
}

/// `Temporal.X.prototype.toLocaleString` for the plain types and Instant.
pub(crate) fn temporal_to_locale_string(
    vm: &mut Vm,
    this: &Value,
    locales: &Value,
    options: &Value,
    required: Required,
    defaults: Defaults,
) -> JsResult<Value> {
    let d = create(vm, locales, options, required, defaults)?;
    let parts = format_value(vm, &d, this)?;
    Ok(Value::str(&join_parts(&parts)))
}

/// `Temporal.ZonedDateTime.prototype.toLocaleString`.
pub(crate) fn zoned_to_locale_string(
    vm: &mut Vm,
    epoch_ns: i128,
    time_zone: &str,
    calendar: &str,
    locales: &Value,
    options: &Value,
) -> JsResult<Value> {
    let zone = match tz::offset_zone_name(time_zone) {
        Some(o) => o,
        None => tz::primary_time_zone(time_zone),
    };
    let d = create_with_zone(
        vm,
        locales,
        options,
        Required::Any,
        Defaults::All,
        Some(zone),
    )?;
    if calendar != "iso8601" && calendar != d.calendar {
        return Err(
            vm.range_error("ZonedDateTime calendar does not match the DateTimeFormat calendar")
        );
    }
    let t = epoch_ns.div_euclid(1_000_000) as f64;
    Ok(Value::str(&join_parts(&d.format_time_value(t))))
}

/// The long name of the local time zone at `t` (e.g. for `Date.prototype.toString`).
pub(crate) fn time_zone_long_name(tzid: &str, t: f64) -> Option<String> {
    let d = DateTimeFormatData {
        locale: "en-US".into(),
        data_locale: Locale::try_from_str("en-US").ok()?,
        calendar: "gregory".into(),
        numbering_system: "latn".into(),
        time_zone: tzid.to_string(),
        hour_cycle: None,
        comps: Components {
            year: Some("numeric".into()),
            month: Some("numeric".into()),
            day: Some("numeric".into()),
            tzn: Some("long".into()),
            ..Default::default()
        },
        date_style: None,
        time_style: None,
        defaulted: false,
    };
    let parts = d.format_time_value(t);
    parts
        .into_iter()
        .find(|(t, _)| *t == "timeZoneName")
        .map(|(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_fields_epoch() {
        let f = local_fields(0.0);
        assert_eq!((f.year, f.month, f.day, f.hour), (1970, 1, 1, 0));
        let f = local_fields(-1.0);
        assert_eq!(
            (f.year, f.month, f.day, f.hour, f.second),
            (1969, 12, 31, 23, 59)
        );
    }

    #[test]
    fn day_periods() {
        assert_eq!(flexible_day_period(12, 0, "narrow"), "n");
        assert_eq!(flexible_day_period(3, 0, "long"), "at night");
        assert_eq!(flexible_day_period(19, 0, "short"), "in the evening");
    }
}
