"""Criterion 9: is the stage blurred under the glass panels?

Usage: python3 scripts/blur_check.py glass.png glass-noblur.png glass.json [KEY ...]

For each panel KEY (default: sessions, inspector) takes the panel's rect from the tree JSON
(any object with that "key" and a "rect" or "bounds" in points), keeps its bottom 35% (empty in
these panels) inset by 16 pt to skip the border, and compares the luminance variance inside it on the blurred snapshot and on
the one taken with RUNE_REDUCE_TRANSPARENCY=1 (no blur, same fill). Blur must lower it. Also
prints the panels' backdropBlur from the tree. Exit 1 if any check fails. Reads PNG with zlib
only (8-bit RGB/RGBA, no interlace).
"""

import json
import struct
import sys
import zlib


def read_png(path):
    data = open(path, "rb").read()
    assert data[:8] == b"\x89PNG\r\n\x1a\n", path
    pos, idat, w = 8, b"", 0
    while pos < len(data):
        n, kind = struct.unpack(">I4s", data[pos:pos + 8])
        body = data[pos + 8:pos + 8 + n]
        if kind == b"IHDR":
            w, h, depth, ctype, _, _, interlace = struct.unpack(">IIBBBBB", body)
            assert depth == 8 and ctype in (2, 6) and interlace == 0, (depth, ctype, interlace)
            bpp = 4 if ctype == 6 else 3
        elif kind == b"IDAT":
            idat += body
        pos += 12 + n
    raw = zlib.decompress(idat)
    stride = w * bpp
    rows, prev, i = [], bytearray(stride), 0
    for _ in range(h):
        f, line = raw[i], bytearray(raw[i + 1:i + 1 + stride])
        i += 1 + stride
        for x in range(stride):
            a = line[x - bpp] if x >= bpp else 0
            b = prev[x]
            c = prev[x - bpp] if x >= bpp else 0
            if f == 1:
                line[x] = (line[x] + a) & 255
            elif f == 2:
                line[x] = (line[x] + b) & 255
            elif f == 3:
                line[x] = (line[x] + (a + b) // 2) & 255
            elif f == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[x] = (line[x] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        rows.append(line)
        prev = line
    return w, h, bpp, rows


def find(node, key, out):
    if isinstance(node, dict):
        if node.get("key") == key:
            out.append(node)
        for v in node.values():
            find(v, key, out)
    elif isinstance(node, list):
        for v in node:
            find(v, key, out)


def variance(img, rect, scale):
    w, h, bpp, rows = img
    # Only the bottom 35% of the panel: the panels' content sits at the top, so this is where the
    # stage shows through and text does not drown the difference.
    x0, y0 = int((rect[0] + 16) * scale), int((rect[1] + rect[3] * 0.65) * scale)
    x1, y1 = int((rect[0] + rect[2] - 16) * scale), int((rect[1] + rect[3] - 16) * scale)
    vals = []
    for y in range(max(y0, 0), min(y1, h), 2):
        line = rows[y]
        for x in range(max(x0, 0), min(x1, w), 2):
            r, g, b = line[x * bpp], line[x * bpp + 1], line[x * bpp + 2]
            vals.append(0.2126 * r + 0.7152 * g + 0.0722 * b)
    mean = sum(vals) / len(vals)
    return sum((v - mean) ** 2 for v in vals) / len(vals)


def main():
    blurred, plain, tree_path, *keys = sys.argv[1:]
    keys = keys or ["sessions", "inspector"]
    tree = json.load(open(tree_path, encoding="utf-8"))
    a, b = read_png(blurred), read_png(plain)
    width_pt = tree.get("size", [1280])[0] if isinstance(tree.get("size"), list) else 1280
    scale = a[0] / width_pt
    ok = True
    for key in keys:
        hits = []
        find(tree, key, hits)
        rect = next((n.get("rect") or n.get("bounds") for n in hits if n.get("rect") or n.get("bounds")), None)
        sigma = next((n["backdropBlur"] for n in hits if "backdropBlur" in n), None)
        va, vb = variance(a, rect, scale), variance(b, rect, scale)
        good = va < vb and (sigma is None or sigma > 0)
        ok &= good
        print(f"{key}: rect={rect} backdropBlur={sigma} var(blur)={va:.2f} var(noblur)={vb:.2f} {'ok' if good else 'FAIL'}")
    sys.exit(0 if ok else 1)


main()
