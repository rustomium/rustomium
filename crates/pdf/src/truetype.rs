//! TrueType (`glyf`) subsetting that keeps glyph ids: the glyphs not used
//! (nor used as components of used composite glyphs) become empty, the
//! tables a PDF viewer needs are kept and the rest dropped.

use std::collections::BTreeSet;

use skrifa::raw::types::Tag;

/// Tables kept (`cmap` is not needed: CIDs are glyph ids).
const KEEP: [&[u8; 4]; 8] = [
    b"cvt ", b"fpgm", b"glyf", b"head", b"hhea", b"hmtx", b"maxp", b"prep",
];

fn be16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*d.get(at)?, *d.get(at + 1)?]))
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes([
        *d.get(at)?,
        *d.get(at + 1)?,
        *d.get(at + 2)?,
        *d.get(at + 3)?,
    ]))
}

/// The glyph offsets of `loca` (`glyph_count + 1` of them).
fn loca(loca: &[u8], long: bool, glyph_count: usize) -> Option<Vec<usize>> {
    (0..=glyph_count)
        .map(|i| {
            if long {
                be32(loca, i * 4).map(|v| v as usize)
            } else {
                be16(loca, i * 2).map(|v| usize::from(v) * 2)
            }
        })
        .collect()
}

/// The components of composite glyph `data`.
fn components(data: &[u8]) -> Vec<u16> {
    let mut out = Vec::new();
    if data.len() < 10 || i16::from_be_bytes([data[0], data[1]]) >= 0 {
        return out;
    }
    let mut at = 10;
    loop {
        let (Some(flags), Some(gid)) = (be16(data, at), be16(data, at + 2)) else {
            break;
        };
        out.push(gid);
        at += 4;
        at += if flags & 0x0001 != 0 { 4 } else { 2 };
        if flags & 0x0008 != 0 {
            at += 2;
        } else if flags & 0x0040 != 0 {
            at += 4;
        } else if flags & 0x0080 != 0 {
            at += 8;
        }
        if flags & 0x0020 == 0 || out.len() > 64 {
            break;
        }
    }
    out
}

/// A TrueType font program with only the glyphs `used` (and their
/// components) and the tables a PDF viewer needs; `None` if `font` is not
/// a usable TrueType font.
pub(crate) fn subset(font: &skrifa::FontRef<'_>, used: &BTreeSet<u16>) -> Option<Vec<u8>> {
    let table = |tag: &[u8; 4]| font.table_data(Tag::new(tag)).map(|d| d.as_bytes());
    let head = table(b"head")?;
    let maxp = table(b"maxp")?;
    let glyf = table(b"glyf")?;
    let loca_data = table(b"loca")?;
    let long = be16(head, 50)? != 0;
    let count = usize::from(be16(maxp, 4)?);
    let offsets = loca(loca_data, long, count)?;
    let glyph = |g: usize| -> Option<&[u8]> {
        let (a, b) = (*offsets.get(g)?, *offsets.get(g + 1)?);
        if a >= b {
            return Some(&[]);
        }
        glyf.get(a..b)
    };
    // The closure of composite glyphs; .notdef is always kept.
    let mut keep: BTreeSet<u16> = BTreeSet::new();
    let mut todo: Vec<u16> = used.iter().copied().chain([0]).collect();
    while let Some(g) = todo.pop() {
        if usize::from(g) >= count || !keep.insert(g) || keep.len() > 70_000 {
            continue;
        }
        for c in components(glyph(usize::from(g))?) {
            todo.push(c);
        }
    }
    let mut new_glyf: Vec<u8> = Vec::new();
    let mut new_loca: Vec<u8> = Vec::with_capacity((count + 1) * 4);
    for g in 0..count {
        new_loca.extend_from_slice(&u32::try_from(new_glyf.len()).ok()?.to_be_bytes());
        if keep.contains(&u16::try_from(g).ok()?) {
            new_glyf.extend_from_slice(glyph(g)?);
            while new_glyf.len() % 4 != 0 {
                new_glyf.push(0);
            }
        }
    }
    new_loca.extend_from_slice(&u32::try_from(new_glyf.len()).ok()?.to_be_bytes());
    let mut new_head = head.to_vec();
    // Long loca offsets; the checksum adjustment is recomputed below.
    new_head.get_mut(50..52)?.copy_from_slice(&1u16.to_be_bytes());
    new_head.get_mut(8..12)?.copy_from_slice(&[0; 4]);
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    for tag in KEEP {
        let data = match tag {
            b"glyf" => std::mem::take(&mut new_glyf),
            b"head" => new_head.clone(),
            _ => match table(tag) {
                Some(d) => d.to_vec(),
                None => continue,
            },
        };
        tables.push((*tag, data));
    }
    tables.push((*b"loca", new_loca));
    tables.sort_by(|a, b| a.0.cmp(&b.0));
    Some(sfnt(&tables))
}

fn checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    for chunk in data.chunks(4) {
        let mut b = [0u8; 4];
        b[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(b));
    }
    sum
}

/// An sfnt file of `tables` (sorted by tag).
pub(crate) fn sfnt(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let n = tables.len() as u16;
    let mut pow = 1u16;
    let mut log = 0u16;
    while pow * 2 <= n {
        pow *= 2;
        log += 1;
    }
    let mut out = Vec::new();
    let version: u32 = if tables.iter().any(|t| &t.0 == b"CFF ") {
        0x4F54_544F
    } else {
        0x0001_0000
    };
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(&n.to_be_bytes());
    out.extend_from_slice(&(pow * 16).to_be_bytes());
    out.extend_from_slice(&log.to_be_bytes());
    out.extend_from_slice(&(n * 16 - pow * 16).to_be_bytes());
    let mut offset = 12 + 16 * tables.len();
    let mut head_at = None;
    for (tag, data) in tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&checksum(data).to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += data.len().div_ceil(4) * 4;
    }
    for (tag, data) in tables {
        if tag == b"head" {
            head_at = Some(out.len());
        }
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    if let Some(at) = head_at {
        let adjust = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
        if let Some(slot) = out.get_mut(at + 8..at + 12) {
            slot.copy_from_slice(&adjust.to_be_bytes());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_components() {
        // numberOfContours -1, bbox, then two components (word args,
        // MORE_COMPONENTS on the first).
        let mut g = vec![0xFF, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0];
        g.extend_from_slice(&[0x00, 0x21, 0x00, 0x05, 0, 0, 0, 0]);
        g.extend_from_slice(&[0x00, 0x00, 0x00, 0x07, 0, 0]);
        assert_eq!(components(&g), vec![5, 7]);
        assert!(components(&[0, 1, 0, 0, 0, 0, 0, 0, 0, 0]).is_empty());
    }

    #[test]
    fn sfnt_directory() {
        let f = sfnt(&[(*b"abcd", vec![1, 2, 3]), (*b"head", vec![0; 54])]);
        assert_eq!(&f[..4], &[0, 1, 0, 0]);
        assert_eq!(be16(&f, 4), Some(2));
        // Whole-file checksum after adjustment.
        assert_eq!(checksum(&f), 0xB1B0_AFBA);
    }
}
