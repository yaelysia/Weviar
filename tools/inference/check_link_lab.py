"""Synthetic channel.Remote worker and local ordered-link comparisons."""
import json
import subprocess
import sys
from contextlib import closing
from pathlib import Path
from time import perf_counter, sleep

from channel import Remote, deadline, serve_frames
from link_lab import Link


class Echo:
    pair, width, context, batch, pos = bytes(16), 576, 1024, 64, 0

    def suffix(self, pos, data, keep):
        self.pos = pos + len(data) // ROW
        return data[-keep*ROW:] if keep else b""


ROW = Echo.width * 4


def connect(bufsize=-1, **limits):
    def launch():
        proc = subprocess.Popen([sys.executable, "-B", "-u", str(Path(__file__).resolve()), "echo"],
                                stdin=-1, stdout=-1, bufsize=bufsize)
        return Link(proc, **limits)
    remote = Remote(Echo(), launch, timeout=5)
    remote.connect()
    return remote


def batch(remote, count, *, serial=False, queued=0):
    # A queued candidate already handed to this byte stream cannot be
    # overtaken by the next mandatory row, even when it no longer matters.
    stats = dict(calls=0, worker_us=0, sent_bytes=0, received_bytes=0)
    pending, result = [], []
    start = perf_counter()
    if queued:
        pending.append(remote.send(0, b"x" * (ROW * queued), 0, stats))
    for i in range(count):
        token = remote.send(i, bytes([i]) * ROW, 1, stats)
        if serial:
            result.append(remote.receive(token, stats, raw=True))
        else:
            pending.append(token)
    for token in pending:
        result.append(remote.receive(token, stats, raw=True))
    elapsed = (perf_counter() - start)*1000
    assert result == ([b""] if queued else []) + [bytes([i])*ROW for i in range(count)]
    return round(elapsed, 2)


def check():
    with closing(connect(rtt_ms=80)) as remote, deadline(remote.proc, 5):
        serial = batch(remote, 4, serial=True)
        concurrent = batch(remote, 4)
        assert serial >= 320 and 80 <= concurrent < serial * .75
        print(json.dumps(dict(serial_ms=serial, pipelined_ms=concurrent)))

    with closing(connect(rtt_ms=80, up_kib_s=64, down_kib_s=128,
                         buffer_bytes=4096)) as remote, deadline(remote.proc, 5):
        delays = [batch(remote, 1, queued=q) for q in (0, 1, 8)]
        stats = remote.proc.stats()
        assert delays[0] >= 80 + 1000 * ROW * (1/65536 + 1/131072)
        assert delays[-1] >= delays[0] + 180
        assert stats["up"]["peak_bytes"] == 4096 and stats["up"]["backpressure_ms"] > 0
        print(json.dumps(dict(queued_rows=[0, 1, 8], response_ms=delays, link=stats)))

    # Even when the return path is paused, B should receive and finish
    # the request. Half-closing input still drains the delayed reply.
    with closing(connect(bufsize=0)) as remote, deadline(remote.proc, 5):
        p = remote.proc
        start = perf_counter()
        p.blackout(250, "down")
        stats = dict(calls=0, worker_us=0, sent_bytes=0, received_bytes=0)
        step = remote.send(0, b"z"*ROW, 1, stats)
        p.stdin.close()
        while not p.stats()["down"]["queued_bytes"] and perf_counter() < start + .2:
            sleep(.001)
        assert p.stats()["up"]["bytes"] == stats["sent_bytes"]
        assert p.stats()["down"]["queued_bytes"] > 0
        assert remote.receive(step, stats, raw=True) == b"z"*ROW
        assert perf_counter()-start >= .25 and p.stdout.read(1) == b""
        assert p.wait(timeout=2) == 0

    # Aborting a full queue must wake the sender and the pending reader.
    with closing(connect(buffer_bytes=128)) as remote:
        p = remote.proc
        p.blackout(30000)
        with deadline(p, .15):
            try:
                p.stdin.write(bytes(ROW))
            except BrokenPipeError:
                pass
            else:
                raise AssertionError("send completed during blackout")
            assert p.stdout.read(1) == b""
            assert p.wait(timeout=2) != 0
    print("one-way blackout, half-close and interrupted backpressure passed")


if __name__ == "__main__":
    if sys.argv[1:] == ["echo"]:
        serve_frames(Echo(), sys.stdin.buffer, sys.stdout.buffer, raw=True)
    else:
        check()
