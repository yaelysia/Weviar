"""Local full-duplex impairment for a binary Popen worker.

Link(proc, rtt_ms=80, up_kib_s=64) wraps a process with PIPE stdin/stdout.
The two directions have independent byte budgets. "up" means to the child.
Each byte crosses a propagation delay and a rate-limited egress. A blackout
pauses egress without losing queued bytes. kill() instead discards both queues.
This models application delivery, not packet loss, congestion control or SSH.
"""
import contextlib
import math
import sys
import threading
from collections import deque
from time import perf_counter as clock, sleep

# A timed condition wait can round up by a whole Windows scheduler tick.
# Python 3.11+ sleep() uses a high-resolution waitable timer on Windows.
_FINE_WAIT = .018 if sys.platform == "win32" else 0


def _duration(value):
    if not math.isfinite(value) or value < 0:
        raise ValueError("expected a finite, non-negative link parameter")
    return value


class _Lane:
    """One writer and one reader, with backpressure including in-flight bytes."""
    def __init__(self, delay, kib_s, capacity, *, upstream):
        self.delay = delay
        self.capacity = capacity
        self.upstream = upstream
        rate = _duration(kib_s) * 1024
        self.per_byte = 1 / rate if rate else 0
        # Let downstream processing overlap a large frame. Keep the Windows
        # scheduler out of the timing model by using absolute delivery times.
        self.chunk = min(capacity, 16384, max(1, int(rate * .005)) if rate else 16384)
        self.events = deque()
        self.changed = threading.Condition()
        self.eof = False
        self.until = 0
        self.queued = self.peak = self.delivered = 0
        self.max_queue = self.backpressure = 0

    def write(self, data):
        buf = memoryview(data).cast("B")
        pos = 0
        with self.changed:
            while pos < len(buf):
                if self.queued == self.capacity and not self.eof:
                    start = clock()
                    self.changed.wait_for(lambda: self.queued < self.capacity or self.eof)
                    self.backpressure += clock() - start
                if self.eof:
                    raise BrokenPipeError("simulated link closed")
                size = min(self.chunk, self.capacity - self.queued, len(buf) - pos)
                now = clock()
                tail = self.events[-1][1] if self.events else 0
                start = max(tail, now + self.delay, self.until)
                due = start + size * self.per_byte
                self.max_queue = max(self.max_queue, start - now - self.delay)
                self.events.append([now, due, bytes(buf[pos:pos+size])])
                pos += size
                self.queued += size
                self.peak = max(self.peak, self.queued)
                if len(self.events) == 1:
                    self.changed.notify_all()
        return pos

    def flush(self):
        # Bytes are handed to the link by write(). Waiting for delivery here
        # would serialize independent outstanding requests.
        pass

    def read_nowait(self, n):
        return self.read1(n, wait=False)

    def read1(self, n=-1, *, wait=True):
        while n:
            with self.changed:
                if not self.events:
                    if self.eof or not wait:
                        break
                    self.changed.wait()
                    continue
                head = self.events[0]
                left = head[1] - clock()
                if not wait and left > 0:
                    break
                if left > _FINE_WAIT:
                    self.changed.wait(left - _FINE_WAIT)
                    continue
                if left <= 0:
                    data = head[2]
                    if 0 < n < len(data):
                        data, head[2] = data[:n], data[n:]
                    else:
                        self.events.popleft()
                    self.queued -= len(data)
                    self.delivered += len(data)
                    self.changed.notify_all()
                    return data
            # No lock during the final fraction of a tick. Recheck the
            # deadline afterwards in case of a concurrent blackout or abort.
            sleep(left)
        return b""

    def read(self, n=-1):
        data = bytearray()
        while n != len(data):
            block = self.read1(n - len(data) if n >= 0 else -1)
            if not block:
                break
            data.extend(block)
        return bytes(data)

    def pause(self, now, end):
        with self.changed:
            if end <= max(self.until, now):
                return
            # Keep eligible bytes readable. Preserve partial serialization
            # credit and never drain a whole backlog at the end of a pause.
            resume = max(self.until, now)
            self.until = tail = end
            for item in self.events:
                entered, due, data = item
                if due > now:
                    cost = len(data) * self.per_byte
                    item[1] = tail = max(due, tail + min(cost, due - resume))
                    self.max_queue = max(self.max_queue, tail - entered - self.delay - cost)
            self.changed.notify_all()

    def finish(self, discard=False):
        with self.changed:
            self.eof = True
            if discard:
                self.events.clear()
                self.queued = 0
            self.changed.notify_all()

    def close(self):
        # Closing the input is a half-close after all pending writes. Closing
        # the output explicitly abandons unread data and releases blocked puts.
        self.finish(discard=not self.upstream)

    def stats(self):
        with self.changed:
            age = clock() - self.events[0][0] if self.events else 0
            return dict(bytes=self.delivered, queued_bytes=self.queued, peak_bytes=self.peak,
                        head_age_ms=round(age*1000, 3), max_queue_ms=round(self.max_queue*1000, 3),
                        backpressure_ms=round(self.backpressure*1000, 3))


class Link:
    """Popen subset for channel.Remote. Zero rate means unlimited KiB/s."""
    def __init__(self, proc, *, rtt_ms=0, up_kib_s=0, down_kib_s=None, buffer_bytes=262144):
        if proc.stdin is None or proc.stdout is None or proc.text_mode:
            raise ValueError("expected a binary subprocess with PIPE stdin and stdout")
        if type(buffer_bytes) is not int or buffer_bytes < 1:
            raise ValueError("buffer_bytes must be a positive integer")
        self.proc = proc
        delay = _duration(rtt_ms) / 2000
        if down_kib_s is None:
            down_kib_s = up_kib_s
        self.stdin = _Lane(delay, up_kib_s, buffer_bytes, upstream=True)
        self.stdout = _Lane(delay, down_kib_s, buffer_bytes, upstream=False)
        for pump in (self._to_child, self._from_child):
            threading.Thread(target=pump, daemon=True).start()

    def _to_child(self):
        # Each OS pipe has exactly one owner, including close(). In particular
        # a timeout never attempts to close a BufferedReader held by read1().
        try:
            with contextlib.suppress(OSError), self.proc.stdin as writer:
                while data := self.stdin.read1():
                    view = memoryview(data)
                    while view:
                        n = writer.write(view)
                        if not n:
                            return
                        view = view[n:]
                    writer.flush()
        finally:
            self.stdin.finish(discard=True)

    def _from_child(self):
        try:
            with contextlib.suppress(OSError), self.proc.stdout as reader:
                # BufferedReader.read(n) waits for the entire frame on Windows.
                read = getattr(reader, "read1", reader.read)
                while data := read(min(self.stdout.capacity, 65536)):
                    self.stdout.write(data)
        finally:
            self.stdout.finish()

    def blackout(self, duration_ms, direction="both"):
        if direction not in ("both", "up", "down"):
            raise ValueError("expected both, up or down")
        now = clock()
        end = now + _duration(duration_ms) / 1000
        if direction != "down":
            self.stdin.pause(now, end)
        if direction != "up":
            self.stdout.pause(now, end)

    def stats(self):
        return dict(up=self.stdin.stats(), down=self.stdout.stats())

    def kill(self):
        self.stdin.finish(discard=True)
        self.stdout.finish(discard=True)
        self.proc.kill()

    def poll(self):
        result = self.proc.poll()
        if result is not None:
            self.stdin.finish(discard=True)
        return result

    def wait(self, timeout=None):
        result = self.proc.wait(timeout=timeout)
        self.stdin.finish(discard=True)
        return result
