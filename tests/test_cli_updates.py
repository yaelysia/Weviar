"""Native update lifecycle checks. Fake executables, no model/API calls."""
import json
from pathlib import Path
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch
from urllib.request import Request, urlopen
from urllib.error import HTTPError

import cli_updates as remote
import updater
import workbench as wb
import dashboard as ui
import bridge
import live_updates
import model_catalog
from tests import test_dashboard as fixtures

FAKE = '''#!/usr/bin/python3
import json,sys,pathlib,time
target=pathlib.Path(__file__).resolve(); base=target.parent.parent; mode=(base/'mode').read_text()
if '--version' in sys.argv: print(target.name+' (Claude Code)');sys.exit()
if sys.argv[1]=='update':
 print('native updater output',flush=True);time.sleep(.2)
 if mode=='fail':sys.exit(7)
 if mode!='noop':
  link=base/'claude';link.unlink();link.symlink_to(base/'versions/2.1.321')
 sys.exit()
chosen=json.loads(pathlib.Path(sys.argv[sys.argv.index('--settings')+1]).read_text()) if '--settings' in sys.argv else {}
for line in sys.stdin:
 x=json.loads(line)
 if x['type']!='control_request':raise Exception('MODEL PROMPT FORBIDDEN')
 value={'commands':[],'claude_code_version':target.name,'current_permission_mode':chosen.get('permissions',{}).get('defaultMode','default'),'models':[{'value':'fable','displayName':'Fable 5.2','resolvedModel':'claude-fable-5-2'}]} if x['request']['subtype']=='initialize' else {'applied':{'model':chosen.get('model','haiku'),'effort':chosen.get('env',{}).get('CLAUDE_CODE_EFFORT_LEVEL','medium')}}
 response={'subtype':'success','request_id':x['request_id'],'response':value}
 if mode=='healthfail':response.update(subtype='error',error='fake initialization failed')
 print(json.dumps({'type':'control_response','response':response}),flush=True)
'''


class RemoteUpdateCheck(unittest.TestCase):
    def setUp(self):
        self.temp=tempfile.TemporaryDirectory();self.base=Path(self.temp.name)
        (self.base/'versions').mkdir();(self.base/'project').mkdir();(self.base/'mode').write_text('ok')
        for version in ('2.1.319','2.1.321'):
            path=self.base/'versions'/version;path.write_text(FAKE);path.chmod(0o755)
        self.cli=self.base/'claude';self.cli.symlink_to(self.base/'versions/2.1.319')
        self.directory=self.base/'updates';self.directory.mkdir()
        self.patches=[patch.object(remote,'CLI',self.cli),patch.object(remote,'DIRECTORY',self.directory),patch.object(remote,'HOME',self.base)]
        for item in self.patches:item.start()
    def tearDown(self):
        for item in reversed(self.patches):item.stop()
        self.temp.cleanup()
    def checked(self):
        return {**remote.installation(),'channel':'latest','available_version':'2.1.321','update_available':True,'checked_at':time.time()}
    def run_worker(self,mode='ok'):
        (self.base/'mode').write_text(mode);folder=self.directory/('a'*32);folder.mkdir()
        remote.save(folder/'status.json',{**self.checked(),'id':folder.name,'phase':'queued','project':str(self.base/'project')})
        remote.worker(folder)
        return remote.status(folder.name)
    def test_native_command_switches_executable_and_checks_control_protocol_without_prompt(self):
        value=self.run_worker()
        self.assertEqual(value['phase'],'complete',value)
        self.assertEqual(value['installed_version'],'2.1.321')
        self.assertTrue(value['resolved_executable'].endswith('/versions/2.1.321'))
        self.assertEqual(value['verification']['model_prompts_sent'],0)
        self.assertTrue(value['verification']['protocol_ready'])
        self.assertIn('native updater output',value['log'])
        self.assertEqual(value['verification']['models'][0]['resolvedModel'],'claude-fable-5-2')
    def test_model_catalog_uses_initialization_without_any_model_message(self):
        value=remote.dispatch({'op':'cli_update_models','root':str(self.base)})
        self.assertEqual(value['models'][0]['displayName'],'Fable 5.2')
        self.assertEqual(value['cli_version'],'2.1.319');self.assertEqual(value['model_prompts_sent'],0)
        self.assertEqual(value['defaults'],{'model':'haiku','effort':'medium','mode':'default','effort_fixed':False})
    def test_model_catalog_follows_the_model_settings_of_the_account_only(self):
        (self.base/'.claude').mkdir()
        chosen={'model':'vendor/model-7[1m]','permissions':{'defaultMode':'plan'},'env':{'ANTHROPIC_DEFAULT_OPUS_MODEL':'vendor/model-7[1m]','CLAUDE_CODE_EFFORT_LEVEL':'max'}}
        (self.base/'.claude/settings.json').write_text(json.dumps({**chosen,'permissions':{'defaultMode':'plan','allow':['Bash']},'hooks':{'SessionStart':[]},
            'env':{**chosen['env'],'ANTHROPIC_AUTH_TOKEN':'fixture-token','ANTHROPIC_BASE_URL':'https://example.invalid'}}),encoding='utf-8-sig')
        self.assertEqual(remote.model_settings(),chosen)
        value=remote.dispatch({'op':'cli_update_models','root':str(self.base)})
        self.assertEqual(value['defaults'],{'model':'vendor/model-7[1m]','effort':'max','mode':'plan','effort_fixed':True})
        self.assertNotIn('defaults',remote.dispatch({'op':'cli_update_health','root':str(self.base)}))
    def test_exit_zero_but_version_unchanged_is_not_success(self):
        value=self.run_worker('noop');self.assertEqual(value['phase'],'error');self.assertIn('没有安装',value['error'])
    def test_native_failure_and_actual_version_preserved(self):
        value=self.run_worker('fail');self.assertEqual(value['exit_code'],7);self.assertEqual(value['installed_version'],'2.1.319');self.assertEqual(value['phase'],'error')
    def test_installed_but_broken_control_protocol_is_not_success(self):
        value=self.run_worker('healthfail');self.assertEqual(value['phase'],'error');self.assertEqual(value['installed_version'],'2.1.321');self.assertIn('initialization failed',value['error'])
    def test_numeric_versions_and_official_source_fallback(self):
        self.assertTrue(remote.newer('2.1.100','2.1.99'))
        response=Mock();response.__enter__=Mock(return_value=response);response.__exit__=Mock();response.read.return_value=b'2.1.321\n'
        with patch.object(remote,'channel_for',return_value='stable'),patch.object(remote.urllib.request,'urlopen',side_effect=[OSError('offline'),response]) as fetch:
            value=remote.check(self.base/'project')
        self.assertTrue(value['update_available']);self.assertTrue(fetch.call_args.args[0].endswith('/stable'))
    def test_detached_worker_is_deduplicated_and_finishes_after_start_returns(self):
        source=Path(remote.__file__).read_text()
        with patch.object(remote,'check',return_value=self.checked()):
            one=remote.start(self.base/'project',source);two=remote.start(self.base/'project',source)
        self.assertEqual(one['id'],two['id'])
        deadline=time.time()+8
        while time.time()<deadline:
            value=remote.status(one['id'])
            if value['phase'] not in remote.ACTIVE:break
            time.sleep(.05)
        self.assertEqual(value['phase'],'complete',value)

    def test_status_can_recover_active_job_without_a_local_identifier(self):
        folder=self.directory/('c'*32);folder.mkdir()
        remote.save(folder/'status.json',{'id':folder.name,'phase':'complete','project':str(self.base/'project'),'installed_version':'2.1.321','error':None})
        remote.save(self.directory/'active.json',{'id':folder.name})
        value=remote.dispatch({'op':'cli_update_status','root':str(self.base),'job_id':None})
        self.assertEqual(value['id'],folder.name);self.assertEqual(value['phase'],'complete')


class LocalUpdateCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp();self.project=self.fixture.project_id
        self.catalog_refresh=patch.object(model_catalog,'refresh');self.catalog_refresh.start();self.addCleanup(self.catalog_refresh.stop)
    def tearDown(self):self.fixture.tearDown()
    def test_cached_status_and_sse_never_issue_ssh(self):
        with patch.object(wb,'rpc') as rpc:
            updater.write(self.project,phase='available',installed_version='2.1.319',available_version='2.1.321',checked_at=123)
            value=wb.overview(self.project)
            view=live_updates.ProjectView(self.project);view.refresh()
            updater.write(self.project,phase='complete',installed_version='2.1.321')
            kind,delta=view.refresh()
        rpc.assert_not_called();self.assertEqual(value['updates']['phase'],'available');self.assertEqual(kind,'update');self.assertEqual(delta['updates']['phase'],'complete')
    def test_auto_check_can_be_disabled_and_manual_check_still_works(self):
        updater.save_settings(self.project,{'auto_check':False,'interval_hours':3})
        with patch.object(updater.threading,'Thread') as thread:
            updater.queue(self.project,automatic=True);thread.assert_not_called()
            updater.queue(self.project);thread.assert_called_once()
        updater.RUNNING.discard(str(updater.folder(self.project)))
        for invalid in (0,-1,float('nan'),True):
            with self.assertRaises(ValueError):updater.save_settings(self.project,{'auto_check':True,'interval_hours':invalid})
    def test_interval_overflow_is_rejected_without_replacing_saved_settings(self):
        updater.write(self.project,checked_at=123)
        expected=updater.save_settings(self.project,{'auto_check':True,'interval_hours':.5})
        self.assertEqual(expected['next_check_at'],1923)
        for invalid in (1e308,10**400,float('inf')):
            with self.subTest(interval=invalid),self.assertRaises(ValueError):
                updater.save_settings(self.project,{'auto_check':True,'interval_hours':invalid})
            self.assertEqual(updater.status(self.project),expected)
        json.dumps(updater.status(self.project),allow_nan=False)
    def test_old_overflowing_settings_remain_readable_without_rewriting_them(self):
        updater.write(self.project,checked_at=123)
        path=updater.folder(self.project)/'settings.json'
        saved={'auto_check':False,'interval_hours':1e308}
        bridge.save(path,saved)
        value=updater.status(self.project)
        self.assertFalse(value['settings']['auto_check'])
        self.assertEqual(value['settings']['interval_hours'],updater.DEFAULTS['interval_hours'])
        self.assertIsNone(value['next_check_at'])
        self.assertEqual(wb.read(path),saved)
        json.dumps(value,allow_nan=False)
        with patch.object(updater.threading,'Thread') as thread:
            updater.queue(self.project,automatic=True)
            thread.assert_not_called()
    def test_lost_connection_resumes_monitoring_same_remote_job(self):
        updater.write(self.project,id='a'*32,phase='installing')
        with patch.object(wb,'rpc',side_effect=[OSError('ssh lost'),{'phase':'complete','installed_version':'2.1.321'}]) as rpc,patch.object(updater.time,'sleep'):
            updater.perform(self.project,'monitor')
        self.assertEqual([x.kwargs['job_id'] for x in rpc.call_args_list],['a'*32]*2)
        self.assertEqual(updater.status(self.project)['phase'],'complete');self.assertIsNone(updater.status(self.project)['connection_error'])
    def test_server_restart_resumes_existing_job_instead_of_installing_again(self):
        updater.write(self.project,id='b'*32,phase='installing')
        with patch.object(updater.threading,'Thread') as thread:
            updater.queue(self.project,automatic=True)
            self.assertEqual(thread.call_args.kwargs['args'],(self.project,'monitor'))
        updater.RUNNING.discard(str(updater.folder(self.project)))

    def test_full_remote_payload_roundtrips_project_and_error_fields(self):
        metadata={'id':'c'*32,'project':'/root/workspace/project','installed_version':'2.1.319','available_version':'2.1.321','update_available':True,'error':None,'connection_error':None}
        queued={**metadata,'phase':'queued'}
        complete={**metadata,'phase':'complete','installed_version':'2.1.321','exit_code':0,'log':'Successfully updated','verification':{'protocol_ready':True,'model_prompts_sent':0}}
        with patch.object(wb,'rpc',side_effect=[queued,complete]) as rpc:
            updater.perform(self.project,'install')
        value=updater.status(self.project)
        self.assertEqual(value['phase'],'complete',value);self.assertEqual(value['project'],metadata['project'])
        self.assertIsNone(value['error']);self.assertFalse(value['update_available']);self.assertTrue(value['verification']['protocol_ready'])
        self.assertEqual([call.args[1] for call in rpc.call_args_list],['cli_update_start','cli_update_status'])

    def test_remote_failure_is_displayed_without_duplicate_keyword_errors(self):
        failure={'id':'d'*32,'project':'/root/project','phase':'error','error':'Native updater failed','installed_version':'2.1.319','connection_error':None}
        with patch.object(wb,'rpc',return_value=failure):updater.monitor(self.project,failure['id'])
        self.assertEqual(updater.status(self.project)['error'],'Native updater failed')

    def test_update_completion_seeds_installed_model_catalog(self):
        models=[{'value':'fable','displayName':'Fable 5.2'}]
        complete={'id':'f'*32,'phase':'complete','installed_version':'2.1.321','verification':{'installed_version':'2.1.321','models':models}}
        with patch.object(wb,'rpc',return_value=complete):updater.monitor(self.project,complete['id'])
        self.assertEqual(model_catalog.status(self.project)['models'],models)
        model_catalog.refresh.assert_not_called()

    def test_stuck_start_without_id_recovers_even_before_next_scheduled_check(self):
        updater.save_settings(self.project,{'auto_check':True,'interval_hours':24})
        updater.write(self.project,phase='starting',checked_at=time.time(),available_version='2.1.321')
        with patch.object(updater.threading,'Thread') as thread:
            updater.queue(self.project,automatic=True)
            self.assertEqual(thread.call_args.kwargs['args'],(self.project,'monitor'))
        updater.RUNNING.discard(str(updater.folder(self.project)))
        complete={'id':'e'*32,'project':'/root/project','phase':'complete','error':None,'installed_version':'2.1.321'}
        with patch.object(wb,'rpc',return_value=complete) as rpc:updater.perform(self.project,'monitor')
        rpc.assert_called_once_with(self.project,'cli_update_status',job_id=None)
        self.assertEqual(updater.status(self.project)['phase'],'complete')

    def test_recovery_does_not_claim_an_old_job_installed_a_newer_target(self):
        updater.write(self.project,phase='starting',available_version='2.1.321')
        old={'id':'f'*32,'project':'/root/project','phase':'complete','error':None,'installed_version':'2.1.319'}
        with patch.object(wb,'rpc',return_value=old):updater.monitor(self.project,None)
        self.assertEqual(updater.status(self.project)['phase'],'error')

    def test_interrupted_version_check_is_resumed_with_a_fresh_schedule(self):
        updater.write(self.project,phase='checking',checked_at=time.time())
        with patch.object(updater.threading,'Thread') as thread:
            updater.queue(self.project,automatic=True)
            self.assertEqual(thread.call_args.kwargs['args'],(self.project,'check'))
        updater.RUNNING.discard(str(updater.folder(self.project)))

    def test_unexpected_result_becomes_visible_error_instead_of_a_dead_thread(self):
        updater.write(self.project,phase='starting')
        with patch.object(wb,'rpc',return_value=None):updater.perform(self.project,'install')
        self.assertEqual(updater.status(self.project)['phase'],'error')
        self.assertIn('状态处理失败',updater.status(self.project)['error'])
    def test_http_update_actions_have_csrf_and_do_not_stop_or_message_cli(self):
        server=ui.ThreadingHTTPServer(('127.0.0.1',0),ui.Handler)
        server.console_credential='fixture-console-credential'
        thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
        base='http://127.0.0.1:'+str(server.server_address[1]);payload=json.dumps({'id':self.project}).encode()
        auth={'X-Wevia-Console':server.console_credential}
        try:
            with patch.object(updater,'queue',return_value={'phase':'starting'}) as action,patch.object(wb,'stop') as stop,patch.object(wb,'send') as send:
                for headers in ({},auth):
                    with self.assertRaises(HTTPError) as error:urlopen(Request(base+'/api/cli-update-install',data=payload,headers=headers))
                    self.assertEqual(error.exception.code,403);error.exception.close();action.assert_not_called()
                headers={**auth,'Origin':base.replace('http:','https:'),'X-Workspace-Token':ui.CSRF}
                with urlopen(Request(base+'/api/cli-update-install',data=payload,headers=headers)) as response:value=json.load(response)
                self.assertEqual(value['updates']['phase'],'starting');action.assert_called_once_with(self.project,'install');stop.assert_not_called();send.assert_not_called()
        finally:server.shutdown();server.server_close();thread.join()


if __name__=='__main__':unittest.main()
