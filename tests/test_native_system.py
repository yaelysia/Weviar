"""Exercise the packaged Rust system and panel interfaces through node code."""
from pathlib import Path
from types import SimpleNamespace
import ctypes
import json
import os
import shutil
import tempfile
import socket
import subprocess
import sys
import threading
import time
import weakref
import unittest
from unittest.mock import Mock, patch

import wevia_loopback
import wevia_manage_system as management
import wevia_native_system as native
import wevia_resources as resources
import wevia_native_storage as native_storage
import wevia_cloud
import wevia_native_panel
from tests.native_fixture import NativeLibraryTest
from wevia_panel_events import HEARTBEAT, PanelEvents


class NativeResultTest(unittest.TestCase):
    def test_bad_snapshot_json_is_freed_once_but_null_is_not(self):
        lib = Mock()
        broken = ctypes.create_string_buffer(b'{')
        ptr = ctypes.addressof(broken)
        lib.wevia_system_snapshot.side_effect = [None, ptr]
        with patch.object(native, 'library', return_value=lib):
            with self.assertRaisesRegex(RuntimeError, '^原生系统采样失败。$'):
                native.snapshot()
            with self.assertRaises(json.JSONDecodeError):
                native.snapshot()
        lib.wevia_system_free.assert_called_once_with(ptr)


class NativeSystemTest(NativeLibraryTest):
    def test_native_storage_indexes_and_streams_the_same_rclone_listing(self):
        rows = [{'Name': 'Straße', 'IsDir': False, 'Size': n, 'ID': str(n)} for n in (3, 1, 2)]
        with tempfile.TemporaryFile('w+b') as listing:
            listing.write(('[\n' + ',\n'.join(map(json.dumps, rows)) + '\n]').encode())
            listing.flush()
            index = native_storage.DirectoryIndex.read(self.lib, listing, 10240, lambda _: True)
            view = index.view('strasse', 'name', True)
            after = dict(directory=False, value='strasse', folded='strasse', name='Straße', id='3')
            indexed = view.page(after, 0, 2)
            disk = native_storage.DirectoryIndex.read_disk(self.lib, listing)
            self.assertIsNotNone(disk)
            self.assertEqual(disk.view('strasse', 'name', True).page(after, 0, 2), indexed)
            streamed = native_storage.DirectoryStream(self.lib, listing, ('strasse', 'name', 'desc')).page(after, 0, 2)
            self.assertEqual(streamed, {'total': 3, 'matched': 3, 'entries': indexed})
            self.assertEqual([e['size'] for e in indexed], [2, 1])
            self.assertTrue(all(e['ambiguous'] for e in indexed))

    def test_directory_budget_refusal_is_distinct_from_a_callback_or_parse_failure(self):
        read = native_storage.DirectoryIndex.read
        with tempfile.TemporaryFile('w+b') as listing:
            listing.write(b'[]')
            listing.flush()
            self.assertIsNone(read(self.lib, listing, 10240, lambda _: False))
            with self.assertRaisesRegex(MemoryError, 'cache busy'):
                read(self.lib, listing, 10240, Mock(side_effect=MemoryError('cache busy')))
            listing.seek(0)
            listing.write(b'[{')
            listing.flush()
            with self.assertRaisesRegex(ValueError, '目录清单'):
                read(self.lib, listing, 10240, lambda _: True)

    def test_native_cloud_accounting_keeps_partial_appended_records(self):
        with tempfile.TemporaryDirectory() as temp:
            log = Path(temp) / 'transfer.log'
            log.write_bytes(b'{"stats":{"bytes":100,"serverSideCopyBytes":10}}\n{"stats":{"bytes":125}}')
            scanner = wevia_cloud.TrafficScan()
            with patch.object(wevia_cloud, 'network_bytes', side_effect=AssertionError('legacy cloud log parser')):
                scanner.read(log, 120, 240)
                self.assertEqual(scanner.buckets, {2: 90})
                with log.open('ab') as stream:
                    stream.write(b'\n')
                scanner.read(log, 120, 240)
                self.assertEqual(scanner.buckets, {2: 125})
                self.assertEqual(wevia_cloud.measure_file(log), 125)

    def test_native_resources_are_used_without_legacy_platform_probes(self):
        with patch.object(resources, 'windows', side_effect=AssertionError('CIM invoked')), \
                patch.object(resources, 'darwin', side_effect=AssertionError('legacy vm_stat invoked')), \
                patch.object(resources, 'linux', side_effect=AssertionError('legacy Linux probe invoked')), \
                patch.object(resources, 'linux_mounts', side_effect=AssertionError('Python mount discovery invoked')), \
                patch.object(resources, 'volume', side_effect=AssertionError('Python disk capacity probe invoked')), \
                patch.object(resources, 'nvidia_gpus', return_value=[]), \
                patch.object(resources, 'other_gpu_names', return_value=[]):
            start = time.perf_counter()
            sample = resources.collect()
            elapsed = time.perf_counter() - start
            self.assertEqual(resources.valid_snapshot(sample)['sampler'], 'rust')
            ram = sample['memory']
            self.assertGreater(ram['total'], 0)
            self.assertGreaterEqual(ram['available'], 0)
            self.assertEqual(ram['used'] + ram['available'], ram['total'])
            self.assertTrue(sample['cpu']['logical'])
            self.assertTrue(sample['disks'])
            disk = sample['disks'][0]
            if sys.platform == 'linux':
                self.assertEqual(disk['path'], '/')
            self.assertEqual(disk['total'], shutil.disk_usage(disk['path']).total)
            self.assertIsInstance(disk['used'], int)
            self.assertIsInstance(disk['available'], int)
            time.sleep(.12)
            second = resources.collect()
            self.assertIsNotNone(second['cpu']['percent'])
            self.assertGreaterEqual(second['cpu']['percent'], 0)
            self.assertLessEqual(second['cpu']['percent'], 100)
            print(f'native resource collection: {elapsed*1000:.2f} ms')

    def test_live_process_rows_and_real_identity_guard(self):
        # On macOS a Python launcher can exec the final interpreter after
        # Popen returns, changing the kernel pidversion. Sample the process
        # only after the disposable fixture has reached its stable image.
        child = subprocess.Popen([sys.executable, '-c', 'import time; print("ready", flush=True); time.sleep(30)'],
                                 stdout=subprocess.PIPE, text=True)
        try:
            self.assertEqual(child.stdout.readline().strip(), 'ready')
            with patch.object(management, 'output', side_effect=AssertionError('external process enumeration')):
                start = time.perf_counter()
                rows = management.process_rows()
                elapsed = time.perf_counter() - start
                own = next(row for row in rows if row['pid'] == os.getpid())
                self.assertTrue(own['name'])
                row = next(row for row in rows if row['pid'] == child.pid)
                self.assertEqual(row['ppid'], os.getpid())
                self.assertIsNotNone(row['memory'])
                print(f'native process enumeration: {elapsed*1000:.2f} ms for {len(rows)} rows')
                if not row['identity']:
                    self.skipTest('Kernel has no safe native process-termination primitive')
                self.assertTrue(row['identity'].startswith('native-v1:'))
                with self.assertRaises(ValueError):
                    management.terminate(child.pid, f'native-v1:{child.pid}:0')
                self.assertIsNone(child.poll())
                with self.assertRaises(ValueError):
                    management.terminate(os.getpid(), own['identity'])
                self.assertTrue(management.terminate(child.pid, row['identity'])['accepted'])
                child.wait(timeout=5)
                self.assertNotEqual(child.returncode, 0)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
            child.stdout.close()

    def test_socket_owner_matches_the_actual_outbound_connection(self):
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0))
            listener.listen()
            with socket.create_connection(listener.getsockname(), timeout=2) as client:
                accepted, _ = listener.accept()
                with accepted:
                    self.assertTrue(native.socket_owner(accepted.getpeername(), accepted.getsockname()))
                    self.assertTrue(wevia_loopback.owned_by_node_account(accepted))
                    bad = ('127.0.0.2', client.getsockname()[1])
                    self.assertFalse(native.socket_owner(bad, accepted.getsockname()))

    def test_native_panel_frames_track_each_readers_last_delivery(self):
        capture = wevia_native_panel.capture_function()
        panel = {'peers': [{'name': '节点\n一', 'busy': False}], 'message': 'ready'}
        first = capture(panel, None)
        self.assertIsInstance(first, wevia_native_panel.NativeFrame)
        encoded = first.event(None)
        self.assertTrue(encoded.startswith(b'event: snapshot\ndata: '))
        self.assertEqual(json.loads(encoded.splitlines()[1][6:]), panel)
        self.assertIs(first.event(None), encoded)
        self.assertIs(capture(panel, first), first)

        panel['peers'][0]['busy'] = True
        middle = capture(panel, first)
        patch_bytes = middle.event(first)
        self.assertEqual(json.loads(patch_bytes.splitlines()[1][6:]), {'peers': panel['peers']})
        self.assertIs(middle.event(first), patch_bytes)
        panel['peers'][0]['busy'] = False
        panel['message'] = 'done'
        latest = capture(panel, middle)
        self.assertEqual(json.loads(latest.event(first).splitlines()[1][6:]), {'message': 'done'})
        self.assertEqual(json.loads(latest.event(middle).splitlines()[1][6:]), panel)
        # A sampling failure clears the current publication. Existing streams
        # still compare the recovered frame to their last successful delivery.
        recovered = capture(panel, None)
        self.assertEqual(recovered.event(latest), HEARTBEAT)
        self.assertEqual(json.loads(recovered.event(None).splitlines()[1][6:]), panel)

    def test_last_panel_disconnect_releases_frames_and_reconnects_fresh(self):
        message = 'before'
        node = SimpleNamespace(state=None, storage=SimpleNamespace(status=lambda: {'jobs': []}),
                               panel=lambda: {'busy': False, 'peers': [], 'update': {}, 'message': message})
        events = PanelEvents(node)
        with patch.object(resources.sampler, 'snapshot', return_value=None), \
                patch.object(management, 'job_status', return_value={}):
            try:
                self.assertTrue(events.subscribe())
                with events.changed:
                    self.assertTrue(events.changed.wait_for(lambda: events.current is not None, 5))
                    self.assertIsInstance(events.current, wevia_native_panel.NativeFrame)
                message = object()  # A transient value the JSON encoder cannot publish.
                events.wake()
                with events.changed:
                    self.assertTrue(events.changed.wait_for(lambda: events.current is None, 5))
                message = 'recovered'
                events.wake()
                with events.changed:
                    self.assertTrue(events.changed.wait_for(lambda: events.current is not None, 5))
                    self.assertEqual(json.loads(events.current.event(None).splitlines()[1][6:])['message'], message)
                    freed = threading.Event()
                    weakref.finalize(events.current, freed.set)
                events.unsubscribe()
                self.assertTrue(freed.wait(5))
                message = 'after'
                self.assertTrue(events.subscribe())
                with events.changed:
                    self.assertTrue(events.changed.wait_for(lambda: events.current is not None, 5))
                    snapshot = json.loads(events.current.event(None).splitlines()[1][6:])
                    self.assertEqual(snapshot['message'], 'after')
                events.unsubscribe()
            finally:
                events.close()
                events.thread.join(5)
                self.assertFalse(events.thread.is_alive())
