"""Criterion 2: frame CPU numbers from headless runs.

Usage: python3 scripts/frame_stats.py OUT.md run-500-1.txt run-5000-1.txt ... [--mem mem.txt]

Every headless rune run ends with summary lines (rune prints them itself; it has no per-frame
lines on stdout at this rev):
  rune: N frames at 60 fps, ..., frame cpu mean A ms p50 B p95 C max D, K instances
  rune: animating frames M (cpu p50 E p95 F ms), at-rest frames R (...)
"All frames" includes the first frame (shaping, uploads). "Scroll frames" are the frames that
moved something (rune's "animating" frames), the ones a person sees while scrolling. The Q3
threshold applies to the median over runs of the scroll-frame p95. `--mem` takes lines
`<run-file-name> <peak private bytes>` and adds a memory column. Exit code 1 when the 5000 runs
fail the threshold (CI gates on it).
"""

import re
import statistics
import sys
from pathlib import Path

ALL = re.compile(r"frame cpu mean ([\d.]+) ms p50 ([\d.]+) p95 ([\d.]+) max ([\d.]+), (\d+) instances")
ANIM = re.compile(r"animating frames (\d+) \(cpu p50 ([\d.]+) p95 ([\d.]+) ms\)")
THRESHOLD_MS = 8.0


def parse(path):
    # rune writes the summary to stderr; a run may keep it in `<run>.err` beside stdout.
    text = "".join(
        p.read_text(encoding="utf-8", errors="replace")
        for p in (Path(path), Path(str(path) + ".err"))
        if p.exists()
    )
    a, b = ALL.search(text), ANIM.search(text)
    if not a or not b:
        raise SystemExit(f"{path}: no summary lines")
    return {
        "mean": float(a[1]), "p50": float(a[2]), "p95": float(a[3]), "max": float(a[4]),
        "instances": int(a[5]), "scroll_n": int(b[1]), "scroll_p50": float(b[2]), "scroll_p95": float(b[3]),
    }


def main():
    args = sys.argv[1:]
    mem = {}
    if "--mem" in args:
        i = args.index("--mem")
        for line in Path(args[i + 1]).read_text(encoding="utf-8").split("\n"):
            if line.strip():
                name, value = line.split()
                mem[name] = int(value)
        del args[i:i + 2]
    out, runs = args[0], args[1:]
    rows, groups = [], {}
    for r in runs:
        n = re.search(r"run-(\d+)-", Path(r).name)[1]
        s = parse(r)
        s["mem"] = mem.get(Path(r).name)
        groups.setdefault(n, []).append(s)
        mib = f"{s['mem'] / 2**20:.1f}" if s["mem"] else "-"
        rows.append(f"| {Path(r).name} | {s['p50']:.3f} | {s['p95']:.3f} | {s['max']:.3f} | {s['scroll_n']} | {s['scroll_p50']:.3f} | {s['scroll_p95']:.3f} | {mib} |")
    lines = [
        "# Criterion 2: list scroll, headless perf build",
        "",
        "Script `scripts/scroll.json` (40 pt wheel steps at 60 Hz over the conversation), `--frames 1200`, 1280x800 at scale 2, headless offscreen (no swapchain).",
        "",
        "| run | all p50 ms | all p95 ms | all max ms | scroll frames | scroll p50 ms | scroll p95 ms | peak private MiB |",
        "|---|---|---|---|---|---|---|---|",
        *rows,
        "",
        "| N | median all p95 ms | median scroll p95 ms | median peak private MiB |",
        "|---|---|---|---|",
    ]
    verdict = True
    for n, g in sorted(groups.items(), key=lambda kv: int(kv[0])):
        p95 = statistics.median(s["p95"] for s in g)
        sp95 = statistics.median(s["scroll_p95"] for s in g)
        mems = [s["mem"] for s in g if s["mem"]]
        m = f"{statistics.median(mems) / 2**20:.1f}" if mems else "-"
        lines.append(f"| {n} | {p95:.3f} | {sp95:.3f} | {m} |")
        if n == "5000":
            verdict = sp95 <= THRESHOLD_MS and p95 <= THRESHOLD_MS
    lines += ["", f"Q3 threshold: p95 scroll frame CPU at 5000 <= {THRESHOLD_MS} ms: {'PASS' if verdict else 'FAIL'}", ""]
    Path(out).write_text("\n".join(lines), encoding="utf-8")
    print("\n".join(lines))
    return 0 if verdict else 1


sys.exit(main())
