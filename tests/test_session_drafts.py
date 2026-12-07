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
import dashboard as ui
import sessions
import session_service
from tests import test_dashboard as fixtures
import workbench as wb


class SessionDraftCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp();self.project=self.fixture.project_id
        self.remote=patch.object(wb,'rpc',return_value={'sessions':[]});self.rpc=self.remote.start()

    def tearDown(self):
        self.remote.stop();self.fixture.tearDown()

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
        server=ui.ThreadingHTTPServer(('127.0.0.1',0),ui.Handler)
        thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
        base='http://127.0.0.1:'+str(server.server_address[1]);headers={'X-Workspace-Token':ui.CSRF,'Origin':base}
        def post(path,**values):
            with urlopen(Request(base+path,data=json.dumps({'id':self.project,**values}).encode(),headers=headers)) as response:return json.load(response)
        try:
            with patch.object(wb,'ensure_watch') as watcher,patch.object(wb,'start_remote') as start:
                one=post('/api/session-new',title='not a required name');two=post('/api/session-new')
                self.assertEqual(one['session_id'],two['session_id'])
                with urlopen(base+'/api/sessions?id='+self.project) as response:self.assertEqual(json.load(response)['sessions'],[])
                watcher.assert_not_called();start.assert_not_called()
                post('/api/message',session=one['session_id'],text='第一条实际消息')
                with urlopen(base+'/api/sessions?id='+self.project) as response:rows=json.load(response)['sessions']
                self.assertEqual(rows[0]['title'],'第一条实际消息');self.assertEqual(rows[0]['session_id'],one['session_id'])
                start.assert_not_called()
        finally:server.shutdown();server.server_close();thread.join()
