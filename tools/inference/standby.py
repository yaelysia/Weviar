"""One-shot replacement of an SSH transport while a Linux stage keeps its KV.

The spare is another authenticated SSH command under the same account. A
one-time ticket is delivered through the first pipe, never argv or a file.
Only a fixed abstract Unix socket namespace is usable. No TCP listener.
"""
import contextlib
import os
import secrets
import select
import signal
import socket
import struct
import sys
import threading

from channel import deadline, exact

TICKET = 80
RESUME = struct.Struct("!4sH")
PROBE_BYTES = 3584  # one raw Qwen row


def _address(ticket):
    if not sys.platform.startswith("linux"):
        raise RuntimeError("warm standby needs a Linux worker")
    return b"\0weviar-flow-" + ticket[:16].hex().encode("ascii")


def _same_account(sock):
    credentials = struct.Struct("3i")
    data = sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, credentials.size)
    return credentials.unpack(data)[1] == os.geteuid()


def prepare(primary, standby, timeout):
    """Caller. The second channel has to prove it found the first worker."""
    with deadline(primary, timeout):
        ticket = bytes(exact(primary.stdout, TICKET))
    # The spare never receives the expected proof from the caller.
    if standby is None:
        return False
    try:
        with deadline(standby, min(12, timeout)):
            standby.stdin.write(ticket[:48])
            standby.stdin.flush()
            proof = bytes(exact(standby.stdout, 32))
    except (EOFError, OSError):
        return False
    if not secrets.compare_digest(proof, ticket[48:]):
        raise ValueError("standby worker mismatch")
    return True


def retained(reader):
    tag, rows = RESUME.unpack(exact(reader, RESUME.size))
    if tag != b"KEPT":
        raise ValueError("missing standby receipt")
    return rows


def responsive(spare, timeout=2):
    """A synthetic round trip verifies both directions without touching KV."""
    sample = secrets.token_bytes(PROBE_BYTES)
    try:
        with deadline(spare, timeout):
            spare.stdin.write(b"P" + sample)
            spare.stdin.flush()
            return exact(spare.stdout, PROBE_BYTES) == sample
    except (OSError, EOFError):
        return False


def join():
    """The second SSH command. Connect before sending any model traffic."""
    ticket = bytes(exact(sys.stdin.buffer, 48))
    with socket.socket(socket.AF_UNIX) as sock:
        sock.connect(_address(ticket))
        if not _same_account(sock):
            raise PermissionError("wrong worker account")
        sock.sendall(ticket[16:])
        # The caller waits for the proof before writing anything else. Use
        # raw descriptors in the pump so no Python buffer is held at exit.
        def inbound():
            try:
                while block := os.read(0, 65536):
                    sock.sendall(block)
            except OSError:
                pass
            finally:
                with contextlib.suppress(OSError):
                    sock.shutdown(socket.SHUT_WR)
        threading.Thread(target=inbound, daemon=True).start()
        while block := sock.recv(65536):
            sys.stdout.buffer.write(block)
            sys.stdout.buffer.flush()


class _Primary:
    """Interrupt both a stalled read and a stalled write on explicit takeover."""
    def __init__(self, cancel, wake):
        self.cancel, self.wake = cancel, wake

    def abort(self):
        # Unblock an outstanding receipt without closing the spare listener.
        with contextlib.suppress(OSError):
            self.wake.sendall(b"X")

    def read_nowait(self, n):
        try:
            return os.read(0, n)
        except BlockingIOError:
            return b""

    def read(self, n):
        while n:
            ready, _, _ = select.select([0, self.cancel], [], [])
            if self.cancel in ready:
                raise EOFError("standby requested takeover")
            try:
                return os.read(0, n)
            except BlockingIOError:
                pass
        return b""

    def write(self, data):
        view = memoryview(data)
        while view:
            ready, _, _ = select.select([self.cancel], [1], [])
            if ready:
                raise EOFError("standby requested takeover")
            try:
                n = os.write(1, view)
            except BlockingIOError:
                continue
            if not n:
                raise BrokenPipeError("primary closed")
            view = view[n:]

    def flush(self):
        pass


def retain(worker, run):
    """Serve the primary, fence its remaining work, then attach the spare.

    run(worker, reader, writer) is the normal per-channel service loop. All
    model and KV access stays on the original thread. No two writers race.
    """
    ticket = secrets.token_bytes(TICKET)
    address = _address(ticket)
    offered = []
    ready = threading.Event()
    joined = threading.Event()
    with contextlib.ExitStack() as stack:
        server = stack.enter_context(socket.socket(socket.AF_UNIX))
        server.bind(address)
        server.listen(1)
        watch, wake = socket.socketpair()
        stack.enter_context(watch)
        stack.enter_context(wake)

        def wait_for_spare():
            with contextlib.suppress(OSError, EOFError):
                while True:
                    candidate, _ = server.accept()
                    candidate.settimeout(5)
                    try:
                        if not _same_account(candidate):
                            continue
                        try:
                            with candidate.makefile("rb", buffering=0) as stream:
                                supplied = bytes(exact(stream, 32))
                        except (OSError, EOFError):
                            continue
                        if not secrets.compare_digest(supplied, ticket[16:48]):
                            continue
                        server.close()  # one authenticated standby, no further joins
                        candidate.settimeout(None)
                        joined.set()
                        candidate.sendall(ticket[48:])
                        with candidate.makefile("rb", buffering=0) as control:
                            while (action := control.read(1)) == b"P":
                                candidate.sendall(exact(control, PROBE_BYTES))
                        if action == b"R":
                            offered.append(candidate)
                            wake.sendall(b"R")
                        ready.set()
                        return
                    finally:
                        if not offered:
                            candidate.close()
            ready.set()

        # Non-PTY sshd can deliver SIGHUP when the first client disappears.
        # Only this dedicated worker is eligible for the one-shot handover.
        stack.callback(signal.signal, signal.SIGHUP, signal.signal(signal.SIGHUP, signal.SIG_IGN))
        sys.stdout.buffer.write(ticket)
        sys.stdout.buffer.flush()
        threading.Thread(target=wait_for_spare, daemon=True).start()
        primary = _Primary(watch, wake)
        for fd in (0, 1):
            stack.callback(os.set_blocking, fd, os.get_blocking(fd))
            os.set_blocking(fd, False)
        with contextlib.suppress(EOFError, BrokenPipeError, ConnectionResetError):
            run(worker, primary, primary)
        # Bound GPU retention when the client and both transports leave.
        if not joined.is_set() or not ready.wait(12) or not offered:
            return
        with offered[0] as active, active.makefile("rb") as reader, active.makefile("wb") as writer:
            writer.write(RESUME.pack(b"KEPT", len(worker.cached)))
            writer.flush()
            run(worker, reader, writer)
