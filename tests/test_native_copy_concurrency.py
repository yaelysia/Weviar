"""Exercise concurrent copy admission through the packaged Rust node and real Rclone workers."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import threading
import time
import unittest

from tests.test_native_http import NodeFixture


def copy_request(source, destination, *, source_device='local', target_device='local', directory=False):
    return {'action': 'storage-copy', 'directory': directory,
            'source': {'source': source_device, 'path': str(source)},
            'destination': {'source': target_device, 'path': str(destination)}}


class NativeCopyConcurrencyTest(NodeFixture, unittest.TestCase):
    def setUp(self):
        rclone = shutil.which('rclone')
        if not rclone:
            self.skipTest('requires the distribution Rclone')
        self.prepare(self.addCleanup)
        shutil.copy2(rclone, self.home / Path(rclone).name)
        self.folder = self.state / 'storage-transfers'
        self.root = self.state.parent / 'files'
        for name in ('source', 'left', 'right', 'third', 'cloud'):
            (self.root / name).mkdir(parents=True)
        self.large = self.root / 'source' / 'sample.bin'
        with self.large.open('wb') as output:
            output.truncate(4 * 1024 * 1024)
        (self.home / 'rclone.conf').write_text(
            f"[fixture]\ntype = alias\nremote = {self.root / 'cloud'}\n", encoding='utf-8')
        (self.state / 'updates/current.json').write_text(json.dumps({'slot': self.slot, 'version': '1.2.3'}))
        # Keep real workers in flight while checking admission and cancellation.
        self.start(RCLONE_BWLIMIT='32k', RCLONE_DISABLE='Copy')
        self.token = json.loads(self.await_get('/api/nodes', 200))['csrf']
        self.addCleanup(self.cancel_workers)

    def call(self, request):
        # Copy admission performs real Rclone preflight before returning a job.
        # Allow the same I/O window as the storage path fixtures, especially on
        # a cold Windows runner; timing out here also hides a late-created worker
        # from cleanup. Status and cancellation keep their short deadline.
        return self.action(request, self.token,
                           timeout=45 if request['action'] == 'storage-copy' else 3)

    def accepted(self, request):
        status, result = self.call(request)
        self.assertEqual(status, 200, result)
        return result

    def rejected(self, request, message):
        status, result = self.call(request)
        self.assertEqual(status, 400, result)
        self.assertIn(message, result['error'])

    def jobs(self):
        return {row['id']: row['phase'] for row in self.accepted({'action': 'storage-status'})['jobs']}

    def cancel_workers(self):
        jobs = self.jobs()
        running = {job for job, phase in jobs.items() if phase == 'running'}
        for job in running:
            self.accepted({'action': 'storage-cancel', 'job': job})
        until = time.monotonic() + 12
        while running and time.monotonic() < until:
            running.intersection_update(job for job, phase in self.jobs().items() if phase == 'running')
            if running:
                time.sleep(.05)
        self.assertFalse(running, 'detached copy workers should have stopped')

    def race(self, first, second, message):
        start = threading.Barrier(2)

        def submit(request):
            start.wait(timeout=5)
            return self.call(request)

        with ThreadPoolExecutor(2) as pool:
            replies = sorted(pool.map(submit, (first, second)), key=lambda item: item[0])
        self.assertEqual([status for status, _ in replies], [200, 400], replies)
        self.assertIn(message, replies[1][1]['error'])
        return replies[0][1]['job']

    def test_concurrent_requests_reserve_distinct_slots_and_keep_live_history(self):
        left = copy_request(self.large, self.root / 'left')
        first = self.race(left, left, '重叠')
        # Populate newer completed receipts so the original, still active worker
        # falls beyond the history limit before the following admissions.
        latest = time.time() + 1
        for i in range(12):
            receipt = self.folder / f'{i:032x}'
            receipt.mkdir()
            (receipt / 'job.json').write_text(json.dumps({'phase': 'complete', 'created': latest + i}))
        second = self.race(copy_request(self.large, self.root / 'right'),
                           copy_request(self.large, self.root / 'third'), '最多同时进行 2 个')
        jobs = self.jobs()
        self.assertEqual({key for key, phase in jobs.items() if phase == 'running'}, {first, second})
        self.assertFalse((self.folder / f'{0:032x}').exists())
        for action in ('update-install', 'node-restart'):
            self.rejected({'action': action}, '复制操作结束')
        self.accepted({'action': 'storage-cancel', 'job': second})
        deadline = time.monotonic() + 10
        while self.jobs()[second] == 'running' and time.monotonic() < deadline:
            time.sleep(.05)
        jobs = self.jobs()
        self.assertEqual((jobs[first], jobs[second]), ('running', 'cancelled'))
        self.rejected({'action': 'update-install'}, '复制操作结束')

    def test_source_and_target_conflicts_in_both_directions(self):
        source = self.large.parent
        (self.root / 'left' / source.name / 'child').mkdir(parents=True)
        child = self.root / 'left' / source.name / 'child' / 'item'
        child.touch()
        self.accepted(copy_request(source, self.root / 'left', directory=True))
        # The running target is left/source. Overlap is component-aware in
        # both directions, including a new write into the running source.
        parent_name = self.root / 'third' / 'left'
        parent_name.mkdir()
        for src, dst in [(source, self.root / 'left'),
                         (parent_name, self.root),
                         (self.large, child.parent),
                         (child, self.root / 'third'),
                         (child, source)]:
            with self.subTest(source=src.name, target=dst.name):
                self.rejected(copy_request(src, dst, directory=src.is_dir()), '正在进行的复制任务重叠')
        unrelated = self.root / 'right' / 'item'
        unrelated.touch()
        self.rejected(copy_request(unrelated, source), '重叠')
        if os.name == 'nt':
            case_variant = self.root / 'third' / source.name.upper()
            case_variant.mkdir()
            self.rejected(copy_request(case_variant, self.root / 'LEFT', directory=True), '重叠')

    @unittest.skipUnless(os.name == 'posix', 'uses a POSIX control character and directory symlinks')
    def test_encoded_reservations_use_rclone_physical_names_and_follow_alias_parents(self):
        real = self.root / 'source' / 'tree\nfolder'
        real.mkdir()
        shortcut = self.root / 'shortcut'
        shortcut.symlink_to(real, target_is_directory=True)
        self.rejected(copy_request(self.root / 'source' / 'tree␊folder', shortcut, directory=True),
                      '源和目标重叠')

        raw = self.root / 'source' / 'note\nfile'
        raw.write_bytes(b'encoded file')
        job = self.accepted(copy_request(self.root / 'source' / 'note␊file', self.root / 'right'))['job']
        until = time.monotonic() + 10
        while self.jobs()[job] == 'running' and time.monotonic() < until:
            time.sleep(.05)
        self.assertEqual(self.jobs()[job], 'complete')
        self.assertEqual((self.root / 'right' / raw.name).read_bytes(), raw.read_bytes())

        cloud = self.root / 'cloud'
        custom = cloud / 'folder？'
        custom.mkdir()
        (self.root / 'custom-shortcut').symlink_to(custom, target_is_directory=True)
        with (self.home / 'rclone.conf').open('a', encoding='utf-8') as conf:
            conf.write(f'[disk]\ntype = local\nencoding = Slash,Dot,Question\n'
                       f'[linked]\ntype = alias\nremote = disk:{cloud}\n')
        self.rejected(copy_request('folder?', self.root / 'custom-shortcut',
                                   source_device='remote/linked', directory=True), '源和目标重叠')

    def test_cloud_direction_and_old_receipts(self):
        (self.root / 'cloud' / 'other').touch()
        self.accepted(copy_request(self.large, '', target_device='remote/fixture'))
        self.rejected(copy_request('other', self.root / 'right', source_device='remote/fixture'),
                      '云盘 fixture')
        # Rewrite only the receipt format of this running worker. It still owns
        # its lock, exactly as an existing worker would after a node upgrade.
        job, = self.jobs()
        path = self.folder / job / 'job.json'
        deadline = time.monotonic() + 8
        while True:
            row = json.loads(path.read_bytes())
            if row.get('started'):
                break
            self.assertLess(time.monotonic(), deadline, 'copy worker did not start')
            time.sleep(.05)
        del row['source_identity'], row['target_identity']
        temp = path.with_suffix('.tmp')
        temp.write_text(json.dumps(row), encoding='utf-8')
        temp.replace(path)
        self.rejected(copy_request(self.large, self.root / 'right'), '无法确定运行中复制任务的路径')
        self.assertEqual(self.jobs(), {job: 'running'})

    def test_live_worker_keeps_reservation_and_can_cancel_without_a_readable_receipt(self):
        job = self.accepted(copy_request(self.large, self.root / 'left'))['job']
        path = self.folder / job / 'job.json'
        deadline = time.monotonic() + 8
        while not json.loads(path.read_bytes()).get('started'):
            self.assertLess(time.monotonic(), deadline, 'copy worker did not start')
            time.sleep(.05)
        for broken in (b'{', b'{}', b'{"phase":"unknown"}', None):
            with self.subTest(receipt=broken):
                if broken is None:
                    path.unlink()
                else:
                    path.write_bytes(broken)
                self.assertEqual(self.jobs(), {job: 'running'})
                self.rejected(copy_request(self.large, self.root / 'right'), '无法确定运行中复制任务的路径')
                self.rejected({'action': 'update-install'}, '复制操作结束')
        self.accepted({'action': 'storage-cancel', 'job': job})
        deadline = time.monotonic() + 10
        while self.jobs().get(job) == 'running':
            self.assertLess(time.monotonic(), deadline, 'worker did not cancel')
            time.sleep(.05)
        self.assertEqual(self.jobs().get(job), 'cancelled')


class NativeLocalConfigurationTest(NodeFixture, unittest.TestCase):
    """Bare OS paths inherit both Rclone's [local] settings and its environment."""

    def check_encoding(self, from_env):
        rclone = shutil.which('rclone')
        if not rclone:
            self.skipTest('requires the distribution Rclone')
        self.prepare(self.addCleanup)
        shutil.copy2(rclone, self.home / Path(rclone).name)
        (self.state / 'updates/current.json').write_text(json.dumps({'slot': self.slot, 'version': '1.2.3'}))
        folder = self.state.parent / 'files'
        destination = self.state.parent / 'out'
        folder.mkdir()
        destination.mkdir()
        disk_name = 'token；leaf'
        display_name = 'token;leaf'
        (folder / disk_name).write_bytes(b'local config fixture')
        config = self.home / 'rclone.conf'
        config.touch()
        encoding = 'Slash,Dot,Semicolon'
        self.start(**({'RCLONE_CONFIG_LOCAL_ENCODING': encoding} if from_env else {}))
        token = json.loads(self.await_get('/api/nodes', 200))['csrf']

        def accepted(op):
            status, result = self.action(op, token)
            self.assertEqual(status, 200, result)
            return result

        def names():
            page = accepted({'action': 'storage-browse', 'location': {'source': 'local', 'path': str(folder)}})
            return [entry['name'] for entry in page['entries']]

        if not from_env:
            self.assertEqual(names(), [disk_name])
            config.write_text(f'[local]\ntype = local\nencoding = {encoding}\n')
        self.assertEqual(names(), [display_name])
        job = accepted(copy_request(folder / display_name, destination))['job']
        deadline = time.monotonic() + 12
        while True:
            row = next(j for j in accepted({'action': 'storage-status'})['jobs'] if j['id'] == job)
            if row['phase'] != 'running':
                break
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.05)
        self.assertEqual(row['phase'], 'complete', row)
        self.assertEqual((destination / disk_name).read_bytes(), b'local config fixture')
        if not from_env:
            config.write_text('')
            self.assertEqual(names(), [disk_name])

    def test_bare_local_file_configuration_replaces_cached_native_view(self):
        self.check_encoding(False)

    def test_bare_local_environment_configuration(self):
        self.check_encoding(True)
