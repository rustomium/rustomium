//! Unicode normalization forms NFC/NFD/NFKC/NFKD (UAX #15) over UTF-16
//! code units, used by `String.prototype.normalize`
//! ([§22.1.3.15](https://tc39.es/ecma262/#sec-string.prototype.normalize)).
//! Lone surrogates are passed through unchanged (class 0, no mapping).
//! Tables are generated in `unorm_tables.rs`.

use crate::unorm_tables::{CCC, COMPOSE, DATA, DECOMP};

/// A normalization form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    Nfc,
    Nfd,
    Nfkc,
    Nfkd,
}

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const N_COUNT: u32 = V_COUNT * T_COUNT;
const S_COUNT: u32 = L_COUNT * N_COUNT;

fn ccc(cp: u32) -> u8 {
    if cp < 0x300 {
        return 0;
    }
    CCC.binary_search_by_key(&cp, |e| e.0)
        .map_or(0, |i| CCC[i].1)
}

fn decompose_into(cp: u32, compat: bool, out: &mut Vec<u32>) {
    if (S_BASE..S_BASE + S_COUNT).contains(&cp) {
        let s = cp - S_BASE;
        out.push(L_BASE + s / N_COUNT);
        out.push(V_BASE + (s % N_COUNT) / T_COUNT);
        let t = s % T_COUNT;
        if t != 0 {
            out.push(T_BASE + t);
        }
        return;
    }
    if cp < 0xA0 || (!compat && cp < 0xC0) {
        out.push(cp);
        return;
    }
    match DECOMP.binary_search_by_key(&cp, |e| e.0) {
        Ok(i) => {
            let (_, co, cl, ko, kl) = DECOMP[i];
            let (off, len) = if compat { (ko, kl) } else { (co, cl) };
            if len == 0 {
                out.push(cp);
            } else {
                let off = usize::from(off);
                out.extend_from_slice(DATA.get(off..off + usize::from(len)).unwrap_or(&[]));
            }
        }
        Err(_) => out.push(cp),
    }
}

fn compose_pair(a: u32, b: u32) -> Option<u32> {
    // Hangul LV and LVT.
    if (L_BASE..L_BASE + L_COUNT).contains(&a) && (V_BASE..V_BASE + V_COUNT).contains(&b) {
        return Some(S_BASE + ((a - L_BASE) * V_COUNT + (b - V_BASE)) * T_COUNT);
    }
    if (S_BASE..S_BASE + S_COUNT).contains(&a)
        && (a - S_BASE).is_multiple_of(T_COUNT)
        && (T_BASE + 1..T_BASE + T_COUNT).contains(&b)
    {
        return Some(a + (b - T_BASE));
    }
    COMPOSE
        .binary_search_by(|e| (e.0, e.1).cmp(&(a, b)))
        .ok()
        .map(|i| COMPOSE[i].2)
}

fn decode(units: &[u16]) -> Vec<u32> {
    let mut v = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let (cp, n, _) = crate::string::code_point_at_units(units, i);
        v.push(cp);
        i += n;
    }
    v
}

/// Normalizes `units` to `form`.
pub(crate) fn normalize(units: &[u16], form: Form) -> Vec<u16> {
    // Fast path: Latin-1 below the first decomposable character.
    if units.iter().all(|&u| u < 0xA0)
        || (matches!(form, Form::Nfc | Form::Nfd) && units.iter().all(|&u| u < 0xC0))
    {
        return units.to_vec();
    }
    let compat = matches!(form, Form::Nfkc | Form::Nfkd);
    let mut d = Vec::with_capacity(units.len());
    for cp in decode(units) {
        decompose_into(cp, compat, &mut d);
    }
    // Canonical ordering: stable sort of each run of non-starters.
    let mut i = 0;
    while i < d.len() {
        if ccc(d[i]) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < d.len() && ccc(d[i]) != 0 {
            i += 1;
        }
        d[start..i].sort_by_key(|&c| ccc(c));
    }
    if matches!(form, Form::Nfc | Form::Nfkc) {
        d = compose(d);
    }
    let mut out = Vec::with_capacity(d.len());
    for cp in d {
        if cp > 0xFFFF {
            let v = cp - 0x10000;
            out.push(0xD800 + (v >> 10) as u16);
            out.push(0xDC00 + (v & 0x3FF) as u16);
        } else {
            out.push(cp as u16);
        }
    }
    out
}

/// Canonical composition algorithm (UAX #15 §1.3 / D117).
fn compose(d: Vec<u32>) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::with_capacity(d.len());
    let mut starter: Option<usize> = None;
    let mut last_ccc: i32 = -1;
    for cp in d {
        let c = i32::from(ccc(cp));
        if let Some(si) = starter {
            // Blocked if a character in between has ccc 0 or >= c.
            let blocked = last_ccc != -1 && (last_ccc == 0 || last_ccc >= c);
            if !blocked && let Some(comp) = compose_pair(out[si], cp) {
                out[si] = comp;
                continue;
            }
        }
        if c == 0 {
            starter = Some(out.len());
            last_ccc = -1;
        } else {
            last_ccc = c;
        }
        out.push(cp);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str, f: Form) -> String {
        let u: Vec<u16> = s.encode_utf16().collect();
        String::from_utf16(&normalize(&u, f)).unwrap_or_default()
    }

    #[test]
    fn forms() {
        assert_eq!(n("e\u{301}", Form::Nfc), "\u{e9}");
        assert_eq!(n("\u{e9}", Form::Nfd), "e\u{301}");
        assert_eq!(n("\u{1E9B}\u{323}", Form::Nfc), "\u{1E9B}\u{323}");
        assert_eq!(n("\u{1E9B}\u{323}", Form::Nfd), "\u{17F}\u{323}\u{307}");
        assert_eq!(n("\u{1E9B}\u{323}", Form::Nfkc), "\u{1E69}");
        assert_eq!(n("\u{1E9B}\u{323}", Form::Nfkd), "s\u{323}\u{307}");
        assert_eq!(n("\u{AC00}", Form::Nfd), "\u{1100}\u{1161}");
        assert_eq!(n("\u{1100}\u{1161}\u{11A8}", Form::Nfc), "\u{AC01}");
    }
}
