# Portable build container

Build a native ARM64 or AMD64 package from the repository root.
The first command prepares the pinned Debian image, dependency archives and
target Cargo registry. Later builds use the local cache and a container with
networking disabled.

```bash
deploy/container/build_portable.sh --prepare --format rpm --profile nvidia
deploy/container/build_portable.sh --offline --format deb --profile ascend
```

The host needs Docker, an appropriate standalone Rust toolchain and the
`neubox-inputs` helper. The wrapper builds this helper with Cargo unless
`NEUBOX_INPUTS_BIN` points at a prebuilt copy. A clean, disconnected host
can import a bundle using the helper and `--import-bundle FILE`.

| Path | Role |
|---|---|
| `versions.lock.json` | Debian image digest, SQLite and libbpf archive hashes |
| `Dockerfile.bullseye` | Build environment for glibc 2.31 |
| `../../tools/inputs` | Cache, integrity checks, image verification and offline transfers |
| `container_entry.sh` | Prepare static libbpf and private SQLite, invoke the release build |
| `../../tools/release` | Build, verify and package Cargo targets |

The builder receives a read-only Rust toolchain and a dedicated Cargo cache.
Do not put personal Cargo credentials in the cache. The container builds
local packages only. See the [build guide](../../docs/build.md).
