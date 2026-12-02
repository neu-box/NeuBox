"""Local node maintenance must never send its requests through a proxy."""

from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from threading import Thread
import urllib.error
import urllib.request

import pytest

from neu_box.maintenance.pause import request_worker


@contextmanager
def server(handler):
    instance = ThreadingHTTPServer(('127.0.0.1', 0), handler)
    thread = Thread(target=instance.serve_forever, daemon=True)
    thread.start()
    try:
        yield instance.server_port
    finally:
        instance.shutdown()
        instance.server_close()
        thread.join(timeout=3)


@pytest.mark.parametrize('method,path', [('GET', '/healthz'), ('POST', '/maintenance/pause')])
def test_loopback_maintenance_bypasses_environment_proxy(monkeypatch, method, path):
    worker_calls = []
    proxy_calls = []
    payload = {'status': 'ok', 'maintenance': {'paused': True}}

    class Worker(BaseHTTPRequestHandler):
        def respond(self):
            worker_calls.append((self.command, self.path))
            body = json.dumps(payload).encode()
            self.send_response(200)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        do_GET = do_POST = respond

        def log_message(self, *_args):
            pass

    class Gateway(BaseHTTPRequestHandler):
        def respond(self):
            proxy_calls.append(self.path)
            self.send_response(502)
            self.end_headers()

        do_GET = do_POST = respond

        def log_message(self, *_args):
            pass

    with server(Worker) as worker_port, server(Gateway) as proxy_port:
        proxy = f'http://127.0.0.1:{proxy_port}'
        for name in ('HTTP_PROXY', 'http_proxy', 'HTTPS_PROXY', 'https_proxy',
                     'ALL_PROXY', 'all_proxy'):
            monkeypatch.setenv(name, proxy)
        for name in ('NO_PROXY', 'no_proxy'):
            monkeypatch.setenv(name, '')
        monkeypatch.setattr(urllib.request, '_opener', None)

        # Prove that this environment routes ordinary urllib requests through
        # the 502 gateway, then exercise the real maintenance transport.
        url = f'http://127.0.0.1:{worker_port}{path}'
        with pytest.raises(urllib.error.HTTPError) as failure:
            urllib.request.build_opener().open(url, timeout=3)
        assert failure.value.code == 502

        assert request_worker(worker_port, path, method, timeout=3) == payload
        assert worker_calls == [(method, path)]
        assert len(proxy_calls) == 1
