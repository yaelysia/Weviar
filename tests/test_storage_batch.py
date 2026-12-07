"""The archive route only admits supported uploads and uses the normal immutable copy."""
from io import BytesIO
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import wevia_storage_batch as batch


class BatchTest(unittest.TestCase):
    def setUp(self):
        sandbox = tempfile.TemporaryDirectory()
        self.addCleanup(sandbox.cleanup)
        self.root = Path(sandbox.name)
        self.job = self.root / 'job'
        self.source = self.root / '项目'
        self.job.mkdir()
        self.source.mkdir()

    def test_small_special_or_mixed_directories_fall_back(self):
        src = self.source
        cancel = self.job / 'cancel'
        for name in ('a', 'b'):
            (src / name).touch()
        self.assertIsNone(batch.source_manifest(src, cancel))
        with patch.object(batch, 'MIN_FILES', 2), patch.object(batch, 'MAX_FILE_BYTES', 4):
            self.assertEqual(batch.source_manifest(src, cancel), {'a': 0, 'b': 0})
            (src / 'b').write_bytes(b'large')
            self.assertIsNone(batch.source_manifest(src, cancel))
            (src / 'b').write_bytes(b'')
            cancel.touch()
            self.assertIsNone(batch.source_manifest(src, cancel))
            cancel.unlink()
            with patch.object(batch, 'MAX_ENTRIES', 1):
                self.assertIsNone(batch.source_manifest(src, cancel))
            if os.name != 'nt':
                (src / 'outside').symlink_to(self.root)
                self.assertIsNone(batch.source_manifest(src, cancel))

    def test_receive_checks_framing_and_validates_before_copy(self):
        contents = BytesIO()
        with zipfile.ZipFile(contents, 'w') as archive:
            archive.writestr('../outside', 'invalid')
        payload = contents.getvalue()
        for size in (0, batch.MAX_ARCHIVE_BYTES + 1, True, len(payload) + 1, len(payload)):
            with self.subTest(size=size), tempfile.TemporaryDirectory(dir=self.job) as staging:
                with self.assertRaises(ValueError):
                    batch.receive_upload(BytesIO(payload), size, staging)
        self.assertFalse((self.job / 'outside').exists())
        contents = BytesIO()
        with zipfile.ZipFile(contents, 'w') as archive:
            entry = zipfile.ZipInfo('link')
            entry.create_system = 3
            entry.external_attr = (stat.S_IFLNK | 0o777) << 16
            archive.writestr(entry, 'another-file')
        payload = contents.getvalue()
        with self.assertRaises(ValueError):
            batch.receive_upload(BytesIO(payload), len(payload), self.job)

    def test_archive_rejects_names_that_collide_on_the_destination(self):
        path = self.root / 'names.zip'
        for names in (('Item', 'item'), ('é', 'e\u0301'), ('A/first', 'a/second'),
                      ('A', 'A/file'), ('A/file', 'A')):
            with zipfile.ZipFile(path, 'w') as archive:
                for name in names:
                    archive.writestr(name, b'')
            with self.assertRaises(ValueError):
                batch.archive_manifest(path)

    def test_growing_source_cannot_exceed_staging_space_limit(self):
        path = self.job / 'files.zip'
        real_popen = subprocess.Popen
        def producer(command, **kwargs):
            return real_popen([sys.executable, '-c', "import sys; sys.stdout.buffer.write(b'x' * 8192)"], **kwargs)
        with patch.object(batch, 'MAX_ARCHIVE_BYTES', 1024), patch.object(subprocess, 'Popen', producer):
            self.assertFalse(batch.pack('source', 'rclone', path, self.job / 'cancel'))
        self.assertLessEqual(path.stat().st_size, 1024)

    def test_user_options_and_unavailable_archiver_fall_back(self):
        plan = {'rclone': str(self.root / 'missing-rclone'), 'source': str(self.source)}
        (self.source / 'a').touch()
        with patch.object(batch, 'MIN_FILES', 1):
            with patch.dict(os.environ, RCLONE_EXCLUDE='a'), patch.object(batch, 'pack') as pack:
                with batch.prepare_upload(plan, self.job) as result:
                    self.assertIsNone(result)
                pack.assert_not_called()
            with batch.prepare_upload(plan, self.job) as result:
                self.assertIsNone(result)

    def test_native_archive_copy_preserves_files_and_reports_conflicts(self):
        exe = shutil.which('rclone')
        if not exe or subprocess.run([exe, 'archive', 'create', '--help'], capture_output=True).returncode:
            self.skipTest('Requires Rclone archive create')
        src = self.source
        (src / 'empty').mkdir()
        (src / 'nested').mkdir()
        timestamp = 1710000001
        for name, data in (('nested/数据.txt', b'test'), ('existing', b'other'), ('example.zip', b'plain file')):
            f = src / name
            f.write_bytes(data)
            os.utime(f, (timestamp, timestamp))
        output = self.root / 'output'
        output.mkdir()
        (output / 'existing').write_bytes(b'keep')
        plan = {'rclone': exe, 'source': str(src)}
        with patch.dict(os.environ, RCLONE_CONFIG=str(self.root / 'empty.conf')), patch.object(batch, 'MIN_FILES', 3):
            entries = batch.upload_manifest(plan, self.job)
            (src / 'added-after-probe').touch()
            with batch.prepare_upload(plan, self.job, entries) as changed:
                self.assertIsNone(changed)
            (src / 'added-after-probe').unlink()
            with batch.prepare_upload(plan, self.job, entries) as path:
                self.assertIsNotNone(path)
                # Bytes following the frame stay available for cancellation or the next command.
                stream = BytesIO(path.read_bytes() + b'control')
                with tempfile.TemporaryDirectory(dir=self.root) as staging:
                    source_arg = batch.receive_upload(stream, path.stat().st_size, staging)
                    self.assertEqual(stream.read(), b'control')
                    result = subprocess.run([exe, 'copy', '--immutable', '--ignore-times', '--inplace=false',
                                             '--retries=1', '--create-empty-src-dirs', '--use-json-log', '--',
                                             source_arg, str(output)], capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(any('immutable file modified' in json.loads(line)['msg']
                            for line in result.stderr.splitlines()))
        self.assertEqual((output / 'existing').read_bytes(), b'keep')
        self.assertEqual((output / 'nested/数据.txt').read_bytes(), b'test')
        self.assertEqual((output / 'nested/数据.txt').stat().st_mtime, timestamp)
        self.assertEqual((output / 'example.zip').read_bytes(), b'plain file')
        self.assertTrue((output / 'empty').is_dir())
        self.assertEqual(list(self.job.iterdir()), [])
