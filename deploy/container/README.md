# Portable build container

This directory contains the committed, reproducible build entry for the
glibc 2.31 release baseline.  It never installs anything on the host and never
touches a service.

## Files

| File | Purpose |
|---|---|
| `versions.lock.json` | Pinned base image, libbpf/SQLite URLs/SHA256 (and SQLite official SHA3-256), distro/tool packages |
| `python-requirements.lock` | Full metadata-backed Python freeze (including transitive wheels) |
| `Dockerfile.bullseye` | Bullseye builder image; uses `archive.debian.org`, metadata-verifies Python pins |
| `install_python.py` | Installs and verifies the exact frozen Python versions |
| `portable_inputs.py` | Prepare/verify/export/import materials, minimal Docker context, safe bundle import |
| `container_entry.sh` | Uses the mounted Rust toolchain, builds opaque upstream libbpf into `<prefix>/lib` (explicit LIBDIR), builds opaque upstream SQLite 3.55.0 private `libsqlite3.so.0`, normalizes its SONAME/RUNPATH, verifies it against the lock version, runs `build_release.py` |
| `build_portable.sh` | Host entry point; offline by default |

## Workflow

```bash
# Online, once: fetch/verify pinned archives, pull pinned base, build builder.
python3 deploy/container/portable_inputs.py prepare --with-image
deploy/container/build_portable.sh --prepare --format rpm --profile nvidia

# Hosts whose SELinux policy denies bind-mount writes can opt in explicitly:
deploy/container/build_portable.sh --offline --disable-selinux-label \
    --format rpm --profile nvidia

# Offline: complete local cache + builder image required; networking disabled.
deploy/container/build_portable.sh --offline --format rpm --profile nvidia
deploy/container/build_portable.sh --offline --format deb --profile ascend
```

Materials live in `build/portable-cache` (Git ignored).  `--prepare` is the
only step that may use the network or the caller's proxy environment.  An
offline build refuses to run `docker build`, `apt` or `pip`; when the builder
image or an archive is missing it exits instead of silently fetching.

## Offline bundle

```bash
python3 deploy/container/portable_inputs.py --arch arm64 export \
    --builder-image neubox-portable-bullseye:arm64 \
    --output build/offline/neubox-portable-arm64.tar
python3 deploy/container/portable_inputs.py import \
    --bundle build/offline/neubox-portable-arm64.tar
```

The import path rejects traversal paths, absolute paths, links, device nodes
and SHA256 mismatches for both input archives and the saved builder image.  It
also verifies the image ID and the lock/provenance labels; `verify` re-hashes
every archive before each build.

## Image provenance

The builder image carries `org.neubox.portable.*` labels with the lock SHA256,
pinned base-image reference and schema.  `build_portable.sh` calls
`portable_inputs.py validate-image` before every run, so an arbitrary image that
merely shares the tag is rejected.  Offline bundle exports record the image
archive SHA256 and ID; imports verify both before loading.

## Docker context

`portable_inputs.py context` writes a minimal context containing only the
Dockerfile, the lock and `install_python.py`.  The repository root is never used
as build context, so `thirds/`, `deploy/local/`, `.git`, `build/`, `dist/` and
private materials are not sent to the Docker daemon.

## Dependency source

Go, libbpf and SQLite are opaque, externally verified archives.  libbpf is built
with the documented upstream `make -C src BUILD_STATIC_ONLY=1 PREFIX=... install`
command.  SQLite is built with its documented upstream `configure
--enable-shared --disable-static --disable-readline`, `make`, `make install`
flow; only the produced ELF SONAME (`libsqlite3.so.0`) and `$ORIGIN` RUNPATH are
normalized.  The expected SQLite version always comes from the current lock;
a stale cached prefix with another version fails the build.  No dependency
implementation source is inspected, edited or vendored into this repository.

The mandatory frozen Worker SQLite version/migration gate runs inside every
package build (`_compose_rootfs`).  `build_portable.sh --cli-smoke` is an opt-in
host-side Rust client smoke which exercises the actual frozen client against
temporary databases in a private unprivileged mount/user namespace when
available; it is never required for a build and preserves HOME.  It never
installs to the host or touches a live database.
