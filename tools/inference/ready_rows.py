"""Bounded lookahead on a single-reader pipe. No background read survives a request."""
import io
import os


def read_nowait(reader, n):
    """Return up to n currently available bytes. Only a normal read detects EOF."""
    if hasattr(reader, "read_nowait"):
        return reader.read_nowait(n)
    if isinstance(reader, io.BytesIO):
        return reader.read(n)
    if not isinstance(reader, (io.BufferedReader, io.FileIO)):
        return b""
    try:
        fd = reader.fileno()
        blocking = os.get_blocking(fd)
        if blocking:
            os.set_blocking(fd, False)
    except (AttributeError, OSError):
        # Includes Windows Python versions without nonblocking anonymous pipes.
        return b""
    try:
        # Read through the existing buffer. Calling os.read here could skip a
        # complete frame already prefetched by the buffered stream.
        return getattr(reader, "read1", reader.read)(n) or b""
    except BlockingIOError:
        return b""
    finally:
        if blocking:
            os.set_blocking(fd, True)


class ReadyRows:
    """Read ahead one frame, or hold a bounded train while a vote is refined."""
    def __init__(self, reader):
        self.reader = reader
        self.buf = bytearray()

    def peek(self, n):
        while len(self.buf) < n:
            chunk = read_nowait(self.reader, n - len(self.buf))
            if not chunk:
                return None
            self.buf.extend(chunk)
        return self.buf

    def read(self, n):
        if not self.buf:
            return self.reader.read(n)
        data = bytes(self.buf[:n])
        del self.buf[:n]
        return data

    def unread(self, data):
        self.buf[:0] = data
