"""Black-box tests for the Rust binaries, with no hardware or privileges.

Use a unique database with a persisted maintenance marker. The sandbox helper
is a recording stub. Execution tests run printf or sleep as the current
non-root account and use no managed devices.
"""

import http.client
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import time

import pytest

ROOT = Path(__file__).resolve().parents[2]
DAEMON = Path(os.environ.get("NEU_BOX_TEST_DAEMON", ROOT / "target/debug/neuboxd"))
CLI = Path(os.environ.get("NEU_BOX_TEST_CLI", ROOT / "target/debug/neubox"))


def request(port, method, path, body=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    if body is not None and not isinstance(body, bytes):
        body = json.dumps(body).encode()
    try:
        conn.request(method, path, body=body, headers={"Content-Type": "application/json"})
        response = conn.getresponse()
        data = response.read()
        return response.status, json.loads(data)
    finally:
        conn.close()


@pytest.fixture
def node(tmp_path):
    assert DAEMON.is_file() and CLI.is_file(), "run cargo build --workspace --bins first"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    (tmp_path / "cgroups").mkdir()
    (tmp_path / "sandbox-state").mkdir()
    db = tmp_path / "test.db"
    sandbox = tmp_path / "neu-box-sandbox"
    sandbox.write_text(
        '#!/bin/sh\ncase " $* " in *" list "*) exit 0;; esac\n'
        'if [ -e "$HOME/allow-cpu" ]; then\n'
        '    case " $* " in *" create sbx_"*|*" join sbx_"*|*" destroy sbx_"*)\n'
        '        echo "$*" >>"$HOME/operations"; exit 0;; esac\nfi\n'
        'echo "$*" >>"$HOME/unexpected-sandbox"\nexit 90\n'
    )
    sandbox.chmod(0o700)
    config = tmp_path / "worker.env"
    config.write_text(
        f"NEU_BOX_DB_PATH={db}\nNEU_BOX_TASK_LOG_DIR={tmp_path}/logs\n"
        f"NEU_BOX_PORT={port}\nNEU_BOX_LISTEN=127.0.0.1\n"
        f"NEU_BOX_SANDBOX_EXECUTABLE={sandbox}\nNEU_BOX_DEVICE_FILTER=^$\n"
        "NEU_BOX_PROTECTED_DEVICES=\nNEU_BOX_HTTP_THREADS=3\n"
        f"NEU_BOX_DEVICE_INFO_SCRIPT={tmp_path}/no-vendor-tool\n"
    )
    # Recovery scans Docker for orphaned labels. Point it at an isolated
    # nonexistent socket so it cannot see or touch the host's containers.
    env = {
        "DOCKER_HOST": f"unix://{tmp_path}/no-docker.sock",
        "HOME": str(tmp_path),
        "PATH": str(tmp_path),
        "NEU_BOX_CONFIG": str(config),
        "NEU_BOX_DB_PATH": str(db),
        "NEU_BOX_URL": f"http://127.0.0.1:{port}",
    }
    base = [str(DAEMON), "--config", str(config)]
    run = dict(env=env, cwd=tmp_path, text=True, capture_output=True, timeout=10)
    # The server cannot create or silently migrate a database on startup.
    serve = [*base, "--test-root", str(tmp_path), "serve"]
    missing = subprocess.run(serve, **run)
    assert missing.returncode != 0
    subprocess.run([*base, "__node_maintenance__", "db", "migrate"], check=True, **run)
    assert db.is_file()
    Path(f"{db}.paused").touch()
    daemon = subprocess.Popen(
        serve, cwd=tmp_path, env=env,
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
    )
    try:
        for _ in range(100):
            if daemon.poll() is not None:
                pytest.fail(daemon.stderr.read())
            try:
                if request(port, "GET", "/healthz")[0] == 200:
                    break
            except OSError:
                time.sleep(0.05)
        else:
            pytest.fail("isolated worker failed to start")
        yield port, run
    finally:
        if daemon.poll() is None:
            daemon.terminate()
            daemon.wait(timeout=10)
        daemon.stderr.close()
        assert not (tmp_path / "unexpected-sandbox").exists()


def wait_for_drain(port):
    # A pause request closes admission immediately. The scheduler may still
    # be completing a dispatch iteration or cleaning up a finished task.
    for _ in range(80):
        status = request(port, "GET", "/maintenance")[1]["maintenance"]
        if status["quiet"]:
            assert status["paused"] and status["running_total"] == 0
            assert not status["maintenance_errors"]
            assert not status["sandbox_lifecycle"]["residuals"]
            return
        time.sleep(0.05)
    pytest.fail(f"worker drain did not finish: {status!r}")


def test_health_tracks_live_schema_and_serve_rejects_pending_history(node, tmp_path):
    port, run = node
    # Keep all columns and change only the migration ledger of this test DB.
    # Neither a static schema constant nor a column check catches this case.
    db = tmp_path / "test.db"
    with sqlite3.connect(db) as conn:
        assert conn.execute("DELETE FROM schema_migrations WHERE version = 9").rowcount == 1
    conn.close()
    status, health = request(port, "GET", "/healthz")
    assert status == 503
    assert health["schema_version"] == 8
    start = subprocess.run(
        [str(DAEMON), "--test-root", str(tmp_path), "serve"], **run,
    )
    assert start.returncode != 0
    assert "state=pending" in start.stderr


def test_maintenance_and_validation(node, tmp_path):
    port, run = node
    status, health = request(port, "GET", "/healthz")
    assert status == 200
    assert health["role"] == "worker"
    assert (health["api_version"], health["schema_version"]) == (2, 9)
    status, worker = request(port, "GET", "/status")
    assert status == 200 and worker["maintenance"]["paused"] is True
    assert worker["total_devices"] == 0
    cli = subprocess.run([str(CLI), "--json", "check"], **run)
    assert cli.returncode == 0, cli.stderr
    assert json.loads(cli.stdout)["compatible"] is True
    assert request(port, "GET", "/devices?refresh=yes")[0] == 200
    assert request(port, "GET", "/tasks/%2e%2e/log")[0] == 400
    assert request(port, "POST", "/tasks", b"{")[0] == 400
    for endpoint in ("/sandbox/acquire", "/sandbox/join"):
        assert request(port, "POST", endpoint, b"{")[0] == 410
    task = {"command": "true", "device_num": 0, "user_id": "nobody"}
    assert request(port, "POST", "/tasks", {**task, "user_id": "root"})[0] == 403
    assert request(port, "POST", "/tasks", task)[0] == 503
    status, result = request(port, "POST", "/maintenance/resume")
    assert status == 200 and result["maintenance"]["paused"] is False
    assert request(port, "POST", "/tasks", {**task, "device_num": 1})[0] == 400
    assert request(port, "POST", "/tasks", {**task, "command_argv": ["true"]})[0] == 400
    status, result = request(port, "POST", "/maintenance/pause")
    assert status == 200 and result["maintenance"]["pause_in_progress"] is True
    assert request(port, "POST", "/maintenance/resume")[0] == 409
    wait_for_drain(port)
    orphan = tmp_path / "cgroups/sandbox_sbx_test_orphan.slice"
    orphan.mkdir()
    status = request(port, "GET", "/maintenance")[1]["maintenance"]
    assert status["quiet"] is False
    assert status["sandbox_lifecycle"]["residuals"] == ["sbx_test_orphan.slice"]
    orphan.rmdir()
    wait_for_drain(port)


@pytest.mark.skipif(os.geteuid() == 0, reason="the worker must reject UID 0 tasks")
@pytest.mark.parametrize("deadline", [False, True], ids=["printf", "hard-timeout"])
def test_client_cpu_submit_execution_and_release(node, tmp_path, deadline):
    port, run = node
    (tmp_path / "allow-cpu").touch()
    assert request(port, "POST", "/maintenance/resume")[0] == 200
    command = (
        ["/usr/bin/sleep", "8"]
        if deadline else ["/usr/bin/printf", "%s", "NEUBOX fixture"]
    )
    submit = subprocess.run(
        [str(CLI), "--json", "submit", "--device-num", "0", "--timeout",
         "1s" if deadline else "10s", "--", *command],
        **run,
    )
    assert submit.returncode == 0, submit.stderr
    task_id = json.loads(submit.stdout)["task_id"]
    for _ in range(200):
        code, task = request(port, "GET", f"/tasks/{task_id}")
        assert code == 200
        if task["status"] in {"failed", "completed", "cancelled"}:
            break
        time.sleep(0.05)
    if deadline:
        assert task["status"] == "failed"
        assert task["result"]["returncode"] == 124
        assert task["result"]["timed_out"] is True
        assert task["result"]["error"] == "execution_timeout"
    else:
        assert task["status"] == "completed", (task["status"], task.get("error"))
        assert "NEUBOX fixture" in request(port, "GET", f"/tasks/{task_id}/log")[1]["data"]
    assert request(port, "POST", "/maintenance/pause")[0] == 200
    wait_for_drain(port)
    ops = (tmp_path / "operations").read_text()
    assert ops.index("create sbx_") < ops.index("join sbx_") < ops.index("destroy sbx_")
