"""Disposable loopback HTTP servers and reserved ports for external programs."""
import atexit
from contextlib import closing, contextmanager, ExitStack
from http.client import HTTPConnection
from http.server import ThreadingHTTPServer
from itertools import cycle, islice
import os
from pathlib import Path
import socket
import tempfile
import threading
from unittest.mock import patch


def console_home(root):
    """Keep console descriptors and native helpers in the same temporary profile."""
    return patch.dict(os.environ, {key: str(root) for key in ('HOME', 'USERPROFILE', 'LOCALAPPDATA')})


@contextmanager
def console_identity():
    import wevia_console
    with tempfile.TemporaryDirectory() as home, console_home(home):
        state = Path(home).resolve()/'state'
        state.mkdir()
        with closing(wevia_console.Identity(state)) as identity:
            yield state, identity


@contextmanager
def serving(server, poll_interval=.05):
    """Run an already configured listener until the end of the block."""
    thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': poll_interval}, daemon=True)
    thread.start()  # Never call shutdown if the thread failed to start.
    try:
        yield server
    finally:
        server.shutdown()
        thread.join()


def start_server(cleanup, server):
    """Keep the listener until cleanup, including failed assertions and setUp."""
    stack = ExitStack()
    cleanup(stack.close)
    stack.enter_context(server)
    return stack.enter_context(serving(server))


def loopback_request(port, method, path, body=None, headers=None, *, timeout=3):
    """One complete response. Stream and connection-reuse tests own their sockets."""
    with closing(HTTPConnection('127.0.0.1', port, timeout=timeout)) as connection:
        connection.request(method, path, body, headers or {})
        result = connection.getresponse()
        return result.status, result.read(), result.headers


@contextmanager
def source_node_port(node):
    """Serve the Python node API without the background discovery loop."""
    import workbench_node as wb
    with wb.NodeServer(('127.0.0.1', 0), wb.Handler) as server, ExitStack() as state:
        server.node = node
        server.trial_slot = None
        server.service_actions = lambda: None
        port = server.server_port
        state.enter_context(patch.object(wb, 'PORT', port))
        state.enter_context(patch.object(wb, 'ORIGIN', f'http://127.0.0.1:{port}'))
        with serving(server):
            yield port


@contextmanager
def http_server(handler, *, credential=None):
    with ThreadingHTTPServer(('127.0.0.1', 0), handler) as server:
        if credential is not None:
            server.console_credential = credential
        with serving(server):
            yield f'http://127.0.0.1:{server.server_port}'


def serve_http(test, handler):
    server = start_server(test.addCleanup, ThreadingHTTPServer(('127.0.0.1', 0), handler))
    return f'http://127.0.0.1:{server.server_port}'


# Systems hand out higher ports to outgoing connections and to port 0. Staying
# below them keeps the number free until the program binds it. Each process
# starts somewhere else in the range to skip fewer ports of the others.
_candidates = islice(cycle(range(20000, 32000)), os.getpid() % 120 * 100, None)
# A program may bind its port much later, or release it while it restarts. The
# same UDP port, held until this process ends, tells other test processes that
# the number is taken.
_leases = []
atexit.register(lambda: [lease.close() for lease in _leases])


def free_port():
    for port in _candidates:
        lease = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            lease.bind(('127.0.0.1', port))
            with socket.socket() as probe:
                probe.bind(('127.0.0.1', port))
        except OSError:
            lease.close()
            continue
        _leases.append(lease)
        return port
