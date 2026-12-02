#!/usr/bin/env python3
"""One-shot, review-first migration from the old /opt Neu Box deployment to DEB.

The old deployment has no dpkg/rpm record:

    /opt/neu-box/current -> /opt/neu-box/releases/<ver>/worker/neu-box-worker
    /etc/systemd/system/neu-box-worker.service

`neubox node update` must not treat that as a fresh install and skip pause.  This
script does the explicit maintenance operation instead.  It is deliberately
conservative: dry-run by default, root only for --apply, backs up before every
mutation, and never deletes Docker containers, snap resources, databases or
logs.

Python 3.8 compatible (the target ships Python 3.8).  It is site-review code,
not part of the installed package.
"""

from __future__ import print_function

import argparse
import datetime
import json
import os
import platform
import re
import shutil
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path


OLD_ROOT = Path("/opt/neu-box/current")
OLD_UNIT = "neu-box-worker.service"
NEW_UNIT = "neuboxd.service"
NEW_NEUBOX = Path("/usr/local/bin/neubox")
CONFIG = Path("/etc/neu-box/worker.env")
RUNTIME_CONFIG = Path("/etc/neu-box/runtime.env")
DB_DEFAULT = Path("/var/lib/neu-box/worker/neu_box.db")
DOCKER_CONFIG = Path("/etc/docker/daemon.json")
RUNTIME_NAME = "neu-box-runtime"
RUNTIME_PATH = "/usr/libexec/neu-box/neu-box-runtime"
# /status can take tens of seconds on a loaded GPU node; the live remote
# evidence showed 5s timing out while a 35s window succeeded.
HTTP_TIMEOUT = 45

# Set immediately before apt/dpkg is invoked.  Once set, the old 3-schema
# Worker must never be started automatically again, even if install/setup fails.
APT_STARTED = False


class MigrationError(RuntimeError):
    pass


def log(message):
    print(message, flush=True)


def run(argv, *, capture=False, check=True, env=None, timeout=None):
    rendered = " ".join(str(item) for item in argv)
    log("+ " + rendered)
    kwargs = {"env": env, "timeout": timeout}
    if capture:
        kwargs.update({"stdout": subprocess.PIPE, "stderr": subprocess.PIPE,
                       "text": True})
        completed = subprocess.run(argv, **kwargs)
        if check and completed.returncode != 0:
            detail = (completed.stderr or completed.stdout or "").strip()
            raise MigrationError(
                "command failed (%d): %s%s" % (
                    completed.returncode, rendered,
                    ("\n" + detail) if detail else "",
                )
            )
        return completed
    completed = subprocess.run(argv, **kwargs)
    if check and completed.returncode != 0:
        raise MigrationError(
            "command failed (%d): %s" % (completed.returncode, rendered)
        )
    return completed


def command_path(name):
    path = shutil.which(name)
    if not path:
        raise MigrationError("missing required command: " + name)
    return path


def read_env_file(path):
    values = {}
    try:
        text = Path(path).read_text(encoding="utf-8")
    except OSError:
        return values
    for line in text.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#") or "=" not in stripped:
            continue
        key, value = stripped.split("=", 1)
        values[key.strip()] = value.strip().strip('"').strip("'")
    return values


def os_release():
    values = {}
    try:
        text = Path("/etc/os-release").read_text(encoding="utf-8")
    except OSError:
        return values
    for line in text.splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            values[key] = value.strip().strip('"')
    return values


def check_host(expected_devices):
    if platform.system() != "Linux":
        raise MigrationError("this migration is Linux-only")
    machine = platform.machine().lower()
    if machine not in {"x86_64", "amd64"}:
        raise MigrationError("amd64 target required, got " + machine)
    release = os_release()
    if release.get("ID") != "ubuntu" or not release.get(
        "VERSION_ID", "",
    ).startswith("20.04"):
        raise MigrationError(
            "expected Ubuntu 20.04, got %s %s" % (
                release.get("ID", "?"), release.get("VERSION_ID", "?"),
            )
        )
    libc_name, libc_version = platform.libc_ver()
    if libc_name != "glibc" or libc_version != "2.31":
        raise MigrationError(
            "expected glibc 2.31, got %s %s" % (libc_name, libc_version)
        )
    dpkg_arch = run(
        ["dpkg", "--print-architecture"], capture=True,
    ).stdout.strip()
    if dpkg_arch != "amd64":
        raise MigrationError("dpkg architecture is %s, expected amd64" % dpkg_arch)
    kernel = os.uname().release
    match = re.match(r"(\d+)\.(\d+)", kernel)
    if not match or (int(match.group(1)), int(match.group(2))) < (5, 11):
        raise MigrationError("kernel 5.11+ required, got " + kernel)
    for path in ("/sys/kernel/btf/vmlinux", "/sys/fs/cgroup/cgroup.controllers"):
        if not Path(path).exists():
            raise MigrationError("required kernel feature missing: " + path)
    for name in ("systemctl", "docker", "dpkg", "dpkg-deb", "dpkg-query",
                 "apt-get", "nvidia-smi"):
        command_path(name)
    if not Path("/sys/fs/cgroup/cgroup.controllers").is_file():
        raise MigrationError("cgroup v2 is not mounted at /sys/fs/cgroup")
    log("host: Ubuntu 20.04 amd64 glibc 2.31, kernel " + kernel
        + ", expected GPUs=%d" % expected_devices)


def package_fields(deb):
    # dpkg-deb -f with multiple fields prints "Package: ..." labels.  Ask for
    # one bare value per line instead; this is also what `neubox node update`
    # uses, so both paths agree on what a package/version/arch is.
    completed = run(
        [
            "dpkg-deb", "--show",
            "--showformat=${Package}\n${Version}\n${Architecture}\n",
            str(deb),
        ],
        capture=True,
    )
    lines = [line.strip() for line in completed.stdout.splitlines() if line.strip()]
    if len(lines) < 3:
        raise MigrationError("cannot parse DEB control fields: %r" % completed.stdout)
    return {"package": lines[0], "version": lines[1], "architecture": lines[2]}


def check_package(deb):
    if not deb.is_file():
        raise MigrationError("DEB does not exist: " + str(deb))
    fields = package_fields(deb)
    if fields["package"] != "neubox":
        raise MigrationError("DEB package is %s, expected neubox" % fields["package"])
    if fields["architecture"] != "amd64":
        raise MigrationError(
            "DEB architecture is %s, expected amd64" % fields["architecture"]
        )
    log("package: neubox %s amd64 (%s)" % (fields["version"], deb))
    return fields


def installed_package():
    completed = run(
        ["dpkg-query", "-W", "-f=${Status}", "neubox"],
        capture=True, check=False,
    )
    if completed.returncode != 0:
        return None
    status = completed.stdout.strip()
    return status if status == "install ok installed" else None


def unit_fragment(unit):
    completed = run(
        ["systemctl", "show", "--property=FragmentPath", "--value", unit],
        capture=True, check=False,
    )
    value = completed.stdout.strip()
    if value and value != "not-found":
        return Path(value)
    fallback = Path("/etc/systemd/system") / (unit + ".service")
    return fallback if fallback.is_file() else None


def unit_active(unit):
    completed = run(
        ["systemctl", "is-active", "--quiet", unit],
        capture=True, check=False,
    )
    return completed.returncode == 0


def unit_enabled(unit):
    completed = run(
        ["systemctl", "is-enabled", "--quiet", unit],
        capture=True, check=False,
    )
    return completed.returncode == 0


def old_paths():
    if not OLD_ROOT.exists():
        raise MigrationError("old deployment not found: " + str(OLD_ROOT))
    try:
        resolved = OLD_ROOT.resolve(strict=True)
    except OSError as exc:
        raise MigrationError("old deployment symlink is broken: %s" % exc)
    worker = resolved / "worker" / "neu-box-worker"
    if not worker.is_file() or not os.access(str(worker), os.X_OK):
        raise MigrationError("old Worker executable missing: " + str(worker))
    candidates = [
        resolved / "share" / "neu-box" / "sandbox" / "v2" / "sandbox.sh",
        OLD_ROOT / "share" / "neu-box" / "sandbox" / "v2" / "sandbox.sh",
    ]
    sandbox = next((path for path in candidates if path.is_file()), None)
    if sandbox is None:
        matches = sorted(resolved.rglob("sandbox.sh"))
        sandbox = matches[0] if matches else None
    if sandbox is None:
        raise MigrationError("old sandbox.sh not found below " + str(resolved))
    unit = unit_fragment(OLD_UNIT)
    if unit is None:
        raise MigrationError("old unit file not found: " + OLD_UNIT)
    return {
        "resolved": resolved,
        "worker": worker,
        "sandbox": sandbox,
        "unit": unit,
        "active": unit_active(OLD_UNIT),
        "enabled": unit_enabled(OLD_UNIT),
    }


def check_new_unit_not_active():
    if unit_active(NEW_UNIT):
        raise MigrationError(
            "%s is already active; this script only migrates the old /opt deployment"
            % NEW_UNIT
        )


def http_json(url, timeout=HTTP_TIMEOUT):
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(url, timeout=timeout) as response:
            return json.load(response)
    except (urllib.error.URLError, OSError, ValueError) as exc:
        raise MigrationError("cannot query local Worker %s: %s" % (url, exc))


def db_status(database):
    if not Path(database).is_file():
        raise MigrationError("database not found: " + str(database))
    connection = sqlite3.connect("file:%s?mode=ro" % database, uri=True)
    try:
        rows = connection.execute(
            "SELECT status, COUNT(*) FROM tasks GROUP BY status"
        ).fetchall()
        statuses = {str(row[0]): int(row[1]) for row in rows}
        try:
            sandboxes = int(
                connection.execute("SELECT COUNT(*) FROM sandboxes").fetchone()[0]
            )
        except sqlite3.Error:
            sandboxes = 0
        return statuses, sandboxes
    finally:
        connection.close()


def require_device_baseline(total, idle, expected, allow_busy):
    """Enforce the fixed device baseline without weakening task/sandbox checks.

    Default: all managed devices must be idle.  With --allow-busy-devices only
    the idle count is relaxed to "at least one"; the total must still match.
    """
    if total != expected:
        raise MigrationError(
            "GPU total does not match the fixed baseline: total=%r expected=%d"
            % (total, expected)
        )
    if allow_busy:
        if idle is None or idle < 1:
            raise MigrationError(
                "no idle GPU available for acceptance: idle=%r expected>=1" % (idle,)
            )
    elif idle != expected:
        raise MigrationError(
            "idle GPU count does not match the fixed baseline: idle=%r expected=%d"
            % (idle, expected)
        )
    log("device baseline: total=%d idle=%r allow_busy=%s"
        % (total, idle, "yes" if allow_busy else "no"))


def _host_mnt_ns():
    return os.stat("/proc/1/ns/mnt").st_ino


def _proc_mnt_ns(pid):
    return os.stat("/proc/%d/ns/mnt" % pid).st_ino


def _proc_cgroup(pid):
    return Path("/proc/%d/cgroup" % pid).read_text(encoding="utf-8")


def _proc_starttime_state(pid):
    text = Path("/proc/%d/stat" % pid).read_text(encoding="utf-8")
    closing = text.rfind(")")
    if closing < 0:
        raise MigrationError("cannot parse /proc/%d/stat" % pid)
    fields = text[closing + 2:].split()
    # field 3 is state, field 22 is starttime; after comm the slice starts at 3.
    if len(fields) < 20:
        raise MigrationError("short /proc/%d/stat" % pid)
    state = fields[0]
    starttime = int(fields[19])
    return state, starttime


def _proc_comm(pid):
    try:
        return Path("/proc/%d/comm" % pid).read_text(encoding="utf-8").strip()
    except OSError:
        return "?"


def inspect_host_gpu_jobs(pids):
    """Prove every GPU compute PID is an independent host process.

    The only accepted shape is: same mount namespace as PID 1, and a cgroup
    with no old/new Worker unit and no sandbox prefix.  Any container process,
    unknown ownership, unreadable starttime, or Worker-owned process is a hard
    refusal.  No PID is signalled or moved.
    """
    host_mnt = _host_mnt_ns()
    snapshots = {}
    for raw in pids:
        try:
            pid = int(str(raw).strip())
        except (TypeError, ValueError) as exc:
            raise MigrationError("invalid GPU compute PID: %r" % (raw,)) from exc
        if pid <= 1:
            raise MigrationError("refusing GPU compute PID %d" % pid)
        if not Path("/proc/%d" % pid).is_dir():
            raise MigrationError(
                "GPU compute PID %d disappeared before ownership proof" % pid
            )
        try:
            state, starttime = _proc_starttime_state(pid)
            cgroup = _proc_cgroup(pid)
            mnt_ns = _proc_mnt_ns(pid)
        except (OSError, ValueError) as exc:
            raise MigrationError(
                "cannot prove GPU compute PID %d: %s" % (pid, exc)
            ) from exc
        if state == "Z":
            raise MigrationError("GPU compute PID %d is a zombie, not live" % pid)
        if mnt_ns != host_mnt:
            raise MigrationError(
                "GPU compute PID %d is not in the host mount namespace "
                "(mnt_ns=%s host=%s); refusing container/unknown ownership"
                % (pid, mnt_ns, host_mnt)
            )
        for marker in ("sandbox_", "neu-box-worker.service", "neuboxd.service"):
            if marker in cgroup:
                raise MigrationError(
                    "GPU compute PID %d belongs to %s (cgroup=%r); refusing"
                    % (pid, marker, cgroup.strip())
                )
        snapshots[str(pid)] = {
            "pid": pid,
            "comm": _proc_comm(pid),
            "state": state,
            "starttime": starttime,
            "cgroup": cgroup,
            "mnt_ns": mnt_ns,
            "host_mnt_ns": host_mnt,
        }
        log("preserved host GPU job: pid=%d comm=%s starttime=%d cgroup=%s"
            % (pid, snapshots[str(pid)]["comm"], starttime, cgroup.strip()))
    return snapshots


def verify_preserved_host_gpu_jobs(snapshots):
    if not snapshots:
        return
    for raw, expected in sorted(snapshots.items(), key=lambda item: int(item[0])):
        pid = int(raw)
        if not Path("/proc/%d" % pid).is_dir():
            log("preserved host GPU job pid=%d ended naturally during migration; "
                "not claiming it was unaffected" % pid)
            continue
        try:
            state, starttime = _proc_starttime_state(pid)
            cgroup = _proc_cgroup(pid)
            mnt_ns = _proc_mnt_ns(pid)
        except (OSError, ValueError) as exc:
            raise MigrationError(
                "cannot re-read preserved GPU job PID %d: %s" % (pid, exc)
            ) from exc
        if state == "Z":
            log("preserved host GPU job pid=%d is now a zombie/ended; not claiming "
                "it was unaffected" % pid)
            continue
        if starttime != expected["starttime"]:
            raise MigrationError(
                "preserved GPU job PID %d was reused (starttime %d -> %d)"
                % (pid, expected["starttime"], starttime)
            )
        if cgroup != expected["cgroup"]:
            raise MigrationError(
                "preserved GPU job PID %d cgroup changed: %r -> %r"
                % (pid, expected["cgroup"], cgroup)
            )
        if mnt_ns != expected["mnt_ns"]:
            raise MigrationError(
                "preserved GPU job PID %d mount namespace changed: %s -> %s"
                % (pid, expected["mnt_ns"], mnt_ns)
            )
        log("verified preserved host GPU job: pid=%d starttime=%d cgroup=%s"
            % (pid, starttime, cgroup.strip()))


def check_gpu_safety(expected_devices, allow_busy, preserve_host_jobs):
    """Cross-check nvidia-smi; with busy devices require low memory and no procs."""
    inventory = run(
        ["nvidia-smi", "--query-gpu=index", "--format=csv,noheader"],
        capture=True, check=False,
    )
    if inventory.returncode != 0:
        raise MigrationError("nvidia-smi GPU inventory query failed")
    observed = len([line for line in inventory.stdout.splitlines() if line.strip()])
    if observed != expected_devices:
        raise MigrationError(
            "nvidia-smi reports %d GPUs, expected %d"
            % (observed, expected_devices)
        )

    if allow_busy and not preserve_host_jobs:
        memory = run(
            ["nvidia-smi", "--query-gpu=memory.used",
             "--format=csv,noheader,nounits"],
            capture=True, check=False,
        )
        if memory.returncode != 0:
            raise MigrationError("nvidia-smi GPU memory query failed")
        values = []
        for line in memory.stdout.splitlines():
            value = line.strip()
            if not value:
                continue
            try:
                values.append(float(value))
            except ValueError as exc:
                raise MigrationError(
                    "cannot parse nvidia-smi memory.used value: %r" % value
                ) from exc
        if len(values) != expected_devices:
            raise MigrationError(
                "nvidia-smi returned %d memory values, expected %d"
                % (len(values), expected_devices)
            )
        over = [value for value in values if value > 200]
        if over:
            raise MigrationError(
                "--allow-busy-devices requires memory.used <= 200 MiB on every "
                "GPU; observed %s" % values
            )
        log("busy-device safety: memory.used (MiB) = %s" % values)

    apps = run(
        ["nvidia-smi", "--query-compute-apps=pid",
         "--format=csv,noheader,nounits"],
        capture=True, check=False,
    )
    if apps.returncode != 0:
        raise MigrationError(
            "nvidia-smi compute-process query failed; refusing to guess GPU idleness"
        )
    busy = [line.strip() for line in apps.stdout.splitlines() if line.strip()]
    if busy:
        if preserve_host_jobs:
            return inspect_host_gpu_jobs(busy)
        raise MigrationError(
            "GPU compute processes still present; refusing migration: %s" % busy
        )
    return {}


def check_business_containers_do_not_request_gpus(container_ids):
    """Conservative read-only guard for --allow-busy-devices.

    The existing five CPU business containers must not have a GPU device
    request, privileged mode, or explicit NVIDIA device mount.  This function
    never changes them; it only refuses the relaxed migration if one appears.
    """
    if not container_ids:
        return
    completed = run(
        ["docker", "inspect", "--format",
         "{{.Id}}\t{{json .HostConfig.DeviceRequests}}\t"
         "{{.HostConfig.Privileged}}\t{{json .HostConfig.Devices}}",
         ] + list(container_ids),
        capture=True,
    )
    for line in completed.stdout.splitlines():
        fields = line.split("\t")
        if len(fields) < 4:
            raise MigrationError("cannot parse business-container inspect: %r" % line)
        container_id, requests, privileged, devices = fields[:4]
        if requests.strip() not in {"", "null", "[]"}:
            raise MigrationError(
                "business container %s has a Docker device request; refusing "
                "--allow-busy-devices" % container_id
            )
        if privileged.strip().lower() == "true":
            raise MigrationError(
                "business container %s is privileged; refusing "
                "--allow-busy-devices" % container_id
            )
        if devices.strip() not in {"", "null", "[]"} and "/dev/nvidia" in devices:
            raise MigrationError(
                "business container %s explicitly mounts an NVIDIA device; "
                "refusing --allow-busy-devices" % container_id
            )
    log("business containers: no GPU device request/privileged NVIDIA mount")


def check_idle(port, database, expected_devices, allow_busy, preserve_host_jobs):
    # 0.4.1 predates the current maintenance payload.  Its health response
    # (worker/API 2/schema 3) plus /status active_sandboxes, SQLite task/sandbox
    # tables, old cgroups and nvidia-smi are the explicit idle contract.  Do
    # not request /maintenance or expect newer maintenance_* fields.
    health = http_json("http://127.0.0.1:%d/healthz" % port)
    if health.get("status") not in (None, "ok"):
        raise MigrationError("old Worker health is not ok: %r" % health.get("status"))
    if health.get("role") != "worker":
        raise MigrationError("old Worker health role is not worker: %r" % health.get("role"))
    if health.get("api_version") != 2:
        raise MigrationError(
            "old Worker API is %r, expected 2" % health.get("api_version")
        )
    if health.get("schema_version") not in (None, 3):
        raise MigrationError(
            "old Worker schema is %r, expected 3" % health.get("schema_version")
        )
    status = http_json("http://127.0.0.1:%d/status" % port)
    if status.get("status") not in (None, "online"):
        raise MigrationError("old /status is %r" % status.get("status"))
    if "active_sandboxes" not in status:
        raise MigrationError("old /status does not report active_sandboxes")
    if status.get("active_sandboxes") != 0:
        raise MigrationError(
            "old Worker still has active sandboxes: %r"
            % status.get("active_sandboxes")
        )
    total = status.get("total_devices")
    idle = status.get("idle_devices")
    require_device_baseline(total, idle, expected_devices, allow_busy)

    statuses, sandboxes = db_status(database)
    terminal = {"completed", "success", "failed", "cancelled", "interrupted", "done"}
    nonterminal = {
        key: value for key, value in statuses.items()
        if key not in terminal and value
    }
    if nonterminal or sandboxes:
        raise MigrationError(
            "database still has active tasks/sandboxes: tasks=%s sandboxes=%d"
            % (json.dumps(nonterminal), sandboxes)
        )
    cgroups = sorted(Path("/sys/fs/cgroup").glob("sandbox_*"))
    states = sorted(Path("/run/neu-box/sandbox-state").glob("cgroup_id_*")) \
        if Path("/run/neu-box/sandbox-state").is_dir() else []
    if cgroups or states:
        raise MigrationError(
            "old sandbox cgroups/state still exist: cgroups=%s states=%s"
            % ([str(path) for path in cgroups], [str(path) for path in states])
        )
    gpu_jobs = check_gpu_safety(
        expected_devices, allow_busy, preserve_host_jobs,
    )
    log("idle: health worker/API2, active_sandboxes=0, DB/cgroups clean, "
        "GPUs=%d" % expected_devices)
    return status, gpu_jobs


def docker_snapshot(expected_containers):
    listed = run(["docker", "ps", "-aq"], capture=True).stdout.split()
    if len(listed) != expected_containers:
        raise MigrationError(
            "expected %d business containers, docker ps shows %d"
            % (expected_containers, len(listed))
        )
    completed = run([
        "docker", "inspect", "--format",
        "{{.Id}}\t{{.Name}}\t{{.State.Pid}}\t{{.State.StartedAt}}\t{{.RestartCount}}",
    ] + listed, capture=True)
    containers = {}
    for line in completed.stdout.splitlines():
        fields = line.split("\t")
        if len(fields) < 5:
            raise MigrationError("cannot parse docker inspect: %r" % line)
        containers[fields[0]] = {
            "name": fields[1].lstrip("/"),
            "pid": fields[2],
            "started_at": fields[3],
            "restart_count": fields[4],
        }
    completed = run(
        ["systemctl", "show", "--property=MainPID", "--value", "docker"],
        capture=True, check=False,
    )
    docker_pid = completed.stdout.strip()
    if not docker_pid or docker_pid == "0":
        pid_file = Path("/run/docker.pid")
        docker_pid = pid_file.read_text(encoding="ascii").strip() if pid_file.is_file() else ""
    if not docker_pid or docker_pid == "0":
        raise MigrationError("cannot determine docker MainPID")
    return {"docker_pid": docker_pid, "containers": containers}


def backup_state(args, paths, status, docker, gpu_jobs):
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    backup = args.backup_dir or Path(
        "/var/backups/neu-box/manual-migration-" + stamp
    )
    if backup.exists() and any(backup.iterdir()):
        raise MigrationError("backup directory is not empty: " + str(backup))
    backup.mkdir(parents=True, exist_ok=True, mode=0o700)
    try:
        os.chmod(backup, 0o700)
    except OSError:
        pass
    config = read_env_file(CONFIG)
    database = Path(config.get("NEU_BOX_DB_PATH") or DB_DEFAULT)
    destination_db = backup / "neu_box.db"
    source = sqlite3.connect("file:%s?mode=ro" % database, uri=True)
    target = sqlite3.connect(str(destination_db))
    try:
        source.backup(target)
        integrity = target.execute("PRAGMA integrity_check").fetchone()[0]
    finally:
        source.close()
        target.close()
    if integrity != "ok":
        raise MigrationError("database backup integrity check failed: " + integrity)
    config_dir = backup / "config"
    config_dir.mkdir(mode=0o700)
    for source_path in (CONFIG, RUNTIME_CONFIG):
        if source_path.is_file():
            shutil.copy2(str(source_path), str(config_dir / source_path.name))
    unit_dir = backup / "unit"
    unit_dir.mkdir(mode=0o700)
    shutil.copy2(str(paths["unit"]), str(unit_dir / paths["unit"].name))
    old_deploy = None
    if not args.skip_old_deployment_copy:
        old_deploy = backup / "old-deploy"
        shutil.copytree(str(paths["resolved"]), str(old_deploy), symlinks=True)
    metadata = {
        "created_at": stamp,
        "old_root": str(OLD_ROOT),
        "old_resolved": str(paths["resolved"]),
        "old_worker": str(paths["worker"]),
        "old_sandbox": str(paths["sandbox"]),
        "old_unit": str(paths["unit"]),
        "old_unit_active": paths["active"],
        "old_unit_enabled": paths["enabled"],
        "worker_status": status,
        "docker": docker,
        "gpu_jobs": gpu_jobs,
        "database": str(database),
        "config": str(CONFIG),
        "runtime_config": str(RUNTIME_CONFIG) if RUNTIME_CONFIG.is_file() else None,
        "package": str(args.deb),
    }
    (backup / "metadata.json").write_text(
        json.dumps(metadata, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    (backup / "gpu-jobs.json").write_text(
        json.dumps(gpu_jobs, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    log("backup: " + str(backup))
    return backup


def stop_old(paths):
    if paths["active"]:
        run(["systemctl", "stop", OLD_UNIT])
        deadline = time.monotonic() + 60
        while unit_active(OLD_UNIT):
            if time.monotonic() >= deadline:
                raise MigrationError("old unit did not stop")
            time.sleep(1)
    run(["systemctl", "disable", OLD_UNIT], check=False)
    if unit_active(OLD_UNIT) or unit_enabled(OLD_UNIT):
        raise MigrationError("old unit is still active/enabled after stop/disable")
    log("old unit stopped and disabled: " + OLD_UNIT)


def cleanup_old(paths):
    log("running original clean-up: " + str(paths["sandbox"]))
    completed = run([str(paths["sandbox"]), "cleanup"], check=False)
    if completed.returncode != 0:
        raise MigrationError(
            "old sandbox.sh cleanup failed (exit %d)" % completed.returncode
        )
    for pin in ("/sys/fs/bpf/device_block", "/sys/fs/bpf/sandbox_maps"):
        if os.path.lexists(pin):
            raise MigrationError("old BPF pin still present after cleanup: " + pin)
    cgroups = sorted(Path("/sys/fs/cgroup").glob("sandbox_*"))
    states = sorted(Path("/run/neu-box/sandbox-state").glob("cgroup_id_*")) \
        if Path("/run/neu-box/sandbox-state").is_dir() else []
    if cgroups or states:
        raise MigrationError(
            "old sandbox cgroups/state remain after cleanup: cgroups=%s states=%s"
            % ([str(path) for path in cgroups], [str(path) for path in states])
        )
    # A pinned program can disappear while an old attachment still holds a
    # kernel reference.  bpftool must prove device_reserve is gone; a missing
    # tool or a failed query is a hard refusal, never an "unverified" pass.
    bpftool = shutil.which("bpftool")
    if bpftool:
        completed = run(
            [bpftool, "cgroup", "show", "/sys/fs/cgroup"],
            capture=True, check=False,
        )
        if completed.returncode != 0:
            raise MigrationError(
                "bpftool cgroup show failed (exit %d); cannot prove the old "
                "device_reserve program is detached: %s"
                % (completed.returncode, (completed.stderr or "").strip())
            )
        if "device_reserve" in completed.stdout:
            raise MigrationError(
                "old device_reserve program is still attached to the root cgroup"
            )
    else:
        raise MigrationError(
            "bpftool not found; cannot prove the old device_reserve program "
            "is detached after cleanup. Install bpftool (or provide it on PATH) "
            "and re-run; do not install the DEB while an old cgroup-device "
            "program may still be attached."
        )
    log("old sandbox/BPF state cleaned; snap pins were not touched")


def move_old_root():
    """Hide /opt/neu-box/current before the first DEB install.

    The DEB preinst refuses a first install while the old /opt deployment is
    visible.  Renaming only the stable symlink preserves the old releases and
    the backup, and makes future package operations unambiguous.
    """
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    target = OLD_ROOT.parent / ("current.pre-deb-" + stamp)
    if target.exists() or target.is_symlink():
        raise MigrationError("old-deployment rename target already exists: " + str(target))
    os.rename(str(OLD_ROOT), str(target))
    log("old deployment symlink moved: %s -> %s" % (OLD_ROOT, target))
    return target


def restore_old_service(paths):
    log("restoring old unit after pre-install failure")
    run(["systemctl", "enable", OLD_UNIT], check=False)
    if paths["active"]:
        run(["systemctl", "start", OLD_UNIT], check=False)
    run(["systemctl", "daemon-reload"], check=False)


def install_deb(deb):
    env = os.environ.copy()
    env.update({
        "DEBIAN_FRONTEND": "noninteractive",
        "APT_LISTCHANGES_FRONTEND": "none",
    })
    run([
        "apt-get", "install", "-y",
        "-o", "Dpkg::Options::=--force-confdef",
        "-o", "Dpkg::Options::=--force-confold",
        "--allow-downgrades", str(deb),
    ], env=env)


def restore_config(backup):
    source_dir = backup / "config"
    if not (source_dir / CONFIG.name).is_file():
        raise MigrationError("backup is missing " + CONFIG.name)
    CONFIG.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(str(source_dir / CONFIG.name), str(CONFIG))
    os.chmod(str(CONFIG), 0o640)
    try:
        os.chown(str(CONFIG), 0, 0)
    except OSError:
        pass
    runtime = source_dir / RUNTIME_CONFIG.name
    if runtime.is_file():
        shutil.copy2(str(runtime), str(RUNTIME_CONFIG))
        os.chmod(str(RUNTIME_CONFIG), 0o640)
        try:
            os.chown(str(RUNTIME_CONFIG), 0, 0)
        except OSError:
            pass
    log("restored site configuration from " + str(source_dir))


def verify_installed(target):
    completed = run(
        ["dpkg-query", "-W", "-f=${Package}\n${Version}\n${Architecture}\n", "neubox"],
        capture=True,
    )
    fields = [line.strip() for line in completed.stdout.splitlines() if line.strip()]
    if len(fields) < 3 or fields[0] != "neubox":
        raise MigrationError("installed package is not neubox: %r" % completed.stdout)
    if fields[1] != target["version"]:
        raise MigrationError(
            "installed version %s, expected %s" % (fields[1], target["version"])
        )
    if fields[2] != "amd64":
        raise MigrationError("installed architecture %s, expected amd64" % fields[2])
    log("verified installed: neubox %s amd64" % fields[1])


def docker_live_runtime():
    completed = run(
        ["docker", "info", "--format", "{{.DefaultRuntime}}"],
        capture=True, check=False,
    )
    if completed.returncode != 0 or completed.stdout.strip() != RUNTIME_NAME:
        return False
    completed = run(
        ["docker", "info", "--format", "{{json .Runtimes}}"],
        capture=True, check=False,
    )
    if completed.returncode != 0:
        return False
    try:
        return json.loads(completed.stdout)[RUNTIME_NAME]["path"] == RUNTIME_PATH
    except (KeyError, TypeError, ValueError):
        return False


def reload_docker():
    run(["systemctl", "reload", "docker"])
    deadline = time.monotonic() + 60
    while not docker_live_runtime():
        if time.monotonic() >= deadline:
            raise MigrationError(
                "Docker did not load neu-box-runtime after reload; "
                "Docker was NOT restarted"
            )
        time.sleep(1)
    log("Docker reloaded (SIGHUP); containers were not restarted")


def setup_new(args):
    completed = run(
        [str(NEW_NEUBOX), "node", "setup", "--timeout", str(args.timeout)],
        check=False,
    )
    if completed.returncode == 0:
        log("new setup completed and resumed the Worker")
        return
    if completed.returncode != 2:
        raise MigrationError(
            "new setup failed (exit %d); Worker remains paused"
            % completed.returncode
        )
    log("new setup wrote Docker config but needs a reload; reloading Docker")
    reload_docker()
    run([str(NEW_NEUBOX), "node", "resume"])
    log("new Worker resumed after Docker reload")


def post_status(port, expected_devices, allow_busy, preserve_host_jobs, gpu_jobs):
    status = http_json("http://127.0.0.1:%d/status" % port)
    maintenance = status.get("maintenance")
    if not isinstance(maintenance, dict):
        raise MigrationError("new Worker did not expose maintenance status")
    if maintenance.get("paused"):
        raise MigrationError("new Worker is still paused")
    for key in ("running_tasks", "running_acquires", "dispatching"):
        if maintenance.get(key) not in (0, None):
            raise MigrationError("new Worker not idle: %s=%r" % (key, maintenance[key]))
    if status.get("active_sandboxes") not in (0, None):
        raise MigrationError("new Worker still has active sandboxes")
    require_device_baseline(
        status.get("total_devices"), status.get("idle_devices"),
        expected_devices, allow_busy,
    )
    if preserve_host_jobs:
        verify_preserved_host_gpu_jobs(gpu_jobs)
    else:
        check_gpu_safety(expected_devices, allow_busy, False)
    log("new Worker status: devices total=%d idle=%d, no active sandboxes"
        % (status.get("total_devices"), status.get("idle_devices")))


def compare_docker(before, after):
    if before["docker_pid"] != after["docker_pid"]:
        raise MigrationError(
            "Docker PID changed: %s -> %s (reload must not restart Docker)"
            % (before["docker_pid"], after["docker_pid"])
        )
    if before["containers"] != after["containers"]:
        raise MigrationError(
            "business containers changed across migration; before=%s after=%s"
            % (json.dumps(before["containers"], ensure_ascii=False),
               json.dumps(after["containers"], ensure_ascii=False))
        )
    log("Docker PID %s unchanged; %d containers unchanged (ID/PID/StartedAt/RestartCount)"
        % (before["docker_pid"], len(before["containers"])))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--deb", required=True, type=Path)
    parser.add_argument("--apply", action="store_true",
                        help="actually mutate the host (root only)")
    parser.add_argument("--backup-dir", type=Path, default=None,
                        help="backup directory (default /var/backups/neu-box/...)")
    parser.add_argument("--expected-devices", type=int, default=4)
    parser.add_argument(
        "--preserve-host-gpu-jobs", action="store_true",
        help=(
            "requires --allow-busy-devices. Replace the <=200 MiB/no-compute "
            "constraint with proof that every GPU compute PID is an independent "
            "host process: same mnt ns as PID 1, cgroup without old/new Worker "
            "unit or sandbox prefix, readable live starttime. Snapshots are "
            "written to backup/gpu-jobs.json and verified after migration; no "
            "PID is signalled or moved"
        ),
    )
    parser.add_argument(
        "--allow-busy-devices", action="store_true",
        help=(
            "relax only the idle-device count: total must still be the expected "
            "count and at least one device must be idle. Also require every GPU "
            "memory.used <= 200 MiB and no nvidia-smi compute processes; the "
            "existing business containers must have no GPU request/privileged "
            "NVIDIA mount. Task/acquire/sandbox/cgroup checks are unchanged"
        ),
    )
    parser.add_argument("--expected-containers", type=int, default=5)
    parser.add_argument("--timeout", type=int, default=120)
    parser.add_argument("--skip-old-deployment-copy", action="store_true",
                        help="record the old deployment but do not copy its tree")
    args = parser.parse_args(argv)
    args.deb = args.deb.expanduser().resolve()

    if args.apply and os.geteuid() != 0:
        parser.error("--apply must run as root")
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    if args.preserve_host_gpu_jobs and not args.allow_busy_devices:
        parser.error("--preserve-host-gpu-jobs requires --allow-busy-devices")

    try:
        check_host(args.expected_devices)
        target = check_package(args.deb)
        if installed_package():
            raise MigrationError(
                "neubox is already installed; this script only migrates the old "
                "/opt deployment. Use `neubox node update` or apt for a normal upgrade."
            )
        check_new_unit_not_active()
        paths = old_paths()
        config = read_env_file(CONFIG)
        database = Path(config.get("NEU_BOX_DB_PATH") or DB_DEFAULT)
        port = int(config.get("NEU_BOX_PORT") or 59075)
        log("old deployment: %s -> %s" % (OLD_ROOT, paths["resolved"]))
        log("old unit: %s (active=%s enabled=%s)"
            % (paths["unit"], paths["active"], paths["enabled"]))
        status, gpu_jobs = check_idle(
            port, database, args.expected_devices, args.allow_busy_devices,
            args.preserve_host_gpu_jobs,
        )
        docker = docker_snapshot(args.expected_containers)
        if args.allow_busy_devices:
            check_business_containers_do_not_request_gpus(
                docker["containers"].keys(),
            )
        log("Docker: pid=%s containers=%d"
            % (docker["docker_pid"], len(docker["containers"])))

        if not args.apply:
            log("")
            log("DRY-RUN passed. No state was changed.")
            log("Re-run with sudo and --apply to perform the migration.")
            return 0

        backup = backup_state(args, paths, status, docker, gpu_jobs)
        try:
            stop_old(paths)
            cleanup_old(paths)
            move_old_root()
        except Exception:
            restore_old_service(paths)
            raise
        global APT_STARTED
        APT_STARTED = True
        try:
            # Once apt/dpkg runs it may migrate the database schema.  From this
            # point on the old 3-schema Worker must NEVER be started again, even
            # if install or setup fails.
            install_deb(args.deb)
            restore_config(backup)
            verify_installed(target)
        except Exception:
            log("")
            log("Migration stopped before the new setup completed.")
            log("Backup: " + str(backup))
            log("apt/dpkg was attempted, so the old Worker will NOT be "
                "restarted (schema may already have advanced). Keep the "
                "Worker paused and inspect the backup/diagnostics.")
            raise
        setup_new(args)
        after = docker_snapshot(args.expected_containers)
        compare_docker(docker, after)
        post_status(
            port, args.expected_devices, args.allow_busy_devices,
            args.preserve_host_gpu_jobs, gpu_jobs,
        )
        log("")
        log("MIGRATION COMPLETE")
        log("Backup: " + str(backup))
        log("GPU functional checks (external open denial/release, hook registration, "
            "CUDA smoke test) are still a separate maintenance-window step.")
        return 0
    except MigrationError as exc:
        if APT_STARTED:
            print(
                "migration failed after apt/dpkg was attempted; the old Worker "
                "will NOT be restarted automatically. Keep it paused and inspect "
                "the backup/diagnostics.",
                file=sys.stderr,
            )
        print("migration failed: " + str(exc), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
