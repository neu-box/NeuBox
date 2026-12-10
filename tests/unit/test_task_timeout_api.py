"""Optional per-task timeout on the HTTP submit path."""

from __future__ import annotations

import os
import pwd

import pytest
from flask import Flask

from neu_box.api import tasks as task_api
from neu_box.execution.timeout import MAX_TASK_TIMEOUT_SECONDS


def _current_user() -> str:
    return pwd.getpwuid(os.getuid()).pw_name


class _Queue:
    def __init__(self):
        self.calls = []

    def submit(self, *args, **kwargs):
        self.calls.append((args, kwargs))
        return 'task-timeout'

    def position(self, _task_id):
        return 1

    def priority_rank(self, _task_id):
        return {'priority': 0, 'rank': 1}


class _Db:
    def get_task(self, _task_id):
        return {'priority': 0, 'timeout_seconds': 90.0,
                'effective_timeout_seconds': 90.0}


@pytest.fixture()
def application(monkeypatch):
    queue = _Queue()
    monkeypatch.setattr(task_api.TaskQueue, 'get_instance', lambda: queue)
    monkeypatch.setattr(task_api.Database, 'get_instance', lambda: _Db())
    monkeypatch.setattr(task_api.SbxManager, 'get_instance', lambda: object())
    monkeypatch.setattr(task_api.devices, 'discover_nodes', lambda: [])
    app = Flask(__name__)
    app.register_blueprint(task_api.command_bp, url_prefix='/tasks')
    return app, queue


def _body(**extra):
    body = {'user_id': _current_user(), 'command': 'echo hi'}
    body.update(extra)
    return body


def test_omitted_or_null_timeout_keeps_no_task_level_limit(application):
    app, queue = application
    client = app.test_client()

    for payload in (_body(), _body(timeout=None)):
        response = client.post('/tasks', json=payload)
        assert response.status_code == 202, response.get_json()
        assert queue.calls[-1][1]['timeout_seconds'] is None
        assert response.get_json()['timeout_seconds'] is None


def test_positive_timeout_is_forwarded_as_seconds(application):
    app, queue = application
    response = app.test_client().post('/tasks', json=_body(timeout=90))
    assert response.status_code == 202, response.get_json()
    assert queue.calls[-1][1]['timeout_seconds'] == 90.0
    assert response.get_json()['timeout_seconds'] == 90.0

    response = app.test_client().post('/tasks', json=_body(timeout=1.5))
    assert response.status_code == 202, response.get_json()
    assert queue.calls[-1][1]['timeout_seconds'] == 1.5


@pytest.mark.parametrize(
    'payload_text',
    [
        '{"user_id": "%s", "command": "echo hi", "timeout": true}',
        '{"user_id": "%s", "command": "echo hi", "timeout": 0}',
        '{"user_id": "%s", "command": "echo hi", "timeout": -1}',
        '{"user_id": "%s", "command": "echo hi", "timeout": "30"}',
        '{"user_id": "%s", "command": "echo hi", "timeout": NaN}',
        '{"user_id": "%s", "command": "echo hi", "timeout": Infinity}',
        '{"user_id": "%s", "command": "echo hi", "timeout": 1e309}',
    ],
)
def test_invalid_timeout_is_rejected(application, payload_text):
    app, queue = application
    raw = payload_text % _current_user()
    response = app.test_client().post(
        '/tasks', data=raw, content_type='application/json',
    )
    assert response.status_code == 400, response.get_json()
    assert 'timeout' in response.get_json()['error']
    assert queue.calls == []


def test_timeout_above_supported_bound_is_rejected(application):
    app, queue = application
    payload = _body(timeout=MAX_TASK_TIMEOUT_SECONDS + 1)
    response = app.test_client().post('/tasks', json=payload)
    assert response.status_code == 400
    assert 'timeout' in response.get_json()['error']
    assert queue.calls == []
