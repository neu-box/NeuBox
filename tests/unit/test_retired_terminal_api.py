"""交互终端入口已移除：旧 POST 必须 fail-closed，不能产生任何副作用。"""

from flask import Flask
import pytest

from neu_box.api import sandboxes
from neu_box.runtime.sandbox import SbxManager
from neu_box.scheduling.queue import TaskQueue


@pytest.fixture
def client(monkeypatch):
    """真 sandbox 路由；所有会分配/落库的入口都换成"一碰就失败"。"""

    def explode(*_args, **_kwargs):
        raise AssertionError('retired terminal endpoint must not allocate or mutate')

    monkeypatch.setattr(SbxManager, 'get_instance', classmethod(explode))
    monkeypatch.setattr(TaskQueue, 'get_instance', classmethod(explode))
    app = Flask(__name__)
    app.register_blueprint(sandboxes.sandbox_bp, url_prefix='/sandbox')
    return app.test_client()


@pytest.mark.parametrize('path', ['/sandbox/acquire', '/sandbox/join'])
def test_removed_creation_routes_return_410_with_guidance(client, path):
    response = client.post(path, json={
        'username': 'yuxd', 'pid': 4242, 'sandbox_name': 'sbx_yuxd_1.slice',
        'device_num': 2, 'priority': 1,
    })
    assert response.status_code == 410
    body = response.get_json()
    assert body['code'] == 'interactive_terminal_removed'
    assert 'neubox submit' in body['error']


@pytest.mark.parametrize('path', ['/sandbox/acquire', '/sandbox/join'])
@pytest.mark.parametrize('payload,content_type', [
    (None, None),
    (b'{not json', 'application/json'),
    ({'pid': 'not-an-int'}, 'application/json'),
    ({'username': 'yuxd', 'pid': 0}, 'application/json'),
    ({'username': 'yuxd', 'pid': 4242}, 'application/json'),
])
def test_removed_creation_routes_reject_malformed_payloads_without_side_effects(
        client, path, payload, content_type):
    if payload is None:
        response = client.post(path)
    elif isinstance(payload, bytes):
        response = client.post(path, data=payload, content_type=content_type)
    else:
        response = client.post(path, json=payload)
    assert response.status_code == 410
    assert response.get_json()['code'] == 'interactive_terminal_removed'


def test_legacy_release_still_cleans_up_without_creating_anything(monkeypatch):
    """历史沙盒必须还能收尾；release 不经过已移除的创建入口。"""

    class Manager:
        def __init__(self):
            self.evacuated = []
            self.destroyed = []

        def evacuate_caller(self, sandbox_name, pid):
            self.evacuated.append((sandbox_name, pid))
            return True

        def destroy_sandbox(self, sandbox_name):
            self.destroyed.append(sandbox_name)
            return True

    manager = Manager()
    monkeypatch.setattr(SbxManager, 'get_instance', classmethod(lambda cls: manager))
    monkeypatch.setattr(TaskQueue, '_instance', None)

    app = Flask(__name__)
    app.register_blueprint(sandboxes.sandbox_bp, url_prefix='/sandbox')
    response = app.test_client().post('/sandbox/release', json={
        'sandbox_name': 'sbx_yuxd_1.slice', 'host_pid': 4242,
    })
    assert response.status_code == 200
    assert manager.evacuated == [('sbx_yuxd_1.slice', 4242)]
    assert manager.destroyed == ['sbx_yuxd_1.slice']
