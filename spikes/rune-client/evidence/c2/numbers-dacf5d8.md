# Criterion 2: list scroll, headless perf build

Script `scripts/scroll.json` (40 pt wheel steps at 60 Hz over the conversation), `--frames 1200`, 1280x800 at scale 2, headless offscreen (no swapchain).

| run | all p50 ms | all p95 ms | all max ms | scroll frames | scroll p50 ms | scroll p95 ms | peak private MiB |
|---|---|---|---|---|---|---|---|
| run-5000-r3.txt | 1.157 | 1.650 | 92.396 | 23 | 1.396 | 2.733 | 386.7 |

| N | median all p95 ms | median scroll p95 ms | median peak private MiB |
|---|---|---|---|
| 5000 | 1.650 | 2.733 | 386.7 |

Q3 threshold: p95 scroll frame CPU at 5000 <= 8.0 ms: PASS
Notes:
- Round 3 re-check after the pin bump to rune dev dacf5d89ba56939c5ff2565c7e6a2983f7f7e276, one run, same fixture and script as `numbers-rich.md` (that file: 23 scroll frames, scroll p95 2.499-3.043 ms, 386 MiB at 5000).
- Host: Windows 11, NVIDIA RTX 4070 Ti, Dx12, perf profile, rev dacf5d8.
