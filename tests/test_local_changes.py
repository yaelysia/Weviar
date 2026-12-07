"""Local visibility and reviewed two-way sync checks, without SSH or models."""
import fcntl
from pathlib import Path
import unittest
from unittest.mock import patch

import bridge
import live_updates as live
import local_changes
import sync_merge as sync
from tests import test_dashboard as fixtures
import workbench as wb


class LocalChangesCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp();self.project=self.fixture.project_id

    def tearDown(self):self.fixture.tearDown()

    def test_local_only_documents_are_visible_without_ssh_and_refresh_without_rehashing(self):
        for path in ('src/CODEX_HANDOFF.md','src/docs/notes.md'):
            self.fixture.merge_inputs(path,'old\n','local document\n','old\n')
        with patch.object(wb,'rpc') as remote:
            first=local_changes.current(self.project,force=True)
            self.assertEqual([r['path'] for r in first['files']],['src/CODEX_HANDOFF.md','src/docs/notes.md'])
            with patch.object(bridge,'fingerprint',wraps=bridge.fingerprint) as fingerprint:
                self.assertEqual(local_changes.current(self.project,force=True),first)
                fingerprint.assert_not_called()
            remote.assert_not_called()
        view=live.ProjectView(self.project);view.refresh()
        (self.fixture.workspace/'src/CODEX_HANDOFF.md').write_text('changed again\n')
        (self.fixture.workspace/'src/added.md').write_text('new\n')
        with patch.object(local_changes,'INTERVAL',0):
            local_changes.current(self.project,force=True)
        kind,update=view.refresh();self.assertEqual(kind,'update')
        self.assertIn('src/added.md',[r['path'] for r in update['local_changes']['files']])

    def test_local_scope_excludes_fixed_data_references_and_environment(self):
        (self.fixture.workspace/'fixed').mkdir()
        source = self.fixture.workspace.parent / 'sample-reference.py'
        source.write_text('# example reference\n', encoding='utf-8')
        config = wb.config(self.project)
        config.update(data_paths=['fixed'], reference_files={'src/reference.py': str(source)})
        wb.save_config(self.project, config)
        for name in ('fixed/large.json','src/reference.py','src/.env.secret','src/__pycache__/cache.pyc'):
            self.fixture.merge_inputs(name,'old','new','old')
        self.fixture.merge_inputs('src/deleted.txt','base',None,'base')
        self.assertEqual(local_changes.current(self.project,force=True)['files'],[{'path':'src/deleted.txt','status':'deleted'}])

    def test_scanning_does_not_block_on_an_in_progress_sync(self):
        previous=local_changes.current(self.project,force=True)
        with (wb.runtime_folder(self.project)/'sync.lock').open('a') as lock:
            fcntl.flock(lock,fcntl.LOCK_EX)
            self.assertEqual(local_changes.current(self.project,force=True),previous)

    def test_preview_handles_local_add_delete_binary_and_modes_without_writing_until_apply(self):
        values=[('src/local.md','old','local','old'),('src/new.txt',None,'new',None),
                ('src/deleted.txt','old',None,'old'),('src/binary.bin',b'\0old',b'\0new',b'\0old'),
                ('src/script.sh','echo hi','echo hi','echo hi')]
        for args in values:self.fixture.merge_inputs(*args)
        (self.fixture.workspace/'src/script.sh').chmod(0o755)
        with patch.object(wb,'rpc',side_effect=self.fixture.capture),patch.object(bridge,'transfer',side_effect=self.fixture.transfer):
            plan=sync.prepare(self.project)
            rows={r['path']:r for r in plan['files']}
            for path,*_ in values:
                self.assertIn(path,rows)
                self.assertEqual(rows[path]['resolution'],'permissions' if path=='src/script.sh' else 'local')
            self.assertTrue(plan['bidirectional']);self.assertEqual((self.fixture.cloud/'src/local.md').read_text(),'old')
            self.assertNotIn('src/local.md',wb.read(wb.folder(self.project)/'changes.json'))
            sync.apply(self.project,plan['id'],plan['revision'])
        self.assertEqual((self.fixture.cloud/'src/local.md').read_text(),'local')
        self.assertEqual((self.fixture.cloud/'src/new.txt').read_text(),'new')
        self.assertFalse((self.fixture.cloud/'src/deleted.txt').exists())
        self.assertEqual((self.fixture.cloud/'src/binary.bin').read_bytes(),b'\0new')
        self.assertTrue((self.fixture.cloud/'src/script.sh').stat().st_mode&0o111)
        self.assertEqual(local_changes.current(self.project,force=True)['files'],[])


if __name__=='__main__':unittest.main()
