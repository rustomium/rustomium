"""Generates crates/js/js-builtins/src/unorm_tables.rs from the UCD.

usage: python -I gen_unorm.py <ucd dir> <out file>
"""
import sys, os

ucd, out = sys.argv[1], sys.argv[2]

ccc = {}
decomp = {}  # cp -> (compat, [cps])
version = "?"
with open(os.path.join(ucd, "UnicodeData.txt"), encoding="utf-8") as f:
    for line in f:
        p = line.rstrip("\n").split(";")
        cp = int(p[0], 16)
        c = int(p[3])
        if c:
            ccc[cp] = c
        d = p[5]
        if d:
            compat = d.startswith("<")
            if compat:
                d = d.split(">", 1)[1]
            decomp[cp] = (compat, [int(x, 16) for x in d.split()])

excl = set()
with open(os.path.join(ucd, "DerivedNormalizationProps.txt"), encoding="utf-8") as f:
    for line in f:
        if line.startswith("# DerivedNormalizationProps-"):
            version = line[len("# DerivedNormalizationProps-"):].strip().removesuffix(".txt")
        line = line.split("#")[0].strip()
        if not line:
            continue
        r, prop = [x.strip() for x in line.split(";")[:2]]
        if prop != "Full_Composition_Exclusion":
            continue
        if ".." in r:
            a, b = r.split("..")
            for cp in range(int(a, 16), int(b, 16) + 1):
                excl.add(cp)
        else:
            excl.add(int(r, 16))


def full(cp, compat):
    d = decomp.get(cp)
    if d is None or (d[0] and not compat):
        return [cp]
    res = []
    for x in d[1]:
        res.extend(full(x, compat))
    return res


data = []
entries = []  # (cp, canon_off, canon_len, compat_off, compat_len)
for cp in sorted(decomp):
    can = full(cp, False)
    com = full(cp, True)
    if can == [cp]:
        co, cl = 0, 0
    else:
        co, cl = len(data), len(can)
        data.extend(can)
    if com == can:
        ko, kl = co, cl
    else:
        ko, kl = len(data), len(com)
        data.extend(com)
    entries.append((cp, co, cl, ko, kl))

comps = []
for cp, (compat, d) in decomp.items():
    if compat or len(d) != 2 or cp in excl:
        continue
    comps.append((d[0], d[1], cp))
comps.sort()

with open(out, "w", encoding="utf-8", newline="\n") as f:
    f.write("//! Unicode normalization data generated from the Unicode Character\n")
    f.write(f"//! Database {version} (UnicodeData.txt, DerivedNormalizationProps.txt).\n")
    f.write("//! Do not edit by hand. Hangul syllables are handled algorithmically.\n\n")
    f.write("/// (code point, canonical combining class) for every non-zero class.\n")
    f.write("pub(crate) static CCC: &[(u32, u8)] = &[\n")
    for cp in sorted(ccc):
        f.write(f"    (0x{cp:X}, {ccc[cp]}),\n")
    f.write("];\n\n")
    f.write("/// (code point, canonical offset, canonical length, compatibility offset,\n")
    f.write("/// compatibility length) into [`DATA`]: full (recursive) decompositions.\n")
    f.write("/// A canonical length of 0 means no canonical decomposition.\n")
    f.write("pub(crate) static DECOMP: &[(u32, u16, u8, u16, u8)] = &[\n")
    for e in entries:
        f.write(f"    (0x{e[0]:X}, {e[1]}, {e[2]}, {e[3]}, {e[4]}),\n")
    f.write("];\n\n")
    f.write("/// Decomposition code points.\n")
    f.write("pub(crate) static DATA: &[u32] = &[\n")
    for i in range(0, len(data), 12):
        f.write("    " + " ".join(f"0x{x:X}," for x in data[i:i + 12]) + "\n")
    f.write("];\n\n")
    f.write("/// Primary composites: (first, second, composite), sorted.\n")
    f.write("pub(crate) static COMPOSE: &[(u32, u32, u32)] = &[\n")
    for a, b, c in comps:
        f.write(f"    (0x{a:X}, 0x{b:X}, 0x{c:X}),\n")
    f.write("];\n")
print(len(ccc), len(entries), len(data), len(comps), max(e[3] + e[4] for e in entries))
