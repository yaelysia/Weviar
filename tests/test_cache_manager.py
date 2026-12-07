from contextlib import contextmanager
from pathlib import Path
import threading
import time
import unittest
from unittest.mock import patch

import bridge
import cache_manager as cache
import fixed_data
from tests import test_dashboard as fixtures
import workbench as wb


class CacheCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp();self.project=self.fixture.project_id
        self.runtime=wb.runtime_folder(self.project)

    def tearDown(self):
        for _ in range(500):
            if self.project not in cache.RUNNING:break
            time.sleep(.01)
        self.fixture.tearDown()

    def job(self,status='completed',legacy=False):
        id='j_'+'a'*24;root=(wb.folder(self.project) if legacy else self.runtime)/'validations'/id
        (root/'snapshot').mkdir(parents=True);(root/'snapshot'/'code.py').write_text('old code\n')
        (root/'worker.log').write_text('preserve log\n');bridge.save(root/'request.json',{'fixture':True})
        bridge.save(root/'status.json',{'id':id,'created_at':wb.now(),'status':status,'result':{'passed':True}})
        return root

    def entry(self,kind):return next(row for row in cache.inventory(self.project)['entries'] if row['kind']==kind)

    def version(self):
        path=self.runtime/'fixed-data'/('a'*64);(path/'data').mkdir(parents=True)
        (path/'data'/'input.json').write_text('{}');bridge.save(path/'metadata.json',{})
        return path

    def test_cleanup_only_removes_completed_snapshot_preserving_results_and_sources(self):
        root=self.job(legacy=True);entry=self.entry('validation');self.assertTrue(entry['cleanable'])
        before=bridge.manifest(self.fixture.workspace);cache.remove(self.project,entry)
        self.assertFalse((root/'snapshot').exists());self.assertEqual((root/'worker.log').read_text(),'preserve log\n')
        self.assertEqual(wb.read(root/'status.json')['result'],{'passed':True})
        self.assertEqual(bridge.manifest(self.fixture.workspace),before)

    def test_active_job_pending_release_and_runner_lock_are_protected(self):
        root=self.job();entry=self.entry('validation')
        bridge.save(root/'status.json',{**wb.read(root/'status.json'),'status':'working'})
        with self.assertRaisesRegex(ValueError,'仍在运行'):cache.remove(self.project,entry)
        bridge.save(root/'status.json',{**wb.read(root/'status.json'),'status':'completed'})
        (root/'snapshot.pending.json').write_text('{}')
        self.assertFalse(self.entry('validation')['cleanable'])
        with self.assertRaisesRegex(ValueError,'待释放'):cache.remove(self.project,entry)
        (root/'snapshot.pending.json').unlink()
        with wb.job_lock(root):
            with self.assertRaisesRegex(ValueError,'持有'):cache.remove(self.project,entry)
        self.assertTrue((root/'snapshot').exists())

    def test_fixed_data_cleanup_obeys_full_lifetime_lease(self):
        version=self.version();entry=self.entry('fixed_data');self.assertTrue(entry['cleanable'])
        @contextmanager
        def mounted(*args):yield {'fixture':True}
        with patch.object(fixed_data,'_mounted',mounted),fixed_data.mounted(None,None,version.parent):
            with self.assertRaisesRegex(ValueError,'使用者'):cache.remove(self.project,entry)
        cache.remove(self.project,entry);self.assertFalse(version.exists())

    def test_active_validations_protect_fixed_cache_and_new_current_preview_is_rechecked(self):
        version=self.version();self.job('working');self.assertFalse(self.entry('fixed_data')['cleanable'])
        plan=self.runtime/'sync-plans'/('m_'+'b'*24);plan.mkdir(parents=True)
        bridge.save(plan/'plan.json',{'id':plan.name,'status':'applied'})
        entry=self.entry('sync_plan');self.assertTrue(entry['cleanable'])
        bridge.save(wb.folder(self.project)/'sync.json',{'id':plan.name})
        with self.assertRaisesRegex(ValueError,'当前同步'):cache.remove(self.project,entry)
        self.assertTrue(plan.exists());self.assertTrue(version.exists())

    def test_symlinks_and_unknown_materials_never_widen_cleanup(self):
        outside=self.fixture.workspace/'preserve';outside.mkdir();(outside/'data').write_text('keep')
        (self.runtime/'source-cache').symlink_to(outside,target_is_directory=True)
        (self.runtime/'repairs').mkdir();(self.runtime/'repairs'/'unknown').write_text('keep')
        report=cache.inventory(self.project)
        self.assertFalse(any(row['cleanable'] for row in report['entries']))
        entry=next(row for row in report['entries'] if row['kind']=='source_cache')
        with self.assertRaisesRegex(ValueError,'符号链接'):cache.remove(self.project,entry)
        self.assertEqual((outside/'data').read_text(),'keep')

    def test_async_scan_and_cleanup_revision_validation(self):
        self.job();started=threading.Event();release=threading.Event();original=cache.inventory
        def slow(*args):started.set();release.wait(3);return original(*args)
        with patch.object(cache,'inventory',side_effect=slow):
            queued=cache.start(self.project);self.assertTrue(started.wait(2));self.assertTrue(queued['busy'])
            self.assertEqual(cache.start(self.project)['operation_id'],queued['operation_id'])
            release.set()
            for _ in range(300):
                if self.project not in cache.RUNNING:break
                time.sleep(.01)
        report=cache.status(self.project)['report'];entry=next(row for row in report['entries'] if row['kind']=='validation')
        with self.assertRaisesRegex(ValueError,'列表已更新'):cache.start(self.project,'clean','wrong',[entry['id']])
        cache.start(self.project,'clean',report['revision'],[entry['id']])
        for _ in range(300):
            if self.project not in cache.RUNNING:break
            time.sleep(.01)
        self.assertEqual(cache.status(self.project)['removed'],[entry['name']])
        self.assertEqual(cache.status(self.project)['skipped'],[])

    def test_service_restart_keeps_last_inventory_and_reports_interruption(self):
        report=cache.inventory(self.project)
        cache.publish(self.project,report=report,busy=True,pid=99999999,process_stamp='lost',removed=['already removed'])
        value=cache.status(self.project);self.assertFalse(value['busy']);self.assertEqual(value['report'],report)
        self.assertEqual(value['removed'],['already removed']);self.assertEqual(value['stage'],'interrupted')


if __name__=='__main__':unittest.main()
