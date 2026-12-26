"""Native UI/backend checks with fake CLI processes and an in-memory SDK surface."""
import json
from pathlib import Path
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen
import uuid

import activity
import base64
import bridge
import dashboard as ui
import live_updates as live
import native_features as nf
import remote_session as rs
import session_service as service
import sessions
import workbench as wb
from tests import test_dashboard as fixtures


class NativeProjectDiscoveryTest(unittest.TestCase):
    def test_existing_native_projects_and_history_use_the_original_working_directory(self):
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            state = base / 'console'
            state.mkdir()
            manual = base / 'manual'
            workspace = base / 'work'
            manual.mkdir()
            workspace.mkdir()
            identifier = str(uuid.uuid4())
            record = SimpleNamespace(session_id=identifier, cwd=str(workspace), last_modified=1, first_prompt='历史会话')
            sdk = Mock()
            sdk.list_sessions.side_effect = lambda directory=None, **_: [record, record] if not directory else (
                [record] if directory == str(workspace) else [])
            message = SimpleNamespace(type='user', uuid=str(uuid.uuid4()), session_id=identifier,
                                      message={'content': '历史会话'})
            sdk.get_session_messages.return_value = [message]
            with patch.multiple(wb, STATE=state, NODE_STATE=str(state), NATIVE_PROJECT_SCAN_AT=float('-inf')), \
                    patch.dict(rs.os.environ, {'WEVIA_CLAUDE_STATE': str(state)}), patch.object(nf, 'sdk', return_value=sdk), \
                    patch.object(wb, 'start_remote') as start:
                selected = wb.register(str(manual))['id']
                rows = wb.projects()
                self.assertEqual([row['workspace'] for row in rows], [str(manual), str(workspace)])
                self.assertEqual(wb.read(state / 'projects.json')['selected'], selected)
                project = rows[1]['id']
                self.assertNotIn('automatic_sync', wb.config(project))
                self.assertEqual(wb.projects(), rows)
                self.assertEqual(sessions.catalog(project)['sessions'][0]['session_id'], identifier)
                self.assertEqual(sessions.history(project, identifier, 0)['messages'][0]['native_uuid'], message.uuid)
                start.assert_not_called()

    def test_managed_resume_preserves_the_verified_worktree(self):
        from types import SimpleNamespace
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder).resolve()
            state = base/'console'
            main, branch = base/'main', base/'branch'
            for path in (state, main, branch):
                path.mkdir()
            sid = str(uuid.uuid4())
            sdk = Mock()
            sdk.list_sessions.return_value=[SimpleNamespace(session_id=sid, cwd=str(branch), first_prompt='branch')]
            sdk.get_session_messages.return_value=[]
            with patch.multiple(wb, STATE=state, NODE_STATE=str(state)), patch.dict(rs.os.environ, {'WEVIA_CLAUDE_STATE':str(state)}), \
                 patch.object(nf,'sdk',return_value=sdk), patch.object(nf,'_project_directories',return_value={branch,main}), \
                 patch.object(wb,'start_remote'), patch.object(wb,'ensure_watch'):
                project = wb.register(str(main))['id']
                route = sessions.activate(project,sid)['route_id']
                self.assertEqual(sessions.native_workspace(route), str(branch))
                request = dict(root=wb.state(route)['remote_root'], control_id=route, native_cwd=sessions.native_workspace(route))
                self.assertEqual(rs.session_paths(request)[1], branch)
                branch.rmdir()
                with self.assertRaisesRegex(ValueError,'工作树'):
                    rs.session_paths(request)

    def test_legacy_session_claim_is_bound_to_a_live_matching_worker(self):
        with tempfile.TemporaryDirectory() as folder:
            home = Path(folder)
            root = home / 'claude-workspaces' / 'project-existing'
            lane = root / 'control' / 'sessions' / ('v_' + '1' * 32)
            lane.mkdir(parents=True)
            identifier = str(uuid.uuid4())
            (lane / 'session.json').write_text(json.dumps({'session_id': identifier}), encoding='utf-8')
            with patch.object(rs.Path, 'home', return_value=home), patch.object(rs, 'alive', return_value=True) as alive:
                self.assertFalse(rs.legacy_session_running(root / 'project', str(uuid.uuid4())))
                self.assertTrue(rs.legacy_session_running(root / 'project', identifier))
                alive.assert_called_once_with(lane)


class NativeCheck(unittest.TestCase):
    def test_logged_tool_result_keeps_text_and_serves_its_local_image(self):
        sid = wb.state(self.project).get('session_id') or 'image-session'
        png = b'\x89PNG\r\n\x1a\nfixture'
        result = {
            'type':'user', 'session_id':sid,
            'message':{'content':[{'type':'tool_result','tool_use_id':'tool-image',
                'content':[{'type':'text','text':'rendered'},
                           {'type':'image','source':{'type':'base64','media_type':'image/png',
                                                     'data':base64.b64encode(png).decode()}}]}]},
        }
        (wb.folder(self.project)/'stream.jsonl').write_text(json.dumps(result)+'\n')
        activity.scan(self.project)
        detail = activity.tool(self.project,'tool-image',sid)
        self.assertEqual(detail['output'],'rendered')
        self.assertEqual(detail['image_count'],1)
        self.assertEqual(activity.tool_image(self.project,sid,'tool-image',0),(png,'image/png'))
        with self.assertRaises(ValueError):
            activity.tool_image(self.project,'other-session','tool-image',0)

    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp()
        self.project=self.fixture.project_id
        self.sid=str(uuid.uuid4())
        wb.update_state(self.project,session_id=self.sid,cli_alive=True,phase='working')

    def tearDown(self):
        self.fixture.tearDown()

    def test_new_session_isolated_routes_queues_tokens_and_shared_project_files(self):
        before=wb.state(self.project)
        route=sessions.create(self.project,title='中文新会话')
        self.assertEqual(wb.state(self.project),before)
        self.assertEqual(wb.config(route),wb.config(self.project))
        self.assertEqual(wb.baseline_path(route),wb.baseline_path(self.project))
        self.assertNotEqual(wb.token(route),wb.token(self.project))
        with patch.object(wb,'ensure_watch') as watcher:
            item=wb.send(route,'新会话的消息')
        watcher.assert_called_once_with(route)
        self.assertEqual(wb.state(self.project),before)
        self.assertEqual(item['session_id'],wb.state(route)['session_id'])
        self.assertFalse((wb.folder(self.project)/'outbox'/(item['id']+'.json')).exists())
        self.assertTrue((wb.folder(route)/'outbox'/(item['id']+'.json')).exists())
        self.assertEqual(len(wb.projects()),1)

    def test_native_control_paths_do_not_replace_legacy_worker(self):
        route=sessions.create(self.project)
        with patch.object(rs,'root_paths',return_value=(self.fixture.base,self.fixture.cloud,self.fixture.base/'control')):
            rs.dispatch({'root':'fixture','op':'prepare'})
            rs.dispatch({'root':'fixture','control_id':route,'op':'prepare'})
            self.assertTrue((self.fixture.base/'control/sessions'/route).is_dir())
            with self.assertRaisesRegex(ValueError,'runtime'):
                rs.dispatch({'root':'fixture','control_id':'../../outside','op':'prepare'})

    def test_session_history_preview_uses_official_data_without_starting_cli(self):
        other=str(uuid.uuid4());message=str(uuid.uuid4())
        payload={'messages':[{'type':'assistant','uuid':message,'session_id':other,'message':{'content':[{'type':'text','text':'历史中文'}]}}], 'offset':0,'next_offset':1,'more':False}
        with patch.object(wb,'rpc',return_value=payload),patch.object(wb,'start_remote') as start,patch.object(wb,'ensure_watch') as watch:
            value=service.view(self.project,other)
        self.assertTrue(value['historical']);self.assertEqual(value['messages'][0]['native_uuid'],message)
        self.assertEqual(value['state']['session_id'],other)
        self.assertEqual(wb.state(self.project)['phase'],'working')
        start.assert_not_called();watch.assert_not_called()

    def test_fork_preserves_native_message_id_and_does_not_run_model(self):
        point=str(uuid.uuid4());forked=str(uuid.uuid4())
        with patch.object(wb,'rpc',return_value={'session_id':forked}) as rpc,patch.object(wb,'start_remote') as start:
            result=sessions.fork(self.project,self.sid,point,'另一个方向')
        self.assertEqual(rpc.call_args.kwargs['message_id'],point)
        self.assertEqual(result['session_id'],forked)
        self.assertFalse(wb.state(result['route_id'])['fresh_session'])
        self.assertEqual(wb.state(self.project)['session_id'],self.sid)
        start.assert_not_called()
        inherited={'messages':[{'type':'user','uuid':point,'session_id':forked,'message':{'content':'继承的上下文'}}], 'offset':0,'next_offset':1,'more':False}
        with patch.object(wb,'rpc',return_value=inherited),patch.object(wb,'start_remote') as start:
            view=service.view(self.project,forked)
        self.assertEqual(view['messages'][0]['text'],'继承的上下文')
        self.assertEqual(view['session_title'],'另一个方向')
        start.assert_not_called()

    def test_official_sdk_helpers_scope_sessions_and_preserve_uuid(self):
        other=str(uuid.uuid4());point=str(uuid.uuid4())
        api=SimpleNamespace(list_sessions=Mock(return_value=[SimpleNamespace(session_id=self.sid,summary='原生')]),
            fork_session=Mock(return_value=SimpleNamespace(session_id=other)),rename_session=Mock(),
            get_session_messages=Mock(return_value=[SimpleNamespace(type='assistant',uuid=point,session_id=self.sid,message={'content':[]})]))
        with patch.object(nf,'sdk',return_value=api):
            nf.session_operation(self.fixture.cloud,{'action':'fork','session_id':self.sid,'message_id':point,'title':'分支'})
            self.assertEqual(api.fork_session.call_args.kwargs['up_to_message_id'],point)
            self.assertEqual(api.fork_session.call_args.kwargs['directory'],str(self.fixture.cloud))
            rows=nf.session_operation(self.fixture.cloud,{'action':'history','session_id':self.sid,'limit':1})
            self.assertEqual(rows['messages'][0]['uuid'],point)
            with self.assertRaisesRegex(ValueError,'此项目'):
                nf.session_operation(self.fixture.cloud,{'action':'rename','session_id':other,'title':'不可改'})
            api.rename_session.assert_not_called()

    def write_events(self,events):
        path=wb.folder(self.project)/'stream.jsonl'
        with path.open('a') as output:
            for event in events:output.write(json.dumps(event,ensure_ascii=False)+'\n')
        activity.scan(self.project)

    def test_activity_indexes_outputs_native_ids_sessions_context_and_task_runs(self):
        other=str(uuid.uuid4());message=str(uuid.uuid4());tool='toolu_one'
        self.write_events([
          {'type':'assistant','uuid':message,'session_id':self.sid,'message':{'usage':{'input_tokens':100,'cache_read_input_tokens':200,'output_tokens':40},'content':[{'type':'tool_use','id':tool,'name':'Bash','input':{'command':'echo 中文'}}]}},
          {'type':'user','session_id':self.sid,'tool_use_result':{'duration_ms':250,'exit_code':7},'message':{'content':[{'type':'tool_result','tool_use_id':tool,'is_error':True,'content':'失败中文🙂'}]}},
          {'type':'result','session_id':self.sid,'usage':{'input_tokens':9000000}},
          {'type':'system','subtype':'task_started','session_id':self.sid,'task_id':'task1','run_id':'run1','description':'第一次','task_type':'local_bash'},
          {'type':'system','subtype':'task_started','session_id':self.sid,'task_id':'task1','run_id':'run2','description':'第二次','task_type':'local_bash'},
          {'type':'system','subtype':'task_notification','session_id':self.sid,'task_id':'task1','run_id':'run1','status':'completed','summary':'第一次结束'},
          {'type':'assistant','session_id':other,'message':{'content':[{'type':'tool_use','id':tool,'name':'Read','input':{'file_path':'other.py'}}]}}
        ])
        result=activity.snapshot(self.project)
        self.assertEqual(result['context']['totalTokens'],300)
        self.assertEqual(len(result['tools']),1);self.assertEqual(result['tools'][0]['native_uuid'],message)
        detail=activity.tool(self.project,tool)
        self.assertEqual(detail['output'],'失败中文🙂');self.assertEqual(detail['exit_code'],7);self.assertEqual(detail['duration'],250)
        runs={row['run_id']:row['status'] for row in result['tasks']}
        self.assertEqual(runs,{'run2':'running'},'Late completion of an older run cannot replace the current run')
        activity.scan(self.project);self.assertEqual(len(activity.snapshot(self.project)['tasks']),1)
        self.assertEqual(activity.snapshot(self.project,other)['tools'][0]['name'],'Read')
        self.write_events([
          {'type':'system','subtype':'background_tasks_changed','session_id':self.sid,'tasks':[{'task_id':'restored','run_id':'run1','description':'恢复的代理','task_type':'local_agent'}]},
          {'type':'system','subtype':'task_updated','session_id':self.sid,'task_id':'restored','run_id':'run1','patch':{'status':'completed','end_time':123}},
          {'type':'tool_progress','session_id':self.sid,'tool_use_id':tool+'-heartbeat-9','tool_name':'Bash','elapsed_time_seconds':30,'heartbeat':True},
          {'type':'tool_progress','session_id':self.sid,'tool_use_id':'active','tool_name':'Bash','elapsed_time_seconds':30}
        ])
        restored=next(r for r in activity.snapshot(self.project)['tasks'] if r['id']=='restored')
        self.assertEqual(restored['status'],'completed');self.assertEqual(restored['description'],'恢复的代理')
        self.assertEqual(activity.tool(self.project,tool)['duration'],250,'Late heartbeats do not reopen completed tools')
        self.assertEqual(activity.tool(self.project,'active')['duration'],30000)
        self.assertFalse(any('-heartbeat-' in row['id'] for row in activity.snapshot(self.project)['tools']))

    def test_partial_records_and_output_paging_do_not_drop_unicode(self):
        payload='中文🙂'*10000
        event={'type':'user','session_id':self.sid,'message':{'content':[{'type':'tool_result','tool_use_id':'t','content':payload}]}}
        path=wb.folder(self.project)/'stream.jsonl';path.write_text(json.dumps(event,ensure_ascii=False))
        activity.scan(self.project);self.assertEqual(activity.snapshot(self.project)['tools'],[])
        with path.open('a') as output:output.write('\n')
        activity.scan(self.project)
        a=activity.tool(self.project,'t',offset=0,max_chars=123)
        b=activity.tool(self.project,'t',offset=a['next_offset'],max_chars=65536)
        self.assertEqual(a['output']+b['output'],payload)

    def test_control_receipt_uses_existing_inbox_and_does_not_modify_worker_state(self):
        control=self.fixture.base/'receipt';control.mkdir()
        state={'generation':'existing','session_id':self.sid};(control/'session.json').write_text(json.dumps(state))
        (control/'stream.jsonl').touch()
        seen=[]
        def worker():
            deadline=time.monotonic()+3
            while time.monotonic()<deadline:
                files=list((control/'native-inbox').glob('*.json'))
                if files:
                    value=json.loads(files[0].read_text());seen.append(value)
                    with (control/'stream.jsonl').open('a') as output:output.write(json.dumps({'type':'control_response','response':{'request_id':value['wire']['request_id'],'subtype':'success','response':{'totalTokens':12,'maxTokens':100}}})+'\n')
                    return
                time.sleep(.01)
        thread=threading.Thread(target=worker);thread.start()
        response=nf.control_roundtrip(control,{'subtype':'get_context_usage','detail':'summary'},self.sid,timeout=3);thread.join()
        self.assertEqual(response['totalTokens'],12);self.assertEqual(seen[0]['generation'],'existing')
        self.assertEqual(json.loads((control/'session.json').read_text()),state)

    def test_validation_is_bound_to_its_route_and_remains_browsable_from_history(self):
        route=sessions.create(self.project)
        sid=wb.state(route)['session_id']
        job=self.fixture.legacy_job(route=route)
        self.assertEqual(job['session_id'],sid)
        self.assertEqual(service.job_route(self.project,sid,job['id']),route)
        with self.assertRaisesRegex(ValueError,'没有找到'):
            service.job_route(self.project,self.sid,job['id'])
        self.assertEqual(service.view(self.project,self.sid)['jobs'],[])

    def test_http_session_views_and_messages_are_isolated(self):
        route=sessions.create(self.project);sid=wb.state(route)['session_id']
        wb.append(self.project,'assistant','原会话内容')
        server=ui.ThreadingHTTPServer(('127.0.0.1',0),ui.Handler)
        server.console_credential = 'fixture-console-credential'
        thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
        host = '127.0.0.1:' + str(server.server_address[1])
        base = 'http://' + host
        headers = {'X-Wevia-Console':server.console_credential,'X-Workspace-Token':ui.CSRF,'Origin':'https://' + host}
        try:
            with urlopen(Request(base+'/api/project?id='+self.project+'&session='+sid, headers=headers)) as response:value=json.load(response)
            self.assertEqual(value['id'],self.project);self.assertEqual(value['route_id'],route);self.assertEqual(value['messages'],[])
            with patch.object(wb,'ensure_watch'):
                with urlopen(Request(base+'/api/message',data=json.dumps({'id':self.project,'session':sid,'text':'仅发送到新会话'}).encode(),headers=headers)) as response:sent=json.load(response)
            self.assertEqual(sent['session_id'],sid)
            self.assertEqual(wb.messages(self.project)[-1]['text'],'原会话内容')
            self.assertEqual(wb.messages(route)[-1]['text'],'仅发送到新会话')
        finally:server.shutdown();server.server_close();thread.join()


if __name__=='__main__':unittest.main()
