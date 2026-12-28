"""Synthetic local subprocesses exercise copy ownership without network access."""
from functools import partial
import json
import io
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest import mock

from tests import wait_for
import wevia_storage as storage
import wevia_storage_lifetime as lifetime
from wevia_update import write_json, read_json

ROOT = Path(__file__).resolve().parent.parent


until = partial(wait_for, seconds=6, interval=.03)


class LifetimeTest(unittest.TestCase):
    def test_finished_writer_releases_update_without_probing_a_recycled_pid(self):
        with tempfile.TemporaryDirectory() as name:
            folder = Path(name)
            (folder / 'cancel').touch()
            write_json(folder / 'writer-fixture.json', dict(stage='finished', lease='writer-fixture.lease',
                                                          identity={'pid': 123, 'birth': 'old'}))
            row = dict(phase='running', lifecycle='unknown', lifecycle_error='access denied')
            with mock.patch.object(lifetime, 'identity', side_effect=PermissionError()) as probe:
                with mock.patch.object(lifetime, 'lease_busy', return_value=True):
                    self.assertTrue(lifetime.recover(folder, row))
                self.assertFalse(lifetime.recover(folder, row))
                probe.assert_not_called()
            self.assertEqual(row['lifecycle'], 'finished')
            self.assertNotIn('lifecycle_error', row)

    def test_partial_go_never_runs_target(self):
        with tempfile.TemporaryDirectory() as name:
            folder = Path(name)
            nonce = 'a' * 32
            target = folder / 'unexpected'
            write_json(folder / f'writer-{nonce}.json', dict(nonce=nonce, stage='prepared'))
            child = subprocess.Popen([sys.executable, '-B', str(ROOT / 'wevia_storage_lifetime.py'),
                str(folder), nonce, sys.executable, '-c', 'from pathlib import Path;Path(__import__("sys").argv[1]).touch()', str(target)],
                stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            until(lambda: (folder / f'writer-{nonce}.ready').exists())
            child.stdin.write(b'a' * 10)
            child.stdin.close()
            child.wait(timeout=5)
            self.assertNotEqual(child.returncode, 0)
            self.assertFalse(target.exists())

    def test_worker_crash_keeps_reservation_then_cancel_stops_real_writer(self):
        self.crash_worker([sys.executable, '-B', str(ROOT / 'wevia_storage.py')])

    def test_writer_exit_preserves_status_and_releases_lease(self):
        for code, phase in ((0, 'complete'), (7, 'error')):
            with self.subTest(code=code), tempfile.TemporaryDirectory() as name:
                folder = Path(name)
                with (folder / 'transfer.log').open('ab', buffering=0) as log:
                    actual = storage.run_transfer(
                        [[sys.executable, '-B', '-c', f'import sys;sys.exit({code})']], folder, log)
                self.assertEqual(actual, phase)
                records = list(folder.glob('writer-*.json'))
                self.assertEqual(len(records), 1)
                record = read_json(records[0])
                self.assertEqual(record['stage'], 'finished')
                self.assertFalse(lifetime.lease_busy(folder / record['lease']))

    def test_cancel_at_armed_gate_never_starts_target_or_reports_failure(self):
        with tempfile.TemporaryDirectory() as temporary:
            folder = Path(temporary)
            target = folder / 'unexpected'
            write_json(folder / 'job.json', dict(phase='running', created=time.time()))
            persist = lifetime.write_json
            def cancel_armed(path, row):
                persist(path, row)
                if row.get('stage') == 'armed':
                    (folder / 'cancel').touch()
            command = [sys.executable, '-B', '-c',
                       'from pathlib import Path; Path(__import__("sys").argv[1]).touch()', str(target)]
            with mock.patch.object(lifetime, 'write_json', side_effect=cancel_armed), \
                    mock.patch('sys.stdin', io.StringIO(json.dumps(dict(commands=[command])))):
                storage.transfer_worker(folder)
            row = read_json(folder / 'job.json')
            self.assertEqual(row['phase'], 'cancelled', row)
            self.assertNotIn('failure', row)
            self.assertFalse(target.exists())
            self.assertFalse(lifetime.recover(folder, row))

    @unittest.skipUnless(os.name == 'posix', 'controls the worker with POSIX stop/continue')
    def test_cancelled_writer_exit_does_not_become_transfer_error(self):
        launchers = [('python', [sys.executable, '-B', str(ROOT / 'wevia_storage.py')])]
        if os.environ.get('WEVIA_TEST_BINARY'):
            launchers.append(('native', [os.environ['WEVIA_TEST_BINARY'], '__storage-transfer']))
        for name, launcher in launchers:
            with self.subTest(worker=name), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                identifier = 'c' * 32
                folder = root / 'storage-transfers' / identifier
                folder.mkdir(parents=True)
                write_json(folder / 'job.json', dict(phase='running', id=identifier,
                           created=time.time(), lifetime_version=1))
                ready, release = root / 'ready', root / 'exit'
                script = ('import pathlib,sys,time; pathlib.Path(sys.argv[1]).touch();'
                          '\nwhile not pathlib.Path(sys.argv[2]).exists(): time.sleep(.01)'
                          '\nsys.exit(7)')
                request = dict(commands=[[sys.executable, '-B', '-c', script, str(ready), str(release)]])
                worker = subprocess.Popen([*launcher, str(folder)], stdin=subprocess.PIPE,
                                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                worker.stdin.write(json.dumps(request).encode())
                worker.stdin.close()
                api = storage.Storage(SimpleNamespace(state=root))
                try:
                    until(ready.exists)
                    record, = [read_json(path) for path in folder.glob('writer-*.json')]
                    # Make cancellation and the nonzero exit both observable
                    # before the worker's next poll, without timing a sleep.
                    os.kill(worker.pid, signal.SIGSTOP)
                    _, status = os.waitpid(worker.pid, os.WUNTRACED)
                    self.assertTrue(os.WIFSTOPPED(status))
                    api.cancel(identifier)
                    release.touch()
                    until(lambda: lifetime.identity(record['identity']['pid']) is None)
                    os.kill(worker.pid, signal.SIGCONT)
                    self.assertEqual(worker.wait(timeout=6), 0)
                    row = read_json(folder / 'job.json')
                    self.assertEqual(row['phase'], 'cancelled', row)
                    self.assertNotIn('failure', row)
                    self.assertEqual(row['lifecycle'], 'finished')
                    self.assertFalse(api.copying())
                finally:
                    release.touch()
                    (folder / 'cancel').touch()
                    if worker.poll() is None:
                        worker.kill()
                        worker.wait()
                    with __import__('contextlib').suppress(Exception):
                        until(lambda: not lifetime.recover(folder, read_json(folder / 'job.json')))
                    api.close()

    @unittest.skipUnless(os.environ.get('WEVIA_TEST_BINARY'), 'native binary supplied by packaged test job')
    def test_native_worker_receipt_is_recoverable_by_compatibility_node(self):
        self.crash_worker([os.environ['WEVIA_TEST_BINARY'], '__storage-transfer'])

    @unittest.skipUnless(os.environ.get('WEVIA_TEST_BINARY'), 'native binary supplied by packaged test job')
    def test_native_gate_preserves_protocol_bytes_after_go(self):
        with tempfile.TemporaryDirectory() as temporary:
            folder = Path(temporary)
            nonce = 'd' * 32
            target = folder / 'input'
            record = folder / f'writer-{nonce}.json'
            ready = folder / f'writer-{nonce}.ready'
            write_json(record, dict(nonce=nonce, stage='prepared'))
            script = 'import pathlib,sys; pathlib.Path(sys.argv[1]).write_bytes(sys.stdin.buffer.read())'
            child = subprocess.Popen([os.environ['WEVIA_TEST_BINARY'], '__storage-exec', str(folder),
                nonce, 'pipe', sys.executable, '-B', '-c', script, str(target)],
                stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                until(ready.exists)
                write_json(record, dict(nonce=nonce, stage='armed', identity=read_json(ready)))
                payload = b'{"op":"copy"}\n{"start":true}\n' + bytes(range(256))
                # Coalesce GO and subsequent protocol bytes in one pipe write.
                # A buffered read of GO must not consume the child's input.
                _, errors = child.communicate(nonce.encode() + payload, timeout=6)
                self.assertEqual(child.returncode, 0, errors.decode(errors='replace'))
                self.assertEqual(target.read_bytes(), payload)
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()

    @unittest.skipUnless(os.environ.get('WEVIA_TEST_LIFETIME_RCLONE'), 'requires the distribution Rclone')
    def test_distribution_rclone_keeps_lifetime_after_worker_crash(self):
        rclone = Path(os.environ['WEVIA_TEST_LIFETIME_RCLONE'])
        self.assertTrue(rclone.is_file())
        self.assertTrue(Path(os.environ['WEVIA_TEST_BINARY']).is_file())
        for label, launcher in (
            ('python', [sys.executable, '-B', str(ROOT / 'wevia_storage.py')]),
            ('native', [os.environ['WEVIA_TEST_BINARY'], '__storage-transfer']),
        ):
            with self.subTest(worker=label):
                self.crash_worker(launcher, rclone=rclone)

    def crash_worker(self, launcher, *, rclone=None):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            identifier = 'b' * 32
            folder = root / 'storage-transfers' / identifier
            folder.mkdir(parents=True)
            row = dict(phase='running', created=time.time(), id=identifier, lifetime_version=1,
                       name='fixture', target=str(root / 'target'), directory=False)
            write_json(folder / 'job.json', row)
            script = ('import sys,time,json; f=open(sys.argv[1],"ab",buffering=0);'
                      '\nfor n in range(1000):\n f.write(b"x"); print(json.dumps({"stats":{"bytes":n+1}}),file=sys.stderr,flush=True);time.sleep(.02)')
            command = [sys.executable, '-B', '-c', script, str(root / 'target')]
            if rclone is not None:
                with (root / 'source').open('wb') as output:
                    output.truncate(4 * 1024 * 1024)
                # Use the product's non-inplace writes and real standard streams.
                # Throttling only keeps this disposable copy in flight at SIGKILL.
                command = [str(rclone), 'copyto', str(root / 'source'), str(root / 'target'),
                           '--inplace=false', '--disable=Copy', '--bwlimit=32k', '--buffer-size=0',
                           '--retries=1', '--stats=100ms', '--use-json-log']
            def written():
                # Rclone writes a .partial sibling until its atomic rename.
                size = 0
                for path in root.glob('target*'):
                    try:
                        size += path.stat().st_size
                    except FileNotFoundError:
                        pass  # The real writer may remove its partial on exit.
                return size
            worker_errors = folder / 'worker.stderr'
            with worker_errors.open('wb') as output:
                worker = subprocess.Popen([*launcher, str(folder)], stdin=subprocess.PIPE,
                                          stdout=subprocess.DEVNULL, stderr=output)
            worker.stdin.write(json.dumps(dict(commands=[command])).encode())
            worker.stdin.close()
            api = storage.Storage(SimpleNamespace(state=root))
            def started():
                if written() >= 3:
                    return True
                self.assertIsNone(worker.poll(), 'worker exited before writes: ' +
                    worker_errors.read_text(errors='replace') + '\n' +
                    storage.log_tail(folder).decode(errors='replace') + '\n' +
                    json.dumps(read_json(folder / 'job.json'), ensure_ascii=False))
                return False
            try:
                until(started, seconds=12 if rclone is not None else 6)
                worker.kill()
                worker.wait(timeout=5)
                if os.name == 'nt':
                    # The worker owns the Job; killing the node alone does not.
                    # Worker death must stop every inherited writer itself.
                    until(lambda: api.status()['jobs'][0]['phase'] == 'error')
                else:
                    status = api.status()['jobs'][0]
                    self.assertEqual(status['phase'], 'running')
                    self.assertEqual(status['lifecycle'], 'recovering')
                    self.assertTrue(api.copying())
                    api.cancel(identifier)
                    api.cancel(identifier)
                    until(lambda: api.status()['jobs'][0]['phase'] == 'cancelled')
                self.assertFalse(api.copying())
                size = written()
                time.sleep(.08)
                self.assertEqual(written(), size)
            finally:
                (folder / 'cancel').touch()
                with __import__('contextlib').suppress(Exception):
                    until(lambda: not lifetime.recover(folder, read_json(folder / 'job.json')))
                if worker.poll() is None:
                    worker.kill()
                    worker.wait()
                api.close()

    def test_finished_historical_interruption_does_not_reopen_reservation(self):
        with tempfile.TemporaryDirectory() as name:
            row = dict(phase='error', created=time.time(), failure={'code': 'interrupted'})
            self.assertFalse(lifetime.legacy(Path(name), row))
            self.assertEqual(row['phase'], 'error')

    def test_unreadable_helper_receipt_keeps_the_reservation(self):
        with tempfile.TemporaryDirectory() as name:
            folder=Path(name)
            write_json(folder/'job.json',dict(phase='running',started=True,lifetime_version=1,created=0))
            (folder/'helper.json').write_text('{',encoding='utf-8')
            row=lifetime.receipt(folder)
            self.assertEqual(row['phase'],'running')
            self.assertEqual(row['lifecycle'],'unknown')


if __name__ == '__main__':
    unittest.main()
