"""Exercise the actual compiled Rust system ABI and the migrated node paths."""
from pathlib import Path
import os
import socket
import subprocess
import sys
import time
import unittest
from unittest.mock import patch

import wevia_loopback
import wevia_manage_system as management
import wevia_native_system as native
import wevia_resources as resources


class NativeSystemTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = Path(__file__).resolve().parents[1]
        path = root / 'terminal-prototype/target/release' / native.LIBRARY_NAME
        cls.lib = native.bind(path)

    def setUp(self):
        patcher = patch.object(native, 'library', return_value=self.lib)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_native_resources_are_used_without_legacy_platform_probes(self):
        with patch.object(resources, 'windows', side_effect=AssertionError('CIM invoked')), \
                patch.object(resources, 'darwin', side_effect=AssertionError('legacy vm_stat invoked')), \
                patch.object(resources, 'linux', side_effect=AssertionError('legacy Linux probe invoked')), \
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

    @unittest.skipUnless(sys.platform == 'linux', 'Linux native socket ownership')
    def test_linux_socket_owner_matches_the_actual_outbound_connection(self):
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0))
            listener.listen()
            with socket.create_connection(listener.getsockname(), timeout=2) as client:
                accepted, _ = listener.accept()
                with accepted:
                    self.assertTrue(native.linux_owner(accepted.getpeername(), accepted.getsockname()))
                    self.assertTrue(wevia_loopback.owned_by_node_account(accepted))
                    bad = ('127.0.0.2', client.getsockname()[1])
                    self.assertFalse(native.linux_owner(bad, accepted.getsockname()))
