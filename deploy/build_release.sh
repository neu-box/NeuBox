#!/bin/sh
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
exec cargo run --manifest-path "$root/Cargo.toml" --locked --offline \
    --target-dir "$root/build/release-tools" -p neubox-build -- "$@"
