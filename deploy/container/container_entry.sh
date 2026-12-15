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
#   /opt/neubox-inputs/sqlite-autoconf-<version>.tar.gz
#       Official SQLite amalgamation source archive, built here with its
#       documented configure/make/install commands into a private
#       libsqlite3.so.0.  We only extract/build it and normalize the resulting
#       ELF SONAME/RUNPATH; its implementation source is never inspected.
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
export PATH="$GO_DIR/bin:/opt/neubox-rust/bin:$PATH"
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

# ── SQLite shared library ─────────────────────────────────────────────────
# The release must carry a modern SQLite because migration 0003 uses
# ALTER TABLE ... DROP COLUMN (SQLite >= 3.35); bullseye's system copy is
# 3.34.1.  Build the pinned upstream archive with its unmodified documented
# configure/make/install flow.  The dependency source is opaque: this script
# only extracts/builds it and normalizes the resulting shared-library metadata.
SQLITE_PREFIX=${NEUBOX_SQLITE_PREFIX:-$SCRATCH/neubox-sqlite}
PINNED_SQLITE_VERSION=${NEU_BOX_SQLITE_VERSION:-}
if [ -z "$PINNED_SQLITE_VERSION" ]; then
    PINNED_SQLITE_VERSION=$(python3 -c \
        'import json, sys; print(json.load(open(sys.argv[1]))["sqlite"]["version"])' \
        "$ROOT/deploy/container/versions.lock.json")
fi
if [ -z "$PINNED_SQLITE_VERSION" ]; then
    echo "cannot determine the lock-pinned SQLite version" >&2
    exit 2
fi
sqlite_archive=${NEUBOX_SQLITE_TARBALL:-}
if [ -z "$sqlite_archive" ]; then
    for candidate in "$INPUTS"/sqlite-autoconf-*.tar.gz; do
        [ -f "$candidate" ] || continue
        sqlite_archive=$candidate
        break
    done
fi
if [ ! -f "$SQLITE_PREFIX/lib/libsqlite3.so.0" ]; then
    if [ -z "$sqlite_archive" ] || [ ! -f "$sqlite_archive" ]; then
        echo "no SQLite shared library at $SQLITE_PREFIX/lib/libsqlite3.so.0" \
             "and no pinned sqlite-autoconf archive in $INPUTS" >&2
        exit 2
    fi
    sqlite_source=${NEUBOX_SQLITE_SOURCE:-$SCRATCH/neubox-sqlite-source}
    if [ ! -f "$sqlite_source/configure" ]; then
        mkdir -p "$sqlite_source"
        tar -xzf "$sqlite_archive" -C "$sqlite_source" --strip-components=1
    fi
    mkdir -p "$SQLITE_PREFIX"
    (
        cd "$sqlite_source"
        ./configure --prefix="$SQLITE_PREFIX" --libdir="$SQLITE_PREFIX/lib" \
            --enable-shared --disable-static --disable-readline
        make -j"${NEUBOX_SQLITE_JOBS:-2}"
        make install
    )
    if [ ! -e "$SQLITE_PREFIX/lib/libsqlite3.so.0" ]; then
        sqlite_library=$(find "$SQLITE_PREFIX/lib" -maxdepth 1 -type f \
            -name 'libsqlite3.so*' | sort | tail -n 1)
        if [ -z "$sqlite_library" ]; then
            echo "SQLite build did not produce a shared library" >&2
            exit 2
        fi
        ln -s "$(basename "$sqlite_library")" "$SQLITE_PREFIX/lib/libsqlite3.so.0"
    fi
    # Attribution only: copy the archive's top-level license texts.  The
    # dependency implementation is never read.
    mkdir -p "$SQLITE_PREFIX/licenses"
    for notice in "$sqlite_source"/LICENSE* "$sqlite_source"/COPYING*; do
        [ -f "$notice" ] || continue
        cp "$notice" "$SQLITE_PREFIX/licenses/"
    done
fi
if [ ! -f "$SQLITE_PREFIX/lib/libsqlite3.so.0" ]; then
    echo "SQLite shared library was not produced at" \
         "$SQLITE_PREFIX/lib/libsqlite3.so.0" >&2
    exit 2
fi
sqlite_library=$(readlink -f "$SQLITE_PREFIX/lib/libsqlite3.so.0")
if [ ! -f "$sqlite_library" ]; then
    echo "SQLite shared library target is missing:" \
         "$SQLITE_PREFIX/lib/libsqlite3.so.0 -> $sqlite_library" >&2
    exit 2
fi
BUILT_SQLITE_VERSION=$(
    PKG_CONFIG_PATH="$SQLITE_PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}" \
        pkg-config --modversion sqlite3 2>/dev/null || true
)
if [ -z "$BUILT_SQLITE_VERSION" ]; then
    echo "cannot determine the built SQLite version from" \
         "$SQLITE_PREFIX/lib/pkgconfig/sqlite3.pc" >&2
    exit 2
fi
if [ "$BUILT_SQLITE_VERSION" != "$PINNED_SQLITE_VERSION" ]; then
    echo "SQLite prefix $SQLITE_PREFIX contains version $BUILT_SQLITE_VERSION," \
         "but versions.lock.json pins $PINNED_SQLITE_VERSION." >&2
    echo "Refusing to package a stale/mismatched build; rebuild with a clean" \
         "scratch/prefix cache." >&2
    exit 2
fi
# Upstream's default shared library has no SONAME and bakes the build prefix
# into RUNPATH.  Normalize every cached/produced copy on every build, in two
# separate patchelf invocations: baseline patchelf 0.12 can lose one of two
# simultaneous metadata edits.  This only changes ELF metadata, never source.
for candidate in "$SQLITE_PREFIX"/lib/libsqlite3.so*; do
    if [ ! -f "$candidate" ]; then
        continue
    fi
    if [ -L "$candidate" ]; then
        continue
    fi
    patchelf --set-soname libsqlite3.so.0 "$candidate"
    patchelf --set-rpath '$ORIGIN' "$candidate"
done
# Assert the normalized metadata with both patchelf and readelf so a cached
# prefix or an older patchelf cannot leak an absolute build path into packages.
sqlite_soname=$(patchelf --print-soname "$sqlite_library" 2>/dev/null || true)
if [ "$sqlite_soname" != "libsqlite3.so.0" ]; then
    echo "SQLite library $sqlite_library has SONAME '$sqlite_soname'," \
         "expected 'libsqlite3.so.0'" >&2
    exit 2
fi
sqlite_rpath=$(patchelf --print-rpath "$sqlite_library" 2>/dev/null || true)
if [ "$sqlite_rpath" != '$ORIGIN' ]; then
    echo "SQLite library $sqlite_library has RPATH/RUNPATH '$sqlite_rpath'," \
         "expected '\$ORIGIN'" >&2
    exit 2
fi
sqlite_dynamic=$(readelf --wide --dynamic "$sqlite_library")
if ! printf '%s\n' "$sqlite_dynamic" | \
    grep -Eq '\(SONAME\).*Library soname: \[libsqlite3\.so\.0\]'; then
    echo "SQLite library $sqlite_library ELF metadata lacks SONAME" \
         "libsqlite3.so.0" >&2
    exit 2
fi
sqlite_runpath_lines=$(printf '%s\n' "$sqlite_dynamic" | \
    grep -E '\((RUNPATH|RPATH)\)' || true)
if [ "$(printf '%s\n' "$sqlite_runpath_lines" | grep -c .)" -ne 1 ]; then
    echo "SQLite library $sqlite_library must have exactly one RUNPATH/RPATH," \
         "got: $sqlite_runpath_lines" >&2
    exit 2
fi
case "$sqlite_runpath_lines" in
    *'Library runpath: [$ORIGIN]'*|*'Library rpath: [$ORIGIN]'*)
        ;;
    *)
        echo "SQLite library $sqlite_library leaked a non-\$ORIGIN RUNPATH:" \
             "$sqlite_runpath_lines" >&2
        exit 2
        ;;
esac
NEU_BOX_SQLITE_VERSION="$PINNED_SQLITE_VERSION"
export NEU_BOX_SQLITE_VERSION
export NEU_BOX_SQLITE_PREFIX="$SQLITE_PREFIX"
# The build interpreter (and PyInstaller's analysis/linking subprocesses) must
# select this private copy, never bullseye's system 3.34.1.  This variable is
# confined to the builder container.
export LD_LIBRARY_PATH="$SQLITE_PREFIX/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
set -- --sqlite-version "$NEU_BOX_SQLITE_VERSION" \
    --library-search-dir "$SQLITE_PREFIX/lib" "$@"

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
