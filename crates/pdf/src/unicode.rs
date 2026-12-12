//! The text of glyphs (for ToUnicode maps): the font's `cmap` in
//! reverse, then what GSUB single substitutions (small caps, alternates)
//! and ligatures (`fi`) make from glyphs whose text is known.

use std::collections::HashMap;

use skrifa::MetadataProvider;
use skrifa::raw::TableProvider;
use skrifa::raw::tables::gsub::{LigatureSubst, SingleSubst, SubstitutionSubtables};

/// Most GSUB entries looked at (malicious fonts).
const MAX_STEPS: usize = 200_000;

/// The text of each glyph of `font` that has one.
pub(crate) fn glyph_text(font: &skrifa::FontRef<'_>) -> HashMap<u32, String> {
    let mut map: HashMap<u32, String> = HashMap::new();
    for (c, gid) in font.charmap().mappings() {
        let Some(ch) = char::from_u32(c) else {
            continue;
        };
        if ch.is_control() {
            continue;
        }
        let g = gid.to_u32();
        // Prefer the lowest code point (e.g. U+0020 over U+00A0), but a
        // BMP letter over a private-use one.
        let better = match map.get(&g).and_then(|s| s.chars().next()) {
            None => true,
            Some(old) => private_use(old) && !private_use(ch) || (!private_use(ch) && ch < old),
        };
        if better {
            map.insert(g, ch.to_string());
        }
    }
    let _ = gsub_text(font, &mut map);
    map
}

fn private_use(c: char) -> bool {
    matches!(c as u32, 0xE000..=0xF8FF | 0xF0000..=0x10FFFF)
}

fn gsub_text(
    font: &skrifa::FontRef<'_>,
    map: &mut HashMap<u32, String>,
) -> Result<(), skrifa::raw::ReadError> {
    let gsub = font.gsub()?;
    let Some(list) = gsub.original_lookup_list() else {
        return Ok(());
    };
    let list = list?;
    let mut steps = 0usize;
    // Two passes: a ligature of alternates, alternates of ligatures.
    for _ in 0..2 {
        for lookup in list.lookups().iter() {
            let Ok(lookup) = lookup else { continue };
            let Ok(subtables) = lookup.subtables() else {
                continue;
            };
            match subtables {
                SubstitutionSubtables::Single(s) => {
                    for t in s.iter() {
                        let Ok(t) = t else { continue };
                        match t {
                            SingleSubst::Format1(f) => {
                                let Ok(cov) = f.coverage() else { continue };
                                let delta = i32::from(f.delta_glyph_id());
                                for g in cov.iter() {
                                    steps += 1;
                                    let to = (g.to_u32() as i32 + delta).rem_euclid(65536) as u32;
                                    add(map, g.to_u32(), to);
                                }
                            }
                            SingleSubst::Format2(f) => {
                                let Ok(cov) = f.coverage() else { continue };
                                for (g, to) in cov.iter().zip(f.substitute_glyph_ids()) {
                                    steps += 1;
                                    add(map, g.to_u32(), u32::from(to.get().to_u16()));
                                }
                            }
                            _ => {}
                        }
                        if steps > MAX_STEPS {
                            return Ok(());
                        }
                    }
                }
                SubstitutionSubtables::Ligature(s) => {
                    for t in s.iter() {
                        let Ok(LigatureSubst::Format1(f)) = t else {
                            continue;
                        };
                        let Ok(cov) = f.coverage() else { continue };
                        for (first, set) in cov.iter().zip(f.ligature_sets().iter()) {
                            let Ok(set) = set else { continue };
                            for lig in set.ligatures().iter() {
                                steps += 1;
                                let Ok(lig) = lig else { continue };
                                let target = u32::from(lig.ligature_glyph().to_u16());
                                if map.contains_key(&target) {
                                    continue;
                                }
                                let mut text = match map.get(&first.to_u32()) {
                                    Some(t) => t.clone(),
                                    None => continue,
                                };
                                let mut ok = true;
                                for c in lig.component_glyph_ids() {
                                    match map.get(&u32::from(c.get().to_u16())) {
                                        Some(t) => text.push_str(t),
                                        None => {
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                if ok && text.chars().count() <= 8 {
                                    map.insert(target, text);
                                }
                            }
                            if steps > MAX_STEPS {
                                return Ok(());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn add(map: &mut HashMap<u32, String>, from: u32, to: u32) {
    if !map.contains_key(&to)
        && let Some(t) = map.get(&from)
    {
        let t = t.clone();
        map.insert(to, t);
    }
}

/// A ToUnicode CMap stream for `entries` (code, text), codes of `bytes`
/// bytes.
pub(crate) fn to_unicode_cmap(entries: &[(u32, String)], bytes: usize) -> String {
    use std::fmt::Write as _;
    let mut out = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n",
    );
    let width = bytes * 2;
    let max = if bytes == 1 { 0xFF } else { 0xFFFF };
    let _ = writeln!(out, "<{:0width$X}> <{max:0width$X}>", 0);
    out.push_str("endcodespacerange\n");
    for chunk in entries.chunks(100) {
        let _ = writeln!(out, "{} beginbfchar", chunk.len());
        for (code, text) in chunk {
            let _ = write!(out, "<{code:0width$X}> <");
            for u in text.encode_utf16() {
                let _ = write!(out, "{u:04X}");
            }
            out.push_str(">\n");
        }
        out.push_str("endbfchar\n");
    }
    out.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    out
}
