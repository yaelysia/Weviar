#!/usr/bin/env python3
"""Read-only benchmark over a generated Weviar SSH configuration.

No deployment, remote file creation, or publication of endpoint IDs/paths.
Use a synthetic remote file for the optional read benchmark.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import queue
import re
import statistics
import struct
import subprocess
import tempfile
import threading
import time

MIB = 1024 * 1024
CHUNK = 32 * 1024
WINDOW = 32
CREATE_FLAGS = subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0
U32 = struct.Struct(">I")
U64 = struct.Struct(">Q")
ROUTE_LOG = "iroh::_events::path::selected=debug"


def ms(start):
    return round((time.perf_counter() - start) * 1000, 3)


def summary(values):
    return {"samples": values, "min": min(values), "median": statistics.median(values),
            "max": max(values)}


def string(value):
    return U32.pack(len(value)) + value


def field(data):
    if len(data) < 4:
        raise ValueError("truncated SFTP string")
    n = U32.unpack_from(data)[0]
    if n > len(data) - 4:
        raise ValueError("truncated SFTP string body")
    return data[4:4+n], data[4+n:]


def exact(stream, n):
    data = bytearray()
    while len(data) < n:
        block = stream.read(n-len(data))
        if not block:
            raise EOFError("SSH data channel closed")
        data.extend(block)
    return bytes(data)


def route_hint(log):
    route = "unknown"
    for line in re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", log.decode("utf-8", "replace")).splitlines():
        if line.startswith("Weviar member relay "):
            route = "member_relay"
        elif route != "member_relay" and line.strip() in ("Weviar native path direct", "Weviar native path relay", "Weviar native path proxy"):
            route = line.strip().rsplit(" ", 1)[1]
        elif route != "member_relay" and "iroh::_events::path::selected:" in line:
            if "network_path=Ip(" in line:
                route = "direct"
            elif "network_path=Relay(" in line:
                route = "relay"
    return route


def diagnostics(log):
    stages = []
    connections = []
    # Only permit fixed stage names and integer timings in the report.
    for line in log.decode("utf-8", "replace").splitlines():
        match = re.fullmatch(
            r"Weviar network stage (pigeons_ensure|pigeons_spawn|member_prepare|member_challenge|member_auth|resident_open|route_native|route_member|route_forced|route_failed) ([0-9]{1,15})",
            line.strip())
        if match:
            stages.append({"stage": match[1], "ms": int(match[2]) / 1000})
        if line.strip() in ("Weviar network connection reused", "Weviar network connection new"):
            connections.append(line.strip().rsplit(" ", 1)[1])
    return {"route": route_hint(log), "stages": stages, "connections": connections}


def ssh_args(ssh, config):
    return [ssh, "-F", str(config), "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=yes", "-o", "ControlMaster=no",
            "-o", "ControlPath=none", "-T"]


def environment():
    return dict(os.environ, RUST_LOG=ROUTE_LOG, NO_COLOR="1", WEVIAR_NETWORK_TRACE="1")


class Sftp:
    """Only the read-only SFTP v3 operations needed by the benchmark."""
    def __init__(self, argv, timeout, window=WINDOW):
        self.timeout = timeout
        self.window = window
        self.responses = queue.Queue()
        self.serial = 0
        self.stderr = tempfile.TemporaryFile()
        self.child = None
        self.reader = None
        self.diagnostics = None
        started = time.perf_counter()
        try:
            self.child = subprocess.Popen(argv + ["-s", "peer", "sftp"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.stderr,
                env=environment(), creationflags=CREATE_FLAGS)
            self.reader = threading.Thread(target=self._reader, daemon=True)
            self.reader.start()
            self.send(b"\x01" + U32.pack(3))
            packet = self.receive()
            if packet[:5] != b"\x02" + U32.pack(3):
                raise RuntimeError("SFTP v3 negotiation failed")
            self.open_ms = ms(started)
        except BaseException:
            self.close()
            raise

    def _reader(self):
        try:
            with self.child.stdout as output:
                while True:
                    n = U32.unpack(exact(output, 4))[0]
                    if not 1 <= n <= MIB:
                        raise ValueError("invalid SFTP packet size")
                    self.responses.put(exact(output, n))
        except (OSError, EOFError, ValueError) as exc:
            self.responses.put(exc)

    def send(self, payload):
        self.child.stdin.write(U32.pack(len(payload)) + payload)
        self.child.stdin.flush()

    def receive(self):
        try:
            packet = self.responses.get(timeout=self.timeout)
        except queue.Empty:
            raise TimeoutError("SFTP response deadline exceeded") from None
        if isinstance(packet, Exception):
            raise packet
        return packet

    def request(self, kind, payload):
        self.serial += 1
        self.send(bytes([kind]) + U32.pack(self.serial) + payload)
        return self.serial

    def response(self):
        packet = self.receive()
        if len(packet) < 5:
            raise ValueError("invalid SFTP response")
        return packet[0], U32.unpack_from(packet, 1)[0], packet[5:]

    def rpc(self, kind, payload, expected):
        ident = self.request(kind, payload)
        typ, received, data = self.response()
        if ident != received or typ != expected:
            raise RuntimeError("unexpected SFTP response type or request ID")
        return data

    def realpath(self):
        self.rpc(16, string(b"."), 104)

    def open_file(self, path):
        data = self.rpc(3, string(path.encode("utf-8")) + U32.pack(1) + U32.pack(0), 102)
        handle, rest = field(data)
        if not handle or rest:
            raise ValueError("invalid SFTP file handle")
        return handle

    def read(self, handle, size):
        # A bounded window avoids measuring one RTT for every 32 KiB.
        pending = {}
        offset = 0
        received_bytes = 0
        started = time.perf_counter()
        def submit(at, count):
            ident = self.request(5, string(handle) + U64.pack(at) + U32.pack(count))
            pending[ident] = (at, count)
        while offset < size or pending:
            while offset < size and len(pending) < self.window:
                count = min(CHUNK, size-offset)
                submit(offset, count)
                offset += count
            typ, ident, body = self.response()
            if typ != 103 or ident not in pending:
                raise RuntimeError("SFTP read failed or fixture is shorter than requested")
            at, count = pending.pop(ident)
            data, rest = field(body)
            if rest or not 0 < len(data) <= count:
                raise ValueError("invalid SFTP data length")
            received_bytes += len(data)
            if len(data) < count:
                submit(at+len(data), count-len(data))
        assert received_bytes == size
        return ms(started)

    def close_file(self, handle):
        status = self.rpc(4, string(handle), 101)
        if len(status) < 4 or U32.unpack_from(status)[0] != 0:
            raise RuntimeError("SFTP close failed")

    def close(self):
        try:
            if self.child is not None:
                try:
                    self.child.stdin.close()
                except OSError:
                    pass
                try:
                    self.child.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    self.child.kill()
                    self.child.wait()
                if self.reader is not None and self.reader.ident is not None:
                    self.reader.join(timeout=2)
                    # Never close another thread's blocked BufferedReader:
                    # its own context closes the pipe when the read finishes.
                else:
                    self.child.stdout.close()
            self.stderr.seek(0)
            self.diagnostics = diagnostics(self.stderr.read(1024 * 1024))
        finally:
            self.stderr.close()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


def throughput(n, elapsed):
    return {"bytes": n, "ms": elapsed,
            "mib_per_s": round(n/MIB/max(elapsed/1000, 0.000001), 3)}


def benchmark(args):
    argv = ssh_args(args.ssh, args.config)
    result = {"schema": 1, "ssh_launches": 0, "cold_ssh_ms": [],
              "cold_routes": [], "cold_diagnostics": [], "errors": []}
    for _ in range(args.samples):
        start = time.perf_counter()
        result["ssh_launches"] += 1
        try:
            proc = subprocess.run(argv + ["-n", "peer", "echo weviar-bench-ready"],
                capture_output=True, timeout=args.timeout, env=environment(),
                creationflags=CREATE_FLAGS)
            if proc.returncode != 0 or proc.stdout.strip() != b"weviar-bench-ready":
                raise RuntimeError("SSH probe failed")
            result["cold_ssh_ms"].append(ms(start))
            result["cold_routes"].append(route_hint(proc.stderr))
            result["cold_diagnostics"].append(diagnostics(proc.stderr))
        except (OSError, RuntimeError, subprocess.TimeoutExpired) as exc:
            result["errors"].append({"phase": "cold_ssh", "kind": type(exc).__name__})
            if isinstance(exc, subprocess.TimeoutExpired) and exc.stderr:
                result["cold_diagnostics"].append(diagnostics(exc.stderr))
    if result["cold_ssh_ms"]:
        result["cold_ssh_ms"] = summary(result["cold_ssh_ms"])
    if getattr(args, "cold_only", False):
        return result
    sessions = []
    handles = []
    phase = "sftp_open"
    healthy = False
    try:
        result["ssh_launches"] += 1
        primary = Sftp(argv, args.timeout, args.window)
        sessions.append(primary)
        result["sftp_open_ms"] = primary.open_ms
        phase = "warm_sftp_realpath"
        values = []
        for _ in range(args.rtt_samples):
            start = time.perf_counter()
            primary.realpath()
            values.append(ms(start))
        result["warm_sftp_realpath_ms"] = summary(values)
        if args.file is not None:
            phase = "file_open"
            started = time.perf_counter()
            handles.append(primary.open_file(args.file))
            result["file_open_ms"] = ms(started)
            phase = "warm_4k_read"
            result["warm_4k_read_ms"] = primary.read(handles[0], 4096)
            phase = "single_stream"
            result["single_stream"] = throughput(args.bytes, primary.read(handles[0], args.bytes))
            if args.streams > 1:
                phase = "parallel_stream_open"
                for _ in range(args.streams-1):
                    result["ssh_launches"] += 1
                    session = Sftp(argv, args.timeout, args.window)
                    sessions.append(session)
                    handles.append(session.open_file(args.file))
                phase = "parallel_stream_read"
                with ThreadPoolExecutor(max_workers=args.streams) as executor:
                    start = time.perf_counter()
                    futures = [executor.submit(s.read, h, args.bytes)
                               for s, h in zip(sessions, handles)]
                    for f in futures:
                        f.result()
                    result["parallel_stream"] = throughput(args.bytes*args.streams, ms(start))
                    result["parallel_stream"]["streams"] = args.streams
        healthy = True
    except (OSError, EOFError, RuntimeError, ValueError, TimeoutError) as exc:
        result["errors"].append({"phase": phase, "kind": type(exc).__name__})
    finally:
        # Do not issue another potentially blocking RPC on a failed session;
        # SSH teardown closes its open file handles on the server.
        if healthy:
            for session, handle in zip(sessions, handles):
                try:
                    session.close_file(handle)
                except (OSError, EOFError, RuntimeError, ValueError, TimeoutError):
                    pass
        for session in sessions:
            session.close()
        result["sftp_diagnostics"] = [session.diagnostics for session in sessions]
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, required=True,
                        help="existing Weviar-generated OpenSSH config (Host peer)")
    parser.add_argument("--ssh", default="ssh")
    parser.add_argument("--samples", type=int, default=3, help="0 skips cold SSH exec")
    parser.add_argument("--cold-only", action="store_true", help="skip SFTP measurements")
    parser.add_argument("--rtt-samples", type=int, default=8)
    parser.add_argument("--timeout", type=float, default=45,
                        help="deadline for a cold SSH invocation or one SFTP response")
    parser.add_argument("--file", help="optional absolute path of synthetic remote file")
    parser.add_argument("--bytes", type=int, default=8*MIB,
                        help="bytes read per stream (4096 to 64 MiB)")
    parser.add_argument("--streams", type=int, default=2)
    parser.add_argument("--window", type=int, default=WINDOW,
                        help="maximum pending SFTP READ requests per stream (1 to 128)")
    args = parser.parse_args()
    if (not args.config.is_file() or not 0 <= args.samples <= 10
            or (args.cold_only and (args.samples == 0 or args.file is not None))
            or not 1 <= args.rtt_samples <= 100 or not 1 <= args.streams <= 4
            or not 1 <= args.window <= 128
            or not 0.1 <= args.timeout <= 120 or not 4096 <= args.bytes <= 64*MIB):
        parser.error("invalid config or benchmark limits")
    result = benchmark(args)
    print(json.dumps(result, ensure_ascii=False, indent=2))
    return 1 if result["errors"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
