# Criterion 9: stage + glass, headless (Windows 11, RTX 4070 Ti, Dx12, perf profile)

Script `scripts/glass.json`: the pointer circles over panels and background for 2 s, then one
click on the background (gutter at x 326) for the ring; `--frames 120`, 1280x800 at scale 2.

| run | frame cpu mean ms | p50 ms | p95 ms | max (first frame) ms |
|---|---|---|---|---|
| glass-1 | 1.234 | 1.188 | 1.573 | 88.0 |
| glass-2 | 1.219 | 1.188 | 1.411 | 92.9 |
| glass-3 | 1.250 | 1.185 | 1.698 | 92.4 |
| noblur-1 (RUNE_REDUCE_TRANSPARENCY=1) | 0.449 | 0.428 | 0.601 | 85.8 |
| noblur-2 | 0.433 | 0.408 | 0.590 | 75.9 |
| noblur-3 | 0.416 | 0.404 | 0.559 | 69.5 |

Median p95: glass 1.573 ms, no blur 0.590 ms: the four 22 pt backdrop blurs cost ~1 ms CPU
(encode/submit) per frame. Headless CPU only: GPU time and presentation are not in it; on
Windows the live number is U4 (`--native --trace`).

Every frame of the script is classed "at rest" by rune (pointer and ring change only Live
values and the compositor, no rebuild, no commit). Whether a live window draws those frames is
the open [unverified] point of plan step 6.9; headless cannot tell (binding the pointer Live to a
1x1 `live_offset` box was tried and is classed the same way, so it was not kept). U4 checks it.

Blur proof (blur_check.txt): luminance variance in the empty lower 35% of each panel, blur vs
RUNE_REDUCE_TRANSPARENCY=1 (same fill, no blur): sessions 0.88 vs 4.92, inspector 0.70 vs 3.27,
rail 0.35 vs 3.65; tree backdropBlur = 22 on rail, sessions, main, inspector.
Ring proof (ring_diff.txt): mean abs pixel diff, frame 0.25 s after the click vs 1.5 s after,
6.67 near the click, 0.000 in a far corner.
