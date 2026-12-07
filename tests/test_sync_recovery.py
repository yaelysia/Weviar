"""Durable sync checkpoints in disposable repositories; no model or real SSH."""
from pathlib import Path
import shutil
import unittest
from unittest.mock import patch

import bridge
import sync_merge as sync
from tests import test_dashboard as fixtures
import workbench as wb


class SyncRecoveryCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp()
        self.project=self.fixture.project_id;self.local=self.fixture.workspace;self.cloud=self.fixture.cloud
        self.rpc=patch.object(wb,'rpc',side_effect=self.fixture.capture);self.rpc.start()
        self.transfer=patch.object(bridge,'transfer',side_effect=self.fixture.transfer);self.transfer.start()

    def tearDown(self):
        self.transfer.stop();self.rpc.stop();self.fixture.tearDown()

    def resume(self):
        plan=sync.current(self.project)
        return sync.apply(self.project,plan['id'],plan['revision'])

    def test_large_upload_uses_transfer_and_rpc_carries_only_metadata(self):
        content = b'x' * (1024 * 1024 + 17)
        (self.local / 'src/asset.bin').write_bytes(content)
        plan = sync.prepare(self.project)
        capture = self.fixture.capture
        uploaded = []
        def transfer(source, destination, host):
            folder = self.fixture.base / 'control/snapshots' / Path(destination.rstrip('/')).name
            shutil.copytree(source, folder)
        def rpc(project, op, **values):
            if op == 'sync_apply':
                uploaded.extend(values['files'])
            if op == 'release':
                shutil.rmtree(self.fixture.base / 'control/snapshots' / values['snapshot'])
                return {'released': True}
            return capture(project, op, **values)
        with patch.object(bridge, 'transfer', side_effect=transfer), patch.object(wb, 'rpc', side_effect=rpc):
            sync.apply(self.project, plan['id'], plan['revision'])
        self.assertTrue(any(item.get('staged') for item in uploaded))
        self.assertFalse(any(item.get('content') for item in uploaded))
        self.assertEqual((self.cloud / 'src/asset.bin').read_bytes(), content)

    def test_permissions_failure_resumes_after_local_files_were_already_applied(self):
        plan=sync.prepare(self.project)
        with patch.object(bridge,'user_file_permissions',side_effect=OSError('permissions temporarily unavailable')):
            with self.assertRaisesRegex(ValueError,'permissions temporarily unavailable'):
                sync.apply(self.project,plan['id'],plan['revision'])
        failed=sync.current(self.project);identifier=failed['operation']['id']
        self.assertEqual(failed['operation']['stage'],'local_applied')
        self.assertEqual((self.local/'src/value.txt').read_text(),'v1')
        applied=self.resume()
        self.assertEqual(applied['operation']['id'],identifier)
        self.assertEqual(applied['operation']['stage'],'complete')
        self.assertEqual((wb.baseline_path(self.project)/'src/value.txt').read_text(),'v1')

    def test_interrupted_baseline_rename_is_restored_before_legacy_initialization(self):
        plan=sync.prepare(self.project);original=Path.rename
        def crash(path,target):
            if path.name=='next-baseline':raise SystemExit('simulated process exit')
            return original(path,target)
        with patch.object(Path,'rename',crash):
            with self.assertRaises(SystemExit):sync.apply(self.project,plan['id'],plan['revision'])
        self.assertFalse((wb.runtime_folder(self.project)/'baseline').exists())
        self.assertEqual(sync.current(self.project)['operation']['stage'],'baseline_pending')
        self.assertEqual(self.resume()['status'],'applied')
        self.assertEqual((wb.baseline_path(self.project)/'src/value.txt').read_text(),'v1')

    def test_published_baseline_recovers_ack_without_overwriting_subsequent_edits(self):
        plan=sync.prepare(self.project);original=shutil.rmtree
        def crash(path,*args,**kwargs):
            if Path(path).name=='previous-baseline':raise SystemExit('exit after baseline publication')
            return original(path,*args,**kwargs)
        with patch.object(shutil,'rmtree',side_effect=crash):
            with self.assertRaises(SystemExit):sync.apply(self.project,plan['id'],plan['revision'])
        (self.local/'src/value.txt').write_text('edit after completed write')
        with patch.object(wb,'rpc') as remote:
            self.assertEqual(self.resume()['status'],'applied');remote.assert_not_called()
        self.assertEqual((self.local/'src/value.txt').read_text(),'edit after completed write')
        self.assertEqual((wb.baseline_path(self.project)/'src/value.txt').read_text(),'v1')

    def test_resume_preserves_new_local_edits_and_keeps_journal(self):
        plan=sync.prepare(self.project)
        with patch.object(bridge,'user_file_permissions',side_effect=OSError('retry permissions')):
            with self.assertRaises(ValueError):sync.apply(self.project,plan['id'],plan['revision'])
        (self.local/'src/value.txt').write_text('new private edit')
        with self.assertRaisesRegex(ValueError,'本机文件在预览后有新改动'):self.resume()
        self.assertEqual((self.local/'src/value.txt').read_text(),'new private edit')
        old=sync.current(self.project);root,_=sync.load(self.project,old['id'])
        new=sync.prepare(self.project)
        self.assertTrue(root.is_dir())
        self.assertEqual(wb.read(root/'plan.json')['superseded_by'],new['id'])


if __name__=='__main__':unittest.main()
