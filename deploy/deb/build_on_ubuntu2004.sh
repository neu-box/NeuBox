#!/bin/sh
# Legacy manual glibc 2.31 build entry for the DEB.
#
# Prefer the committed, reproducible container workflow:
#   deploy/container/build_portable.sh --offline --format deb
#
# This script remains for site-owned manual builds.  It does not install
# anything or use a Docker builder: point PYTHON at a Python 3.11+ (with
# os.pidfd_open), put the Go toolchain first on PATH, and point LIBBPF_PREFIX at
# a libbpf 1.x prefix that contains lib/pkgconfig/libbpf.pc, lib/libbpf.a and
# licenses/ (LICENSE/COPYING).  If the host linux/bpf.h is older than libbpf's
# bpf/libbpf.h, set LIBBPF_UAPI_DIR to the matching include/uapi directory.
#
# The native sandbox is linked with libbpf.a.  The BPF object and its
# program/map/rodata layout are unchanged; libbpf1 is not needed on the target
# and the host's libbpf0 package is never replaced.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
PYTHON=${PYTHON:-python3.11}
LIBBPF_PREFIX=${LIBBPF_PREFIX:-}
LIBBPF_A=${LIBBPF_A:-}
LIBBPF_LICENSE_DIR=${LIBBPF_LICENSE_DIR:-}
if [ -z "$LIBBPF_LICENSE_DIR" ] && [ -d "${LIBBPF_PREFIX:-/nonexistent}/licenses" ]; then
    LIBBPF_LICENSE_DIR="$LIBBPF_PREFIX/licenses"
fi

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
    ${LIBBPF_LICENSE_DIR:+--libbpf-license-dir "$LIBBPF_LICENSE_DIR"} \
    "$@"
