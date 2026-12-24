"""Loopback ports for fixtures that must name a port before a program listens."""
import atexit
from itertools import cycle, islice
import os
import socket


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
