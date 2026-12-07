"""The optimized peer path must prove the namespace before its first write."""
from datetime import datetime, timezone
import json
import os
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

import wevia_storage_peer as peer


def sftp_path(path):
    absolute = path.absolute().as_posix()
    return '/' + absolute if os.name == 'nt' else absolute


class PeerTransferTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.folder = self.root / 'receipts'
        self.folder.mkdir()
        self.src = self.root / 'input' / 'spaces ü; cat $(test).txt'
        self.src.parent.mkdir()
        self.src.write_bytes(b'original')
        self.dst = self.root / 'out'
        self.dst.mkdir()
        self.logfile = (self.folder / 'log').open('w+b', buffering=0)
        self.addCleanup(self.logfile.close)
        # Exercise both ends through pipes. A Python child provides Rclone's
        # immutable-copy contract without requiring a recent binary on PATH.
        helper = """import json,sys,wevia_storage as s,wevia_storage_peer as p
child = '''import json,os,pathlib,sys,time
a,b=map(pathlib.Path,sys.argv[1:3])
if (a.parent/'hold').exists():
    (a.parent/'started').write_text(str(os.getpid()))
    time.sleep(60)
try:
    with b.open('xb') as out: out.write(a.read_bytes())
except FileExistsError:
    print(json.dumps({'level':'error','msg':'immutable file modified'}),file=sys.stderr)
    sys.exit(1)
print(json.dumps({'level':'info','object':a.name,'msg':'copied'}),file=sys.stderr)
'''
s.Storage.command=lambda self,op,paths,flags:[sys.executable,'-c',child,*paths]
p.suitable_rclone=lambda *_:True
sys.exit(p.remote_copy(json.loads(sys.stdin.buffer.readline()),sys.stdin.buffer,sys.stdout.buffer))
"""
        self.plan = {'op': 'copy', 'source': sftp_path(self.src), 'folder': sftp_path(self.dst),
                     'target': sftp_path(self.dst / self.src.name), 'directory': False,
                     'rclone': 'unused', 'remote': 'unused', 'platform': 'windows' if os.name == 'nt' else 'linux',
                     'ssh': [sys.executable, '-B', '-c', helper],
                     'sourceStat': {'IsDir': False, 'Size': self.src.stat().st_size,
                                    'ModTime': datetime.fromtimestamp(self.src.stat().st_mtime, timezone.utc).isoformat()}}

    def check_proofs(self, plan, hello, cancel):
        proofs = hello['proofs']
        for path, (name, token) in zip((self.dst, self.src.parent), proofs):
            self.assertEqual((path / name).read_text(), token)
        name, token = proofs[0]
        challenge = self.dst / peer.challenge_path(name, plan['directory'])
        challenge.parent.mkdir(exist_ok=True)
        challenge.write_bytes(token[::-1].encode())
        return True

    def run_copy(self):
        return peer.run_peer(self.plan, self.folder, self.logfile)

    def test_copy_and_conflict_return_final_result_and_forward_file_details(self):
        with patch.object(peer, 'verify_paths', self.check_proofs):
            self.assertEqual(self.run_copy(), 'complete')
            target = self.dst / self.src.name
            self.assertEqual(target.read_bytes(), b'original')
            target.write_bytes(b'keep')
            self.assertEqual(self.src.read_bytes(), b'original')
            self.assertEqual(self.run_copy(), 'error')
            self.assertEqual(target.read_bytes(), b'keep')
            self.assertFalse(list(self.root.rglob('.wevia-path-*')))
            self.logfile.seek(0)
            logs = [json.loads(line) for line in self.logfile]
            self.assertTrue(any(entry.get('object') == self.src.name for entry in logs))
            self.assertTrue(any(entry.get('msg') == 'immutable file modified' for entry in logs))

    @unittest.skipIf(os.name == 'nt', 'POSIX creation modes')
    def test_sftp_creation_modes_are_respected(self):
        def restrictive(plan, hello, cancel):
            self.check_proofs(plan, hello, cancel)
            name, _ = hello['proofs'][0]
            path = self.dst / peer.challenge_path(name, False)
            path.chmod(0o400)
            return True
        with patch.object(peer, 'verify_paths', restrictive):
            self.assertIsNone(self.run_copy())
        self.assertFalse((self.dst / self.src.name).exists())
        self.assertFalse(list(self.root.rglob('.wevia-path-*')))

    def test_replacing_source_after_sftp_read_declines_before_writing(self):
        def replace_source(plan, hello, cancel):
            self.check_proofs(plan, hello, cancel)
            original = self.src.stat()
            replacement = self.src.with_suffix('.new')
            replacement.write_bytes(b'replaced')
            os.utime(replacement, ns=(original.st_atime_ns, original.st_mtime_ns))
            replacement.replace(self.src)
            return True
        with patch.object(peer, 'verify_paths', replace_source):
            self.assertIsNone(self.run_copy())
        self.assertFalse((self.dst / self.src.name).exists())

    def test_nested_encoded_name_selects_sftp_before_writing(self):
        source = self.src.parent / 'tree'
        nested = source / 'sub'
        nested.mkdir(parents=True)
        (nested / 'data！').touch()
        self.plan.update(source=sftp_path(source), target=sftp_path(self.dst / source.name), directory=True,
                         sourceStat={'IsDir': True, 'ModTime': datetime.fromtimestamp(
                             source.stat().st_mtime, timezone.utc).isoformat()})
        with patch.object(peer, 'verify_paths') as verify:
            self.assertIsNone(self.run_copy())
            verify.assert_not_called()
        self.assertFalse((self.dst / source.name).exists())

    def test_older_peer_protocol_falls_back_before_write_probe(self):
        self.plan['ssh'][-1] = self.plan['ssh'][-1].replace('p.suitable_rclone=', 'p.PROTOCOL=1\np.suitable_rclone=')
        with patch.object(peer, 'verify_paths') as verify:
            self.assertIsNone(self.run_copy())
            verify.assert_not_called()
        self.assertFalse((self.dst / self.src.name).exists())
        self.assertFalse(list(self.root.rglob('.wevia-path-*')))

    def test_different_sftp_namespace_falls_back_before_writing(self):
        with patch.object(peer, 'verify_paths', return_value=False):
            self.assertIsNone(self.run_copy())
        self.assertFalse((self.dst / self.src.name).exists())
        self.assertFalse(list(self.root.rglob('.wevia-path-*')))

    def test_cancel_stops_remote_child_and_cleans_markers(self):
        (self.src.parent / 'hold').touch()
        def cancel():
            deadline = time.monotonic() + 8
            while not (self.src.parent / 'started').exists() and time.monotonic() < deadline:
                time.sleep(.02)
            (self.folder / 'cancel').touch()
        thread = threading.Thread(target=cancel)
        with patch.object(peer, 'verify_paths', self.check_proofs):
            thread.start()
            try:
                self.assertEqual(self.run_copy(), 'cancelled')
            finally:
                thread.join()
        marker = self.src.parent / 'started'
        self.assertTrue(marker.exists())
        if os.name == 'posix':
            with self.assertRaises(ProcessLookupError):
                os.kill(int(marker.read_text()), 0)
        self.assertFalse((self.dst / self.src.name).exists())
        self.assertFalse(list(self.root.rglob('.wevia-path-*')))

    def test_existing_tree_including_links_is_left_for_the_sftp_copy(self):
        src = self.root / 'tree'
        src.mkdir()
        target = self.dst / 'tree'
        target.mkdir()
        existing = self.root / 'important'
        existing.write_bytes(b'keep')
        (target / 'data').write_bytes(b'existing')
        if os.name != 'nt':
            (target / 'child').symlink_to(existing)
            (target / 'dangling').symlink_to(self.root / 'gone')
        for op in ('copy', 'upload'):
            with self.subTest(op=op):
                request = dict(op=op, source=sftp_path(src), folder=sftp_path(self.dst),
                               target=sftp_path(target), directory=True)
                with patch.object(peer, 'suitable_rclone') as binary:
                    self.assertEqual(peer.remote_copy(request, None, None), 2)
                    binary.assert_not_called()
        self.assertEqual(existing.read_bytes(), b'keep')
        self.assertEqual((target / 'data').read_bytes(), b'existing')
        if os.name != 'nt':
            self.assertTrue((target / 'child').is_symlink())
            self.assertTrue((target / 'dangling').is_symlink())

    def test_overlap_confirmed_by_sftp_is_terminal(self):
        self.plan.update(folder=sftp_path(self.src.parent), target=sftp_path(self.src))
        with patch.object(peer, 'verify_paths', return_value=True):
            self.assertEqual(self.run_copy(), 'error')
        self.assertEqual(self.src.read_bytes(), b'original')
        self.assertFalse(list(self.root.rglob('.wevia-path-*')))

    def test_installed_helper_runs_through_platform_shell(self):
        rclone = shutil.which('rclone')
        if not peer.suitable_rclone(rclone, False):
            self.skipTest('需要 Rclone 1.76+ 验证实际复制')
        if os.name == 'nt':
            account = self.root / 'local app'
            settings = {'LOCALAPPDATA': str(account)}
            binding_dir = account / 'ClaudeWorkbench'
            shell = [os.environ['COMSPEC'], '/d', '/c']
        else:
            account = self.root / 'ssh home'
            settings = {'HOME': str(account)}
            binding_dir = account / '.local/share/claude-workbench'
            shell = ['/bin/sh', '-c']
        with patch.dict(os.environ, settings), patch.object(peer, 'HOME', binding_dir):
            peer.install_helper()
            self.plan.update(ssh=shell, rclone=rclone)
            with patch.object(peer, 'verify_paths', self.check_proofs):
                phase = self.run_copy()
            self.logfile.seek(0)
            self.assertEqual(phase, 'complete', self.logfile.read().decode(errors='replace'))
        self.assertEqual((self.dst / self.src.name).read_bytes(), self.src.read_bytes())

    def test_invalid_probe_cannot_choose_paths_for_the_controller(self):
        self.assertFalse(peer.verify_paths(self.plan, {'proofs': [['../other', '0' * 48]] * 2}, self.folder / 'cancel'))

    def test_read_only_sftp_cannot_delegate_writes_through_a_writable_shell(self):
        operations = []
        def read_only(command, cancel, limit=0):
            op = command[1]
            operations.append(op)
            if op == 'copyto':
                return None
            path = peer.native_path(command[-1].partition(':')[2])
            if '--tail=1' in command:
                return path.read_bytes()[-1:] + b':'
            return path.read_bytes()
        with patch.object(peer, 'probe', side_effect=read_only):
            self.assertIsNone(self.run_copy())
        self.assertEqual(operations, ['cat', 'cat', 'cat', 'copyto'])
        self.assertFalse((self.dst / self.src.name).exists())
        self.assertFalse(list(self.root.rglob('.wevia-path-*')))

    def test_old_rclone_declines_before_copy(self):
        with patch.object(subprocess, 'run', return_value=subprocess.CompletedProcess([], 0, b'rclone v1.60.0\n')):
            self.assertFalse(peer.suitable_rclone('rclone', False))
