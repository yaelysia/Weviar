"""Independent sync task state, cancellation and interrupted-operation recovery."""
from pathlib import Path
import unittest
import subprocess
import sys
import time
from unittest.mock import patch

import bridge
import sync_tasks as tasks
import sync_merge as sync
from tests import test_dashboard as fixtures
import workbench as wb
import dashboard as ui
import live_updates as live
import threading
import json
from urllib.request import Request,urlopen


class SyncTasksCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp();self.project=self.fixture.project_id
        self.rpc=patch.object(wb,'rpc',side_effect=self.fixture.capture);self.rpc.start()
        self.transfer=patch.object(bridge,'transfer',side_effect=self.fixture.transfer);self.transfer.start()
        self.spawn_patch=patch.object(tasks,'spawn');self.spawn=self.spawn_patch.start()

    def tearDown(self):self.spawn_patch.stop();self.transfer.stop();self.rpc.stop();self.fixture.tearDown()

    def test_start_returns_immediately_and_worker_publishes_persisted_result(self):
        task=tasks.start(self.project,'prepare');self.assertEqual(task['status'],'queued')
        self.assertIsNone(sync.current(self.project))
        same=tasks.start(self.project,'prepare');self.assertEqual(same['id'],task['id'])
        tasks.run(self.project,task['id'])
        value=tasks.status(self.project,task['id']);self.assertEqual(value['status'],'complete')
        self.assertEqual(value['result']['plan']['id'],sync.current(self.project)['id'])
        self.assertIsNone(value.get('snapshot'));self.assertNotIn('result',tasks.latest(self.project))

    def test_readonly_cancellation_changes_no_project_or_common_baseline(self):
        before=bridge.manifest(self.fixture.workspace);base=bridge.manifest(wb.baseline_path(self.project))
        task=tasks.start(self.project,'prepare');tasks.cancel(self.project,task['id']);tasks.run(self.project,task['id'])
        self.assertEqual(tasks.status(self.project,task['id'])['status'],'cancelled')
        self.assertEqual(bridge.manifest(self.fixture.workspace),before)
        self.assertEqual(bridge.manifest(wb.baseline_path(self.project)),base)

    def test_readonly_transport_failure_retries_and_can_be_cancelled(self):
        task=tasks.start(self.project,'refresh')
        with patch.object(wb,'refresh_changes',side_effect=subprocess.SubprocessError('SSH timeout')):tasks.run(self.project,task['id'])
        value=tasks.status(self.project,task['id']);self.assertEqual(value['status'],'retry_wait')
        tasks.write(self.project,task['id'],retry_after=0)
        with patch.object(tasks,'alive',return_value=False):tasks.reconcile()
        self.assertEqual(tasks.status(self.project,task['id'])['status'],'queued')
        self.assertEqual(self.spawn.call_args.kwargs,{'resume':False})
        tasks.run(self.project,task['id']);self.assertEqual(tasks.status(self.project,task['id'])['status'],'complete')
        other=tasks.start(self.project,'prepare')
        with patch.object(sync,'prepare',side_effect=subprocess.SubprocessError('SSH timeout')):tasks.run(self.project,other['id'])
        self.assertEqual(tasks.cancel(self.project,other['id'])['status'],'cancelled')

    def test_remote_version_error_is_not_misclassified_as_ssh_transport_failure(self):
        task=tasks.start(self.project,'prepare')
        with patch.object(sync,'prepare',side_effect=RuntimeError('SSH capture 失败，退出码 1：Git 状态已变化，请重新扫描')):tasks.run(self.project,task['id'])
        self.assertEqual(tasks.status(self.project,task['id'])['status'],'error')

    def test_cancellation_during_capture_releases_snapshot(self):
        task=tasks.start(self.project,'prepare')
        def capture(project,operation,**values):
            result=self.fixture.capture(project,operation,**values)
            if operation=='capture':tasks.cancel(project,task['id'])
            return result
        with patch.object(wb,'rpc',side_effect=capture):tasks.run(self.project,task['id'])
        value=tasks.status(self.project,task['id']);self.assertEqual(value['status'],'cancelled');self.assertIsNone(value.get('snapshot'))

    def test_apply_worker_survives_restart_by_reusing_operation_identity(self):
        plan=sync.prepare(self.project);task=tasks.start(self.project,'apply',{'plan':plan['id'],'revision':plan['revision']})
        with patch.object(bridge,'user_file_permissions',side_effect=SystemExit('hard exit')):
            with self.assertRaises(SystemExit):tasks.run(self.project,task['id'])
        persisted=tasks.status(self.project,task['id']);self.assertEqual(persisted['status'],'working')
        tasks.write(self.project,task['id'],created_at='2020-01-01T00:00:00+00:00')
        with patch.object(tasks,'alive',return_value=False) as alive:tasks.reconcile()
        self.assertTrue(tasks.status(self.project,task['id'])['recovery_attempted'])
        self.spawn.assert_called_with(self.project,task['id'],resume=True)
        tasks.run(self.project,task['id'],resume=True)
        self.assertEqual(tasks.status(self.project,task['id'])['result']['plan']['status'],'applied')
        self.assertEqual((self.fixture.workspace/'src/value.txt').read_text(),'v1')

    def test_write_task_is_not_cancelled_midway_or_replayed_as_git_after_exit(self):
        plan=sync.prepare(self.project);task=tasks.start(self.project,'git',{'plan':plan['id'],'revision':plan['revision']})
        with self.assertRaisesRegex(ValueError,'不能在中途取消'):tasks.cancel(self.project,task['id'])
        tasks.write(self.project,task['id'],status='working',created_at='2020-01-01T00:00:00+00:00')
        with patch.object(tasks,'alive',return_value=False):tasks.reconcile()
        self.assertEqual(tasks.status(self.project,task['id'])['status'],'error')

    def test_local_patch_rejection_is_not_retried_as_network_failure(self):
        plan = sync.prepare(self.project)
        task = tasks.start(self.project,'apply',{'plan':plan['id'],'revision':plan['revision']})
        def reject(*args):
            try:
                raise subprocess.CalledProcessError(1, ['git','apply','--check'])
            except subprocess.CalledProcessError as error:
                raise ValueError('补丁不适用') from error
        operation = dict(plan, operation={'task_id':task['id']})
        with patch.object(sync, 'apply', side_effect=reject), patch.object(sync, 'current', return_value=operation):
            tasks.run(self.project,task['id'])
        value = tasks.status(self.project,task['id'])
        self.assertEqual(value['status'],'error')
        self.assertEqual(value['error'],'补丁不适用')
        self.assertTrue(tasks.transport_failure(ConnectionResetError()))

    def test_transport_failure_waits_and_can_resume_without_model_messages(self):
        plan=sync.prepare(self.project);task=tasks.start(self.project,'apply',{'plan':plan['id'],'revision':plan['revision']})
        original=self.fixture.capture
        def broken(project,op,**values):
            if op=='sync_apply':raise subprocess.SubprocessError('SSH connection lost')
            return original(project,op,**values)
        with patch.object(wb,'rpc',side_effect=broken):tasks.run(self.project,task['id'])
        self.assertEqual(tasks.status(self.project,task['id'])['status'],'retry_wait')
        tasks.write(self.project,task['id'],retry_after=0)
        with patch.object(tasks,'alive',return_value=False):tasks.reconcile()
        self.spawn.assert_called_with(self.project,task['id'],resume=True)
        tasks.run(self.project,task['id'],resume=True)
        self.assertEqual(tasks.status(self.project,task['id'])['status'],'complete')

    def test_real_independent_worker_uses_the_recorded_state_directory(self):
        task=tasks.start(self.project,'prepare');tasks.cancel(self.project,task['id'])
        process=subprocess.Popen([sys.executable,'-B',str(Path(tasks.__file__).resolve()),'run',self.project,task['id'],'--state-root',str(wb.STATE)],stdout=subprocess.PIPE,stderr=subprocess.PIPE,start_new_session=True)
        stdout,stderr=process.communicate(timeout=10)
        self.assertEqual(process.returncode,0,stderr.decode())
        self.assertEqual(tasks.status(self.project,task['id'])['status'],'cancelled')

    def test_http_accepts_task_before_running_and_sse_observes_progress(self):
        server=ui.ThreadingHTTPServer(('127.0.0.1',0),ui.Handler);thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
        base='http://127.0.0.1:'+str(server.server_address[1]);view=live.ProjectView(self.project);view.refresh()
        server.console_credential = 'fixture-console-credential'
        headers = {'Content-Type':'application/json','X-Workspace-Token':ui.CSRF,
                   'X-Wevia-Console':server.console_credential,'Origin':base.replace('http:', 'https:')}
        try:
            request=Request(base+'/api/sync-tasks',data=json.dumps({'id':self.project,'kind':'prepare'}).encode(),headers=headers)
            with urlopen(request) as response:
                self.assertEqual(response.status,202);task=json.load(response)['task']
            self.assertEqual(view.refresh()[1]['sync_task']['id'],task['id'])
            self.assertIsNone(sync.current(self.project));tasks.run(self.project,task['id'])
            with urlopen(Request(base+'/api/sync-tasks?id='+self.project+'&task='+task['id'], headers=headers)) as response:
                self.assertEqual(json.load(response)['task']['result']['plan']['status'],'review')
        finally:server.shutdown();server.server_close();thread.join()


if __name__=='__main__':unittest.main()
