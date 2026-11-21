"""Generates a JS conformance script from the UCD NormalizationTest.txt.

usage: python -I gen_normalization_test.py <dir containing ucd/>  -> writes <dir>/nt.js
Run the output with `oxjs nt.js`; it prints the number of failing rows.
"""
import sys
S = sys.argv[1]
rows = []
for line in open(S + "/ucd/NormalizationTest.txt", encoding="utf-8"):
    line = line.split("#")[0].strip()
    if not line or line.startswith("@"):
        continue
    cols = [c.strip() for c in line.split(";")[:5]]
    rows.append(["".join("\\u{%s}" % x for x in c.split()) for c in cols])
with open(S + "/nt.js", "w", encoding="utf-8") as f:
    f.write("var T=[\n")
    for r in rows:
        f.write("[" + ",".join('"%s"' % c for c in r) + "],\n")
    f.write("];var bad=0;for(var r of T){var c1=r[0],c2=r[1],c3=r[2],c4=r[3],c5=r[4];\n")
    f.write("if(c1.normalize('NFC')!==c2||c2.normalize('NFC')!==c2||c3.normalize('NFC')!==c2||c1.normalize('NFD')!==c3||c4.normalize('NFC')!==c4||c1.normalize('NFKC')!==c4||c3.normalize('NFKC')!==c4||c1.normalize('NFKD')!==c5||c5.normalize('NFKD')!==c5){if(bad++<5)print(escape(c1));}}print('rows',T.length,'bad',bad);\n")
