"""A Docker stop timeout must be an integer accepted by the Engine API."""

from types import SimpleNamespace

from neu_box.runtime import sandbox


def test_container_stop_uses_docker_accepted_timeout(monkeypatch):
    calls = []
    container = SimpleNamespace(stop=lambda *, timeout: calls.append(timeout))
    client = SimpleNamespace(
        containers=SimpleNamespace(get=lambda _reference: container),
        close=lambda: None,
    )
    monkeypatch.setattr(sandbox, "docker_client", lambda **_kwargs: client)
    monkeypatch.setattr(
        sandbox, "load_docker",
        lambda: SimpleNamespace(errors=SimpleNamespace(NotFound=KeyError)),
    )

    manager = sandbox.SbxManager.__new__(sandbox.SbxManager)
    assert manager._stop_container("container-id")
    assert calls == [10]
    assert isinstance(calls[0], int)


def test_hard_kill_registered_container_already_stopped_is_success(monkeypatch):
    class Container:
        attrs = {'State': {'Running': False}}
        killed = 0
        def reload(self):
            pass
        def kill(self, signal=None):
            self.killed += 1
            raise AssertionError('already stopped container must not be killed')

    container = Container()
    client = SimpleNamespace(
        containers=SimpleNamespace(get=lambda _ref: container),
        close=lambda: None,
    )
    monkeypatch.setattr(sandbox, 'docker_client', lambda **_kwargs: client)
    monkeypatch.setattr(
        sandbox, 'load_docker',
        lambda: SimpleNamespace(errors=SimpleNamespace(NotFound=KeyError)),
    )
    manager = sandbox.SbxManager.__new__(sandbox.SbxManager)
    manager.containers_of = lambda _name, alive_only=True: [
        {'container_id': 'cid'}]
    assert manager._hard_kill_registered_containers('sbx_x.slice') is True
    assert container.killed == 0


def test_hard_kill_registered_container_409_after_stop_is_success(monkeypatch):
    class Container:
        def __init__(self):
            self.attrs = {'State': {'Running': True}}
        def reload(self):
            pass
        def kill(self, signal=None):
            self.attrs = {'State': {'Running': False}}
            raise RuntimeError('409 Conflict: container is not running')

    container = Container()
    client = SimpleNamespace(
        containers=SimpleNamespace(get=lambda _ref: container),
        close=lambda: None,
    )
    monkeypatch.setattr(sandbox, 'docker_client', lambda **_kwargs: client)
    monkeypatch.setattr(
        sandbox, 'load_docker',
        lambda: SimpleNamespace(errors=SimpleNamespace(NotFound=KeyError)),
    )
    manager = sandbox.SbxManager.__new__(sandbox.SbxManager)
    manager.containers_of = lambda _name, alive_only=True: [
        {'container_id': 'cid'}]
    assert manager._hard_kill_registered_containers('sbx_x.slice') is True


def test_hard_kill_registered_container_still_running_is_failure(monkeypatch):
    class Container:
        attrs = {'State': {'Running': True}}
        def reload(self):
            pass
        def kill(self, signal=None):
            pass

    container = Container()
    client = SimpleNamespace(
        containers=SimpleNamespace(get=lambda _ref: container),
        close=lambda: None,
    )
    monkeypatch.setattr(sandbox, 'docker_client', lambda **_kwargs: client)
    monkeypatch.setattr(
        sandbox, 'load_docker',
        lambda: SimpleNamespace(errors=SimpleNamespace(NotFound=KeyError)),
    )
    manager = sandbox.SbxManager.__new__(sandbox.SbxManager)
    manager.containers_of = lambda _name, alive_only=True: [
        {'container_id': 'cid'}]
    assert manager._hard_kill_registered_containers('sbx_x.slice') is False
