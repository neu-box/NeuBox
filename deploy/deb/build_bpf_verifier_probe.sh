#!/bin/sh
# Build the load-only BPF verifier probe against the private static libbpf.
# Nothing here is installed or attached; the probe is a maintenance-window check.
set -eu

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
SRC=${SRC:-$HERE/bpf_verifier_probe.cpp}
OUT=${OUT:-/tmp/neubox-bpf-verify-load}
LIBBPF_PREFIX=${LIBBPF_PREFIX:-}
LIBBPF_A=${LIBBPF_A:-${LIBBPF_PREFIX:+$LIBBPF_PREFIX/lib/libbpf.a}}
LIBBPF_UAPI_DIR=${LIBBPF_UAPI_DIR:-}

if [ -z "$LIBBPF_A" ] || [ ! -f "$LIBBPF_A" ]; then
    echo "set LIBBPF_A (or LIBBPF_PREFIX) to the private libbpf.a" >&2
    exit 2
fi
if [ -n "$LIBBPF_PREFIX" ]; then
    PKG_CONFIG_PATH="$LIBBPF_PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
    export PKG_CONFIG_PATH
fi
if ! command -v pkg-config >/dev/null 2>&1; then
    echo "pkg-config is required" >&2
    exit 2
fi

set -- g++ -std=c++17 -O2 -D_GNU_SOURCE \
    ${LIBBPF_UAPI_DIR:+-I"$LIBBPF_UAPI_DIR"} \
    $(pkg-config --cflags libbpf) \
    "$SRC" "$LIBBPF_A" \
    $(pkg-config --libs --static libbpf | sed 's/-lbpf//g') \
    -o "$OUT"
echo "+ $*"
exec "$@"
