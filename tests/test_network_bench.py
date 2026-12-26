import importlib.util
from pathlib import Path
import struct
import unittest
from unittest.mock import Mock
import io

spec = importlib.util.spec_from_file_location(
    "bench_network", Path(__file__).resolve().parents[1] / "tools" / "bench-network.py")
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


class TestNetworkBench(unittest.TestCase):
    def test_read_string_bounds(self):
        self.assertEqual(bench.field(bench.string(b"abc") + b"rest"), (b"abc", b"rest"))
        with self.assertRaises(ValueError):
            bench.field(struct.pack(">I", 9) + b"x")

    def test_route_hint_does_not_emit_address(self):
        log = b"iroh::_events::path::selected: network_path=Ip(private)\n"
        self.assertEqual(bench.route_hint(log), "direct")
        self.assertEqual(bench.route_hint(log + b"Weviar member relay hidden\n"), "member_relay")
        self.assertEqual(bench.route_hint(b"unrecognized"), "unknown")

    def test_pipeline_out_of_order_and_short_reads(self):
        class Fixture(bench.Sftp):
            def __init__(self):
                self.serial = 0
                self.window = 2
                self.pending = []
                self.max_pending = 0
                self.short = True
            def request(self, kind, payload):
                self.assert_kind(kind)
                handle, fields = bench.field(payload)
                if handle != b"fixture":
                    raise AssertionError("wrong handle")
                at, count = struct.unpack(">QI", fields)
                self.serial += 1
                self.pending.append((self.serial, at, count))
                self.max_pending = max(self.max_pending, len(self.pending))
                return self.serial
            def assert_kind(self, kind):
                if kind != 5:
                    raise AssertionError("not READ")
            def response(self):
                ident, _, count = self.pending.pop()
                if self.short and count > 1:
                    count //= 2
                    self.short = False
                return 103, ident, bench.string(b"x" * count)
        fixture = Fixture()
        self.assertGreaterEqual(fixture.read(b"fixture", bench.CHUNK * 3 + 7), 0)
        self.assertEqual(fixture.serial, 5)
        self.assertEqual(fixture.max_pending, fixture.window)
        self.assertEqual(fixture.pending, [])

    def test_diagnostics_excludes_untrusted_payloads(self):
        log = (b"Weviar network stage pigeons_ensure 40700\n"
               b"Weviar network stage private-address 42\n"
               b"Weviar network stage member_auth 100\nWeviar network stage route_native 50000\n"
               b"\x1b[32mINFO\x1b[0m iroh::_events::path::selected: network_path=Ip(private)\n")
        self.assertEqual(bench.diagnostics(log), {"route": "direct", "stages": [
            {"stage": "pigeons_ensure", "ms": 40.7}, {"stage": "member_auth", "ms": 0.1},
            {"stage": "route_native", "ms": 50.0}], "connections": []})

    def test_proxy_and_forced_route_timing(self):
        log = b"Weviar native path proxy\nWeviar network stage route_forced 1234\n"
        self.assertEqual(bench.diagnostics(log), {"route": "proxy", "stages": [
            {"stage": "route_forced", "ms": 1.234}], "connections": []})
        self.assertEqual(bench.route_hint(b"Weviar member relay hidden\n" + log), "member_relay")

    def test_resident_diagnostics(self):
        log = (b"Weviar native path relay\nWeviar network connection reused\n"
               b"Weviar network stage resident_open 840\n")
        self.assertEqual(bench.diagnostics(log), {"route": "relay", "stages": [
            {"stage": "resident_open", "ms": 0.84}], "connections": ["reused"]})

    def test_teardown_does_not_close_another_threads_reader(self):
        session = bench.Sftp.__new__(bench.Sftp)
        session.child = Mock()
        session.reader = Mock(ident=1)
        session.stderr = io.BytesIO()
        session.diagnostics = None
        session.close()
        session.reader.join.assert_called_once_with(timeout=2)
        session.child.stdout.close.assert_not_called()
        session.child.stdin.close.assert_called_once()

    def test_summary(self):
        self.assertEqual(bench.summary([3, 1, 2])["median"], 2)
        self.assertEqual(bench.throughput(bench.MIB, 1000)["mib_per_s"], 1)


if __name__ == "__main__":
    unittest.main()
