"""Regression tests for the four audited failures. No Claude/SSH requests."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import threading
import time
import unittest
from unittest.mock import patch

import bridge
import remote_session as remote
import sessions
from tests import test_dashboard as fixtures
import workbench as wb


class FailureRecoveryCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp();self.project=self.fixture.project_id
    def tearDown(self):self.fixture.tearDown()

    def queued_job(self,route=None):
        route=route or self.project
        row=self.fixture.legacy_job({'argv':[sys.executable,'-c','print(42)']},route)
        return wb.job_path(route,row['id'])

    def test_messages_survive_restart_and_stale_controls_do_not_replay(self):
        project=self.fixture.base/'worker-project';control=self.fixture.base/'worker-control'
        project.mkdir();control.mkdir();(control/'inbox').mkdir();(control/'native-inbox').mkdir()
        sid='11111111-1111-4111-8111-111111111111'
        remote.save(control/'session.json',{'generation':'old','initialized':True,'api_version':2,'session_id':sid})
        launch=self.fixture.base/'worker.json'
        bridge.save(launch,{'root':'fixture','session_id':sid,'model':'haiku','effort':'low','system_prompt':'',
            'mcp_url':'http://127.0.0.1:1/mcp/fixture','mcp_token':'fixture','tmux_session':'fixture'})
        normal='22222222-2222-4222-8222-222222222222';legacy='33333333-3333-4333-8333-333333333333'
        program="""import json,sys
for line in sys.stdin:
 e=json.loads(line)
 if e['type']=='control_request':print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':e['request_id'],'response':{'commands':[]}}}),flush=True)
 else:print(json.dumps({'received_user':e}),flush=True)
"""
        popen=subprocess.Popen;errors=[]
        def fake_cli(args,**kwargs):return popen([sys.executable,'-u','-c',program],**kwargs)
        def run():
            try:remote.worker(launch)
            except BaseException as error:errors.append(error)
        with patch.object(remote,'root_paths',return_value=(self.fixture.base,project,control)),patch.object(remote.subprocess,'Popen',side_effect=fake_cli):
            remote.dispatch({'root':'fixture','op':'message','message':{'id':normal,'text':'durable user','message_mode':'queue'}})
            old_wire=remote.user_input({'id':legacy,'text':'legacy user','message_mode':'steer'},{'session_id':'old-sid'})
            bridge.save(control/'native-inbox'/(legacy+'.json'),{'generation':'old','wire':old_wire})
            os.utime(control/'inbox'/(normal+'.json'),ns=(100,100))
            os.utime(control/'native-inbox'/(legacy+'.json'),ns=(200,200))
            bridge.save(control/'native-inbox/stale-control.json',{'generation':'old','wire':{'type':'control_request','request_id':'stale','request':{'subtype':'interrupt'}}})
            thread=threading.Thread(target=run);thread.start()
            try:
                deadline=time.monotonic()+4
                while time.monotonic()<deadline:
                    rows=[json.loads(line) for line in (control/'stream.jsonl').read_text().splitlines() if line] if (control/'stream.jsonl').exists() else []
                    users=[row['received_user'] for row in rows if 'received_user' in row]
                    if len(users)==2:break
                    time.sleep(.03)
                self.assertEqual({row['uuid'] for row in users},{normal,legacy})
                self.assertEqual([row['uuid'] for row in users],[normal,legacy])
                self.assertTrue(all(row['session_id']==sid for row in users))
                self.assertEqual({row['uuid']:row['priority'] for row in users},{normal:'later',legacy:'next'})
                self.assertFalse(any(row.get('response',{}).get('request_id')=='stale' for row in rows))
                self.assertTrue((control/'native-sent/stale-control.json').exists())
            finally:(control/'stop').touch();thread.join(5)
        self.assertFalse(thread.is_alive());self.assertEqual(errors,[])

    def test_timeout_and_cancel_kill_sigterm_ignoring_test_after_wrapper_exits(self):
        stop_group=bridge.stop_process_group
        for cancelled in (False,True):
            with self.subTest(cancelled=cancelled):
                run=self.fixture.base/('cancel' if cancelled else 'timeout');run.mkdir()
                pid_file=run/'pid';source=self.fixture.base/'source';source.mkdir(exist_ok=True);(source/'file').write_text('fixed')
                script="import os,signal,time;from pathlib import Path;signal.signal(signal.SIGTERM,signal.SIG_IGN);Path("+repr(str(pid_file))+").write_text(str(os.getpid()));time.sleep(30)"
                config={'checks':[[sys.executable,'-c',script]],'include_paths':['file'],'reference_files':{},'test_timeout_seconds':1}
                pid=None
                try:
                    with patch.object(bridge,'stop_process_group',side_effect=lambda child:stop_group(child,grace=.2)):
                        if cancelled:
                            with self.assertRaises(InterruptedError):bridge.run_tests(config,source,run,1,lambda:pid_file.exists())
                        else:
                            result=bridge.run_tests(config,source,run,1,lambda:False)[0]
                            self.assertTrue(result['timed_out']);self.assertEqual(result['returncode'],124)
                    pid=int(pid_file.read_text());deadline=time.monotonic()+1
                    while time.monotonic()<deadline:
                        state=Path('/proc',str(pid),'stat')
                        if not state.exists() or state.read_text().rsplit(')',1)[1].split()[0]=='Z':break
                        time.sleep(.02)
                    else:self.fail('Cancelled/timed-out test process survived')
                finally:
                    if pid_file.exists():
                        try:
                            group=os.getpgid(int(pid_file.read_text()));self.assertNotEqual(group,os.getpgrp());os.killpg(group,signal.SIGKILL)
                        except ProcessLookupError:pass

    def test_dead_runner_becomes_failed_for_mcp_and_is_not_automatically_rerun(self):
        route=sessions.create(self.project);path=self.queued_job(route)
        with patch.object(wb,'rpc',side_effect=self.fixture.capture) as rpc,patch.object(wb.subprocess,'Popen') as start:
            wb.reconcile_validations()
        result=wb.task(route,path.name)
        self.assertEqual(result['status'],'failed');self.assertIn('执行器已退出',result['error']['message']);start.assert_not_called()
        self.assertTrue(any(call.args[1]=='release' for call in rpc.call_args_list))
        self.assertFalse((path/'snapshot.pending.json').exists())

    def test_reconciliation_does_not_fail_active_submitter_or_worker(self):
        path=self.queued_job();entered=threading.Event();release=threading.Event()
        def owner():
            with wb.job_lock(path):entered.set();release.wait(3)
        thread=threading.Thread(target=owner);thread.start();self.assertTrue(entered.wait(1))
        try:
            with patch.object(wb,'rpc') as rpc:wb.reconcile_validations()
            self.assertEqual(wb.task(self.project,path.name)['status'],'working');rpc.assert_not_called()
        finally:release.set();thread.join(3)
        with patch.object(wb,'validation_runner_alive',return_value=True),patch.object(wb,'rpc') as rpc:
            wb.reconcile_validations()
        self.assertEqual(wb.task(self.project,path.name)['status'],'working');rpc.assert_not_called()

    def test_download_failure_and_early_cancel_release_snapshots(self):
        for cancelled in (False,True):
            with self.subTest(cancelled=cancelled):
                path=self.queued_job()
                if cancelled:(path/'cancel').touch()
                with patch.object(wb,'download_snapshot',side_effect=OSError('transfer failed')) as download,patch.object(wb,'rpc',side_effect=self.fixture.capture) as rpc:
                    wb.validate_job(self.project,path.name)
                self.assertEqual(wb.task(self.project,path.name)['status'],'cancelled' if cancelled else 'failed')
                self.assertEqual([call.args[1] for call in rpc.call_args_list],['release'])
                self.assertFalse((path/'snapshot.pending.json').exists())
                if cancelled:download.assert_not_called()

    def test_release_failure_is_durable_and_retried_after_restart(self):
        path=self.queued_job()
        with patch.object(wb,'download_snapshot',side_effect=OSError('download failed')),patch.object(wb,'rpc',side_effect=OSError('ssh offline')):
            wb.validate_job(self.project,path.name)
        pending=wb.read(path/'snapshot.pending.json');self.assertIn('ssh offline',pending['error'])
        with patch.object(wb.time,'time',return_value=pending['retry_after']+1),patch.object(wb,'rpc',side_effect=self.fixture.capture) as rpc:
            wb.reconcile_validations()
        self.assertEqual(rpc.call_args.args[1],'release');self.assertFalse((path/'snapshot.pending.json').exists())
        self.assertIn('download failed',wb.task(self.project,path.name)['error']['message'])

    def test_remote_capture_failure_removes_partial_directory(self):
        control=self.fixture.base/'capture-control';control.mkdir();identifier='j_'+'a'*24
        with patch.object(remote,'root_paths',return_value=(self.fixture.base,self.fixture.cloud,control)),patch.object(remote.shutil,'copy2',side_effect=OSError('capture failed')):
            with self.assertRaises(OSError):remote.dispatch({'root':'fixture','op':'capture','snapshot':identifier,'data_paths':[]})
        self.assertFalse((control/'snapshots'/identifier).exists())


if __name__=='__main__':unittest.main()
