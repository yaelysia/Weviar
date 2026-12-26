"""Disposable loopback HTTP servers and reserved ports for external programs."""
import atexit
from contextlib import contextmanager, ExitStack
from http.server import ThreadingHTTPServer
from itertools import cycle, islice
import os
import socket
import threading


@contextmanager
def http_server(handler, *, credential=None):
    with ThreadingHTTPServer(('127.0.0.1', 0), handler) as server:
        if credential is not None:
            server.console_credential = credential
        thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': .05}, daemon=True)
        thread.start()  # Never call shutdown if the thread failed to start.
        try:
            yield f'http://127.0.0.1:{server.server_port}'
        finally:
            server.shutdown()
            thread.join()


def serve_http(test, handler):
    """Keep a fixture alive across setUp and the test, including failed assertions."""
    servers = ExitStack()
    test.addCleanup(servers.close)
    return servers.enter_context(http_server(handler))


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
