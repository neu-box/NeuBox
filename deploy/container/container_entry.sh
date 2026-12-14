#!/bin/sh
# Container entry point for the glibc 2.31 portable build.
#
# All third-party build inputs are opaque, externally verified artifacts:
#
#   /opt/neubox-inputs/go<version>.linux-<arch>.tar.gz
#       Official Go binary release.  Extracted to /tmp/neubox-go.
#   /opt/neubox-inputs/libbpf-<version>.tar.gz
#       Official libbpf source archive, built here with its documented
#       `make -C src BUILD_STATIC_ONLY=1 PREFIX=... install` command.  We do not
#       read or modify its source.
#   /opt/neubox-libbpf/lib/libbpf.a
#       Alternatively, a prebuilt static libbpf prefix (recommended when the
#       caller already verified it).
#   /opt/neubox-libbpf-source/include/uapi
#       UAPI headers matching the libbpf version, used only as a C++ include
#       path for the old bullseye kernel headers.
#
# Nothing here downloads libraries: the package-private runtime closure is
# collected from the packages already installed in the image.
set -eu

ROOT=${NEUBOX_ROOT:-/src}
INPUTS=${NEUBOX_INPUTS:-/opt/neubox-inputs}
SCRATCH=${TMPDIR:-/tmp}
GO_DIR=${NEUBOX_GO_DIR:-$SCRATCH/neubox-go}

machine=$(uname -m)
case "$machine" in
    x86_64) go_arch=amd64 ;;
    aarch64|arm64) go_arch=arm64 ;;
    *) echo "unsupported container architecture: $machine" >&2; exit 2 ;;
esac

# ── Go toolchain ──────────────────────────────────────────────────────────
if [ ! -x "$GO_DIR/bin/go" ]; then
    go_tarball=${NEUBOX_GO_TARBALL:-}
    if [ -z "$go_tarball" ]; then
        for candidate in "$INPUTS"/go*.linux-"$go_arch".tar.gz; do
            [ -f "$candidate" ] || continue
            go_tarball=$candidate
            break
        done
    fi
    if [ -z "$go_tarball" ] || [ ! -f "$go_tarball" ]; then
        echo "no Go binary tarball found (expected $INPUTS/go*.linux-$go_arch.tar.gz)" >&2
        exit 2
    fi
    mkdir -p "$GO_DIR"
    tar -xzf "$go_tarball" -C "$GO_DIR" --strip-components=1
fi
export PATH="$GO_DIR/bin:$PATH"
go version

# ── libbpf static prefix ──────────────────────────────────────────────────
PREFIX=${LIBBPF_PREFIX:-/opt/neubox-libbpf}
UAPI=${LIBBPF_UAPI_DIR:-/opt/neubox-libbpf-source/include/uapi}

if [ ! -f "$PREFIX/lib/libbpf.a" ]; then
    archive=${LIBBPF_ARCHIVE:-}
    if [ -z "$archive" ]; then
        for candidate in "$INPUTS"/libbpf-*.tar.gz; do
            [ -f "$candidate" ] || continue
            archive=$candidate
            break
        done
    fi
    if [ -z "$archive" ] || [ ! -f "$archive" ]; then
        echo "no static libbpf prefix at $PREFIX/lib/libbpf.a and no pinned" \
             "libbpf source archive in $INPUTS" >&2
        exit 2
    fi
    source_dir=${LIBBPF_SOURCE:-$SCRATCH/neubox-libbpf-source}
    if [ ! -d "$source_dir/src" ]; then
        mkdir -p "$source_dir"
        tar -xzf "$archive" -C "$source_dir" --strip-components=1
    fi
    if ! mkdir -p "$PREFIX" 2>/dev/null; then
        PREFIX=$SCRATCH/neubox-libbpf
        mkdir -p "$PREFIX"
    fi
    # Documented upstream build/install commands; dependency source is opaque.
    # The matching UAPI headers are only an include path for old kernel headers.
    # Upstream defaults to lib64 on some hosts; the packaging contract needs
    # the static archive at <prefix>/lib/libbpf.a (and pkg-config beside it).
    CPPFLAGS="-I$source_dir/include/uapi${CPPFLAGS:+ $CPPFLAGS}" \
        make -C "$source_dir/src" BUILD_STATIC_ONLY=1 \
        PREFIX="$PREFIX" LIBDIR="$PREFIX/lib" install
    if [ "$UAPI" = "/opt/neubox-libbpf-source/include/uapi" ]; then
        UAPI="$source_dir/include/uapi"
    fi
    # Attribution only: copy the archive's top-level license texts.  The
    # dependency implementation is never read.
    mkdir -p "$PREFIX/licenses"
    for notice in "$source_dir"/LICENSE* "$source_dir"/COPYING*; do
        [ -f "$notice" ] || continue
        cp "$notice" "$PREFIX/licenses/"
    done
fi

if [ ! -f "$PREFIX/lib/libbpf.a" ]; then
    echo "libbpf.a was not produced at $PREFIX/lib/libbpf.a" >&2
    exit 2
fi
export PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
if [ -z "${NEU_BOX_LIBBPF_VERSION:-}" ]; then
    NEU_BOX_LIBBPF_VERSION=$(pkg-config --modversion libbpf 2>/dev/null || true)
    export NEU_BOX_LIBBPF_VERSION
fi

if [ "${NEUBOX_ALLOW_DYNAMIC_LIBBPF:-0}" = "1" ]; then
    exec python3 "$ROOT/deploy/build_release.py" "$@"
fi
if [ -d "$UAPI/linux" ]; then
    exec python3 "$ROOT/deploy/build_release.py" \
        --libbpf static \
        --libbpf-static-lib "$PREFIX/lib/libbpf.a" \
        --libbpf-uapi-dir "$UAPI" "$@"
fi
exec python3 "$ROOT/deploy/build_release.py" \
    --libbpf static \
    --libbpf-static-lib "$PREFIX/lib/libbpf.a" "$@"
