# neubox-admin

Offline administrative tools for NeuBox, packaged as Rust binaries without a
Python or Go runtime payload:

- `neubox-hot-replace-telemetry` atomically installs a versioned direct-driver
  telemetry collector and replaces the `gpu_info.sh` / `npu_info.sh` wrappers.
  It supports `apply`, `rollback`, and `status`, with `--root` for temporary
  fixture roots. `apply` mutates only the selected root. Rollback restores
  saved wrappers and the old unversioned collector binary; versioned collectors
  are intentionally left untouched.
- `neubox-migrate-legacy-opt` is a one-shot, review-first migration from the
  old `/opt/neu-box/current` deployment to the DEB package. It is dry-run by
  default and performs mutations only with `--apply` as root.

## CLI

Hot replace (all operations accept `--root`, `--libexec-dir`, `--info-dir`,
and `--backup-dir`):

```
neubox-hot-replace-telemetry status [--root DIR]
neubox-hot-replace-telemetry apply --collector PATH [--version TOKEN] [--backup-id ID]
neubox-hot-replace-telemetry rollback [--backup-id ID]
```

Legacy migration:

```
neubox-migrate-legacy-opt --deb PATH [--expected-devices N]
    [--allow-busy-devices] [--preserve-host-gpu-jobs]
    [--expected-containers N] [--timeout SECONDS]
    [--backup-dir DIR] [--skip-old-deployment-copy] [--apply]
```

## Safety and failure semantics

- Hot replace validates that the collector is an executable, non-empty native
  ELF (64-bit little-endian, `ET_EXEC`/`ET_DYN`, matching machine), and runs
  `collector --self-check` with a 10 second timeout and bounded output.
- Versioned collectors are never overwritten with different bytes. Existing
  wrappers and the old unversioned binary are backed up before switching, and
  a failed wrapper switch restores the saved wrappers.
- Legacy migration is Linux/amd64 Ubuntu 20.04 + glibc 2.31 specific, checks
  kernel features, package identity, old deployment paths, idle Worker state,
  SQLite active tasks/sandboxes, sandbox cgroups/state, GPU state, and Docker
  container stability. `--allow-busy-devices` relaxes only the idle-device
  count while keeping total-device, memory, and GPU-process checks.
  `--preserve-host-gpu-jobs` requires `--allow-busy-devices` and proves every
  GPU compute PID is an independent host process.
- After `apt-get` is attempted, migration failures never restart the old
  schema Worker; the backup path and paused-state guidance are printed.
- Backup before mutation uses timestamped directories and an SQLite online
  backup with `PRAGMA integrity_check`; migration never deletes containers,
  snap resources, databases, or logs.

## Validation and test limits

- Automated tests are strictly fixture-backed or mocked and operate only on
  temporary directories. They never invoke real host maintenance, `sudo`,
  Docker, `systemctl`, `apt-get`, or live services.
- The migration binary's host checks target the legacy production host
  contract; they are not exercised against the test runner host. Unit tests
  cover option validation, environment parsing, baseline/GPU/container guards,
  Docker comparison, SQLite status/backup fixtures, and config restoration.
- Hot-replace tests inject the collector validation hook for apply/rollback
  flows and separately test ELF header validation and fixture self-check
  execution. Real collector self-check timing and live host deployment remain
  external maintenance-window validation steps.
- `rusqlite` is built with bundled SQLite by default via the
  `default = ["bundled-sqlite"]` crate feature. Production packages that
  provide system SQLite can build with `--no-default-features`.
