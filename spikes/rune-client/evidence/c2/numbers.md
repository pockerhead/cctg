# Criterion 2: list scroll, headless perf build

Script `scripts/scroll.json` (40 pt wheel steps at 60 Hz over the conversation), `--frames 1200`, 1280x800 at scale 2, headless offscreen (no swapchain).

| run | all p50 ms | all p95 ms | all max ms | scroll frames | scroll p50 ms | scroll p95 ms | peak private MiB |
|---|---|---|---|---|---|---|---|
| run-500-1.txt | 1.195 | 1.721 | 102.803 | 444 | 1.304 | 1.771 | 329.1 |
| run-5000-1.txt | 0.990 | 1.468 | 92.765 | 275 | 1.103 | 1.544 | 344.0 |
| run-500-2.txt | 1.141 | 1.597 | 94.462 | 444 | 1.237 | 1.646 | 329.4 |
| run-5000-2.txt | 0.992 | 1.453 | 92.940 | 275 | 1.127 | 1.542 | 343.3 |
| run-500-3.txt | 1.146 | 1.617 | 99.976 | 444 | 1.238 | 1.679 | 329.3 |
| run-5000-3.txt | 1.046 | 1.519 | 91.232 | 275 | 1.173 | 1.599 | 346.0 |

| N | median all p95 ms | median scroll p95 ms | median peak private MiB |
|---|---|---|---|
| 500 | 1.617 | 1.679 | 329.3 |
| 5000 | 1.468 | 1.544 | 344.0 |

Q3 threshold: p95 scroll frame CPU at 5000 <= 8.0 ms: PASS
Notes:
- rune classifies frames as "animating" (something moved through layout/animation) or "at rest" (renderer-owned scroll offset only, no rebuild; rune still runs them, "forced cpu"). The scroll does move every frame (2400 pt/s, sampled with `--at 0/1/5/10/20/25 --tree`: offset 84758 -> 82558 -> 72958 -> 60958 -> 53541, then End jumps to the bottom). Both columns stay far under 8 ms, so the split does not change the verdict.
- The max (~90-100 ms) is the first frame (shaping and glyph upload), not a scroll frame.
- Peak private bytes are of the whole headless process (wgpu device, offscreen targets, 2x scale), not a windowed app with a swapchain. 5000 vs 500 messages: +15 MiB.
- Host: Windows 11, NVIDIA RTX 4070 Ti, Dx12, perf profile, rev 9983027.
