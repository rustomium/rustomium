//! CFF subsetting by blanking: the charstrings of the glyphs not used
//! become `endchar`, everything else is kept (subroutines included), and
//! the font is written again with the offsets that changed. Glyph ids do
//! not change; for CID-keyed fonts the CIDs of glyphs come from the
//! charset ([`Cff::gid_to_cid`]).

use std::collections::BTreeSet;

/// A parsed INDEX: the byte range of each item, and where it ends.
struct Index {
    items: Vec<(usize, usize)>,
    end: usize,
}

fn u8_at(d: &[u8], at: usize) -> Option<usize> {
    d.get(at).map(|&b| usize::from(b))
}

fn u16_at(d: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16::from_be_bytes([
        *d.get(at)?,
        *d.get(at + 1)?,
    ])))
}

fn offset_at(d: &[u8], at: usize, size: usize) -> Option<usize> {
    let mut v = 0usize;
    for i in 0..size {
        v = (v << 8) | usize::from(*d.get(at + i)?);
    }
    Some(v)
}

fn index(d: &[u8], at: usize) -> Option<Index> {
    let count = u16_at(d, at)?;
    if count == 0 {
        return Some(Index {
            items: Vec::new(),
            end: at + 2,
        });
    }
    let off_size = u8_at(d, at + 2)?;
    if !(1..=4).contains(&off_size) {
        return None;
    }
    let base = at + 3 + (count + 1) * off_size - 1;
    let mut items = Vec::with_capacity(count);
    let mut prev = offset_at(d, at + 3, off_size)?;
    for i in 1..=count {
        let next = offset_at(d, at + 3 + i * off_size, off_size)?;
        if next < prev || base + next > d.len() {
            return None;
        }
        items.push((base + prev, base + next));
        prev = next;
    }
    Some(Index {
        items,
        end: base + prev,
    })
}

/// Writes an INDEX of `items`.
fn write_index(out: &mut Vec<u8>, items: &[&[u8]]) {
    out.extend_from_slice(&(items.len() as u16).to_be_bytes());
    if items.is_empty() {
        return;
    }
    let total: usize = items.iter().map(|i| i.len()).sum::<usize>() + 1;
    let off_size = if total < 0x100 {
        1
    } else if total < 0x1_0000 {
        2
    } else if total < 0x100_0000 {
        3
    } else {
        4
    };
    out.push(off_size as u8);
    let mut off = 1usize;
    let push = |out: &mut Vec<u8>, v: usize| {
        out.extend_from_slice(&(v as u32).to_be_bytes()[4 - off_size..]);
    };
    push(out, off);
    for i in items {
        off += i.len();
        push(out, off);
    }
    for i in items {
        out.extend_from_slice(i);
    }
}

/// The size of an INDEX of items of these sizes.
fn index_size(sizes: &[usize]) -> usize {
    if sizes.is_empty() {
        return 2;
    }
    let total: usize = sizes.iter().sum::<usize>() + 1;
    let off_size = if total < 0x100 {
        1
    } else if total < 0x1_0000 {
        2
    } else if total < 0x100_0000 {
        3
    } else {
        4
    };
    3 + (sizes.len() + 1) * off_size + total - 1
}

/// A DICT entry: the operator (escaped ones as `1200 + b`), its operands
/// as written and as integers (reals are 0).
struct Entry {
    op: u16,
    raw: Vec<u8>,
    ints: Vec<i64>,
}

fn parse_dict(d: &[u8]) -> Option<Vec<Entry>> {
    let mut out = Vec::new();
    let mut raw = Vec::new();
    let mut ints = Vec::new();
    let mut i = 0;
    while i < d.len() {
        let b = d[i];
        match b {
            0..=21 => {
                let op = if b == 12 {
                    i += 1;
                    1200 + u16::from(*d.get(i)?)
                } else {
                    u16::from(b)
                };
                i += 1;
                out.push(Entry {
                    op,
                    raw: std::mem::take(&mut raw),
                    ints: std::mem::take(&mut ints),
                });
            }
            28 => {
                raw.extend_from_slice(d.get(i..i + 3)?);
                ints.push(i64::from(i16::from_be_bytes([d[i + 1], d[i + 2]])));
                i += 3;
            }
            29 => {
                raw.extend_from_slice(d.get(i..i + 5)?);
                ints.push(i64::from(i32::from_be_bytes([
                    d[i + 1],
                    d[i + 2],
                    d[i + 3],
                    d[i + 4],
                ])));
                i += 5;
            }
            30 => {
                let start = i;
                i += 1;
                loop {
                    let n = *d.get(i)?;
                    i += 1;
                    if n & 0x0F == 0x0F || n >> 4 == 0x0F {
                        break;
                    }
                }
                raw.extend_from_slice(&d[start..i]);
                ints.push(0);
            }
            32..=246 => {
                raw.push(b);
                ints.push(i64::from(b) - 139);
                i += 1;
            }
            247..=250 => {
                let w = *d.get(i + 1)?;
                raw.extend_from_slice(&[b, w]);
                ints.push((i64::from(b) - 247) * 256 + i64::from(w) + 108);
                i += 2;
            }
            251..=254 => {
                let w = *d.get(i + 1)?;
                raw.extend_from_slice(&[b, w]);
                ints.push(-(i64::from(b) - 251) * 256 - i64::from(w) - 108);
                i += 2;
            }
            _ => return None,
        }
    }
    Some(out)
}

fn int5(v: usize) -> [u8; 5] {
    let b = (v as i32).to_be_bytes();
    [29, b[0], b[1], b[2], b[3]]
}

/// Writes `entries` with the operands of the operators in `replace`
/// written as 5-byte integers.
fn write_dict(entries: &[Entry], replace: &[(u16, Vec<usize>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in entries {
        match replace.iter().find(|r| r.0 == e.op) {
            Some((_, values)) => {
                for v in values {
                    out.extend_from_slice(&int5(*v));
                }
            }
            None => out.extend_from_slice(&e.raw),
        }
        if e.op >= 1200 {
            out.extend_from_slice(&[12, (e.op - 1200) as u8]);
        } else {
            out.push(e.op as u8);
        }
    }
    out
}

fn get(entries: &[Entry], op: u16) -> Option<&[i64]> {
    entries
        .iter()
        .find(|e| e.op == op)
        .map(|e| e.ints.as_slice())
}

fn uint(v: i64) -> Option<usize> {
    usize::try_from(v).ok()
}

/// A Private DICT and its local subroutines, written together.
fn private_blob(cff: &[u8], size: usize, offset: usize) -> Option<Vec<u8>> {
    let dict = cff.get(offset..offset.checked_add(size)?)?;
    let entries = parse_dict(dict)?;
    let Some(subrs) = get(&entries, 19).and_then(|v| v.last().copied()) else {
        return Some(dict.to_vec());
    };
    let subrs_at = offset.checked_add(uint(subrs)?)?;
    let subrs_index = index(cff, subrs_at)?;
    let subrs_data = cff.get(subrs_at..subrs_index.end)?;
    // The dict's own size with a 5-byte Subrs operand.
    let mut out = write_dict(&entries, &[(19, vec![0])]);
    let len = out.len();
    out = write_dict(&entries, &[(19, vec![len])]);
    out.extend_from_slice(subrs_data);
    Some(out)
}

/// The size of a charset of `glyphs` glyphs at `at`.
fn charset_size(d: &[u8], at: usize, glyphs: usize) -> Option<usize> {
    match u8_at(d, at)? {
        0 => Some(1 + glyphs.saturating_sub(1) * 2),
        f @ (1 | 2) => {
            let mut covered = 1;
            let mut p = at + 1;
            while covered < glyphs {
                let left = if f == 1 {
                    u8_at(d, p + 2)?
                } else {
                    u16_at(d, p + 2)?
                };
                covered += left + 1;
                p += if f == 1 { 3 } else { 4 };
            }
            Some(p - at)
        }
        _ => None,
    }
}

/// The CIDs (or SIDs) of the glyphs, from a charset.
fn charset_ids(d: &[u8], at: usize, glyphs: usize) -> Option<Vec<u16>> {
    let mut out = vec![0u16];
    match u8_at(d, at)? {
        0 => {
            for i in 1..glyphs {
                out.push(u16_at(d, at + 1 + (i - 1) * 2)? as u16);
            }
        }
        f @ (1 | 2) => {
            let mut p = at + 1;
            while out.len() < glyphs {
                let first = u16_at(d, p)?;
                let left = if f == 1 {
                    u8_at(d, p + 2)?
                } else {
                    u16_at(d, p + 2)?
                };
                for k in 0..=left {
                    if out.len() >= glyphs {
                        break;
                    }
                    out.push((first + k).min(0xFFFF) as u16);
                }
                p += if f == 1 { 3 } else { 4 };
            }
        }
        _ => return None,
    }
    Some(out)
}

fn encoding_size(d: &[u8], at: usize) -> Option<usize> {
    let format = u8_at(d, at)?;
    let mut size = match format & 0x7F {
        0 => 2 + u8_at(d, at + 1)?,
        1 => 2 + u8_at(d, at + 1)? * 2,
        _ => return None,
    };
    if format & 0x80 != 0 {
        size += 1 + u8_at(d, at + size)? * 3;
    }
    Some(size)
}

fn fd_select_size(d: &[u8], at: usize, glyphs: usize) -> Option<usize> {
    match u8_at(d, at)? {
        0 => Some(1 + glyphs),
        3 => Some(1 + 2 + u16_at(d, at + 1)? * 3 + 2),
        _ => None,
    }
}

/// A CFF font program subset by blanking.
#[derive(Debug)]
pub(crate) struct Cff {
    /// The new font program.
    pub(crate) data: Vec<u8>,
    /// For CID-keyed fonts, the CID of each glyph.
    pub(crate) gid_to_cid: Option<Vec<u16>>,
}

/// Blanks the glyphs of `cff` not in `used` (.notdef stays); `None` if the
/// font cannot be read.
pub(crate) fn subset(cff: &[u8], used: &BTreeSet<u16>) -> Option<Cff> {
    let hdr_size = u8_at(cff, 2)?;
    let names = index(cff, hdr_size)?;
    let top = index(cff, names.end)?;
    let strings = index(cff, top.end)?;
    let gsubrs = index(cff, strings.end)?;
    let &(t0, t1) = top.items.first()?;
    let top_dict = parse_dict(cff.get(t0..t1)?)?;
    let charstrings_at = uint(*get(&top_dict, 17)?.first()?)?;
    let charstrings = index(cff, charstrings_at)?;
    let glyphs = charstrings.items.len();
    let cid_keyed = get(&top_dict, 1230).is_some();
    let charset_at = get(&top_dict, 15)
        .and_then(|v| v.first().copied())
        .unwrap_or(0);
    let charset_at = uint(charset_at)?;
    let encoding_at = uint(
        get(&top_dict, 16)
            .and_then(|v| v.first().copied())
            .unwrap_or(0),
    )?;

    // The new charstrings.
    const ENDCHAR: &[u8] = &[14];
    let new_strings: Vec<&[u8]> = charstrings
        .items
        .iter()
        .enumerate()
        .map(|(g, &(a, b))| {
            if g == 0 || u16::try_from(g).is_ok_and(|g| used.contains(&g)) {
                &cff[a..b]
            } else {
                ENDCHAR
            }
        })
        .collect();

    // Pieces after the fixed part, in order.
    let charset = if charset_at > 2 {
        let n = charset_size(cff, charset_at, glyphs)?;
        Some(cff.get(charset_at..charset_at + n)?.to_vec())
    } else {
        None
    };
    let encoding = if encoding_at > 1 && !cid_keyed {
        let n = encoding_size(cff, encoding_at)?;
        Some(cff.get(encoding_at..encoding_at + n)?.to_vec())
    } else {
        None
    };
    let private = match get(&top_dict, 18) {
        Some([size, offset]) if !cid_keyed => {
            Some(private_blob(cff, uint(*size)?, uint(*offset)?)?)
        }
        _ => None,
    };
    let (fd_select, fd_dicts, fd_privates) = if cid_keyed {
        let at = uint(*get(&top_dict, 1237)?.first()?)?;
        let n = fd_select_size(cff, at, glyphs)?;
        let select = cff.get(at..at + n)?.to_vec();
        let fd_array = index(cff, uint(*get(&top_dict, 1236)?.first()?)?)?;
        let mut dicts = Vec::new();
        let mut privates = Vec::new();
        for &(a, b) in &fd_array.items {
            let d = parse_dict(cff.get(a..b)?)?;
            let p = match get(&d, 18) {
                Some([size, offset]) => Some(private_blob(cff, uint(*size)?, uint(*offset)?)?),
                _ => None,
            };
            dicts.push(d);
            privates.push(p);
        }
        (Some(select), dicts, privates)
    } else {
        (None, Vec::new(), Vec::new())
    };

    // Layout: header, Name, Top DICT, String, Global Subrs, then charset,
    // encoding, CharStrings, Private, FDSelect, FDArray, FD privates.
    let placeholder = |v: usize| vec![v];
    let mut replace: Vec<(u16, Vec<usize>)> = vec![(17, placeholder(0))];
    if charset.is_some() {
        replace.push((15, placeholder(0)));
    }
    if encoding.is_some() {
        replace.push((16, placeholder(0)));
    }
    if private.is_some() {
        replace.push((18, vec![0, 0]));
    }
    if cid_keyed {
        replace.push((1236, placeholder(0)));
        replace.push((1237, placeholder(0)));
    }
    let top_len = write_dict(&top_dict, &replace).len();
    let mut pos = 4
        + (names.end - hdr_size)
        + index_size(&[top_len])
        + (strings.end - top.end)
        + (gsubrs.end - strings.end);
    let mut set = |op: u16, values: Vec<usize>| {
        if let Some(r) = replace.iter_mut().find(|r| r.0 == op) {
            r.1 = values;
        }
    };
    if let Some(c) = &charset {
        set(15, vec![pos]);
        pos += c.len();
    }
    if let Some(e) = &encoding {
        set(16, vec![pos]);
        pos += e.len();
    }
    set(17, vec![pos]);
    let sizes: Vec<usize> = new_strings.iter().map(|s| s.len()).collect();
    pos += index_size(&sizes);
    if let Some(p) = &private {
        // (The Private DICT's own size, without its subroutines.)
        set(18, vec![private_dict_len(p), pos]);
        pos += p.len();
    }
    let mut fd_out: Vec<Vec<u8>> = Vec::new();
    if let Some(s) = &fd_select {
        set(1237, vec![pos]);
        pos += s.len();
        set(1236, vec![pos]);
        // FD dicts with placeholder Private offsets have a fixed size.
        let sized: Vec<Vec<u8>> = fd_dicts
            .iter()
            .zip(&fd_privates)
            .map(|(d, p)| match p {
                Some(_) => write_dict(d, &[(18, vec![0, 0])]),
                None => write_dict(d, &[]),
            })
            .collect();
        let sizes: Vec<usize> = sized.iter().map(Vec::len).collect();
        let mut private_pos = pos + index_size(&sizes);
        for (d, p) in fd_dicts.iter().zip(&fd_privates) {
            match p {
                Some(p) => {
                    fd_out.push(write_dict(
                        d,
                        &[(18, vec![private_dict_len(p), private_pos])],
                    ));
                    private_pos += p.len();
                }
                None => fd_out.push(write_dict(d, &[])),
            }
        }
    }
    let new_top = write_dict(&top_dict, &replace);
    debug_assert_eq!(new_top.len(), top_len);

    let mut out = Vec::with_capacity(cff.len());
    out.extend_from_slice(&[1, 0, 4, 4]);
    out.extend_from_slice(&cff[hdr_size..names.end]);
    write_index(&mut out, &[&new_top]);
    out.extend_from_slice(&cff[top.end..gsubrs.end]);
    if let Some(c) = &charset {
        out.extend_from_slice(c);
    }
    if let Some(e) = &encoding {
        out.extend_from_slice(e);
    }
    write_index(&mut out, &new_strings);
    if let Some(p) = &private {
        out.extend_from_slice(p);
    }
    if let Some(s) = &fd_select {
        out.extend_from_slice(s);
        let items: Vec<&[u8]> = fd_out.iter().map(Vec::as_slice).collect();
        write_index(&mut out, &items);
        for p in fd_privates.iter().flatten() {
            out.extend_from_slice(p);
        }
    }
    let gid_to_cid = if cid_keyed {
        Some(if charset_at > 2 {
            charset_ids(cff, charset_at, glyphs)?
        } else {
            (0..glyphs).map(|g| g as u16).collect()
        })
    } else {
        None
    };
    Some(Cff {
        data: out,
        gid_to_cid,
    })
}

/// The length of the Private DICT at the start of `blob` (made by
/// [`private_blob`]: the subroutines, if any, start where its Subrs
/// operand says).
fn private_dict_len(blob: &[u8]) -> usize {
    // The dict is followed by the Subrs INDEX: find the Subrs operator by
    // parsing entries until the dict's own length is reached.
    let mut i = 0;
    let mut last_subrs: Option<usize> = None;
    let mut ints: Vec<i64> = Vec::new();
    while i < blob.len() {
        let b = blob[i];
        match b {
            0..=21 => {
                if b == 19 {
                    last_subrs = ints.last().and_then(|&v| usize::try_from(v).ok());
                    // Subrs is written last-but-not-necessarily; its value
                    // is the dict length.
                    if let Some(len) = last_subrs {
                        return len;
                    }
                }
                ints.clear();
                i += if b == 12 { 2 } else { 1 };
            }
            28 => {
                ints.push(0);
                i += 3;
            }
            29 => {
                let v = blob
                    .get(i + 1..i + 5)
                    .map(|s| i64::from(i32::from_be_bytes([s[0], s[1], s[2], s[3]])))
                    .unwrap_or(0);
                ints.push(v);
                i += 5;
            }
            30 => {
                i += 1;
                while let Some(&n) = blob.get(i) {
                    i += 1;
                    if n & 0x0F == 0x0F || n >> 4 == 0x0F {
                        break;
                    }
                }
                ints.push(0);
            }
            32..=246 => {
                ints.push(i64::from(b) - 139);
                i += 1;
            }
            _ => {
                ints.push(0);
                i += 2;
            }
        }
    }
    last_subrs.unwrap_or(blob.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_round_trip() {
        let mut out = Vec::new();
        write_index(&mut out, &[b"ab", b"", b"cde"]);
        assert_eq!(out.len(), index_size(&[2, 0, 3]));
        let idx = index(&out, 0).unwrap();
        let items: Vec<&[u8]> = idx.items.iter().map(|&(a, b)| &out[a..b]).collect();
        assert_eq!(items, vec![&b"ab"[..], b"", b"cde"]);
        assert_eq!(idx.end, out.len());
    }

    #[test]
    fn dict_operands() {
        // 100 200 Private, 5 Subrs (escaped ROS-like op after).
        let d = [239, 247, 92, 18, 144, 19, 139, 139, 139, 12, 30];
        let e = parse_dict(&d).unwrap();
        assert_eq!(e[0].op, 18);
        assert_eq!(e[0].ints, vec![100, 200]);
        assert_eq!(e[1].ints, vec![5]);
        assert_eq!(e[2].op, 1230);
        let w = write_dict(&e, &[(19, vec![70000])]);
        let back = parse_dict(&w).unwrap();
        assert_eq!(back[1].ints, vec![70000]);
        assert_eq!(back[0].ints, vec![100, 200]);
    }

    #[test]
    fn private_with_subrs() {
        // A Private DICT (Subrs at its end + 0) followed by an empty INDEX.
        let mut cff = vec![0u8; 10];
        let dict = [139 + 2, 19];
        cff.extend_from_slice(&dict);
        cff.extend_from_slice(&[0, 0]);
        let blob = private_blob(&cff, 2, 10).unwrap();
        assert_eq!(private_dict_len(&blob), 6);
        assert_eq!(&blob[6..], &[0, 0]);
    }
}
