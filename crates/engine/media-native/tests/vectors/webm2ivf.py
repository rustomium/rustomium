#!/usr/bin/env python3
"""Rewraps the frames of a single-track VP8/VP9 WebM test vector into IVF,
byte for byte (the decoded output, and so the published MD5s, do not
change). Used once for the vectors marked "remuxed" in README.md:

    python -I webm2ivf.py in.webm out.ivf
"""

import struct
import sys

# EBML IDs (Matroska).
SEGMENT, CLUSTER, BLOCK_GROUP = 0x18538067, 0x1F43B675, 0xA0
SIMPLE_BLOCK, BLOCK, TIMECODE = 0xA3, 0xA1, 0xE7
TRACKS, TRACK_ENTRY, CODEC_ID, VIDEO = 0x1654AE6B, 0xAE, 0x86, 0xE0
PIXEL_W, PIXEL_H = 0xB0, 0xBA
MASTERS = {SEGMENT, CLUSTER, BLOCK_GROUP, TRACKS, TRACK_ENTRY, VIDEO}


def vint(b, i, keep_marker):
    first = b[i]
    n = 1
    while n <= 8 and not first & (0x80 >> (n - 1)):
        n += 1
    v = first if keep_marker else first & (0xFF >> n)
    for k in range(1, n):
        v = (v << 8) | b[i + k]
    return v, i + n, n


def walk(b, start, end, out, state):
    i = start
    while i < end:
        eid, i, _ = vint(b, i, True)
        size, i, n = vint(b, i, False)
        if size == (1 << (7 * n)) - 1:  # unknown size
            size = end - i
        body_end = min(i + size, end)
        if eid in MASTERS:
            walk(b, i, body_end, out, state)
        elif eid == TIMECODE:
            state["cluster"] = int.from_bytes(b[i:body_end], "big")
        elif eid == CODEC_ID:
            state["codec"] = b[i:body_end].decode()
        elif eid == PIXEL_W:
            state["w"] = int.from_bytes(b[i:body_end], "big")
        elif eid == PIXEL_H:
            state["h"] = int.from_bytes(b[i:body_end], "big")
        elif eid in (SIMPLE_BLOCK, BLOCK):
            track, j, _ = vint(b, i, False)
            rel = struct.unpack(">h", b[j:j + 2])[0]
            flags = b[j + 2]
            if flags & 0x06:
                raise ValueError("laced blocks are not supported")
            out.append((state.get("cluster", 0) + rel, b[j + 3:body_end]))
        i = body_end


def main():
    src, dst = sys.argv[1], sys.argv[2]
    with open(src, "rb") as f:
        b = f.read()
    frames, state = [], {}
    walk(b, 0, len(b), frames, state)
    fourcc = {"V_VP8": b"VP80", "V_VP9": b"VP90"}[state["codec"]]
    with open(dst, "wb") as f:
        f.write(b"DKIF" + struct.pack("<HH4sHHIIII", 0, 32, fourcc, state["w"],
                                      state["h"], 1000, 1, len(frames), 0))
        for pts, data in frames:
            f.write(struct.pack("<IQ", len(data), pts) + data)
    print(f"{len(frames)} frames, {state['w']}x{state['h']} {state['codec']}")


if __name__ == "__main__":
    main()
