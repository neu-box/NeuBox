"""Ordinary command tasks must never execute as host UID 0."""

from __future__ import annotations

from types import SimpleNamespace
import threading

import pytest
from flask import Flask

from neu_box.api import tasks as task_api
from neu_box.runtime.sandbox import SbxManager
from neu_box.scheduling.queue import TaskQueue
from neu_box.task_identity import RootTaskUserError


class _Queue:
    def __init__(self):
        self.calls = []

    def submit(self, *args, **kwargs):
        self.calls.append((args, kwargs))
        return 'task-1'

    def position(self, _task_id):
        return 1

    def priority_rank(self, _task_id):
        return {'priority': 0, 'rank': 1}


class _Db:
    def get_task(self, _task_id):
        return {'priority': 0}


class _Sbx:
    def allocations_paused(self):
        return False


@pytest.fixture()
def application(monkeypatch):
    queue = _Queue()
    monkeypatch.setattr(task_api.TaskQueue, 'get_instance', lambda: queue)
    monkeypatch.setattr(task_api.Database, 'get_instance', lambda: _Db())
    monkeypatch.setattr(task_api.SbxManager, 'get_instance', lambda: _Sbx())
    monkeypatch.setattr(task_api.devices, 'discover_nodes', lambda: [])
    app = Flask(__name__)
    app.register_blueprint(task_api.command_bp, url_prefix='/tasks')
    return app, queue


def _fake_account(uid):
    def lookup(_name):
        return SimpleNamespace(pw_uid=uid)
    return lookup


def test_api_rejects_uid_zero_and_aliases_before_queueing(monkeypatch, application):
    app, queue = application
    monkeypatch.setattr(
        'neu_box.task_identity.pwd.getpwnam', _fake_account(0),
    )
    for user_id in ('root', 'root-like-alias'):
        response = app.test_client().post('/tasks', json={
            'user_id': user_id, 'command': 'true',
        })
        assert response.status_code == 403, response.get_json()
        assert 'UID 0' in response.get_json()['error']
    assert queue.calls == []


def test_api_allows_nonzero_uid_with_rootish_name(monkeypatch, application):
    app, queue = application
    monkeypatch.setattr(
        'neu_box.task_identity.pwd.getpwnam', _fake_account(1000),
    )
    response = app.test_client().post('/tasks', json={
        'user_id': 'rootish-but-unprivileged', 'command': 'true',
    })
    assert response.status_code == 202, response.get_json()
    assert queue.calls[-1][0][0] == 'rootish-but-unprivileged'


def test_api_unknown_user_keeps_existing_400(monkeypatch, application):
    app, queue = application

    def missing(_name):
        raise KeyError(_name)

    monkeypatch.setattr('neu_box.task_identity.pwd.getpwnam', missing)
    response = app.test_client().post('/tasks', json={
        'user_id': 'missing-user', 'command': 'true',
    })
    assert response.status_code == 400
    assert '不存在' in response.get_json()['error']
    assert queue.calls == []


class _QueueDb:
    def __init__(self):
        self.inserted = []
        self.recovered = []

    def insert_task(self, *args, **kwargs):
        self.inserted.append((args, kwargs))

    def get_queue_tasks(self):
        return list(self.recovered)

    def update_task_result(self, task_id, status, *args, **kwargs):
        self.inserted.append(('__result__', task_id, status, kwargs))

    def update_task_timeout_metadata(self, *args, **kwargs):
        self.inserted.append(('__timeout__', args, kwargs))


def _bare_queue(db):
    queue = TaskQueue.__new__(TaskQueue)
    queue._lock = threading.RLock()
    queue._round_lock = threading.Lock()
    queue._queues = {1: {}, 0: {}}
    queue._sequence = 0
    queue._db = db
    queue._node_command_timeout = None
    queue._maintenance_errors = {}
    queue._wake_scheduler = lambda: None
    return queue


def test_direct_queue_submit_rejects_root_alias(monkeypatch):
    monkeypatch.setattr(
        'neu_box.task_identity.pwd.getpwnam', _fake_account(0),
    )
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: _Sbx()))
    db = _QueueDb()
    queue = _bare_queue(db)

    with pytest.raises(RootTaskUserError):
        queue.submit('root-alias', 'true')
    assert db.inserted == []


def test_direct_queue_submit_allows_nonzero_uid(monkeypatch):
    monkeypatch.setattr(
        'neu_box.task_identity.pwd.getpwnam', _fake_account(1000),
    )
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: _Sbx()))
    db = _QueueDb()
    queue = _bare_queue(db)

    task_id = queue.submit('rootish-but-unprivileged', 'true')
    assert task_id
    assert db.inserted[0][0][1] == 'rootish-but-unprivileged'
    assert queue._lookup('task', task_id) is not None


def test_recovery_terminal_fails_legacy_queued_root(monkeypatch):
    monkeypatch.setattr(
        'neu_box.task_identity.pwd.getpwnam', _fake_account(0),
    )
    db = _QueueDb()
    db.recovered = [{
        'task_id': 'legacy-root', 'user_id': 'root-alias',
        'status': 'queued', 'priority': 0, 'created_at': 1.0,
        'target_spec': {'type': 'host'}, 'timeout_metadata_version': 1,
    }]
    queue = _bare_queue(db)

    queue._recover_orphaned()

    assert queue._lookup('task', 'legacy-root') is None
    assert any(
        entry[0] == '__result__' and entry[1] == 'legacy-root'
        and entry[2] == 'failed' for entry in db.inserted
    )
    assert not any(entry[0] == '__timeout__' for entry in db.inserted)


def test_recovery_keeps_nonroot_queued_task_runnable(monkeypatch):
    monkeypatch.setattr(
        'neu_box.task_identity.pwd.getpwnam', _fake_account(1000),
    )
    db = _QueueDb()
    db.recovered = [{
        'task_id': 'normal-queued', 'user_id': 'normal-user',
        'status': 'queued', 'priority': 0, 'created_at': 1.0,
        'target_spec': {'type': 'host'}, 'timeout_metadata_version': 1,
    }]
    queue = _bare_queue(db)

    queue._recover_orphaned()

    assert queue._lookup('task', 'normal-queued') is not None
    assert not any(entry[0] == '__result__' for entry in db.inserted)
