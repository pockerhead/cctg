# Criterion 2: list scroll, headless perf build

Script `scripts/scroll.json` (40 pt wheel steps at 60 Hz over the conversation), `--frames 1200`, 1280x800 at scale 2, headless offscreen (no swapchain).

| run | all p50 ms | all p95 ms | all max ms | scroll frames | scroll p50 ms | scroll p95 ms | peak private MiB |
|---|---|---|---|---|---|---|---|
| run-5000-1.txt | 1.136 | 1.743 | 90.786 | 23 | 1.390 | 2.901 | 386.2 |
| run-5000-2.txt | 1.082 | 1.448 | 181.803 | 23 | 1.341 | 2.499 | 386.0 |
| run-5000-3.txt | 1.085 | 1.522 | 87.619 | 23 | 1.317 | 3.043 | 387.1 |
| run-500-1.txt | 1.177 | 2.273 | 89.241 | 139 | 1.427 | 2.495 | 373.8 |
| run-500-2.txt | 1.043 | 1.778 | 88.314 | 139 | 1.330 | 1.895 | 374.0 |
| run-500-3.txt | 1.040 | 1.775 | 87.186 | 139 | 1.314 | 1.950 | 373.5 |

| N | median all p95 ms | median scroll p95 ms | median peak private MiB |
|---|---|---|---|
| 500 | 1.778 | 1.950 | 373.8 |
| 5000 | 1.522 | 2.901 | 386.2 |

Q3 threshold: p95 scroll frame CPU at 5000 <= 8.0 ms: PASS
