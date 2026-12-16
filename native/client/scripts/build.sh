#!/bin/sh
# Compatibility entry point for building only the CLI.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
root=$(CDPATH= cd -- "$here/../.." && pwd)
cargo build --manifest-path "$root/Cargo.toml" --locked --release \
    --target-dir "$root/target" --bin neubox
cp "$root/target/release/neubox" "$here/neubox"
