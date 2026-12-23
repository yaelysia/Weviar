"""Loopback ports for fixtures that must name a port before a program listens."""
from itertools import cycle, islice
import os
import socket


# Systems hand out higher ports to outgoing connections and to port 0. Staying
# below them keeps the number free until the program binds it, even while other
# test modules run. Each process starts somewhere else in the range.
_candidates = islice(cycle(range(20000, 32000)), os.getpid() % 120 * 100, None)


def free_port():
    for port in _candidates:
        with socket.socket() as probe:
            try:
                probe.bind(('127.0.0.1', port))
            except OSError:
                continue
        return port
