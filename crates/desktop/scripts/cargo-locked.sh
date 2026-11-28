#!/usr/bin/env bash
# Executable override for Rune's web-build.sh.
set -euo pipefail
cargo=${CCTG_TOOLCHAIN_CARGO:?missing toolchain Cargo}
case ${1-} in
    build|metadata)
        for arg in "$@"; do
            [[ $arg != -- ]] || break
            if [[ $arg == --locked ]]; then exec "$cargo" "$@"; fi
        done
        subcommand=$1
        shift
        exec "$cargo" "$subcommand" --locked "$@"
        ;;
esac
exec "$cargo" "$@"
