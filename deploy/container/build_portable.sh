#!/usr/bin/env bash
# Reproducible portable RPM/DEB build on the pinned glibc 2.31 baseline.
#
# Materials are project-local and hash-locked in
# deploy/container/versions.lock.json:
#
#   build/portable-cache/archives/<sha256>/...   SQLite and libbpf release archives
#   build/portable-cache/links-<arch>/...        stable names used by the builder
#   build/portable-cache/images/...              optional saved builder images
#
# `--prepare` is the ONLY online step: it fetches the pinned archives, pulls the
# pinned base image and builds the builder image.  A normal/`--offline` build
# verifies every material and the complete builder image, refuses to continue
# when anything is missing, and runs the packaging container with networking
# disabled.  It never invokes `docker build`, or apt.
#
# Nothing is installed on the host and no service is touched.  Artifacts land in
# the repository's dist/ directory through the mounted /src.
set -euo pipefail

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
export NEUBOX_PROJECT_ROOT="$ROOT"
LOCK=${NEU_BOX_PORTABLE_LOCK:-$ROOT/deploy/container/versions.lock.json}
CACHE=${NEU_BOX_PORTABLE_CACHE:-$ROOT/build/portable-cache}
SCRATCH=${NEU_BOX_PORTABLE_SCRATCH:-$ROOT/build/portable-scratch}
FORMAT=rpm
PROFILE=nvidia
OUTPUT_DIR=
LIBBPF_PREFIX=
LIBBPF_SOURCE=
PLATFORM=
ARCH=
IMAGE=
EXTRA=()
PREPARE=0
REBUILD=0
NETWORK=none
IMPORT_BUNDLE=
EXPORT_BUNDLE=
SELINUX_LABEL=1
CLI_SMOKE=0

usage() {
    cat <<'EOF'
usage: deploy/container/build_portable.sh [options] [-- neubox-build args]

  --format rpm|deb         package format (default: rpm)
  --profile nvidia|ascend  shipped default configuration profile
  --output-dir DIR         artifact directory (default: dist/<format>)
  --arch arm64|amd64       target architecture (default: host)
  --platform linux/ARCH    docker platform (default: the arch above)
  --lock FILE              pinned material lock (default: versions.lock.json)
  --cache DIR              project-local material cache
                           (default: build/portable-cache)
  --prepare                ONLINE: fetch pinned archives, pull the pinned base
                           image and build the builder image.  May use the
                           caller's HTTP(S)_PROXY; never needed for an existing
                           offline cache/builder image.
  --offline                require the complete local cache + builder image and
                           run with networking disabled (default)
  --rebuild                rebuild the builder image (requires --prepare)
  --import-bundle FILE     restore an offline materials/builder-image bundle
  --export-bundle FILE     export archives + builder image after the build
  --libbpf-prefix DIR      optional prebuilt static libbpf prefix (read-only)
  --libbpf-source DIR      optional extracted libbpf source (UAPI headers)
  --with-network           allow run-time network (explicit; not used by release)
  --disable-selinux-label  add docker run --security-opt label=disable for hosts
                           whose SELinux policy blocks bind-mount writes even
                           when the current namespace reports Disabled
  --cli-smoke              opt-in host smoke of the frozen Rust client's SQLite
                           DB flow (requires unprivileged mount/user namespace;
                           never required for a build; the packaged Worker gate
                           always runs inside the package builder)
  -- ...                    arguments forwarded to neubox-build

Requires a standalone native Rust toolchain. NEUBOX_RUST_SYSROOT defaults
to the output of rustc --print sysroot. Only that directory is mounted read-only.

Typical reproducible flow:
  deploy/container/build_portable.sh --prepare --format rpm --profile nvidia
  deploy/container/build_portable.sh --format deb --profile ascend

Offline machine:
  deploy/container/build_portable.sh --import-bundle portable.tar --format rpm --offline
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --format) FORMAT=$2; shift 2 ;;
        --profile) PROFILE=$2; shift 2 ;;
        --output-dir) OUTPUT_DIR=$2; shift 2 ;;
        --arch) ARCH=$2; shift 2 ;;
        --platform) PLATFORM=$2; shift 2 ;;
        --lock) LOCK=$2; shift 2 ;;
        --cache) CACHE=$2; shift 2 ;;
        --prepare) PREPARE=1; shift ;;
        --offline) PREPARE=0; shift ;;
        --rebuild) REBUILD=1; shift ;;
        --import-bundle) IMPORT_BUNDLE=$2; shift 2 ;;
        --export-bundle) EXPORT_BUNDLE=$2; shift 2 ;;
        --libbpf-prefix) LIBBPF_PREFIX=$2; shift 2 ;;
        --libbpf-source) LIBBPF_SOURCE=$2; shift 2 ;;
        --with-network) NETWORK=host; shift ;;
        --disable-selinux-label) SELINUX_LABEL=0; shift ;;
        --cli-smoke) CLI_SMOKE=1; shift ;;
        --help|-h) usage; exit 0 ;;
        --) shift; EXTRA=("$@"); break ;;
        *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
done

case "$FORMAT" in rpm|deb) ;; *) echo "--format must be rpm or deb" >&2; exit 2 ;; esac
case "$PROFILE" in nvidia|ascend) ;; *) echo "--profile must be nvidia or ascend" >&2; exit 2 ;; esac
if [ "$REBUILD" = "1" ] && [ "$PREPARE" != "1" ]; then
    echo "--rebuild requires --prepare: image rebuilding needs apt/pip network" >&2
    exit 2
fi

if [ -z "$ARCH" ]; then
    case "$(uname -m)" in
        x86_64) ARCH=amd64 ;;
        aarch64|arm64) ARCH=arm64 ;;
        *) echo "unsupported host architecture: $(uname -m)" >&2; exit 2 ;;
    esac
fi
case "$ARCH" in
    arm64) DEFAULT_PLATFORM=linux/arm64 ;;
    amd64) DEFAULT_PLATFORM=linux/amd64 ;;
    *) echo "--arch must be arm64 or amd64" >&2; exit 2 ;;
esac
PLATFORM=${PLATFORM:-$DEFAULT_PLATFORM}
IMAGE=${IMAGE:-neubox-portable-bullseye:$ARCH}

mkdir -p "$CACHE" "$SCRATCH"
CACHE=$(CDPATH= cd -- "$CACHE" && pwd)
SCRATCH=$(CDPATH= cd -- "$SCRATCH" && pwd)
LOCK=$(CDPATH= cd -- "$(dirname -- "$LOCK")" && pwd)/$(basename -- "$LOCK")
# The host helper is also distributed as a standalone executable for an offline bootstrap.
INPUTS=${NEUBOX_INPUTS_BIN:-}
if [ -z "$INPUTS" ]; then
    flags=(--locked)
    if [ "$PREPARE" != 1 ]; then flags+=(--offline); fi
    cargo build --manifest-path "$ROOT/Cargo.toml" -p neubox-inputs \
        --target-dir "$ROOT/build/host-tools" "${flags[@]}"
    INPUTS="$ROOT/build/host-tools/debug/neubox-inputs"
fi
SQLITE_VERSION=$("$INPUTS" --lock "$LOCK" --cache "$CACHE" --arch "$ARCH" show | sed -n 's/^sqlite_version=//p')
test -n "$SQLITE_VERSION" || { echo "No pinned SQLite version" >&2; exit 2; }

if [ -n "$IMPORT_BUNDLE" ]; then
    "$INPUTS" --lock "$LOCK" --cache "$CACHE" \
        --arch "$ARCH" import --bundle "$IMPORT_BUNDLE"
fi

if [ "$PREPARE" = "1" ]; then
    "$INPUTS" --lock "$LOCK" --cache "$CACHE" \
        --arch "$ARCH" prepare --with-image

    # Minimal Docker context: recipe + lock only.  Never
    # send the repository (third-party checkouts, deploy/local, build outputs)
    # to the Docker daemon.
    CONTEXT="$ROOT/build/portable-context"
    "$INPUTS" --lock "$LOCK" --cache "$CACHE" \
        --arch "$ARCH" context --output "$CONTEXT"
    IMAGE_REF=$("$INPUTS" --lock "$LOCK" --cache "$CACHE" \
        --arch "$ARCH" show | sed -n 's/^image=//p')
    LOCK_SHA=$("$INPUTS" --lock "$LOCK" --cache "$CACHE" \
        --arch "$ARCH" show | sed -n 's/^lock_sha256=//p')

    BUILD_ARGS=(
        --platform "$PLATFORM"
        --build-arg "BASE_IMAGE=$IMAGE_REF"
        --build-arg "NEUBOX_LOCK_SHA256=$LOCK_SHA"
        --build-arg "NEUBOX_BASE_IMAGE_REF=$IMAGE_REF"
    )
    # Only preparation may receive the caller's proxy configuration.  Nothing
    # is hardcoded; normal builds never see these variables or the network.
    for variable in HTTP_PROXY HTTPS_PROXY NO_PROXY http_proxy https_proxy no_proxy; do
        value=${!variable:-}
        if [ -n "$value" ]; then
            BUILD_ARGS+=(--build-arg "$variable=$value")
        fi
    done
    docker build "${BUILD_ARGS[@]}" \
        -f "$CONTEXT/Dockerfile" -t "$IMAGE" "$CONTEXT"
fi

# Offline gate: every pinned archive is hash-checked before anything runs.
"$INPUTS" --lock "$LOCK" --cache "$CACHE" --arch "$ARCH" verify

if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    echo "builder image $IMAGE is not available locally." >&2
    echo "An offline build needs a complete image: run with --prepare once" >&2
    echo "(online) and export it, or import an offline bundle first." >&2
    echo "This build will not run docker build, or apt." >&2
    exit 2
fi

# Never trust an arbitrary preexisting tag: the image must carry the pinned
# lock digest, base-image reference, architecture and schema labels.
"$INPUTS" --lock "$LOCK" --cache "$CACHE" --arch "$ARCH" \
    validate-image --image "$IMAGE"

# Mount only the selected standalone toolchain, never cargo's home (which
# may contain credentials). Compile/link with the container's system libc.
RUST_ROOT=${NEUBOX_RUST_SYSROOT:-}
if [ -z "$RUST_ROOT" ]; then
    RUST_ROOT=$(rustc --print sysroot) || {
        echo "Set NEUBOX_RUST_SYSROOT to a local Rust toolchain for $ARCH" >&2
        exit 2
    }
fi
RUST_ROOT=$(CDPATH= cd -- "$RUST_ROOT" && pwd -P)
case "$ARCH" in
    arm64) RUST_TARGET=aarch64-unknown-linux-gnu ;;
    amd64) RUST_TARGET=x86_64-unknown-linux-gnu ;;
esac
if [ "$RUST_ROOT" = / ] || [ "$RUST_ROOT" = /usr ] || [ "$RUST_ROOT" = /usr/local ] ||
   [ ! -x "$RUST_ROOT/bin/cargo" ] || [ ! -x "$RUST_ROOT/bin/rustc" ] ||
   [ ! -d "$RUST_ROOT/lib/rustlib/$RUST_TARGET/lib" ]; then
    echo "NEUBOX_RUST_SYSROOT must point to a standalone Rust toolchain for $RUST_TARGET" >&2
    exit 2
fi
mkdir -p "$SCRATCH/tmp" "$SCRATCH/xdg-cache" "$CACHE/cargo-$ARCH"
# Only this dedicated cache is passed to the network-disabled builder.
# Never mount the user's Cargo home, which can include access credentials.
if [ "$PREPARE" = "1" ]; then
    CARGO_HOME="$CACHE/cargo-$ARCH" "$RUST_ROOT/bin/cargo" fetch --locked \
        --manifest-path "$ROOT/Cargo.toml" --target "$RUST_TARGET"
fi
RUN_ARGS=(
    --rm
    --platform "$PLATFORM"
    --user "$(id -u):$(id -g)"
    --network "$NETWORK"
    -e "TMPDIR=/var/tmp/neubox/tmp"
    -e "XDG_CACHE_HOME=/var/tmp/neubox/xdg-cache"
    -e "CARGO_HOME=/var/tmp/neubox/cargo"
    -v "$RUST_ROOT:/opt/neubox-rust:ro"
    -e "NEUBOX_INPUTS=/opt/neubox-cache/links-$ARCH"
    -e "NEU_BOX_SQLITE_VERSION=$SQLITE_VERSION"
    -v "$ROOT:/src"
    -v "$CACHE:/opt/neubox-cache:ro"
    -v "$SCRATCH:/var/tmp/neubox"
    -v "$CACHE/cargo-$ARCH:/var/tmp/neubox/cargo"
    -w /src
)
if [ "$SELINUX_LABEL" = "0" ]; then
    RUN_ARGS+=(--security-opt label=disable)
fi
# Preserve the caller's exact HOME value instead of repurposing it as a
# scratch directory.  Forwarding the value (not just the name) survives
# privilege wrappers such as `sudo -n docker` that reset the CLI environment.
if [ -n "${HOME:-}" ]; then
    RUN_ARGS+=(-e "HOME=$HOME")
fi
if [ -n "$LIBBPF_PREFIX" ]; then
    RUN_ARGS+=(-v "$(CDPATH= cd -- "$LIBBPF_PREFIX" && pwd):/opt/neubox-libbpf:ro")
fi
if [ -n "$LIBBPF_SOURCE" ]; then
    RUN_ARGS+=(-v "$(CDPATH= cd -- "$LIBBPF_SOURCE" && pwd):/opt/neubox-libbpf-source:ro")
fi

COMMAND=(--format "$FORMAT" --profile "$PROFILE")
if [ -n "$OUTPUT_DIR" ]; then
    COMMAND+=(--output-dir "$OUTPUT_DIR")
fi
COMMAND+=("${EXTRA[@]}")

if [ "$CLI_SMOKE" = "1" ]; then
    smoke=$(mktemp -d "$SCRATCH/cli-smoke.XXXXXXXX")
    RUN_ARGS+=(-e "NEUBOX_CLI_SMOKE_DIR=/var/tmp/neubox/${smoke##*/}/snapshot")
fi
docker run "${RUN_ARGS[@]}" "$IMAGE" "${COMMAND[@]}"

# The mandatory packaged Worker SQLite/version+real-migration gate runs inside
# every package build .  The host Rust-client namespace smoke is
# explicitly opt-in so no build depends on new namespace capabilities.
if [ "$CLI_SMOKE" = "1" ]; then
    cargo run --locked --offline --manifest-path "$ROOT/Cargo.toml" -p neubox-sqlite-gate -- \
        --worker-bundle "$smoke/snapshot/neuboxd" \
        --client "$smoke/snapshot/neubox" \
        --lock "$LOCK" \
        --expected-sqlite-version "$SQLITE_VERSION" \
        --cli-smoke
fi

if [ -n "$EXPORT_BUNDLE" ]; then
    "$INPUTS" --lock "$LOCK" --cache "$CACHE" --arch "$ARCH" \
        export --output "$EXPORT_BUNDLE" --builder-image "$IMAGE"
fi
