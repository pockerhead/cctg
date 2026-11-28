#!/usr/bin/env bash
# Builds the web page into OUT with rune's own web-build.sh at the pinned rev.
# Run from crates/desktop. Needs wasm-bindgen 0.2.129 and python3 >= 3.11 on PATH.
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
toolchain_cargo=$(rustup which cargo)
toolchain_cargo=${toolchain_cargo%$'\r'}
if command -v cygpath >/dev/null; then
    toolchain_cargo=$(cygpath -u "$toolchain_cargo")
fi
mkdir -p "$out"
cp web/index.html web/manifest.webmanifest web/icon-*.png assets/NotoSansJP-subset.ttf "$out/"
CCTG_TOOLCHAIN_CARGO="$toolchain_cargo" CARGO="$PWD/scripts/cargo-locked.sh" \
    bash "$rune_root/scripts/web-build.sh" cctg-desktop --out "$out"
gzip -9 -n -k -f "$out/app_bg.wasm"
