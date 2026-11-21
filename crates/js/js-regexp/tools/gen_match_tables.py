#!/usr/bin/env python3
"""Generates the Unicode data tables used by the oxide-js-regexp *matcher*.

Usage (from the repository root):

    python crates/js/js-regexp/tools/gen_match_tables.py <ucd-dir>

where <ucd-dir> holds, from https://www.unicode.org/Public/17.0.0/ucd/ (flattened):
  CaseFolding.txt UnicodeData.txt SpecialCasing.txt Scripts.txt
  ScriptExtensions.txt PropList.txt DerivedCoreProperties.txt
  DerivedBinaryProperties.txt DerivedNormalizationProps.txt
  PropertyAliases.txt PropertyValueAliases.txt emoji-data.txt
  DerivedGeneralCategory.txt
and, from https://www.unicode.org/Public/17.0.0/emoji/:
  emoji-sequences.txt emoji-zwj-sequences.txt

Output: crates/js/js-regexp/src/match_tables.rs
  - simple case folding (ECMA-262 Canonicalize for u/v + i, sec 22.2.2.7.3)
  - the non-Unicode Canonicalize mapping (toUppercase based) for the BMP
  - range tables for General_Category, Script, Script_Extensions, the binary
    properties of ECMA-262 table 67 and the properties of strings (table 68)
"""

import os
import sys

UNICODE_VERSION = "17.0.0"

BINARY = [
    "ASCII", "ASCII_Hex_Digit", "Alphabetic", "Any", "Assigned", "Bidi_Control",
    "Bidi_Mirrored", "Case_Ignorable", "Cased", "Changes_When_Casefolded",
    "Changes_When_Casemapped", "Changes_When_Lowercased",
    "Changes_When_NFKC_Casefolded", "Changes_When_Titlecased",
    "Changes_When_Uppercased", "Dash", "Default_Ignorable_Code_Point",
    "Deprecated", "Diacritic", "Emoji", "Emoji_Component", "Emoji_Modifier",
    "Emoji_Modifier_Base", "Emoji_Presentation", "Extended_Pictographic",
    "Extender", "Grapheme_Base", "Grapheme_Extend", "Hex_Digit",
    "IDS_Binary_Operator", "IDS_Trinary_Operator", "ID_Continue", "ID_Start",
    "Ideographic", "Join_Control", "Logical_Order_Exception", "Lowercase",
    "Math", "Noncharacter_Code_Point", "Pattern_Syntax", "Pattern_White_Space",
    "Quotation_Mark", "Radical", "Regional_Indicator", "Sentence_Terminal",
    "Soft_Dotted", "Terminal_Punctuation", "Unified_Ideograph", "Uppercase",
    "Variation_Selector", "White_Space", "XID_Continue", "XID_Start",
]

STRINGS = [
    "Basic_Emoji", "Emoji_Keycap_Sequence", "RGI_Emoji_Modifier_Sequence",
    "RGI_Emoji_Flag_Sequence", "RGI_Emoji_Tag_Sequence",
    "RGI_Emoji_ZWJ_Sequence", "RGI_Emoji",
]

GC_GROUPS = {
    "L": ["Lu", "Ll", "Lt", "Lm", "Lo"],
    "LC": ["Lu", "Ll", "Lt"],
    "M": ["Mn", "Mc", "Me"],
    "N": ["Nd", "Nl", "No"],
    "P": ["Pc", "Pd", "Ps", "Pe", "Pi", "Pf", "Po"],
    "S": ["Sm", "Sc", "Sk", "So"],
    "Z": ["Zs", "Zl", "Zp"],
    "C": ["Cc", "Cf", "Cs", "Co", "Cn"],
}

MAX = 0x10FFFF


def data_lines(path):
    with open(path, encoding="utf-8") as f:
        for line in f:
            line = line.split("#", 1)[0].strip()
            if line:
                yield [p.strip() for p in line.split(";")]


def cp_range(s):
    if ".." in s:
        a, b = s.split("..")
        return range(int(a, 16), int(b, 16) + 1)
    return range(int(s, 16), int(s, 16) + 1)


def to_ranges(cps):
    out = []
    for cp in sorted(cps):
        if out and out[-1][1] + 1 == cp:
            out[-1][1] = cp
        elif not out or out[-1][1] < cp:
            out.append([cp, cp])
    return out


def complement(cps):
    return set(range(0, MAX + 1)) - cps


def prop_sets(path, field=1):
    sets = {}
    for parts in data_lines(path):
        if len(parts) <= field:
            continue
        sets.setdefault(parts[field], set()).update(cp_range(parts[0]))
    return sets


def utf16_len(cps):
    return sum(2 if c > 0xFFFF else 1 for c in cps)


def main():
    ucd = sys.argv[1]
    p = lambda n: os.path.join(ucd, n)
    root = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", ".."))
    with open(p("DerivedCoreProperties.txt"), encoding="utf-8") as f:
        assert UNICODE_VERSION in f.readline()

    # --- Case folding (C + S) ---
    fold = {}
    for parts in data_lines(p("CaseFolding.txt")):
        if parts[1] in ("C", "S"):
            fold[int(parts[0], 16)] = int(parts[2], 16)

    # --- Non-Unicode Canonicalize (sec 22.2.2.7.3 step 3+) ---
    upper = {}
    for parts in data_lines(p("UnicodeData.txt")):
        if parts[12]:
            upper[int(parts[0], 16)] = [int(parts[12], 16)]
    for parts in data_lines(p("SpecialCasing.txt")):
        # Unconditional mappings only (no condition list in field 4).
        if len(parts) >= 5 and parts[4]:
            continue
        cp = int(parts[0], 16)
        up = [int(x, 16) for x in parts[3].split()]
        upper[cp] = up
    canon = {}
    for c in range(0x10000):
        if 0xD800 <= c <= 0xDFFF:
            continue
        u = upper.get(c, [c])
        if utf16_len(u) != 1:
            continue
        cu = u[0]
        if c >= 128 and cu < 128:
            continue
        if cu != c:
            canon[c] = cu
    for c, v in canon.items():
        assert canon.get(v, v) == v, (hex(c), hex(v))
    for c, v in fold.items():
        assert fold.get(v, v) == v

    # --- General_Category ---
    gc = prop_sets(p("DerivedGeneralCategory.txt"))
    for g, members in GC_GROUPS.items():
        gc[g] = set().union(*(gc.get(m, set()) for m in members))

    # --- Scripts ---
    sc = prop_sets(p("Scripts.txt"))
    pva_sc = {}  # short -> long
    gc_alias, sc_alias = {}, {}
    for parts in data_lines(p("PropertyValueAliases.txt")):
        if parts[0] == "gc":
            names = [x for x in parts[1:] if x and x != "n/a"]
            for n in names:
                gc_alias[n] = parts[1]
        elif parts[0] == "sc":
            names = [x for x in parts[1:] if x and x != "n/a"]
            pva_sc[parts[1]] = parts[2]
            for n in names:
                sc_alias[n] = parts[2]
    assigned_sc = set().union(*sc.values())
    sc["Unknown"] = complement(assigned_sc)
    scx = {k: set(v) for k, v in sc.items()}
    for parts in data_lines(p("ScriptExtensions.txt")):
        cps = set(cp_range(parts[0]))
        # Remove from the Script value they had, add to every listed one.
        for k in scx:
            scx[k] -= cps
        for short in parts[1].split():
            scx.setdefault(pva_sc[short], set()).update(cps)

    # --- Binary properties ---
    binsets = {}
    for f in ["PropList.txt", "DerivedCoreProperties.txt", "DerivedBinaryProperties.txt",
              "DerivedNormalizationProps.txt", "emoji-data.txt"]:
        for parts in data_lines(p(f)):
            if len(parts) == 2 and parts[1] in BINARY:
                binsets.setdefault(parts[1], set()).update(cp_range(parts[0]))
    binsets["Any"] = set(range(MAX + 1))
    binsets["ASCII"] = set(range(0x80))
    binsets["Assigned"] = complement(gc["Cn"])
    for b in BINARY:
        assert b in binsets, b
    bin_alias = {}
    for parts in data_lines(p("PropertyAliases.txt")):
        if parts[1] in BINARY:
            for n in parts[:2]:
                bin_alias[n] = parts[1]
    for b in BINARY:
        bin_alias[b] = b
    bin_alias["space"] = "White_Space"
    bin_alias.pop("WSpace", None)

    # --- Properties of strings ---
    strs = {s: set() for s in STRINGS}
    for f in ["emoji-sequences.txt", "emoji-zwj-sequences.txt"]:
        for parts in data_lines(p(f)):
            prop = parts[1]
            if prop not in strs:
                continue
            if ".." in parts[0]:
                for c in cp_range(parts[0]):
                    strs[prop].add((c,))
            else:
                strs[prop].add(tuple(int(x, 16) for x in parts[0].split()))
    rgi = set()
    for s in STRINGS[:-1]:
        rgi |= strs[s]
    strs["RGI_Emoji"] = rgi

    # --- Emit ---
    out = [
        f"// @generated by crates/js/js-regexp/tools/gen_match_tables.py from the Unicode {UNICODE_VERSION}",
        "// Character Database. Do not edit by hand.",
        "",
        "//! Unicode data for the RegExp matcher: case folding, canonicalization and",
        "//! `\\p{…}` property ranges (inclusive, sorted).",
        "",
        "/// A table of inclusive code point ranges.",
        "pub(crate) type Ranges = &'static [(u32, u32)];",
        "",
    ]

    def emit_pairs(name, ty, pairs):
        out.append(f"pub(crate) static {name}: &[({ty}, {ty})] = &[")
        row = []
        for a, b in pairs:
            row.append(f"(0x{a:X},0x{b:X})")
            if len(row) == 8:
                out.append("    " + ",".join(row) + ",")
                row = []
        if row:
            out.append("    " + ",".join(row) + ",")
        out.append("];")
        out.append("")

    out.append("/// Simple case folding (CaseFolding.txt statuses C and S), sorted by source.")
    emit_pairs("CASE_FOLD", "u32", sorted(fold.items()))
    out.append("/// Non-Unicode `Canonicalize` (toUppercase based), only code units that change.")
    emit_pairs("UPPER_CANON", "u16", sorted(canon.items()))

    table_names = {}

    def table(cps):
        key = tuple(tuple(r) for r in to_ranges(cps))
        if key not in table_names:
            name = f"T{len(table_names)}"
            table_names[key] = name
            emit_pairs(name, "u32", key)
        return table_names[key]

    def emit_index(name, entries):
        out.append(f"pub(crate) static {name}: &[(&str, Ranges)] = &[")
        for n, t in sorted(entries):
            out.append(f'    ("{n}", {t}),')
        out.append("];")
        out.append("")

    gc_tables = {k: table(v) for k, v in gc.items()}
    emit_index("GENERAL_CATEGORY", [(a, gc_tables[gc_alias[a]]) for a in gc_alias if gc_alias[a] in gc_tables])
    sc_tables = {k: table(v) for k, v in sc.items()}
    emit_index("SCRIPT", [(a, sc_tables[sc_alias[a]]) for a in sc_alias if sc_alias[a] in sc_tables])
    scx_tables = {k: table(v) for k, v in scx.items()}
    emit_index("SCRIPT_EXTENSIONS", [(a, scx_tables[sc_alias[a]]) for a in sc_alias if sc_alias[a] in scx_tables])
    bin_tables = {k: table(v) for k, v in binsets.items()}
    emit_index("BINARY", [(a, bin_tables[bin_alias[a]]) for a in bin_alias])

    single_tables = {}
    for s in STRINGS:
        singles = {x[0] for x in strs[s] if len(x) == 1}
        single_tables[s] = table(singles) if singles else None
    out.append("/// Properties of strings: (name, single code points, multi-code-point strings).")
    out.append("pub(crate) static STRING_PROPERTY: &[(&str, Ranges, &[&[u32]])] = &[")
    for s in sorted(STRINGS):
        multi = sorted(x for x in strs[s] if len(x) > 1)
        t = single_tables[s]
        out.append(f'    ("{s}", {t if t else "&[]"}, &[')
        for m in multi:
            out.append("        &[" + ",".join(f"0x{c:X}" for c in m) + "],")
        out.append("    ]),")
    out.append("];")
    out.append("")

    with open(os.path.join(root, "crates/js/js-regexp/src/match_tables.rs"), "w", encoding="utf-8", newline="\n") as f:
        f.write("\n".join(out))


if __name__ == "__main__":
    main()
