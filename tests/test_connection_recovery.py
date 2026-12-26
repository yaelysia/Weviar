"""Output-only recovery checks: never restart a CLI or send a model prompt."""
from collections import deque
import io
import json
import os
import queue
import subprocess
import threading
import unittest
from unittest.mock import Mock,patch

import live_updates as live
from tests import test_dashboard as fixtures
import workbench as wb
import remote_session as remote
import bridge
import native_features
import native_runtime


class ConnectionRecoveryCheck(fixtures.ProjectCase):
    def silent(self):
        feed=fixtures.REAL_REMOTE_FOLLOW.__new__(fixtures.REAL_REMOTE_FOLLOW)
        feed.frames=queue.Queue();feed.closed=threading.Event();feed.process=Mock();feed.process.poll.return_value=None
        feed.reader=Mock();feed.reader.is_alive.return_value=True;feed.last_frame_at=100;feed.errors=deque()
        return feed

    def test_silent_live_process_is_detected_without_waiting_for_ssh_exit(self):
        feed=self.silent()
        with patch.object(live.time,'monotonic',return_value=100+live.FRAME_TIMEOUT-1):self.assertIsNone(feed.next(0))
        with patch.object(live.time,'monotonic',return_value=100+live.FRAME_TIMEOUT):
            with self.assertRaisesRegex(subprocess.SubprocessError,'无心跳'):feed.next(0)
        feed.process.terminate.assert_not_called()

    def test_dead_reader_is_detected_even_when_ssh_process_still_exists(self):
        feed=self.silent();feed.reader.is_alive.return_value=False
        with self.assertRaisesRegex(subprocess.SubprocessError,'已结束'):feed.next(0)

    def test_recovery_transport_preserves_offset_and_leaves_sync_on_normal_ssh(self):
        wb.update_state(self.project, connection_recovery={'status':'retrying','attempt':1})
        # The mocked SSH command passes ownership of an open descriptor, never a real key.
        identity = os.memfd_create('test-ssh-identity') if hasattr(os, 'memfd_create') else os.open(os.devnull, os.O_RDONLY)
        frames = io.BytesIO(b'{"type":"status","value":{}}\n')
        process = Mock(stdout=frames, stderr=io.BytesIO())
        process.poll.return_value = 0
        with patch.object(bridge, 'SSH', [str(bridge.WINDOWS_SSH), *bridge.SSH[1:]]), \
             patch.object(live.direct_ssh,'recovery_command',return_value=(['alternate-ssh'],identity)) as fallback, \
             patch.object(live.subprocess,'Popen',return_value=process) as start:
            feed = fixtures.REAL_REMOTE_FOLLOW(self.project,32768,threading.Event())
            try:
                fallback.assert_called_once()
                self.assertEqual(start.call_args.args[0][0],'alternate-ssh')
                payload = json.loads(process.stdin.write.call_args.args[0])
                self.assertEqual(payload['offset'],32768)
                feed.reader.join(1)
                with self.assertRaises(OSError):
                    os.fstat(identity)
            finally:
                feed.close()
            process.stdout = io.BytesIO()
            process.stderr = io.BytesIO()
            control = fixtures.REAL_REMOTE_FOLLOW(self.project,0,threading.Event(),control_only=True)
            try:
                fallback.assert_called_once()
                self.assertEqual(start.call_args.args[0][0],live.control_ssh()[0])
            finally:
                control.close()

    def test_control_channel_heartbeats_cannot_block_rpc_during_long_transfers(self):
        feed=self.silent();feed.control_only=True;feed.status=None;feed.wake=threading.Event()
        feed.frames=queue.Queue(maxsize=16);feed.pending_lock=threading.Lock()
        response={'ready':threading.Event()};feed.pending={'request':response}
        frames=[{'type':'status','value':{'rpc_api_version':4,'state':{'phase':'idle'}}}]
        frames.extend({'type':'data','value':{}} for _ in range(64))
        frames.append({'type':'rpc','value':{'request_id':'request','result':{'ok':True}}})
        feed.process.stdout=io.BytesIO(b''.join((json.dumps(frame)+'\n').encode() for frame in frames))
        thread=threading.Thread(target=feed._read,daemon=True);thread.start()
        try:
            self.assertTrue(response['ready'].wait(1),'RPC reply was blocked behind an undrained heartbeat queue')
            self.assertEqual(response['value']['result'],{'ok':True})
            self.assertEqual(feed.status['rpc_api_version'],4)
            thread.join(timeout=1);self.assertFalse(thread.is_alive())
        finally:feed.closed.set();thread.join(timeout=1)

    def test_monitor_restores_only_active_lost_subscriptions(self):
        wb.update_state(self.project,phase='working',cli_alive=True)
        dead=Mock();dead.is_alive.return_value=False
        with patch.object(wb,'WATCHERS',{self.project:dead}),patch.object(wb,'ensure_watch') as watch,patch.object(wb,'ensure_tunnel'),patch.object(wb,'start_remote') as start:
            wb.reconcile_connections();watch.assert_called_once_with(self.project);start.assert_not_called()
        self.assertEqual(wb.state(self.project)['connection_recovery']['status'],'connecting')
        for phase,alive in [('stopped',True),('stopping',True),('error',True),('idle',False)]:
            wb.update_state(self.project,phase=phase,cli_alive=alive)
            with patch.object(wb,'ensure_watch') as watch,patch.object(wb,'ensure_tunnel'):
                wb.reconcile_connections();watch.assert_not_called()

    def test_live_watcher_is_not_duplicated_by_monitor(self):
        wb.update_state(self.project,phase='idle',cli_alive=True)
        thread=Mock();thread.is_alive.return_value=True
        with patch.object(wb,'WATCHERS',{self.project:thread}),patch.object(wb,'ensure_watch') as watch,patch.object(wb,'ensure_tunnel'):
            wb.reconcile_connections();watch.assert_not_called()

    def test_mcp_monitor_replaces_stale_wsl_relay_and_adopts_healthy_windows_forward(self):
        record = wb.STATE / 'reverse-tunnel.pid'
        record.write_text('41')
        stale = Mock(pid=41)
        stale.poll.return_value = None
        running = Mock(pid=42)
        with patch.dict(os.environ, {'WSL_DISTRO_NAME': 'fixture'}), \
             patch.object(bridge, 'SSH', [str(bridge.WINDOWS_SSH), *bridge.SSH[1:]]), \
             patch.object(wb, 'TUNNEL', stale), patch.object(wb, 'TUNNEL_CHECK_AT', 0), \
             patch.object(wb.time, 'monotonic', return_value=100) as clock, \
             patch.object(wb, 'windows_ssh_forward', side_effect=[False, True]) as check, \
             patch.object(wb.subprocess, 'Popen', return_value=running) as launch:
            wb.ensure_tunnel()
            self.assertEqual(record.read_text(), '42')
            self.assertIn('127.0.0.1:18866:127.0.0.1:18767', launch.call_args.args[0])
            wb.ensure_tunnel()
            check.assert_called_once()
            clock.return_value = 116
            wb.ensure_tunnel()
            self.assertEqual(check.call_count, 2)
            launch.assert_called_once()

    def test_mcp_recovery_is_scheduled_only_after_the_forward_is_available(self):
        wb.update_state(self.project, phase='idle', cli_alive=True, native={'initialized': True})
        thread = Mock()
        thread.is_alive.return_value = True
        with patch.object(wb, 'WATCHERS', {self.project: thread}), patch.object(wb, 'MCP_RECOVERY', None), \
                patch.object(wb, 'ensure_tunnel', side_effect=[None, True, True]), patch.object(wb.threading, 'Thread') as worker:
            wb.reconcile_connections()
            worker.assert_not_called()
            wb.reconcile_connections()
            wb.reconcile_connections()
            worker.assert_called_once_with(target=wb.recover_workbench_connections, args=([self.project],),
                                           name='workbench-mcp-recovery', daemon=True)
            worker.return_value.start.assert_called_once()

    def test_mcp_recovery_uses_the_original_identity_and_skips_a_live_or_busy_connection(self):
        wb.update_state(self.project, phase='idle', cli_alive=True, session_id='original', native={'generation': 'worker'})
        connected = {'mcpServers': [{'name': 'workbench', 'status': 'connected'}]}
        failed = {'mcpServers': [{'name': 'workbench', 'status': 'failed'}]}
        identity = {'session_id': 'original', 'expected_generation': 'worker'}
        with patch.object(wb, 'rpc', side_effect=[connected, failed, connected]) as rpc, patch.object(native_runtime, 'save') as save:
            native_runtime.recover_workbench_mcp(self.project)
            rpc.assert_called_once_with(self.project, 'control_roundtrip', request={'subtype': 'mcp_status'}, **identity)
            native_runtime.recover_workbench_mcp(self.project)
            self.assertEqual(rpc.call_args.args, (self.project, 'recover_workbench_mcp'))
            self.assertEqual(rpc.call_args.kwargs, identity)
            self.assertEqual(save.call_args.kwargs['expected'], ('original', 'worker'))
            wb.update_state(self.project, phase='working')
            native_runtime.recover_workbench_mcp(self.project)
            self.assertEqual(rpc.call_count, 3)

    def test_remote_mcp_recovery_waits_for_http_and_only_reconnects_workbench(self):
        control = wb.folder(self.project)
        state = {'phase': 'idle', 'session_id': 'original', 'generation': 'worker'}
        (control / 'session.json').write_text(json.dumps(state))
        failed = {'mcpServers': [{'name': 'other', 'status': 'failed'}, {'name': 'workbench', 'status': 'failed'}]}
        connected = {'mcpServers': [{'name': 'other', 'status': 'failed'}, {'name': 'workbench', 'status': 'connected'}]}
        with patch.object(native_features, 'workbench_forward_ready', side_effect=[False, True]) as probe, \
                patch.object(native_features, 'control_roundtrip', side_effect=[failed, {}, connected]) as control_rpc:
            self.assertEqual(native_features.recover_workbench_mcp(control, 'original', 'worker'), {})
            self.assertEqual(native_features.recover_workbench_mcp(control, 'original', 'replaced'), {})
            control_rpc.assert_not_called()
            self.assertEqual(native_features.recover_workbench_mcp(control, 'original', 'worker'), connected)
            self.assertEqual([call.args[1] for call in control_rpc.call_args_list], [
                {'subtype': 'mcp_status'}, {'subtype': 'mcp_reconnect', 'serverName': 'workbench'}, {'subtype': 'mcp_status'}])
            self.assertEqual(probe.call_count, 2)

    def test_workbench_forward_requires_an_authenticated_mcp_response(self):
        control = wb.folder(self.project)
        config = control / 'mcp.json'
        config.write_text(json.dumps({'mcpServers': {'workbench': {
            'url': 'http://127.0.0.1:18866/mcp/test', 'headers': {'Authorization': 'Bearer fixture'}}}}))
        with patch.object(native_features, 'HTTPConnection') as connect:
            connection = connect.return_value
            response = connection.getresponse.return_value
            response.status = 200
            response.read.return_value = json.dumps({'result': {'_meta': {
                'io.modelcontextprotocol/serverInfo': {'name': 'project-workbench'}}}}).encode()
            self.assertTrue(native_features.workbench_forward_ready(control))
            connect.assert_called_once_with('127.0.0.1', 18866, timeout=2)
            self.assertEqual(connection.request.call_args.args[:2], ('POST', '/mcp/test'))
            self.assertEqual(connection.request.call_args.args[3]['Authorization'], 'Bearer fixture')
            response.status = 401
            self.assertFalse(native_features.workbench_forward_ready(control))
            self.assertEqual(connection.close.call_count, 2)

    def test_node_mcp_revision_requires_authenticated_configured_endpoint(self):
        control = wb.folder(self.project)
        config = control/'mcp.json'
        config.write_text(json.dumps({'mcpServers':{'wevia':{
            'url':'http://127.0.0.1:29876/mcp/test','headers':{'Authorization':'Bearer fixture'}}}}))
        with patch.object(native_features,'HTTPConnection') as connect, \
                patch('wevia_loopback.connect_owned') as owner:
            response=connect.return_value.getresponse.return_value
            response.status=200
            response.read.return_value=json.dumps({'result':{'capabilities':{'tools':{}},'_meta':{
                'io.modelcontextprotocol/serverInfo':{'name':'wevia'},'wevia/toolsetRevision':'a'*64}}}).encode()
            self.assertEqual(native_features.node_mcp_revision(control,29876),'a'*64)
            connect.assert_called_once_with('127.0.0.1',29876,timeout=2)
            self.assertEqual(connect.return_value.request.call_args.args[3]['Authorization'],'Bearer fixture')
            self.assertIsNone(native_features.node_mcp_revision(control,18769))
            self.assertEqual(connect.call_count,1)
            owner.assert_called_once_with(connect.return_value)
            owner.side_effect = PermissionError
            self.assertIsNone(native_features.node_mcp_revision(control,29876))
            self.assertEqual(connect.return_value.request.call_count, 1)
            owner.side_effect = None
            response.status=401
            self.assertIsNone(native_features.node_mcp_revision(control,29876))

    def test_node_mcp_reconnects_failed_or_stale_tools_only_in_original_idle_session(self):
        control=wb.folder(self.project)
        state={'phase':'idle','session_id':'original','generation':'worker'}
        (control/'session.json').write_text(json.dumps(state))
        good={'mcpServers':[{'name':'other','status':'failed'},{'name':'wevia','status':'connected'}]}
        bad={'mcpServers':[{'name':'other','status':'failed'},{'name':'wevia','status':'disconnected'}]}
        rev='a'*64
        with patch.object(native_features,'node_mcp_revision',return_value=rev), \
                patch.object(native_features,'control_roundtrip',side_effect=[good,good,{},good,bad,{},good]) as rpc:
            self.assertEqual(native_features.recover_node_mcp(control,'original','worker',29876,rev)['wevia_toolset_revision'],rev)
            self.assertEqual(rpc.call_count,1)
            self.assertTrue(native_features.recover_node_mcp(control,'original','worker',29876,'b'*64)['wevia_reconnected'])
            self.assertTrue(native_features.recover_node_mcp(control,'original','worker',29876,rev)['wevia_reconnected'])
            self.assertEqual([c.args[1] for c in rpc.call_args_list if c.args[1]['subtype']=='mcp_reconnect'],
                             [{'subtype':'mcp_reconnect','serverName':'wevia'}]*2)
            (control/'session.json').write_text(json.dumps({**state,'phase':'working'}))
            self.assertEqual(native_features.recover_node_mcp(control,'original','worker',29876,rev),{})
            self.assertEqual(native_features.recover_node_mcp(control,'original','replaced',29876,rev),{})
            self.assertEqual(rpc.call_count,7)

    def test_node_monitor_does_not_require_legacy_tunnel_or_control_channel(self):
        wb.update_state(self.project,phase='idle',cli_alive=True,session_id='original',
                        native={'initialized':True,'generation':'worker'})
        thread=Mock()
        thread.is_alive.return_value=True
        with patch.object(wb,'NODE_STATE',str(wb.STATE)),patch.object(wb,'WATCHERS',{self.project:thread}), \
                patch.object(wb,'MCP_RECOVERY',None),patch.object(wb,'NODE_MCP_RECOVERY_AT',0), \
                patch.object(wb,'ensure_tunnel') as tunnel,patch.object(wb.threading,'Thread') as worker:
            wb.reconcile_connections()
            wb.reconcile_connections()
            tunnel.assert_not_called()
            worker.assert_called_once()
        result={'mcpServers':[{'name':'wevia','status':'connected','headers':{'Authorization':'hidden'}}],
                'wevia_toolset_revision':'a'*64,'wevia_reconnected':True}
        with patch.object(wb,'NODE_STATE',str(wb.STATE)),patch.object(wb,'rpc',return_value=result) as rpc, \
                patch.object(live,'control_channel',return_value=None):
            wb.recover_workbench_connections([self.project])
            rpc.assert_called_once_with(self.project,'recover_workbench_mcp',known_revision=None,
                                        session_id='original',expected_generation='worker')
        saved=wb.read(wb.folder(self.project)/'runtime.json')
        self.assertEqual(saved['wevia_toolset_revision'],'a'*64)
        self.assertNotIn('headers',saved['mcp_servers'][0])

    def test_automatic_reconnect_keeps_offset_and_reports_recovery_without_starting_model(self):
        import base64,zlib,json
        raw=(json.dumps({'type':'result','session_id':'original','usage':{}})+'\n').encode()
        frame={'state':{'phase':'idle'},'alive':False,'native':{},'stderr':'','chunk':base64.b64encode(zlib.compress(raw)).decode(),'offset':len(raw),'eof':True}
        replies=[subprocess.SubprocessError('silent connection'),frame]
        wb.update_state(self.project,phase='working',cli_alive=True,session_id='original')
        wb.WATCH_EVENTS[self.project]=Mock()
        with patch.object(wb,'rpc',side_effect=replies) as rpc,patch.object(wb,'ensure_tunnel'),patch.object(wb,'start_remote') as start:
            wb.watch(self.project);start.assert_not_called()
        self.assertEqual([call.kwargs['offset'] for call in rpc.call_args_list],[0,0])
        self.assertEqual((wb.folder(self.project)/'stream.jsonl').read_bytes(),raw)
        s=wb.state(self.project);self.assertEqual(s['session_id'],'original');self.assertEqual(s['connection_recovery']['status'],'recovered')
        self.assertEqual(s['connection_recovery']['attempt'],1)

    def test_start_after_sync_discards_prelaunch_status_in_old_subscription(self):
        import base64,zlib
        with patch.object(wb,'ensure_watch'):message=wb.send(self.project,'first turn')
        path=wb.folder(self.project)/'outbox'/(message['id']+'.json')
        item=wb.read(path);item['sync_before']=True;bridge.save(path,item)
        raw=(json.dumps({'type':'assistant','message':{'content':[{'type':'text','text':'recovered output'}]}})+'\n').encode()
        terminal={'state':{'phase':'stopped'},'alive':False,'native':{},'stderr':'',
                  'chunk':base64.b64encode(zlib.compress(raw)).decode(),'offset':len(raw),'eof':True}
        feeds=[]
        class Feed:
            def __init__(self,*args):self.index=len(feeds);self.calls=0;self.closed=False;feeds.append(self)
            def next(self,timeout):
                self.calls+=1
                if self.index==0 and self.calls==1:
                    item['sync_before']=False;bridge.save(path,item)
                    return None
                if self.index==0:
                    return {**terminal,'state':{'phase':'not_started'},'offset':0,
                            'chunk':base64.b64encode(zlib.compress(b'')).decode()}
                return terminal
            def close(self):self.closed=True
        def start(route):wb.update_state(route,phase='starting')
        with patch.object(live,'RemoteFollow',Feed),patch.object(wb,'start_remote',side_effect=start) as launch,\
             patch.object(wb,'rpc',return_value={'queued':True}),patch.object(wb,'check_quota_in_background'),\
             patch('project_sync.wake'):
            wb.watch(self.project)
        launch.assert_called_once_with(self.project)
        self.assertEqual(len(feeds),2);self.assertTrue(feeds[0].closed)
        self.assertTrue(any(row['text']=='recovered output' for row in wb.messages(self.project)))
        self.assertEqual(wb.state(self.project)['stream_offset'],len(raw))

    def test_accepted_first_launch_is_not_repeated_before_first_status(self):
        import base64,zlib
        with patch.object(wb,'ensure_watch'):wb.send(self.project,'first turn')
        frame={'state':{'phase':'stopped'},'alive':False,'native':{},'stderr':'',
               'chunk':base64.b64encode(zlib.compress(b'')).decode(),'offset':0,'eof':True}
        def start(route):wb.update_state(route,phase='starting',cli_alive=False)
        with patch.object(wb,'start_remote',side_effect=start) as launch,patch.object(wb,'rpc',side_effect=[{'queued':True},frame]):
            wb.watch(self.project)
        launch.assert_called_once_with(self.project)

    def test_start_acknowledgement_publishes_starting_before_worker_exists(self):
        control=self.fixture.base/'control';control.mkdir()
        request={'root':'fixture','op':'start','id':'fixture','source':'# worker',
                 'new_session_id':'fixture-session'}
        def launch(*args,**kwargs):
            poll=remote.dispatch({'root':'fixture','op':'poll'})
            self.assertEqual(poll['state']['phase'],'starting')
            self.assertEqual(poll['state']['session_id'],'fixture-session')
            self.assertFalse(poll['alive'])
        with patch.object(remote,'root_paths',return_value=(self.fixture.base,self.fixture.cloud,control)),\
             patch.object(remote,'alive',return_value=False),patch.object(remote.subprocess,'run',side_effect=launch):
            self.assertTrue(remote.dispatch(request)['started'])

    def test_failed_tmux_launch_restores_previous_state(self):
        control=self.fixture.base/'control';control.mkdir()
        previous={'phase':'stopped','session_id':'old'};bridge.save(control/'session.json',previous)
        with patch.object(remote,'root_paths',return_value=(self.fixture.base,self.fixture.cloud,control)),\
             patch.object(remote,'alive',return_value=False),\
             patch.object(remote.subprocess,'run',side_effect=subprocess.CalledProcessError(1,['tmux'])):
            with self.assertRaises(subprocess.CalledProcessError):
                remote.dispatch({'root':'fixture','op':'start','id':'fixture','source':'# worker'})
        self.assertEqual(wb.read(control/'session.json'),previous)

    def test_failed_managed_launch_only_rolls_back_its_own_marker(self):
        control = self.fixture.base / 'control'
        control.mkdir()
        path = control / 'session.json'
        request = {'op':'start', 'root':'fixture', 'new_session_id':'new'}

        def fail(*_):
            self.assertEqual(wb.read(path)['phase'], 'starting')
            if advanced:
                remote.save(path, {'phase':'idle', 'generation':'newer'})
            raise OSError('lost reply')

        for advanced in (False, True):
            with patch.dict(os.environ, WEVIA_CLAUDE_STATE=str(self.fixture.base), WEVIA_SESSION_PROGRAM='fake'), \
                 patch.object(remote, 'root_paths', return_value=(self.fixture.base,self.fixture.cloud,control)), \
                 patch.object(remote, 'alive', return_value=False), patch('wevia_process.start', side_effect=fail), \
                 self.assertRaisesRegex(OSError, 'lost reply'):
                remote.dispatch(request)
            self.assertEqual(wb.read(path), {'phase':'idle','generation':'newer'} if advanced else None)


if __name__=='__main__':unittest.main()
