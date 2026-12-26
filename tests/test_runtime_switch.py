"""Runtime control regressions: no model requests, no real SSH connections."""
import io
import base64
import json
import subprocess
import sys
import threading
from types import SimpleNamespace
import unittest
import zlib
from unittest.mock import Mock, patch

import bridge
import live_updates as live
import native_features
import native_runtime
import remote_session as remote
from tests import test_dashboard as fixtures
import workbench as wb


class RuntimeSwitchCheck(fixtures.ProjectCase):
    def setUp(self):
        super().setUp()
        wb.update_state(self.project,session_id='fixture',cli_alive=True,native={'generation':'same'})
    def test_ignored_effort_is_reported_without_false_success_or_saved_launch_selection(self):
        native_runtime.save(self.project,applied={'model':'haiku','effort':'medium'})
        with patch.object(wb,'rpc',return_value={'application':{'ignored':['effortLevel']},'settings':{'applied':{'model':'haiku','effort':'medium'}}}):
            with self.assertRaisesRegex(ValueError,'请求 xhigh，CLI 实际仍为 medium'):
                native_runtime.apply(self.project,{'effort':'xhigh'})
        runtime=wb.read(wb.folder(self.project)/'runtime.json')
        self.assertEqual(runtime['applied']['effort'],'medium')
        self.assertEqual(wb.state(self.project)['effort'],'medium')
        self.assertNotIn('launch_settings',wb.state(self.project))
        self.assertEqual(runtime['requested'],{'effort':'xhigh'})

    def test_batch_applies_and_reads_back_without_touching_cli_worker(self):
        control=self.fixture.base/'control';control.mkdir()
        bridge.save(control/'session.json',{'generation':'same','session_id':'fixture'})
        with patch.object(remote,'session_paths',return_value=(self.fixture.base,self.fixture.cloud,control)),patch.object(remote,'alive',return_value=True),patch.object(native_features,'control_roundtrip',side_effect=[{}, {'applied':{'model':'haiku','effort':'high'},'effective':{'env':{'secret':'x'*200000}}}]) as call:
            result=remote.dispatch({'op':'runtime_settings','root':'fixture','session_id':'fixture','settings':{'effortLevel':'high'}})
        self.assertEqual([c.args[1]['subtype'] for c in call.call_args_list],['apply_flag_settings','get_settings'])
        self.assertEqual(result['settings']['applied']['effort'],'high')
        self.assertLess(len(json.dumps(result)),200,'Unused settings and environment never travel in a UI reply')
        self.assertEqual(json.loads((control/'session.json').read_text())['generation'],'same')

    def test_restarted_cli_never_receives_settings_for_the_previous_generation(self):
        control = self.fixture.base / 'control'
        control.mkdir()
        send = native_features.control_roundtrip
        def restart(*args, **kwargs):
            bridge.save(control / 'session.json', {'generation': 'new', 'session_id': 'fixture'})
            return send(*args, timeout=0, **kwargs)
        bridge.save(control / 'session.json', {'generation': 'old', 'session_id': 'fixture'})
        with patch.object(remote, 'session_paths', return_value=(self.fixture.base, self.fixture.cloud, control)), \
                patch.object(remote, 'alive', return_value=True), patch.object(native_features, 'control_roundtrip', restart):
            with self.assertRaisesRegex(ValueError, '会话已变化'):
                remote.dispatch({'root':'fixture', 'op':'runtime_settings', 'session_id':'fixture',
                                 'expected_generation':'old', 'settings':{'effortLevel':'high'}})
        self.assertFalse(list((control / 'native-inbox').glob('*.json')))

    def test_worker_does_not_inject_pins_and_preserves_native_environment(self):
        control=self.fixture.base/'worker';control.mkdir();(control/'stream.jsonl').touch()
        config={'root':'fixture','model':'haiku','effort':'medium','system_prompt':'','mcp_url':'http://localhost/fixture','mcp_token':'test','tmux_session':'fixture'}
        path=self.fixture.base/'launch.json';bridge.save(path,config)
        child=SimpleNamespace(pid=999999,stdin=io.BytesIO(),poll=lambda:0,returncode=0)
        with patch.object(remote,'session_paths',return_value=(self.fixture.base,self.fixture.cloud,control)),patch.dict(remote.os.environ,{},clear=True),patch.object(remote.subprocess,'Popen',return_value=child) as start:
            remote.worker(path)
        self.assertNotIn('CLAUDE_CODE_EFFORT_LEVEL',start.call_args.kwargs['env'])
        self.assertNotIn('CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS',start.call_args.kwargs['env'])
        self.assertEqual(start.call_args.kwargs['env']['CLAUDE_AUTO_BACKGROUND_TASKS'],'1')
        args=start.call_args.args[0];self.assertEqual(args[args.index('--effort')+1],'medium')
        self.assertNotIn('--settings',args);self.assertNotIn('--permission-mode',args)
        config.update(model=None,effort=None,permission_mode='plan');bridge.save(path,config)
        child=SimpleNamespace(pid=999999,stdin=io.BytesIO(),poll=lambda:0,returncode=0)
        with patch.object(remote,'session_paths',return_value=(self.fixture.base,self.fixture.cloud,control)),patch.dict(remote.os.environ,{'CLAUDE_CODE_EFFORT_LEVEL':'high','CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS':'90000'},clear=True),patch.object(remote.subprocess,'Popen',return_value=child) as start:
            remote.worker(path)
        self.assertEqual(start.call_args.kwargs['env']['CLAUDE_CODE_EFFORT_LEVEL'],'high')
        self.assertEqual(start.call_args.kwargs['env']['CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS'],'90000')
        args=start.call_args.args[0]
        self.assertEqual(args[args.index('--permission-mode')+1],'plan')
        self.assertNotIn('--model',args);self.assertNotIn('--effort',args)

    def test_effort_only_change_does_not_turn_default_into_resolved_model(self):
        wb.update_state(self.project,launch_settings={'model':'default'})
        with patch.object(wb,'rpc',return_value={'application':{},'settings':{'applied':{'model':'resolved-default','effort':'high'}}}):
            native_runtime.apply(self.project,{'effort':'high'})
        self.assertEqual(wb.state(self.project)['launch_settings'],{'model':'default','effort':'high'})

    def test_native_readback_changes_survive_resume_without_old_defaults(self):
        wb.update_state(self.project,launch_settings={'model':'old-alias','effort':'medium'},native={'generation':'same','permission_mode':'plan'})
        native_runtime.settings(self.project,{'applied':{'model':'new-native-model','effort':'high'}})
        with patch.object(wb,'prepare'),patch.object(wb,'ensure_tunnel'),patch.object(wb,'rpc',return_value={'started':True}) as rpc:
            wb.start_remote(self.project)
        self.assertIsNone(rpc.call_args.kwargs['model']);self.assertIsNone(rpc.call_args.kwargs['effort'])
        self.assertEqual(rpc.call_args.kwargs['permission_mode'],'plan')

    def test_stopped_resume_overrides_only_the_field_explicitly_changed(self):
        wb.update_state(self.project,cli_alive=False,phase='stopped',launch_settings={'model':'old-alias','effort':'medium'})
        native_runtime.apply(self.project,{'effort':'high'})
        with patch.object(wb,'prepare'),patch.object(wb,'ensure_tunnel'),patch.object(wb,'rpc',return_value={'started':True}) as rpc:
            wb.start_remote(self.project)
        self.assertIsNone(rpc.call_args.kwargs['model']);self.assertEqual(rpc.call_args.kwargs['effort'],'high')

    def test_live_transport_reuses_connection_and_routes_control_replies_outside_log_queue(self):
        program='''import json,sys,time,base64,zlib
json.loads(sys.stdin.readline())
status={'rpc_api_version':1,'chunk':'','offset':0,'eof':True}
print(json.dumps({'type':'status','chunk':base64.b64encode(zlib.compress(json.dumps(status).encode())).decode()}),flush=True)
for line in sys.stdin:
 x=json.loads(line)
 result={'applied':{'effort':x['request']['request']['level']}}
 print(json.dumps({'type':'rpc','value':{'request_id':x['request_id'],'chunk':base64.b64encode(zlib.compress(json.dumps(result).encode())).decode()}}),flush=True)
'''
        original=subprocess.Popen
        def fake(argv,**options):return original([sys.executable,'-u','-c',program],**options)
        with patch.object(live.subprocess,'Popen',side_effect=fake) as start:
            feed=fixtures.REAL_REMOTE_FOLLOW(self.project,0,threading.Event())
            try:
                feed.next(timeout=2)
                for level in ['high','medium']:
                    self.assertEqual(wb.rpc(self.project,'control_roundtrip',request={'level':level})['applied']['effort'],level)
                self.assertEqual(start.call_count,1)
                self.assertTrue(feed.frames.empty(),'RPC replies never become conversation log frames')
            finally:feed.close()
        self.assertIsNone(live.control_channel(self.project))

    def test_inflight_failure_is_not_retried_as_a_second_mutating_request(self):
        channel=SimpleNamespace(roundtrip=lambda *args:(_ for _ in ()).throw(RuntimeError('disconnected after write')))
        with patch.object(live,'control_channel',return_value=channel),patch.object(bridge,'command') as fallback:
            with self.assertRaisesRegex(RuntimeError,'disconnected'):
                wb.rpc(self.project,'runtime_settings',settings={'effortLevel':'high'})
        fallback.assert_not_called()

    def test_next_decodes_compressed_status_at_the_consumer_boundary(self):
        import queue
        feed=object.__new__(fixtures.REAL_REMOTE_FOLLOW)
        feed.frames=queue.Queue();feed.errors=[];feed.status=None
        value={'state':{'phase':'idle'},'rpc_api_version':1,'chunk':'','offset':0,'eof':True}
        feed.frames.put({'type':'status','chunk':base64.b64encode(zlib.compress(json.dumps(value).encode())).decode()})
        self.assertEqual(feed.next(),value)

    def test_snapshot_requests_reuse_capable_channel_without_new_ssh(self):
        channel=SimpleNamespace(status={'rpc_api_version':3},roundtrip=Mock(return_value={'path':'snapshot'}))
        with patch.object(live,'control_channel',return_value=channel),patch.object(bridge,'command') as fallback:
            wb.rpc(self.project,'capture',snapshot='s_'+'a'*24,data_paths=[])
            wb.rpc(self.project,'release',snapshot='s_'+'a'*24)
        self.assertEqual([c.args[0]['op'] for c in channel.roundtrip.call_args_list],['capture','release'])
        self.assertEqual(channel.roundtrip.call_args_list[0].kwargs,{'timeout':90})
        fallback.assert_not_called()

    def test_worktree_capture_does_not_use_an_older_live_channel(self):
        channel=SimpleNamespace(status={'rpc_api_version':5},roundtrip=Mock(return_value={}))
        with patch.object(live,'control_channel',return_value=channel),patch.object(bridge,'command',return_value=SimpleNamespace(stdout=b'{}')) as fresh:
            wb.rpc(self.project,'capture',snapshot='s_'+'a'*24,data_paths=[],worktree='wt-feature')
            self.assertEqual(json.loads(fresh.call_args.kwargs['data'])['worktree'], 'wt-feature')
            channel.roundtrip.assert_not_called()
            channel.status['rpc_api_version']=6
            wb.rpc(self.project,'capture',snapshot='s_'+'b'*24,data_paths=[],worktree='wt-feature')
            self.assertEqual(channel.roundtrip.call_args.args[0]['worktree'], 'wt-feature')
        fresh.assert_called_once()

    def test_git_status_reuses_channel_but_git_mutations_do_not(self):
        channel=SimpleNamespace(status={'rpc_api_version':3},roundtrip=Mock(return_value={'state':{}}))
        with patch.object(live,'control_channel',return_value=channel),patch.object(bridge,'command',return_value=SimpleNamespace(stdout=b'{}')) as fresh:
            wb.rpc(self.project,'git_sync_action',action='describe')
            wb.rpc(self.project,'git_sync_action',action='merge',target='a'*40,expected={})
        self.assertEqual(channel.roundtrip.call_count,1)
        self.assertEqual(channel.roundtrip.call_args.args[0]['action'],'describe')
        self.assertEqual(fresh.call_count,1)

    def test_idle_reload_never_stops_busy_changed_or_queued_session(self):
        control=self.fixture.base/'reload-control';control.mkdir()
        with patch.object(remote,'session_paths',return_value=(self.fixture.base,self.fixture.cloud,control)):
            for phase in ('working','waiting_input'):
                bridge.save(control/'session.json',{'generation':'one','phase':phase})
                self.assertFalse(remote.dispatch({'root':'fixture','op':'stop','if_idle':True,'generation':'one'})['stopping'])
                self.assertFalse((control/'stop').exists())
            bridge.save(control/'session.json',{'generation':'one','phase':'idle'})
            inbox=control/'inbox';inbox.mkdir();(inbox/'message.json').write_text('{}')
            self.assertFalse(remote.dispatch({'root':'fixture','op':'stop','if_idle':True,'generation':'one'})['stopping'])
            (inbox/'message.json').unlink()
            with self.assertRaisesRegex(ValueError,'进程已变化'):remote.dispatch({'root':'fixture','op':'stop','if_idle':True,'generation':'other'})
            self.assertTrue(remote.dispatch({'root':'fixture','op':'stop','if_idle':True,'generation':'one'})['stopping'])

    def test_follow_serves_control_requests_while_streaming_without_restarting_worker(self):
        control=self.fixture.base/'follow';control.mkdir();(control/'stream.jsonl').touch()
        frames=[];request=io.StringIO('\n'.join(json.dumps({'request_id':name,'request':value}) for name,value in [
            ('snapshot',{'op':'capture','snapshot':'s_'+'a'*24,'data_paths':[]}),
            ('cleanup',{'op':'release','snapshot':'s_'+'a'*24}),
            ('setting',{'op':'runtime_settings','settings':{'effortLevel':'high'}})])+'\n')
        done=threading.Event()
        def dispatch(value):
            if value['op']=='capture':return {'path':'snapshot'}
            if value['op']=='release':return {'released':True}
            if value['op']=='runtime_settings':return {'settings':{'applied':{'effort':'high'}}}
            return {'state':{},'alive':True,'native':{},'offset':0,'eof':True,'chunk':''}
        def emit(kind,value):
            frames.append((kind,value))
            if kind=='rpc' and value['request_id']=='setting':done.set()
        with patch.object(remote,'session_paths',return_value=(self.fixture.base,self.fixture.cloud,control)),patch.object(remote,'dispatch',side_effect=dispatch):
            remote.follow({'root':'fixture','offset':0},stopping=done.is_set,on_frame=emit,request_stream=request)
        self.assertTrue(done.is_set())
        replies={value['request_id']:json.loads(zlib.decompress(base64.b64decode(value['chunk']))) for kind,value in frames if kind=='rpc'}
        self.assertEqual(replies['setting']['settings']['applied']['effort'],'high')
        self.assertEqual(replies['snapshot']['path'],'snapshot')
        self.assertTrue(replies['cleanup']['released'])

    def test_idle_heartbeats_do_not_repeat_the_full_native_command_catalog(self):
        control=self.fixture.base/'heartbeats';control.mkdir();(control/'stream.jsonl').touch()
        frames=[];clock=[0]
        value={'state':{'phase':'idle'},'alive':True,'native':{'commands':[{'description':'native '*20000}]},'offset':0,'chunk':'','eof':True}
        def sleep(seconds):clock[0]+=6
        with patch.object(remote,'session_paths',return_value=(self.fixture.base,self.fixture.cloud,control)),patch.object(remote,'dispatch',return_value=value),patch.object(remote.time,'monotonic',side_effect=lambda:clock[0]),patch.object(remote.time,'sleep',side_effect=sleep):
            remote.follow({'root':'fixture'},stopping=lambda:len(frames)>=3,on_frame=lambda kind,data:frames.append((kind,data)))
        self.assertEqual([kind for kind,data in frames],['status','data','data'])
        self.assertLess(len(json.dumps(frames[1:])),200)


if __name__=='__main__':unittest.main()
