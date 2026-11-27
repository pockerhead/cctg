#!/usr/bin/env bash
# Builds the web page into OUT with rune's own web-build.sh at the pinned rev (plan step 8).
# Run from spikes/rune-client. Needs wasm-bindgen 0.2.129 and python3 >= 3.11 on PATH.
# web-build.sh keeps our index.html (no generated-by marker) and copies only Inter, so the
# page and the Noto subset go in first.
set -euo pipefail
out=${1:?usage: scripts/web.sh OUT}
# rune's checkout: <root>/crates/rune/Cargo.toml.
rune_root=$(cargo metadata --format-version 1 --locked | python3 -c '
import json, pathlib, sys
m = next(p["manifest_path"] for p in json.load(sys.stdin)["packages"] if p["name"] == "rune")
print(pathlib.Path(m).parents[2].as_posix())')
rune_root=${rune_root%$'\r'}
mkdir -p "$out"
cp web/index.html assets/NotoSansJP-subset.ttf "$out/"
bash "$rune_root/scripts/web-build.sh" rune-client --out "$out"
