#!/bin/sh
# Ubuntu 20.04 / glibc 2.31 build entry point for the DEB.
#
# It deliberately does not install anything and does not use a Docker builder:
# point PYTHON at a private Python 3.11+ (with os.pidfd_open), put the private
# Go toolchain first on PATH, and point LIBBPF_PREFIX at a libbpf 1.x prefix
# that contains lib/pkgconfig/libbpf.pc and lib/libbpf.a.  If Ubuntu 20.04's
# system linux/bpf.h is older than libbpf's bpf/libbpf.h, also set
# LIBBPF_UAPI_DIR to the libbpf source include/uapi directory.
#
# Example (paths are site-owned):
#   PATH=/data/pengyt/tools/go/bin:$PATH \
#   PYTHON=/data/pengyt/tools/python/bin/python3.11 \
#   LIBBPF_PREFIX=/data/pengyt/tools/libbpf-prefix \
#   ./deploy/deb/build_on_ubuntu2004.sh --profile nvidia --output-dir dist/deb
#
# The native sandbox is linked with libbpf.a.  The BPF object and its
# program/map/rodata layout are unchanged; libbpf1 is not needed on the target
# and the host's libbpf0 package is never replaced.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
PYTHON=${PYTHON:-python3.11}
LIBBPF_PREFIX=${LIBBPF_PREFIX:-}
LIBBPF_A=${LIBBPF_A:-}

if [ -z "$LIBBPF_PREFIX" ] && [ -z "$LIBBPF_A" ]; then
    echo "set LIBBPF_PREFIX (recommended) or LIBBPF_A to the private libbpf 1.x prefix" >&2
    exit 2
fi
if [ -z "$LIBBPF_A" ]; then
    LIBBPF_A="$LIBBPF_PREFIX/lib/libbpf.a"
fi
if [ ! -f "$LIBBPF_A" ]; then
    echo "libbpf static archive not found: $LIBBPF_A" >&2
    exit 2
fi
if [ -n "$LIBBPF_PREFIX" ]; then
    PKG_CONFIG_PATH="$LIBBPF_PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
    export PKG_CONFIG_PATH
fi
if [ -n "${LIBBPF_UAPI_DIR:-}" ]; then
    set -- --libbpf-uapi-dir "$LIBBPF_UAPI_DIR" "$@"
fi

exec "$PYTHON" "$ROOT/deploy/build_release.py" \
    --format deb \
    --libbpf static \
    --libbpf-static-lib "$LIBBPF_A" \
    "$@"
