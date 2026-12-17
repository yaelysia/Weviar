"""One ordered stream per worker. The caller supplies authenticated transport.

Frames are fixed-size headers followed by bounded little-endian fp32 rows.
Never deserialize Python objects or accept a file name from the connection.
"""
import contextlib
import struct
import subprocess
import sys
import threading
import time

HELLO = struct.Struct("!4s16sII")
FRAME = struct.Struct("!4sIIII")
CHUNK = 512


def exact(reader, n):
    block = bytearray()
    while len(block) < n:
        data = reader.read(n - len(block))
        if not data:
            raise EOFError("inference worker stream closed")
        block.extend(data)
    return block


def bytes_of(x):
    return x.contiguous().numpy().astype("<f4", copy=False).tobytes()


def read_rows(reader, n, width):
    import torch
    if sys.byteorder != "little":
        raise RuntimeError("little-endian host required")
    return torch.frombuffer(exact(reader, n * width * 4), dtype=torch.float32).view(1, n, width)


def serve(stage, reader, writer, control=None):
    import torch
    with torch.inference_mode():
        serve_frames(stage, reader, writer, control=control)


def serve_frames(stage, reader, writer, *, raw=False, control=None):
    writer.write(HELLO.pack(b"WVI1", stage.pair, stage.width, stage.context))
    writer.flush()
    seq = 0
    floor = 0
    while True:
        first = reader.read(1)
        if not first:
            return
        lead = first + exact(reader, 3)
        if control and lead != b"STEP":
            if not control(lead, reader, writer):
                return
            # Only the authenticated interactive client can start a new
            # prompt. Within a prompt the rollback floor remains monotonic.
            if lead == b"ASK1":
                floor = 0
            continue
        tag, number, pos, rows, keep = FRAME.unpack(lead + exact(reader, FRAME.size - 4))
        if (tag != b"STEP" or number != seq or not 0 < rows <= (stage.batch if raw else CHUNK)
                or keep > rows or pos + rows > stage.context
                or (pos and not floor <= pos <= (stage.pos if raw else stage.cache.get_seq_length()))):
            raise ValueError("invalid or out-of-order inference request")
        hidden = (bytes(exact(reader, rows * stage.width * 4)) if raw
                  else read_rows(reader, rows, stage.width))
        start = time.perf_counter_ns()
        if raw:
            body = stage.suffix(pos, hidden, keep)
        else:
            if pos == 0:
                stage.reset()
            answer = stage.forward(pos, hidden=hidden)
            body = bytes_of(answer[:, -keep:]) if keep else b""
        # The next request's position commits the accepted prefix. Only
        # the speculative tail can be rolled back, never a prefill chunk.
        floor = pos + rows - max(0, keep - 1)
        micros = (time.perf_counter_ns() - start) // 1000
        writer.write(FRAME.pack(b"DONE", number, pos, keep, micros) + body)
        writer.flush()
        seq += 1


@contextlib.contextmanager
def deadline(proc, seconds):
    timer = threading.Timer(seconds, proc.kill)
    timer.daemon = True
    timer.start()
    try:
        yield
    finally:
        timer.cancel()


class Remote:
    def __init__(self, stage, launch, timeout=90):
        self.stage = stage
        self.launch = launch
        self.timeout = timeout
        self.proc = None

    def close(self):
        if self.proc is None:
            return
        proc, self.proc = self.proc, None
        with contextlib.suppress(OSError):
            proc.stdin.close()
        proc.stdout.close()
        if proc.poll() is None:
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()

    def connect(self):
        self.close()
        self.proc = self.launch()
        self.seq = 0
        try:
            with deadline(self.proc, self.timeout):
                hello = HELLO.unpack(exact(self.proc.stdout, HELLO.size))
            if hello != (b"WVI1", self.stage.pair, self.stage.width, self.stage.context):
                raise ValueError("incompatible shard or protocol")
        except BaseException:
            self.close()
            raise

    def step(self, pos, hidden, keep, stats):
        return self.exchange(pos, bytes_of(hidden), keep, stats)

    def send(self, pos, data, keep, stats):
        n, tail = divmod(len(data), self.stage.width * 4)
        if tail or not 0 <= keep <= n:
            raise ValueError("invalid activation packet")
        request = FRAME.pack(b"STEP", self.seq, pos, n, keep) + data
        stats["calls"] += 1
        stats["sent_bytes"] += len(request)
        self.proc.stdin.write(request)
        self.proc.stdin.flush()
        self.seq += 1
        return (b"DONE", self.seq - 1, pos, keep)

    def receive(self, expected, stats, *, raw=False):
        reply = FRAME.unpack(exact(self.proc.stdout, FRAME.size))
        if reply[:4] != expected:
            raise ValueError("worker replied to a different step")
        keep = reply[3]
        if raw:
            result = bytes(exact(self.proc.stdout, keep * self.stage.width * 4))
        else:
            result = read_rows(self.proc.stdout, keep, self.stage.width) if keep else None
        stats["received_bytes"] += FRAME.size + keep * self.stage.width * 4
        stats["worker_us"] += reply[4]
        return result

    def exchange(self, pos, data, keep, stats, *, raw=False):
        with deadline(self.proc, self.timeout):
            expected = self.send(pos, data, keep, stats)
            return self.receive(expected, stats, raw=raw)
