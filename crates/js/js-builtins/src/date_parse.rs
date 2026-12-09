//! The implementation-defined fallback of `Date.parse`
//! ([§21.4.3.2](https://tc39.es/ecma262/#sec-date.parse)): a port of V8's
//! `DateParser` (`src/date/dateparser*.{h,cc}`), so strings that Chrome
//! accepts (`Sun Dec 08 12:00:00 +0000 2026`, `12/08/2026`,
//! `2026-12-08 12:00:00`, ...) parse the same way here.
//!
//! The input is first scanned as an ES5 date-time string as far as it goes;
//! whatever is left is read by the legacy rules:
//!
//! - Any unrecognised word before the first number is ignored; after it,
//!   unrecognised words reject the string.
//! - Parenthesised text is ignored.
//! - An unsigned number followed by `:` is a time component; one followed
//!   by `.` (when a time component is expected) starts seconds and
//!   milliseconds.
//! - A signed number after a time or after `UTC`/`GMT`/`Z` is a UTC offset
//!   (`+hh`, `+hhmm`, `+hh:mm`).
//! - Any other number is a date component; month names (any word starting
//!   with the first three letters of one) set the month.
//! - `AM`/`PM` adjust the hour; `UT`, `UTC`, `GMT`, `Z` and the US zone
//!   abbreviations `EST EDT CST CDT MST MDT PST PDT` set the offset.
//! - Without an offset, the result is local time.

use oxide_js_vm::conv::is_js_whitespace;

/// The components of a parsed date; `offset_s` is `None` for local time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Parsed {
    pub year: i64,
    /// 0-based.
    pub month: i64,
    pub day: i64,
    pub hour: i64,
    pub minute: i64,
    pub second: i64,
    pub ms: i64,
    /// Seconds east of UTC.
    pub offset_s: Option<i64>,
}

const NONE: i64 = i64::MIN;
const MAX_SIGNIFICANT_DIGITS: usize = 9;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kw {
    Month,
    AmPm,
    TzName,
    TimeSep,
    Invalid,
}

#[derive(Clone, Copy)]
enum Tok {
    End,
    Num {
        v: i64,
        len: usize,
    },
    Sym(u8),
    Word {
        kind: Kw,
        val: i64,
        len: usize,
    },
    Ws,
    Unknown,
    /// The ES5 scan hit a definite error.
    Invalid,
}

impl Tok {
    fn is_fixed_num(self, n: usize) -> bool {
        matches!(self, Tok::Num { len, .. } if len == n)
    }

    fn num(self) -> i64 {
        match self {
            Tok::Num { v, .. } => v,
            _ => NONE,
        }
    }

    fn is_sym(self, c: u8) -> bool {
        matches!(self, Tok::Sym(s) if s == c)
    }

    fn sign(self) -> Option<i64> {
        match self {
            Tok::Sym(b'+') => Some(1),
            Tok::Sym(b'-') => Some(-1),
            _ => None,
        }
    }

    fn is_z(self) -> bool {
        matches!(
            self,
            Tok::Word {
                kind: Kw::TzName,
                val: 0,
                len: 1
            }
        )
    }
}

/// (prefix, kind, value); words longer than the prefix only match months.
const KEYWORDS: [(&[u8; 3], Kw, i64); 27] = [
    (b"jan", Kw::Month, 1),
    (b"feb", Kw::Month, 2),
    (b"mar", Kw::Month, 3),
    (b"apr", Kw::Month, 4),
    (b"may", Kw::Month, 5),
    (b"jun", Kw::Month, 6),
    (b"jul", Kw::Month, 7),
    (b"aug", Kw::Month, 8),
    (b"sep", Kw::Month, 9),
    (b"oct", Kw::Month, 10),
    (b"nov", Kw::Month, 11),
    (b"dec", Kw::Month, 12),
    (b"am\0", Kw::AmPm, 0),
    (b"pm\0", Kw::AmPm, 12),
    (b"ut\0", Kw::TzName, 0),
    (b"utc", Kw::TzName, 0),
    (b"z\0\0", Kw::TzName, 0),
    (b"gmt", Kw::TzName, 0),
    (b"cdt", Kw::TzName, -5),
    (b"cst", Kw::TzName, -6),
    (b"edt", Kw::TzName, -4),
    (b"est", Kw::TzName, -5),
    (b"mdt", Kw::TzName, -6),
    (b"mst", Kw::TzName, -7),
    (b"pdt", Kw::TzName, -7),
    (b"pst", Kw::TzName, -8),
    (b"t\0\0", Kw::TimeSep, 0),
];

fn lookup(prefix: [u16; 3], len: usize) -> (Kw, i64) {
    for (p, kind, val) in KEYWORDS {
        if p.iter().zip(prefix).all(|(&a, b)| u16::from(a) == b) && (len <= 3 || kind == Kw::Month)
        {
            return (kind, val);
        }
    }
    (Kw::Invalid, 0)
}

struct Scanner<'a> {
    s: &'a [u16],
    pos: usize,
    next: Tok,
}

impl<'a> Scanner<'a> {
    fn new(s: &'a [u16]) -> Self {
        let mut sc = Scanner {
            s,
            pos: 0,
            next: Tok::End,
        };
        sc.next = sc.scan();
        sc
    }

    /// The current character; 0 at the end (as in V8, a NUL ends the input).
    fn ch(&self) -> u16 {
        self.s.get(self.pos).copied().unwrap_or(0)
    }

    fn is_digit(&self) -> bool {
        (u16::from(b'0')..=u16::from(b'9')).contains(&self.ch())
    }

    fn is_word_char(&self) -> bool {
        self.ch() >= u16::from(b'A') && !is_js_whitespace(self.ch())
    }

    fn scan(&mut self) -> Tok {
        let start = self.pos;
        let c = self.ch();
        if c == 0 {
            return Tok::End;
        }
        if self.is_digit() {
            while self.ch() == u16::from(b'0') {
                self.pos += 1;
            }
            let (mut v, mut i) = (0i64, 0usize);
            while self.is_digit() {
                if i < MAX_SIGNIFICANT_DIGITS {
                    v = v * 10 + i64::from(self.ch() - u16::from(b'0'));
                }
                i += 1;
                self.pos += 1;
            }
            return Tok::Num {
                v,
                len: self.pos - start,
            };
        }
        if let Ok(b @ (b':' | b'-' | b'+' | b'.' | b')')) = u8::try_from(c) {
            self.pos += 1;
            return Tok::Sym(b);
        }
        if self.is_word_char() {
            let mut prefix = [0u16; 3];
            let mut len = 0;
            while self.is_word_char() {
                if len < 3 {
                    prefix[len] = self.ch() | 0x20;
                }
                len += 1;
                self.pos += 1;
            }
            let (kind, val) = lookup(prefix, len);
            return Tok::Word { kind, val, len };
        }
        if is_js_whitespace(c) {
            while is_js_whitespace(self.ch()) {
                self.pos += 1;
            }
            return Tok::Ws;
        }
        if c == u16::from(b'(') {
            let mut balance = 0i32;
            loop {
                match self.ch() {
                    0x29 => balance -= 1,
                    0x28 => balance += 1,
                    _ => {}
                }
                self.pos += 1;
                if !(balance > 0 && self.ch() != 0) {
                    break;
                }
            }
            return Tok::Unknown;
        }
        self.pos += 1;
        Tok::Unknown
    }

    fn peek(&self) -> Tok {
        self.next
    }

    fn next(&mut self) -> Tok {
        let t = self.next;
        self.next = self.scan();
        t
    }

    fn skip_sym(&mut self, c: u8) -> bool {
        if self.next.is_sym(c) {
            self.next();
            true
        } else {
            false
        }
    }
}

fn is_minute(x: i64) -> bool {
    (0..=59).contains(&x)
}

fn is_hour(x: i64) -> bool {
    (0..=23).contains(&x)
}

fn is_ms(x: i64) -> bool {
    (0..=999).contains(&x)
}

fn is_month(x: i64) -> bool {
    (1..=12).contains(&x)
}

fn is_day(x: i64) -> bool {
    (1..=31).contains(&x)
}

struct TzComposer {
    sign: i64,
    hour: i64,
    minute: i64,
}

impl TzComposer {
    fn set(&mut self, hours: i64) {
        self.sign = if hours < 0 { -1 } else { 1 };
        self.hour = hours * self.sign;
        self.minute = 0;
    }

    fn is_expecting(&self, n: i64) -> bool {
        self.hour != NONE && self.minute == NONE && is_minute(n)
    }

    fn is_utc(&self) -> bool {
        self.hour == 0 && self.minute == 0
    }

    fn is_empty(&self) -> bool {
        self.sign == NONE && self.hour == NONE && self.minute == NONE
    }

    fn write(&self) -> Option<Option<i64>> {
        if self.sign == NONE {
            return Some(None);
        }
        let h = if self.hour == NONE { 0 } else { self.hour };
        let m = if self.minute == NONE { 0 } else { self.minute };
        let total = h * 3600 + m * 60;
        if total > i64::from(i32::MAX >> 1) {
            return None;
        }
        Some(Some(total * self.sign))
    }
}

struct TimeComposer {
    comp: [i64; 4],
    index: usize,
    hour_offset: i64,
}

impl TimeComposer {
    fn is_empty(&self) -> bool {
        self.index == 0
    }

    fn is_expecting(&self, n: i64) -> bool {
        (self.index == 1 && is_minute(n))
            || (self.index == 2 && is_minute(n))
            || (self.index == 3 && is_ms(n))
    }

    fn add(&mut self, n: i64) -> bool {
        if self.index < 4 {
            self.comp[self.index] = n;
            self.index += 1;
            true
        } else {
            false
        }
    }

    fn add_final(&mut self, n: i64) -> bool {
        if !self.add(n) {
            return false;
        }
        while self.index < 4 {
            self.comp[self.index] = 0;
            self.index += 1;
        }
        true
    }

    fn write(&mut self) -> Option<[i64; 4]> {
        while self.index < 4 {
            self.comp[self.index] = 0;
            self.index += 1;
        }
        let [mut h, m, s, ms] = self.comp;
        if self.hour_offset != NONE {
            if !(0..=12).contains(&h) {
                return None;
            }
            h = h % 12 + self.hour_offset;
        }
        if !(is_hour(h) && is_minute(m) && is_minute(s) && is_ms(ms))
            && (h != 24 || m != 0 || s != 0 || ms != 0)
        {
            return None;
        }
        Some([h, m, s, ms])
    }
}

struct DayComposer {
    comp: [i64; 3],
    index: usize,
    named_month: i64,
    is_iso: bool,
}

impl DayComposer {
    fn is_empty(&self) -> bool {
        self.index == 0
    }

    fn add(&mut self, n: i64) -> bool {
        if self.index < 3 {
            self.comp[self.index] = n;
            self.index += 1;
            true
        } else {
            false
        }
    }

    /// (year, 0-based month, day).
    fn write(&mut self) -> Option<(i64, i64, i64)> {
        if self.index < 1 {
            return None;
        }
        // Day and month default to 1 (and so does a missing year: 2001).
        while self.index < 3 {
            self.comp[self.index] = 1;
            self.index += 1;
        }
        let c = self.comp;
        let (mut year, month, day);
        if self.named_month == NONE {
            if self.is_iso || !is_day(c[0]) {
                (year, month, day) = (c[0], c[1], c[2]);
            } else {
                (month, day, year) = (c[0], c[1], c[2]);
            }
        } else {
            month = self.named_month;
            if !is_day(c[0]) {
                (year, day) = (c[0], c[1]);
            } else {
                (day, year) = (c[0], c[1]);
            }
        }
        if !self.is_iso {
            if (0..=49).contains(&year) {
                year += 2000;
            } else if (50..=99).contains(&year) {
                year += 1900;
            }
        }
        if !is_month(month) || !is_day(day) {
            return None;
        }
        Some((year, month - 1, day))
    }
}

/// The first three significant digits of a fraction token.
fn read_ms(t: Tok) -> i64 {
    let Tok::Num { v, len } = t else {
        return -1;
    };
    match len {
        1 => v * 100,
        2 => v * 10,
        3 => v,
        _ => {
            let len = len.min(MAX_SIGNIFICANT_DIGITS);
            v / 10i64.pow((len - 3) as u32)
        }
    }
}

/// V8's `ParseES5DateTime`: scans as much of an ES5 date-time string as
/// matches and returns the first token it did not handle.
fn parse_es5(
    sc: &mut Scanner<'_>,
    day: &mut DayComposer,
    time: &mut TimeComposer,
    tz: &mut TzComposer,
) -> Tok {
    // [('-'|'+')yy]yyyy['-'MM['-'DD]]
    if let Some(sign) = sc.peek().sign() {
        let sign_tok = sc.next();
        if !sc.peek().is_fixed_num(6) {
            return sign_tok;
        }
        let year = sc.next().num();
        if sign < 0 && year == 0 {
            return sign_tok;
        }
        day.add(sign * year);
    } else if sc.peek().is_fixed_num(4) {
        day.add(sc.next().num());
    } else {
        return sc.next();
    }
    if sc.skip_sym(b'-') {
        if !sc.peek().is_fixed_num(2) || !is_month(sc.peek().num()) {
            return sc.next();
        }
        day.add(sc.next().num());
        if sc.skip_sym(b'-') {
            if !sc.peek().is_fixed_num(2) || !is_day(sc.peek().num()) {
                return sc.next();
            }
            day.add(sc.next().num());
        }
    }
    // 'T'HH':'mm[':'ss['.'sss]][Z|(+|-)hh[:]mm]
    if !matches!(
        sc.peek(),
        Tok::Word {
            kind: Kw::TimeSep,
            ..
        }
    ) {
        if !matches!(sc.peek(), Tok::End) {
            return sc.next();
        }
    } else {
        sc.next();
        if !sc.peek().is_fixed_num(2) || !(0..=24).contains(&sc.peek().num()) {
            return Tok::Invalid;
        }
        let hour_is_24 = sc.peek().num() == 24;
        time.add(sc.next().num());
        if !sc.skip_sym(b':') {
            return Tok::Invalid;
        }
        if !sc.peek().is_fixed_num(2)
            || !is_minute(sc.peek().num())
            || (hour_is_24 && sc.peek().num() > 0)
        {
            return Tok::Invalid;
        }
        time.add(sc.next().num());
        if sc.skip_sym(b':') {
            if !sc.peek().is_fixed_num(2)
                || !is_minute(sc.peek().num())
                || (hour_is_24 && sc.peek().num() > 0)
            {
                return Tok::Invalid;
            }
            time.add(sc.next().num());
            if sc.skip_sym(b'.') {
                if !matches!(sc.peek(), Tok::Num { .. }) || (hour_is_24 && sc.peek().num() > 0) {
                    return Tok::Invalid;
                }
                time.add(read_ms(sc.next()));
            }
        }
        if sc.peek().is_z() {
            sc.next();
            tz.set(0);
        } else if let Some(sign) = sc.peek().sign() {
            sc.next();
            tz.sign = sign;
            if sc.peek().is_fixed_num(4) {
                let hm = sc.next().num();
                let (h, m) = (hm / 100, hm % 100);
                if !is_hour(h) || !is_minute(m) {
                    return Tok::Invalid;
                }
                tz.hour = h;
                tz.minute = m;
            } else {
                if !sc.peek().is_fixed_num(2) || !is_hour(sc.peek().num()) {
                    return Tok::Invalid;
                }
                tz.hour = sc.next().num();
                if !sc.skip_sym(b':') {
                    return Tok::Invalid;
                }
                if !sc.peek().is_fixed_num(2) || !is_minute(sc.peek().num()) {
                    return Tok::Invalid;
                }
                tz.minute = sc.next().num();
            }
        }
        if !matches!(sc.peek(), Tok::End) {
            return Tok::Invalid;
        }
    }
    // Date-only forms are UTC, date-time forms local.
    if tz.is_empty() && time.is_empty() {
        tz.set(0);
    }
    day.is_iso = true;
    Tok::End
}

/// Parses `s` the way V8's `DateParser::Parse` does.
pub(crate) fn parse(s: &[u16]) -> Option<Parsed> {
    let mut sc = Scanner::new(s);
    let mut tz = TzComposer {
        sign: NONE,
        hour: NONE,
        minute: NONE,
    };
    let mut time = TimeComposer {
        comp: [0; 4],
        index: 0,
        hour_offset: NONE,
    };
    let mut day = DayComposer {
        comp: [0; 3],
        index: 0,
        named_month: NONE,
        is_iso: false,
    };
    let mut tok = parse_es5(&mut sc, &mut day, &mut time, &mut tz);
    if matches!(tok, Tok::Invalid) {
        return None;
    }
    let mut has_read_number = !day.is_empty();
    loop {
        match tok {
            Tok::End => break,
            Tok::Num { v: n, .. } => {
                has_read_number = true;
                if sc.skip_sym(b':') {
                    if sc.skip_sym(b':') {
                        // n + "::"
                        if !time.is_empty() {
                            return None;
                        }
                        time.add(n);
                        time.add(0);
                    } else {
                        if !time.add(n) {
                            return None;
                        }
                        if sc.peek().is_sym(b'.') {
                            sc.next();
                        }
                    }
                } else if sc.skip_sym(b'.') && time.is_expecting(n) {
                    time.add(n);
                    if !matches!(sc.peek(), Tok::Num { .. }) {
                        return None;
                    }
                    let ms = read_ms(sc.next());
                    if ms < 0 {
                        return None;
                    }
                    time.add_final(ms);
                } else if tz.is_expecting(n) {
                    tz.minute = n;
                } else if time.is_expecting(n) {
                    time.add_final(n);
                    // The time must be followed by the end, white space,
                    // `Z` or a sign.
                    let p = sc.peek();
                    if !matches!(p, Tok::End | Tok::Ws) && !p.is_z() && p.sign().is_none() {
                        return None;
                    }
                } else {
                    if !day.add(n) {
                        return None;
                    }
                    sc.skip_sym(b'-');
                }
            }
            Tok::Word { kind, val, .. } => {
                if kind == Kw::AmPm && !time.is_empty() {
                    time.hour_offset = val;
                } else if kind == Kw::Month {
                    day.named_month = val;
                    sc.skip_sym(b'-');
                } else if kind == Kw::TzName && has_read_number {
                    tz.set(val);
                } else {
                    // Unknown words are only allowed before the first number,
                    // and must be separated from it.
                    if has_read_number || matches!(sc.peek(), Tok::Num { .. }) {
                        return None;
                    }
                }
            }
            Tok::Sym(_) if tok.sign().is_some() && (tz.is_utc() || !time.is_empty()) => {
                // A UTC offset (only after UTC or a time).
                tz.sign = tok.sign().unwrap_or(1);
                let (mut n, mut len) = (0, 0);
                if let Tok::Num { v, len: l } = sc.peek() {
                    sc.next();
                    n = v;
                    len = l;
                }
                has_read_number = true;
                if sc.peek().is_sym(b':') {
                    tz.hour = n;
                    tz.minute = NONE;
                } else if len == 1 || len == 2 {
                    tz.hour = n;
                    tz.minute = 0;
                } else if len == 3 || len == 4 {
                    tz.hour = n / 100;
                    tz.minute = n % 100;
                } else {
                    return None;
                }
            }
            Tok::Sym(c) if (c == b'+' || c == b'-' || c == b')') && has_read_number => {
                return None;
            }
            _ => {}
        }
        tok = sc.next();
    }
    let (year, month, d) = day.write()?;
    let [hour, minute, second, ms] = time.write()?;
    let offset_s = tz.write()?;
    Some(Parsed {
        year,
        month,
        day: d,
        hour,
        minute,
        second,
        ms,
        offset_s,
    })
}
