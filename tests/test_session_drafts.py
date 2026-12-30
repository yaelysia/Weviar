"""Drafts are separate from conversation history and never start a model."""
import json
from pathlib import Path
from types import SimpleNamespace
import threading
import unittest
from unittest.mock import patch, Mock
from urllib.request import Request,urlopen
import uuid

import attachments
import bridge
import native_features
import native_runtime
import sessions
import session_service
from tests import test_dashboard as fixtures
import workbench as wb


class SessionDraftCheck(fixtures.ProjectCase):
    def test_stale_catalog_visible_while_one_refresh_is_blocked(self):
        path = wb.folder(self.project) / 'session-catalog.json'
        wb.bridge.save(path, {'version': 2, 'sessions': [], 'checked_at':'2020-01-01T00:00:00+00:00'})
        started, finish = threading.Event(), threading.Event()
        def scan(*args, **kwargs):
            started.set()
            finish.wait(5)
            return {'sessions': []}
        with patch.object(wb, 'NODE_STATE', True), patch.object(wb, 'rpc', side_effect=scan) as rpc:
            try:
                self.assertTrue(sessions.catalog(self.project)['refreshing'])
                self.assertTrue(started.wait(2))
                self.assertTrue(sessions.catalog(self.project)['refreshing'])
                self.assertEqual(rpc.call_count, 1)
            finally:
                finish.set()
                sessions._catalog_refreshes[path][0].result(5)
            self.assertNotIn('refreshing', sessions.catalog(self.project))

    def test_live_suggestion_is_not_a_message_and_waits_for_an_empty_queue(self):
        import agent_panel
        route = sessions.new_draft(self.project)
        sid = wb.state(route)['session_id']
        suggestion = {'turn_id':'first','text':'验证一下'}
        wb.update_state(route,phase='idle',cli_alive=True,native={'suggestion':suggestion})
        page = agent_panel.live(self.project,sid,after=0)
        self.assertEqual(page['suggestion'],suggestion)
        self.assertEqual(page['tail']['messages'],[])
        outbox = wb.folder(route)/'outbox'
        outbox.mkdir(exist_ok=True)
        (outbox/'queued.json').write_text('{}')
        self.assertIsNone(agent_panel.live(self.project,sid)['suggestion'])

    def test_native_question_phase_tracks_only_outstanding_requests(self):
        import agent_panel
        route = sessions.new_draft(self.project)
        sid = wb.state(route)['session_id']
        ask = {'subtype':'can_use_tool','tool_name':'AskUserQuestion',
               'input':{'questions':[{'question':'Q','options':[{'label':'A','description':'x'*9000}]}]}}
        requests = [{'id':str(i),'request':ask} for i in range(35)]
        chunk = (json.dumps({'type':'assistant','message':{'content':[{'type':'text','text':'ready'}]}})+'\n').encode()
        def apply(data,pending):
            wb.apply_frame(route,dict(chunk=data,offset=len(chunk),native=dict(requests=pending),
                state=dict(phase='working'),stderr='',alive=True))
            return agent_panel.live(self.project,sid)
        wb.update_state(route,phase='working',parsed_offset=0,stream_offset=0)
        page = apply(chunk,requests)
        self.assertEqual(page['phase'],'waiting_input')
        self.assertGreater(len(page['pending']),8)
        self.assertEqual(len(page['pending'])+page['pending_more'],35)
        self.assertFalse(page['pending'][0]['truncated'])
        self.assertEqual(json.loads(page['pending'][0]['details']),ask['input'])
        self.assertEqual(apply(b'',[])['phase'],'working')
        apply(b'',requests[:2])
        with patch.object(wb,'rpc',return_value={'queued':True}),patch.object(wb,'ensure_watch'):
            wb.native_response(route,'0',{'behavior':'deny'})
            self.assertEqual(wb.state(route)['phase'],'waiting_input')
            wb.native_response(route,'1',{'behavior':'deny'})
            self.assertEqual(wb.state(route)['phase'],'working')
            self.assertFalse(agent_panel.live(self.project,sid)['pending'])
            # A status frame already in flight cannot reopen the same requests.
            self.assertFalse(apply(b'',requests[:2])['pending'])

    def test_question_history_and_incremental_reply_exclude_other_tool_outputs(self):
        import agent_panel
        import cc_terminal
        route = sessions.new_draft(self.project)
        sid = wb.state(route)['session_id']
        log = self.fixture.workspace/'questions.jsonl'
        def append(kind,blocks,**more):
            with log.open('a',encoding='utf8') as f:
                print(json.dumps(dict(type=kind,sessionId=sid,uuid=str(uuid.uuid4()),message={'content':blocks},**more)),file=f)
        def result(key,text):
            return {'type':'tool_result','tool_use_id':key,'content':text}
        ask = {'type':'tool_use','name':'AskUserQuestion','id':'q','input':{
            'questions':[{'question':'Pick one','options':[{'label':'A'},{'label':'B'}]}]}}
        append('assistant',[ask,{'type':'tool_use','name':'Read','id':'file'}])
        append('assistant',[dict(ask,id='other')],isSidechain=True)
        with patch.object(cc_terminal,'transcript',return_value=log):
            page = agent_panel.live(self.project,sid,after=0)['tail']
            self.assertEqual(page['messages'],[{'role':'assistant','text':'Pick one\n- A\n- B'}])
            append('user',[result('file','private file'),result('other','sidechain'),result('q','Pick one: B')])
            cursor = {k:page[k] for k in ('after','source')}
            tail = agent_panel.live(self.project,sid,**cursor)['tail']
            self.assertEqual(tail['messages'],[{'role':'user','text':'Pick one: B'}])
            self.assertFalse(cc_terminal.input_confirmed(route,sid,cursor,'Pick one: B'))
            all_rows = cc_terminal.chat_page(self.project,sid)['messages']
            self.assertEqual([r['text'] for r in all_rows if r['kind']=='user'],['Pick one: B'])
            append('assistant',[dict(ask,id='second')])
            append('user',[result('second','native details')], toolUseResult={'answers':{'Pick one':'A'}})
            self.assertEqual(cc_terminal.chat_page(self.project,sid)['messages'][-1]['text'],'Pick one：A')

    def test_live_tail_follows_committed_native_text_during_tools(self):
        import agent_panel
        import cc_terminal
        route = sessions.new_draft(self.project)
        sid = wb.state(route)['session_id']
        log = self.fixture.workspace / 'stream-test.jsonl'
        log.write_bytes(b'')
        with patch.object(cc_terminal, 'transcript', return_value=log):
            wb.update_state(route, phase='working', partial_text='先查')
            first = agent_panel.live(self.project,sid,after=0)
            self.assertEqual(first['partial'], '先查')
            row = dict(type='assistant', sessionId=sid, uuid='answer',
                       message={'content':[{'type':'text','text':'先查真机状态'}]})
            log.write_text(json.dumps(row)+'\n',encoding='utf8')
            wb.update_state(route,partial_text='')
            next_page = agent_panel.live(self.project,sid,after=0,source=first['tail']['source'],revision=first['revision'])
            tail = next_page['tail']
            self.assertEqual(tail['messages'],[{'role':'assistant','text':'先查真机状态'}])
            self.assertEqual(agent_panel.live(self.project,sid,after=tail['after'],source=tail['source'])['tail']['messages'],[])
            # A long gap can fill the first page entirely with tool blocks.
            row['message']['content']=[dict(type='tool_use',name='Read',id=str(i)) for i in range(80)]
            with log.open('a',encoding='utf8') as stream:
                print(json.dumps(row),file=stream)
                row['message']['content']='最终回复'
                print(json.dumps(row),file=stream)
            wb.update_state(route,phase='idle')
            full=agent_panel.live(self.project,sid,after=tail['after'],source=tail['source'])['tail']
            self.assertTrue(full['more'])
            self.assertEqual(full['messages'],[])
            last=agent_panel.live(self.project,sid,after=full['after'],source=full['source'])['tail']
            self.assertEqual(last['messages'],[{'role':'assistant','text':'最终回复'}])
            self.assertFalse(last['more'])

    def test_idle_panel_catches_external_final_line_without_state_notification(self):
        import agent_panel
        import cc_terminal
        route=sessions.new_draft(self.project)
        sid=wb.state(route)['session_id']
        wb.update_state(route,phase='idle')
        log=self.fixture.workspace/'native-tail.jsonl'
        record=json.dumps(dict(type='assistant',sessionId=sid,uuid='late',message={'content':'检查已完成'}))
        with patch.object(cc_terminal,'transcript',return_value=log):
            log.write_bytes(record.encode())
            first=agent_panel.live(self.project,sid,after=0)
            self.assertEqual(first['tail']['messages'],[])
            self.assertEqual(first['tail']['after'],0)
            with log.open('ab') as native:
                native.write(b'\n')
            last=agent_panel.live(self.project,sid,source=first['tail']['source'],after=0)
            self.assertEqual((last['phase'],last['revision']),('idle',first['revision']))
            self.assertEqual(last['tail']['messages'],[{'role':'assistant','text':'检查已完成'}])
            quiet=agent_panel.live(self.project,sid,source=last['tail']['source'],after=last['tail']['after'])
            self.assertEqual(quiet['tail']['messages'],[])

    def test_panel_pairs_echo_by_input_id_and_limits_tool_summary(self):
        import agent_panel
        import cc_terminal
        route = sessions.new_draft(self.project)
        sid = wb.state(route)['session_id']
        log = self.fixture.workspace / 'inputs.jsonl'
        log.write_text(json.dumps(dict(type='user',sessionId=sid,uuid='second',message={'content':'同样的内容'}))+'\n', encoding='utf8')
        tools = [dict(type='tool_use',id='a',name='Read',input={'file_path':'/private/demo.js'}),
                 dict(type='tool_use',id='b',name='Bash',input={'description':'检查项目','command':'private'}),
                 dict(type='tool_use',id='c',name='Edit',input={'new_string':'private'*5000})]
        with (wb.folder(route)/'stream.jsonl').open('a',encoding='utf8') as stream:
            print(json.dumps(dict(type='assistant',session_id=sid,message={'content':tools})),file=stream)
            print(json.dumps(dict(type='tool_progress',session_id=sid,tool_use_id='b',elapsed_time_seconds=1.5)),file=stream)
        wb.parse_stream(route)
        with patch.object(cc_terminal,'transcript',return_value=log):
            page=agent_panel.live(self.project,sid,after=0)
        self.assertEqual(page['tail']['messages'],[{'role':'user','text':'同样的内容','input_id':'second'}])
        large, command, read = page['tools']
        self.assertNotIn('detail',large)
        self.assertEqual((command['detail'],command['duration'],read['detail']),('检查项目',1500,'demo.js'))
        self.assertNotIn('private',json.dumps(page['tools']))

    def test_live_tool_total_exceeds_both_display_and_history_limits(self):
        import agent_panel
        route = sessions.new_draft(self.project)
        sid = wb.state(route)['session_id']
        def emit(*events):
            with (wb.folder(route)/'stream.jsonl').open('a', encoding='utf8') as stream:
                for row in events:
                    print(json.dumps(dict(session_id=sid, **row)),file=stream)
            wb.parse_stream(route)
            return agent_panel.live(self.project,sid)
        def calls(start,n):
            return dict(type='assistant',message={'content':[
                dict(type='tool_use',id=str(i),name='Read',input={}) for i in range(start,start+n)]})
        emit(calls(0,2),dict(type='result'))
        page = emit(calls(2,105),dict(type='tool_progress',tool_use_id='2',tool_name='Read'))
        self.assertEqual((page['tool_count'],len(page['tools']),page['tools'][0]['id']),(105,30,'106'))
        self.assertEqual(emit(dict(type='result'))['tool_count'],105)
        self.assertEqual(emit(calls(107,1))['tool_count'],1)

    def test_live_tools_follow_cli_turns(self):
        import activity
        import agent_panel
        route = sessions.new_draft(self.project)
        sid = wb.state(route)['session_id']

        def emit(kind, **fields):
            with (wb.folder(route)/'stream.jsonl').open('a', encoding='utf8') as stream:
                print(json.dumps(dict(type=kind, session_id=sid, **fields)), file=stream)
            wb.parse_stream(route)
            return [row['id'] for row in agent_panel.live(self.project, sid)['tools']]

        def tool(key):
            return emit('assistant', message={'content':[{'type':'tool_use','name':'Read','id':key,'input':{}}]})

        self.assertEqual(tool('a'), ['a'])
        emit('user', message={'content':[{'type':'tool_result','tool_use_id':'a','content':'ok'}]})
        self.assertEqual(tool('b'), ['b','a'])
        self.assertEqual(emit('result'), ['b','a'])
        self.assertEqual(emit('stream_event', event={'type':'message_start'}), [])
        self.assertEqual(tool('c'), ['c'])
        self.assertEqual(emit('result'), ['c'])
        self.assertEqual(emit('result'), [])
        self.assertEqual(len(activity.snapshot(route, sid)['tools']), 3)

    def test_panel_model_selection_and_attachment_use_only_selected_route(self):
        import agent_panel
        route=sessions.new_draft(self.project)
        sid=wb.state(route)['session_id']
        models=[{'value':'sample','supportedEffortLevels':['low','high'],'private':'omit'}]
        with patch.object(agent_panel.model_catalog,'refresh',return_value={'models':models}), \
             patch('cc_terminal.check_managed_writer'):
            choices=agent_panel.options({'id':self.project,'session':sid})
            self.assertNotIn('private',choices['models'][0])
            agent_panel.configure(route,{'model':'sample','effort':'low','mode':'plan'})
            self.assertEqual(wb.state(route)['launch_permission'],'plan')
            self.assertEqual(wb.state(route)['launch_settings'],{'model':'sample','effort':'low'})
            self.assertFalse(sessions.has_conversation(route))
            with self.assertRaises(ValueError):
                agent_panel.configure(route,{'mode':'bypassPermissions'})
            with patch.object(wb,'ensure_watch'):
                row=agent_panel.attach(route,{'files':[{'name':'hello.txt','data':'SGk='}],'text':'','message_mode':'queue'})
            self.assertEqual(row['session_id'],sid)
            self.assertEqual(row['attachments'][0]['name'],'hello.txt')
            page=agent_panel.live(self.project,sid)
            self.assertEqual((page['queued'],page['queued_ids']),(1,[row['id']]))

    def test_panel_reports_what_the_cli_uses_for_the_next_message(self):
        import agent_panel
        import cc_terminal
        defaults = {'model':'device-model','effort':'medium','mode':'plan','effort_fixed':False}
        sid, log = str(uuid.uuid4()), self.fixture.workspace/'outside.jsonl'
        def record(*rows):
            log.write_text(''.join(json.dumps({'sessionId':sid,**row})+'\n' for row in rows)+'{"partial":',encoding='utf8')
        first = {'type':'user','permissionMode':'auto','message':{'content':'first'}}
        record(first, {'type':'assistant','effort':'max','message':{'model':'older-model'}},
               {'type':'user','permissionMode':'acceptEdits','message':{'content':'second'}},
               {'type':'assistant','effort':'high','message':{'model':'session-model'}},
               {'type':'assistant','effort':'low','isSidechain':True,'message':{'model':'helper-model'}},
               {'type':'assistant','message':{'model':'<synthetic>'}})
        with patch.object(agent_panel.model_catalog,'refresh',return_value={'models':[{'value':'sample'}],'defaults':defaults}), \
             patch.object(cc_terminal,'transcript',return_value=log), patch.object(cc_terminal,'check_managed_writer'):
            def shown(session=None):
                value = agent_panel.options({'id':self.project,'session':session})
                return tuple(value[key] for key in ('model','effort','mode','resuming'))
            self.assertEqual(shown(),('device-model','medium','plan',False))
            # Started outside this console: only its own log knows the choices.
            self.assertEqual(shown(sid),('session-model','high','acceptEdits',True))
            # A mode the panel cannot select must not be replaced by an older one.
            record(first,{'type':'user','permissionMode':'bypassPermissions','message':{'content':'later'}})
            self.assertEqual(shown(sid),('device-model','medium','plan',True))

            route = sessions.new_draft(self.project)
            own = wb.state(route)['session_id']
            self.assertEqual(shown(own),('device-model','medium','plan',False))
            wb.update_state(route,fresh_session=False,phase='stopped',model='own-model',effort='low',native={'permission_mode':'auto'})
            self.assertEqual(shown(own),('own-model','low','auto',True))
            agent_panel.configure(route,{'effort':'high','mode':'plan'})
            self.assertEqual(shown(own),('own-model','high','plan',False))
            wb.update_state(route,cli_alive=True,launch_pending=False,launch_permission=None)
            self.assertEqual(shown(own),('own-model','high','auto',False))
            defaults['effort_fixed'] = True
            self.assertEqual(shown(own),('own-model','medium','auto',False))

    def setUp(self):
        super().setUp()
        self.rpc = self.fixture.override(wb, 'rpc', return_value={'sessions': []})

    def test_catalog_reads_one_route_snapshot_and_picks_up_the_next_rename(self):
        routes = [sessions.create(self.project) for _ in range(4)]
        for route in routes:
            wb.update_state(route, conversation_started=True, first_prompt='原名')
        with patch.object(sessions, 'routes', wraps=sessions.routes) as read_routes:
            catalog = sessions.catalog(self.project)
        self.assertEqual(read_routes.call_count, 1)
        self.assertEqual({row['route_id'] for row in catalog['sessions']}, set(routes))
        sid = wb.state(routes[0])['session_id']
        last = wb.state(routes[-1])['session_id']
        with patch.object(sessions, 'routes', wraps=sessions.routes) as read_routes:
            self.assertEqual(sessions.resolve(self.project, last), routes[-1])
        # Validating the project and searching all runtime states takes two table reads.
        self.assertLessEqual(read_routes.call_count, 2)
        sessions.rename(self.project, sid, '更新的名字')
        names = {row['session_id']: row['title'] for row in sessions.catalog(self.project)['sessions']}
        self.assertEqual(names[sid], '更新的名字')

    def test_weviar_same_directory_projects_have_distinct_native_routes(self):
        import weviar_project_session as projects
        workspace = str(self.fixture.workspace)
        def args(project):
            return {'project_id': project, 'main_directory': 'main', 'session': '',
                    'request_id': 'a' * 24, 'context': {'working_directory': workspace, 'execution_device': 'node_a'}}
        first = projects.owner_operation('open', args('project_a'))
        other = projects.owner_operation('open', args('project_b'))
        self.assertEqual(first, projects.owner_operation('open', args('project_a')))
        self.assertNotEqual(first['session'], other['session'])
        import cc_terminal
        own = sessions.new_draft(self.project)
        items = cc_terminal.catalog(self.project, refresh=False)['sessions']
        self.assertEqual({row['session_id'] for row in items if row.get('project_bound')},
                         {first['session'], other['session']})
        self.assertIn(wb.state(own)['session_id'], {row['session_id'] for row in items})
        rows = projects.owner_operation('list', {'project_id': 'project_a'})['sessions']
        self.assertEqual([row['id'] for row in rows], [first['session']])
        self.rpc.return_value = {'session_id': str(uuid.uuid4())}
        fork = sessions.fork(self.project, first['session'])
        self.assertEqual(wb.read(projects.cache_path(wb, fork['route_id']), None), args('project_a')['context'])
        moved = self.fixture.workspace / 'different'
        moved.mkdir()
        other_main = {**args('project_a'), 'context': {**args('project_a')['context'], 'working_directory': str(moved)}}
        with self.assertRaises(ValueError):
            projects.owner_operation('open', other_main)
        self.assertEqual(sessions.route_info(fork['route_id'])['weviar_project']['project_id'], 'project_a')
        with self.assertRaises(ValueError):
            projects.owner_operation('open', {**args('project_b'), 'session': first['session']})
        with self.assertRaises(ValueError):
            projects.owner_operation('open', {**args('project_a'), 'main_directory': 'changed', 'session': first['session']})
        self.assertNotIn(sessions.new_draft(self.project), [sessions.runtime(self.project, row['session'])
                                                           for row in (first, other)])

    def test_project_session_list_shares_one_route_table_and_sees_later_changes(self):
        import weviar_project_session as projects
        binding = {'project_id':'mesh-project', 'directory_id':'main',
                   'working_directory':str(self.fixture.workspace)}
        routes = [sessions.create(self.project, weviar_project=binding) for _ in range(12)]
        with patch.object(sessions, 'routes', wraps=sessions.routes) as read_routes:
            rows = projects.owner_operation('list', {'project_id':'mesh-project'})['sessions']
        self.assertEqual(len(rows), 12)
        self.assertEqual(read_routes.call_count, 1)
        session = wb.state(routes[0])['session_id']
        sessions.rename(self.project, session, '新名称')
        rows = projects.owner_operation('list', {'project_id':'mesh-project'})['sessions']
        self.assertEqual(next(row['label'] for row in rows if row['id'] == session), '新名称')

    def test_project_open_returns_native_handles_without_sending_or_exposing_credentials(self):
        import weviar_project_session as projects
        workspace = str(self.fixture.workspace)
        args = {'project_id':'mesh-project','main_directory':'main','session':'','request_id':'c'*24,
                'context':{'working_directory':workspace,'execution_device':'node_a',
                           'directories':[{'id':'main','member':'member','incarnation':'first'}]}}
        with patch.object(wb,'start_remote') as start, patch.object(wb,'ensure_watch') as watch, \
                patch.object(wb,'send') as send:
            value = projects.owner_operation('open', args)
            self.assertEqual(value, projects.owner_operation('open', args))
            self.assertEqual(value['id'],value['route'])
            self.assertTrue(value['draft'])
            self.assertFalse(value['model_turn_enqueued'])
            start.assert_not_called();watch.assert_not_called();send.assert_not_called()
        self.assertEqual(set(value),{'route','id','session','draft','phase','model_turn_enqueued'})
        row, = projects.owner_operation('list', {'project_id':'mesh-project'})['sessions']
        self.assertEqual((row['native_project_id'],row['id']),(value['id'],value['session']))
        route = sessions.runtime(value['id'],value['session'])
        latest = wb.now()
        wb.update_state(route, last_input_at=latest)
        updated, = projects.owner_operation('list', {'project_id':'mesh-project'})['sessions']
        self.assertEqual(updated['updated_at'], latest)
        native_runtime.apply(route,{'model':'chosen-model','effort':'high'})
        self.assertEqual(wb.state(route)['launch_settings'],{'model':'chosen-model','effort':'high'})
        changed = {**args,'context':{**args['context'],'directories':[
            {'id':'main','member':'member','incarnation':'second'}]}}
        with self.assertRaisesRegex(ValueError,'主目录已变化'):
            projects.owner_operation('open',changed)

    def test_project_resume_reconnects_without_duplicating_existing_queued_message(self):
        import weviar_project_session as projects
        args = {'project_id':'mesh-project','main_directory':'main','session':'','request_id':'d'*24,
                'context':{'working_directory':str(self.fixture.workspace),'execution_device':'node_a'}}
        value = projects.owner_operation('open',args)
        route = sessions.runtime(value['id'],value['session'])
        with patch.object(wb,'ensure_watch'):
            queued = wb.send(route,'already queued')
        wb.update_state(route,cli_alive=False,fresh_session=False,conversation_started=True)
        before = wb.messages(route)
        with patch.object(wb,'start_remote') as start, patch.object(wb,'ensure_watch') as watch, \
                patch.object(wb,'send') as send:
            resumed = projects.owner_operation('open',{**args,'session':value['session']})
        start.assert_called_once_with(route);watch.assert_called_once_with(route);send.assert_not_called()
        self.assertEqual(resumed['session'],value['session'])
        self.assertFalse(resumed['draft'])
        self.assertFalse(resumed['model_turn_enqueued'])
        self.assertEqual(wb.messages(route),before)
        self.assertEqual([p.stem for p in (wb.folder(route)/'outbox').glob('*.json')],[queued['id']])

    def test_new_reuses_unsubmitted_draft_and_hides_it_from_history(self):
        with patch.object(wb,'start_remote') as start,patch.object(wb,'ensure_watch') as watch:
            route=sessions.new_draft(self.project)
            self.assertEqual(sessions.new_draft(self.project),route)
            self.assertEqual(sessions.catalog(self.project)['sessions'],[])
            value=session_service.view(self.project,wb.state(route)['session_id'])
        self.assertTrue(value['draft']);self.assertEqual(value['session_title'],'新会话')
        self.assertEqual(len(sessions.runtimes(self.project)),2)
        start.assert_not_called();watch.assert_not_called()

    def test_model_choice_and_attachment_do_not_create_a_conversation(self):
        route=sessions.new_draft(self.project)
        native_runtime.apply(route,{'model':'haiku','effort':'low'})
        file=attachments.upload(route,'draft.txt','ZHJhZnQ=')
        self.assertEqual(sessions.new_draft(self.project),route)
        self.assertEqual(sessions.catalog(self.project)['sessions'],[])
        self.assertEqual(wb.state(route)['launch_settings'],{'model':'haiku','effort':'low'})
        self.assertEqual(attachments.select(route,[file['id']])[0]['name'],'draft.txt')

    def test_first_message_enters_history_without_pinning_native_title(self):
        route=sessions.new_draft(self.project)
        with patch.object(wb,'ensure_watch'):wb.send(route,'  请检查登录流程\n保留现有改动  ')
        rows=sessions.catalog(self.project)['sessions']
        self.assertEqual(rows[0]['title'],'请检查登录流程 保留现有改动')
        self.assertIsNone(sessions.launch_title(route))
        self.assertFalse(session_service.view(self.project,wb.state(route)['session_id'])['draft'])
        self.assertNotEqual(sessions.new_draft(self.project),route)

    def test_attachment_only_message_is_not_an_empty_session(self):
        route=sessions.new_draft(self.project)
        file=attachments.upload(route,'picture.txt','aGVsbG8=')
        with patch.object(wb,'ensure_watch'):wb.send(route,'',attachment_ids=[file['id']])
        self.assertEqual(sessions.catalog(self.project)['sessions'][0]['title'],'附件 · picture.txt')

    def test_native_title_replaces_preview_and_manual_rename_remains_explicit(self):
        route=sessions.new_draft(self.project);sid=wb.state(route)['session_id']
        with patch.object(wb,'ensure_watch'):wb.send(route,'first prompt')
        self.rpc.return_value={'sessions':[{'session_id':sid,'custom_title':'原生自动标题','summary':'原生自动标题','has_messages':True}]}
        self.assertEqual(sessions.catalog(self.project,refresh=True)['sessions'][0]['title'],'原生自动标题')
        self.assertEqual(sessions.title(route),'原生自动标题')
        sessions.rename(self.project,sid,'自己起的名字')
        self.assertEqual(sessions.title(route),'自己起的名字')
        self.assertEqual(sessions.launch_title(route),'自己起的名字')

    def test_legacy_named_empty_draft_is_hidden_but_sent_failed_input_is_retained(self):
        empty=sessions.create(self.project,title='旧的空会话')
        sent=sessions.create(self.project,title='尚未启动的请求')
        with patch.object(wb,'ensure_watch'):wb.send(sent,'queued, no native reply yet')
        rows=sessions.catalog(self.project)['sessions']
        self.assertEqual([r['session_id'] for r in rows],[wb.state(sent)['session_id']])
        self.assertEqual(sessions.new_draft(self.project),empty)
        self.assertIsNone(sessions.launch_title(empty))

    def test_activating_draft_does_not_start_cli(self):
        route=sessions.new_draft(self.project)
        with patch.object(wb,'start_remote') as start,patch.object(wb,'ensure_watch') as watch:
            value=sessions.activate(self.project,wb.state(route)['session_id'])
        self.assertEqual(value['route_id'],route);start.assert_not_called();watch.assert_not_called()

    def test_legacy_started_empty_cli_is_not_relaunched_with_duplicate_id(self):
        old=sessions.create(self.project)
        wb.update_state(old,cli_alive=False,native={'generation':'old-initialized-process'})
        new=sessions.new_draft(self.project)
        self.assertNotEqual(old,new);self.assertEqual(sessions.new_draft(self.project),new)
        self.assertEqual(sessions.catalog(self.project)['sessions'],[])

    def test_metadata_only_native_history_is_hidden_without_deleting_transcript(self):
        empty,used=str(uuid.uuid4()),str(uuid.uuid4())
        self.rpc.return_value={'sessions':[
            {'session_id':empty,'custom_title':'name only','has_messages':False},
            {'session_id':used,'summary':'attachment conversation','has_messages':True}]}
        self.assertEqual([r['session_id'] for r in sessions.catalog(self.project)['sessions']],[used])
        self.assertFalse(any(c.kwargs.get('action')=='delete' for c in self.rpc.call_args_list))

    def test_resolved_native_empty_record_is_still_empty_after_import(self):
        sid=str(uuid.uuid4());route=sessions.create(self.project,sid,fresh=False)
        self.rpc.return_value={'sessions':[{'session_id':sid,'summary':'name only','has_messages':False}]}
        self.assertEqual(sessions.catalog(self.project)['sessions'],[])
        self.assertFalse(sessions.has_conversation(route));self.assertEqual(sessions.title(route),'新会话')

    def test_native_message_probe_preserves_image_only_conversation(self):
        empty,used=str(uuid.uuid4()),str(uuid.uuid4())
        api=SimpleNamespace(list_sessions=Mock(return_value=[SimpleNamespace(session_id=empty,first_prompt=None),SimpleNamespace(session_id=used,first_prompt=None)]),
            get_session_messages=Mock(side_effect=[[],[SimpleNamespace(type='user',message={'content':[{'type':'image'}]})]]))
        with patch.object(native_features,'sdk',return_value=api):
            result=native_features.session_operation(self.fixture.cloud,{'action':'list'})
        self.assertEqual([r['has_messages'] for r in result['sessions']],[False,True])

    def test_native_new_rotating_id_drops_previous_display_title(self):
        route=sessions.new_draft(self.project);old=wb.state(route)['session_id'];new=str(uuid.uuid4())
        with patch.object(wb,'ensure_watch'):wb.send(route,'old conversation')
        sessions.rename(self.project,old,'old custom title')
        path=wb.folder(route)/'stream.jsonl'
        path.write_text(json.dumps({'type':'system','subtype':'init','session_id':new,'model':'haiku'})+'\n')
        wb.parse_stream(route)
        self.assertFalse(sessions.has_conversation(route));self.assertEqual(sessions.title(route),'新会话')
        self.assertIsNone(sessions.launch_title(route))

    def test_first_native_id_does_not_erase_initial_message_preview(self):
        with patch.object(wb,'ensure_watch'):wb.send(self.project,'new project first message')
        (wb.folder(self.project)/'stream.jsonl').write_text(json.dumps({'type':'system','subtype':'init','session_id':str(uuid.uuid4()),'model':'haiku'})+'\n')
        wb.parse_stream(self.project)
        self.assertEqual(sessions.title(self.project),'new project first message')

    def test_start_does_not_pass_an_obsolete_preassigned_name(self):
        route=sessions.create(self.project,title='old preassigned title')
        self.rpc.return_value={'started':True}
        with patch.object(wb,'ensure_tunnel'):wb.start_remote(route)
        self.assertIsNone(self.rpc.call_args.kwargs['session_name'])
        self.assertEqual(self.rpc.call_args.kwargs['new_session_id'],wb.state(route)['session_id'])
        sessions.rename(self.project,wb.state(route)['session_id'],'明确改名')
        with patch.object(wb,'ensure_tunnel'):wb.start_remote(route)
        self.assertEqual(self.rpc.call_args.kwargs['session_name'],'明确改名')

    def test_http_new_is_idempotent_and_first_submission_saves_history(self):
        with fixtures.console_server() as base:
            headers = fixtures.write_headers(base)
            def post(path,**values):
                with urlopen(Request(base+path,data=json.dumps({'id':self.project,**values}).encode(),headers=headers)) as response:return json.load(response)
            with patch.object(wb,'ensure_watch') as watcher,patch.object(wb,'start_remote') as start:
                one=post('/api/session-new',title='not a required name');two=post('/api/session-new')
                self.assertEqual(one['session_id'],two['session_id'])
                with urlopen(Request(base+'/api/sessions?id='+self.project,headers=headers)) as response:self.assertEqual(json.load(response)['sessions'],[])
                watcher.assert_not_called();start.assert_not_called()
                post('/api/message',session=one['session_id'],text='第一条实际消息')
                with urlopen(Request(base+'/api/sessions?id='+self.project,headers=headers)) as response:rows=json.load(response)['sessions']
                self.assertEqual(rows[0]['title'],'第一条实际消息');self.assertEqual(rows[0]['session_id'],one['session_id'])
                start.assert_not_called()

class WeviarClaudeProtocolCheck(unittest.TestCase):
    def test_transient_loss_keeps_known_definition_but_confirmed_removal_clears_it(self):
        import weviar_project_session as projects
        binding = {'project_id':'p','execution_device':'a','directory_id':'d','working_directory':'/project'}
        previous = {'directories':[{'path':'/away'}]}
        with patch.object(projects, 'current', side_effect=ConnectionRefusedError('offline')):
            value = projects.snapshot(binding, previous)
            self.assertEqual(value['directories'], previous['directories'])
            self.assertEqual(value['snapshot_status'], 'last_known')
        with patch.object(projects, 'current', side_effect=projects.DefinitionRemoved('项目已删除或不存在')):
            self.assertEqual(projects.snapshot(binding, previous)['directories'], [])

    def test_mcp_read_distinguishes_definitive_removal_from_node_failure(self):
        import weviar_project_session as projects
        binding = {'project_id':'p', 'execution_device':'local', 'directory_id':'d', 'working_directory':'/work'}
        previous = {'directories':[{'id':'original'}]}
        def read_error(reason):
            return {'result': {'isError': True, 'structuredContent': {'error':reason}}}
        with patch('wevia_capabilities.owner_post', return_value=read_error('读取目录登记失败')):
            self.assertEqual(projects.snapshot(binding, previous)['directories'], previous['directories'])
        removed = {'result': {'structuredContent': {'definition_status':'unavailable', 'reason':'项目已删除', 'directories':[]}}}
        with patch('wevia_capabilities.owner_post', return_value=removed):
            self.assertEqual(projects.snapshot(binding, previous)['directories'], [])

    def test_reenrolled_execution_device_cannot_supply_roots_to_an_old_session(self):
        import weviar_project_session as projects
        binding = {'project_id':'p', 'execution_device':'a', 'directory_id':'removed',
                   'working_directory':'/work', 'member':'original', 'incarnation':'first'}
        definition = {'execution_device':'a', 'mcp_access_device':'a',
                      'execution_member':'new', 'execution_incarnation':'second',
                      'directories':[{'id':'different','path':'/new-context'}]}
        with patch.object(projects, '_read', return_value=definition):
            result = projects.snapshot(binding, {'directories':[{'path':'/cached'}]})
            self.assertEqual(result['directories'], [])
            self.assertIn('原执行节点的成员身份已变化', result['context_error'])

    def test_worker_reopens_same_native_session_and_updates_prompt_hook(self):
        import os
        import shlex
        import sys
        import tempfile
        import remote_session as rs
        import weviar_project_session as projects

        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            ctrl = root / 'control'
            ctrl.mkdir()
            main = root / 'workspace'
            main.mkdir()
            dirs = [root / 'first folder', root / 'second folder']
            for path in dirs:
                path.mkdir()
            native_id = str(uuid.uuid4())
            binding = {'project_id':'project_a', 'directory_id':'main', 'working_directory':str(main), 'execution_device':'a'}
            config = {'root': str(root), 'mcp_url':'http://127.0.0.1/mcp/fixture', 'system_prompt':'用户设置',
                      'weviar_project':binding, 'new_session_id':native_id}
            bridge.save(ctrl/'launch.json', config)
            bridge.save(ctrl/'inbox/first.json', {'id':'first', 'text':'first'})
            script = ctrl/'cli.py'
            script.write_text(r"""
import json, sys, time
from pathlib import Path
ctrl = Path(__file__).parent
def emit(value):
    print(json.dumps(value), flush=True)
def record(value):
    with (ctrl/'observed.jsonl').open('a', encoding='utf-8') as out:
        print(json.dumps(value), file=out)
if sys.argv[1:] == ['--help']:
    print('  --prompt-suggestions   Enable native suggestions')
    raise SystemExit
record({'args':sys.argv[1:], 'system':(ctrl/'system.md').read_text(encoding='utf-8')})
for line in sys.stdin.buffer:
    message = json.loads(line)
    if message['type'] == 'control_request':
        emit({'type':'control_response','response':{'request_id':message['request_id'],'subtype':'success'}})
    elif message['type'] == 'user':
        text = message['message']['content']
        emit({'type':'control_request','request_id':text, 'request':{'subtype':'hook_callback','callback_id':'wb-sync-UserPromptSubmit'}})
    elif message['type'] == 'control_response':
        reply = message['response']
        record({'context':reply['response'].get('hookSpecificOutput',{}).get('additionalContext')})
        if reply['request_id'] == 'first':
            emit({'type':'control_request','request_id':'unchanged', 'request':{'subtype':'hook_callback','callback_id':'wb-sync-UserPromptSubmit'}})
        elif reply['request_id'] == 'unchanged':
            (ctrl/'changed').touch()
            (ctrl/'inbox/second.json').write_text(json.dumps({'id':'second','text':'second'}))
            time.sleep(.8)  # The next message arrives during the first turn.
            emit({'type':'result'})
        elif reply['request_id'] == 'second':
            (ctrl/'removed').touch()
            # Older workers may have left a native-format input queued.
            (ctrl/'native-inbox/third.json').write_text(json.dumps({'generation':'old','wire':{
                'type':'user','message':{'role':'user','content':'third'}}}))
            emit({'type':'result'})
        else:
            (ctrl/'stop').touch()
""", encoding='utf-8')
            cli = ctrl / ('claude.cmd' if os.name == 'nt' else 'claude')
            if os.name == 'nt':
                cli.write_text(f'@"{sys.executable}" -u "%~dp0cli.py" %*\n', encoding='utf-8')
            else:
                cli.write_text('#!/bin/sh\nexec ' + shlex.join([sys.executable, str(script)]) + ' "$@"\n')
                cli.chmod(0o700)
            def context(_, previous):
                if (ctrl/'removed').exists():
                    return {'project':{'id':'project_a'}, 'working_directory':str(main), 'execution_device':'a',
                            'directories':[], 'context_error':'项目已删除或不存在。'}
                changed = (ctrl/'changed').exists()
                return {'project':{'id':'project_a','name':'updated' if changed else 'original'},
                        'execution_device':'a','working_directory':str(main),
                        'directories':[{'path':str(main),'access':'local','native_available':True},
                                       {'path':str(dirs[int(changed)]),'access':'local','native_available':True},
                                       {'path':str(main/'..'/main.name),'access':'local','native_available':True},
                                       {'path':'/remote','device_id':'b','access':'weviar_mcp'},
                                       {'path':'/gone','device_id':'a','access':'local','native_available':False}]}
            timeout = threading.Timer(12, (ctrl/'stop').touch)
            timeout.start()
            try:
                with patch.object(rs,'root_paths',return_value=(root, main, ctrl)), \
                     patch.dict(os.environ, {'WEVIA_CLAUDE_CLI':str(cli),'WEVIA_CLAUDE_STATE':str(root)}), \
                     patch.object(projects, 'snapshot', side_effect=context):
                    rs.worker(ctrl/'launch.json')
            finally:
                timeout.cancel()
            records = [json.loads(line) for line in (ctrl/'observed.jsonl').read_text(encoding='utf-8').splitlines()]
            launches = [row for row in records if 'args' in row]
            self.assertEqual(len(launches), 3, records)
            self.assertTrue(all('--prompt-suggestions' in row['args'] for row in launches))
            for i, (start, mode) in enumerate(zip(launches, ('--session-id','--resume'))):
                args = start['args']
                self.assertEqual(args[args.index(mode)+1], native_id)
                self.assertEqual(args.count('--add-dir'), 1)
                self.assertEqual(args[args.index('--add-dir')+1], str(dirs[i]))
                self.assertNotIn('/remote', args)
                self.assertNotIn('/remote', start['system'])
            self.assertNotIn('--add-dir', launches[2]['args'])
            self.assertEqual(launches[2]['args'][launches[2]['args'].index('--resume')+1], native_id)
            self.assertEqual(json.loads((ctrl/'project-snapshot.json').read_text(encoding='utf-8'))['directories'], [])
            self.assertEqual([bool(row['context']) for row in records if 'context' in row], [True,False,True,True])
            contexts = [json.loads(row['context'].split('\n',1)[1]) for row in records if row.get('context')]
            self.assertIn('/remote',[d['path'] for d in contexts[0]['directories']])
            self.assertEqual([c['project'].get('name') for c in contexts], ['original','updated',None])
            self.assertEqual([len(c['directories']) for c in contexts], [5,5,0])
