"""Native runtime and multimodal input checks. No Claude requests or SSH."""
import base64
import hashlib
import json
from pathlib import Path
import threading
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit
from urllib.request import Request, urlopen
from urllib.error import HTTPError
import uuid
import zlib

import activity
import attachments
import dashboard as ui
import native_runtime as native
import remote_session as rs
import sessions
import session_service
import live_updates
import wevia_capabilities
from tests import test_dashboard as fixtures
import workbench as wb

PNG = base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aD1sAAAAASUVORK5CYII=')


class RuntimeInputCheck(unittest.TestCase):
    def setUp(self):
        self.fixture=fixtures.WorkbenchCheck();self.fixture.setUp()
        aliases = patch('model_catalog.status', return_value={'models':[
            dict(value='native-alias', resolvedModel='resolved-native'),
            dict(value='haiku', resolvedModel='resolved-haiku')]})
        aliases.start()
        self.addCleanup(aliases.stop)
        self.project=self.fixture.project_id;self.sid=str(uuid.uuid4())
        wb.update_state(self.project,session_id=self.sid,cli_alive=True,native={'generation':'first'})

    def tearDown(self):
        with activity.IMAGE_LOCK:
            activity.IMAGE_CACHE.clear()
        self.fixture.tearDown()

    def upload(self,name,data):
        return attachments.upload(self.project,name,base64.b64encode(data).decode())

    def test_runtime_settings_native_ack_then_readback_without_project_changes(self):
        before=wb.settings_snapshot(self.project)
        with patch.object(wb,'rpc',return_value={'application':{},'settings':{'applied':{'model':'resolved-native','effort':'high'},'effective':{'env':{'SECRET':'do-not-copy'}}}}) as rpc:
            result=native.apply(self.project,{'model':'native-alias','effort':'high'})
        self.assertEqual(rpc.call_count,1)
        self.assertEqual(rpc.call_args.args[1],'runtime_settings')
        self.assertEqual(rpc.call_args.kwargs['settings'],{'model':'native-alias','effortLevel':'high'})
        self.assertEqual(result['runtime']['applied']['model'],'resolved-native')
        self.assertEqual(wb.state(self.project)['effort'],'high')
        self.assertNotIn('SECRET',json.dumps(result));self.assertEqual(wb.settings_snapshot(self.project),before)
        wb.update_state(self.project,native={'generation':'second'})
        value=native.save(self.project,mcp_servers=[])
        self.assertNotIn('applied',value,'A restarted CLI must not inherit stale applied settings')

    def test_rejected_model_or_wrong_readback_cannot_replace_launch_settings(self):
        wb.update_state(self.project, launch_settings={'model':'old'})
        for application, model in [({'error':'unavailable'}, 'new'), ({}, 'old')]:
            with patch.object(wb,'rpc',return_value={'application':application,'settings':{'applied':{'model':model}}}):
                with self.assertRaisesRegex(ValueError, 'unavailable|未确认所选模型'):
                    native.apply(self.project, {'model':'new'})
            self.assertEqual(wb.state(self.project)['launch_settings'], {'model':'old'})
            self.assertEqual(wb.read(wb.folder(self.project)/'runtime.json')['applied']['model'], model)

    def test_file_index_reuses_sorted_candidates_and_detects_replacement(self):
        path = wb.folder(self.project) / 'file-suggestions.json'
        wb.bridge.save(path, dict(checked_at=native.time.time(),files=['a/b','B_long']+['foo'+str(n) for n in range(41)]))
        self.assertTrue(native.file_suggestions(self.project,'')['more'])
        before = native._file_index.cache_info().hits
        self.assertEqual(native.file_suggestions(self.project,'b')['files'],['B_long','a/b'])
        self.assertEqual(native._file_index.cache_info().hits, before+1)
        wb.bridge.save(path, dict(checked_at=native.time.time(),files=['only']))
        self.assertEqual(native.file_suggestions(self.project,'')['files'],['only'])

    def test_acknowledged_settings_read_failure_is_reported_without_fake_applied_values(self):
        with patch.object(wb,'rpc',side_effect=RuntimeError('readback offline')):
            with self.assertRaisesRegex(ValueError,'切换未确认'):native.apply(self.project,{'effort':'high'})
        value=wb.read(wb.folder(self.project)/'runtime.json')
        self.assertIsNone(value['applied']);self.assertIn('offline',value['settings_read_error'])

    def test_prelaunch_settings_are_saved_per_session_without_starting_cli(self):
        route=sessions.create(self.project);other=sessions.create(self.project)
        original=wb.state(self.project);defaults=wb.settings_snapshot(self.project)
        with patch.object(wb,'rpc') as rpc,patch.object(wb,'ensure_watch') as watch:
            native.apply(route,{'model':'haiku'})
            result=native.apply(route,{'effort':'low'})
        rpc.assert_not_called();watch.assert_not_called()
        self.assertEqual(wb.state(route)['launch_settings'],{'model':'haiku','effort':'low'})
        self.assertEqual(wb.state(route)['phase'],'stopped');self.assertFalse(wb.state(route)['cli_alive'])
        self.assertIsNone(result['runtime']['applied']);self.assertEqual(result['runtime']['planned']['model'],'haiku')
        self.assertNotIn('launch_settings',wb.state(other));self.assertEqual(wb.state(self.project),original)
        self.assertEqual(wb.settings_snapshot(self.project),defaults)
        self.assertEqual(session_service.view(self.project,wb.state(route)['session_id'])['state']['launch_settings']['effort'],'low')

    def test_first_launch_uses_saved_selection_instead_of_project_defaults(self):
        route=sessions.create(self.project);sid=wb.state(route)['session_id']
        native.apply(route,{'model':'haiku','effort':'low'})
        with patch.object(wb,'prepare'),patch.object(wb,'ensure_tunnel'),patch.object(wb,'rpc',return_value={'started':True}) as rpc:
            wb.start_remote(route)
        self.assertEqual(rpc.call_count,1)
        args=rpc.call_args.kwargs
        self.assertEqual((args['model'],args['effort']),('haiku','low'))
        self.assertEqual(args['new_session_id'],sid);self.assertIsNone(args['session_id'])
        self.assertFalse(wb.state(route)['launch_pending'])

    def test_saved_selection_is_applied_if_remote_cli_was_already_running(self):
        route=sessions.create(self.project);native.apply(route,{'model':'haiku','effort':'low'})
        with patch.object(wb,'prepare'),patch.object(wb,'ensure_tunnel'),patch.object(wb,'rpc',side_effect=[{'already_running':True},{'application':{},'settings':{'applied':{'model':'resolved-haiku','effort':'low'}}}]) as rpc:
            wb.start_remote(route)
        self.assertEqual(rpc.call_args_list[1].kwargs['settings'],{'model':'haiku','effortLevel':'low'})
        self.assertFalse(wb.state(route)['launch_pending'])
        self.assertEqual(wb.state(route)['model'],'resolved-haiku')

    def test_live_selection_is_retained_when_same_session_is_restarted(self):
        with patch.object(wb,'rpc',return_value={'application':{},'settings':{'applied':{'model':'resolved-haiku','effort':'low'}}}):
            native.apply(self.project,{'model':'haiku','effort':'low'})
        wb.update_state(self.project,cli_alive=False,phase='stopped')
        with patch.object(wb,'prepare'),patch.object(wb,'ensure_tunnel'),patch.object(wb,'rpc',return_value={'started':True}) as rpc:
            wb.start_remote(self.project)
        self.assertIsNone(rpc.call_args.kwargs['model']);self.assertIsNone(rpc.call_args.kwargs['effort'])
        self.assertEqual(rpc.call_args.kwargs['session_id'],self.sid)

    def test_start_and_selection_are_serialized_without_overwriting_launch_parameters(self):
        route=sessions.create(self.project);native.apply(route,{'model':'haiku'})
        entered=threading.Event();release=threading.Event();finished=threading.Event();errors=[]
        def rpc(*args,**kwargs):entered.set();release.wait(3);return {'started':True}
        def update():
            try:native.apply(route,{'model':'sonnet'})
            except ValueError as error:errors.append(str(error))
            finally:finished.set()
        with patch.object(wb,'prepare'),patch.object(wb,'ensure_tunnel'),patch.object(wb,'rpc',side_effect=rpc):
            launch=threading.Thread(target=wb.start_remote,args=(route,));launch.start();self.assertTrue(entered.wait(2))
            edit=threading.Thread(target=update);edit.start();self.assertFalse(finished.wait(.05))
            release.set();launch.join(3);edit.join(3)
        self.assertTrue(finished.is_set());self.assertTrue(errors)
        self.assertEqual(wb.state(route)['launch_settings']['model'],'haiku')

    def test_new_sessions_share_only_model_catalog_in_snapshot_and_push(self):
        activity.save_native(self.project,{'models':[{'value':'haiku','resolvedModel':'native-haiku','displayName':'Haiku'}],
            'tools':['Bash'],'skills':['private-skill'],'plugins':[{'name':'private-plugin'}]})
        route=sessions.create(self.project)
        with patch.object(wb,'rpc') as rpc:
            snapshot=wb.overview(route)['activity'];kind,push=live_updates.ProjectView(route).refresh()
        rpc.assert_not_called()
        self.assertEqual(snapshot['native']['models'][0]['displayName'],'Haiku')
        self.assertEqual(push['activity']['native']['models'],snapshot['native']['models'])
        self.assertEqual(snapshot['tools'],[]);self.assertNotIn('skills',snapshot['native']);self.assertNotIn('plugins',snapshot['native'])

    def test_mcp_details_exclude_credentials_and_preserve_native_tools_and_errors(self):
        server={'name':'server with spaces','status':'failed','error':'connection reset','serverInfo':{'name':'test','version':'1.2'},'config':{'headers':{'Authorization':'secret'}},'tools':[{'name':'run','description':'Native description'}]}
        with patch.object(wb,'rpc',side_effect=[{'mcpServers':[server]},{'skills':[{'name':'skill','state':'on'}]}]):
            value=native.extensions(self.project)
        self.assertNotIn('Authorization',json.dumps(value));self.assertNotIn('secret',json.dumps(value))
        self.assertEqual(value['mcp_servers'][0]['tools'][0]['name'],'run')
        with patch.object(wb,'rpc',side_effect=[{}, {'mcpServers':[]},{'skills':[]}]) as rpc:
            native.extension_action(self.project,'reconnect','server with spaces')
        self.assertEqual(rpc.call_args_list[0].kwargs['request'],{'subtype':'mcp_reconnect','serverName':'server with spaces'})

    def test_catalog_keeps_native_models_skills_and_plugin_reload_commands(self):
        events=[{'type':'system','subtype':'init','session_id':self.sid,'skills':['native-skill'],'plugins':[{'name':'plugin','version':'1'}]},
                {'type':'control_response','response':{'subtype':'success','response':{'models':[{'value':'alias','supportsEffort':True}], 'commands':[{'name':'native-command'}],'account':{'token':'secret'}}}}]
        path=wb.folder(self.project)/'stream.jsonl';path.write_text(''.join(json.dumps(e)+'\n' for e in events))
        activity.scan(self.project);value=activity.native(self.project)
        self.assertEqual(value['models'][0]['value'],'alias');self.assertNotIn('account',value)
        with patch.object(wb,'rpc',side_effect=[{'plugins':[{'name':'new-plugin','version':'2'}],'commands':[{'name':'new-skill'}],'error_count':1},{'mcpServers':[]},{'skills':[]}]):
            result=native.extension_action(self.project,'reload-plugins')
        self.assertEqual(result['runtime']['plugin_errors'],1)
        self.assertEqual(activity.native(self.project)['commands'][0]['name'],'new-skill')

    def test_image_and_unicode_file_inputs_preserve_bytes_and_native_priority(self):
        image=self.upload('截图.png',PNG);file=self.upload('中文 文档.txt','你好🙂\n'.encode())
        with patch.object(wb,'ensure_watch'):
            message=wb.send(self.project,'  请查看\n','queue',[image['id'],file['id']])
        with self.assertRaisesRegex(ValueError, '已用于消息'):
            attachments.discard(self.project, file['id'])
        queued=wb.read(wb.folder(self.project)/'outbox'/(message['id']+'.json'))
        self.assertNotIn('data',queued['attachments'][0]);self.assertNotIn(base64.b64encode(PNG).decode(),json.dumps(wb.messages(self.project)))
        delivered=attachments.wire(self.project,queued)
        control=self.fixture.base/'attachment-control';control.mkdir()
        content=attachments.remote_content(control,delivered)
        self.assertEqual(content[0],{'type':'text','text':'  请查看\n'})
        self.assertEqual(base64.b64decode(content[1]['source']['data']),PNG)
        self.assertEqual(content[1]['source']['media_type'],'image/png')
        target=control/'attachments'/file['id']/file['name'];self.assertEqual(target.read_bytes(),'你好🙂\n'.encode())
        wire=rs.user_input({**queued,'content':content},{'session_id':self.sid})
        self.assertEqual(wire['priority'],'later');self.assertEqual(wire['message']['content'],content)
        self.assertTrue(content[2]['text'].startswith('@"'))
        with patch.object(wb,'ensure_watch'):self.assertEqual(wb.send(self.project,'',attachment_ids=[image['id']])['text'],'')

    def test_selection_and_rejected_messages_leave_attachments_removable(self):
        draft = self.upload('draft.txt', b'draft')
        attachments.select(self.project, [draft['id']])
        for text, mode in [('message', 'invalid'), (None, 'queue')]:
            with self.subTest(text=text, mode=mode), self.assertRaises(ValueError):
                wb.send(self.project, text, mode, [draft['id']])
        attachments.discard(self.project, draft['id'])
        self.assertFalse(attachments.path(self.project, draft['id']).exists())

    def test_failed_outbox_write_leaves_attachment_removable(self):
        draft = self.upload('draft.txt', b'draft')
        outbox = wb.folder(self.project) / 'outbox'
        outbox.mkdir(exist_ok=True)
        identifier = uuid.uuid4()
        collision = outbox / (str(identifier) + '.json')
        collision.mkdir()
        before = wb.messages(self.project)
        with patch.object(wb.uuid, 'uuid4', return_value=identifier), self.assertRaises(OSError):
            wb.send(self.project, 'message', attachment_ids=[draft['id']])
        self.assertEqual(wb.messages(self.project), before)
        attachments.discard(self.project, draft['id'])
        self.assertFalse(attachments.path(self.project, draft['id']).exists())

    def test_bad_attachment_does_not_block_later_messages_or_hide_worker_error(self):
        item = self.upload('broken.txt',b'before')
        with patch.object(wb,'ensure_watch'):
            first = wb.send(self.project,'first',attachment_ids=[item['id']])
            second = wb.send(self.project,'second')
        attachments.get(self.project,item['id'])[1].write_bytes(b'changed')
        stopped = {'state':{'phase':'error','error':'CLI 文件不存在'},'alive':False,'offset':0,'eof':True,
                   'chunk':base64.b64encode(zlib.compress(b'')).decode(),'stderr':''}
        with patch.object(wb,'start_remote'), patch.object(wb,'rpc',side_effect=[{'queued':True},stopped]) as rpc:
            wb.watch(self.project)
        self.assertEqual(rpc.call_args_list[0].kwargs['message']['id'],second['id'])
        self.assertEqual(activity.with_input_receipts(self.project,[first])[0]['delivery_state'],'failed')
        self.assertEqual(wb.state(self.project)['error'],'CLI 文件不存在')
        attachments.discard(self.project,item['id'])

    def test_missing_body_and_malformed_metadata_do_not_stall_other_messages(self):
        removed = self.upload('missing.txt', b'x')
        broken = self.upload('metadata.txt', b'x')
        with patch.object(wb,'ensure_watch'):
            first = wb.send(self.project,'first',attachment_ids=[removed['id']])
            second = wb.send(self.project,'second',attachment_ids=[broken['id']])
            last = wb.send(self.project,'last')
        attachments.get(self.project,removed['id'])[1].unlink()
        wb.bridge.save(attachments.path(self.project,broken['id'])/'metadata.json', ['unexpected'])
        stopped = {'state':{'phase':'idle'},'alive':False,'offset':0,'eof':True,
                   'chunk':base64.b64encode(zlib.compress(b'')).decode(),'stderr':''}
        with patch.object(wb,'start_remote'), patch.object(wb,'rpc',side_effect=[{'queued':True}, stopped]) as rpc:
            wb.watch(self.project)
        self.assertEqual(rpc.call_args_list[0].kwargs['message']['id'],last['id'])
        for item in (first, second):
            self.assertEqual(activity.with_input_receipts(self.project,[item])[0]['delivery_state'],'failed')
        attachments.discard(self.project, removed['id'])
        self.assertFalse(attachments.path(self.project,removed['id']).exists())

    def test_pending_native_index_skips_archived_records(self):
        control = self.fixture.base/'control'
        (control/'requests').mkdir(parents=True,exist_ok=True)
        for n in range(100):
            rs.native_request_path(control,str(n)).write_text('not read')
        path = rs.native_request_path(control,'new')
        record = dict(id='new',generation='current',status='pending')
        rs.save(path,record)
        state = dict(generation='current',pending_requests={'new':True})
        self.assertEqual(rs.native_status(control,state)['requests'],[record])
        rs.save(path,dict(record,status='answered'))
        self.assertEqual(rs.native_status(control,state)['requests'],[])

    def test_committed_outbox_keeps_attachment_across_interruption_and_delivery(self):
        sent = self.upload('used.txt', b'message bytes')
        save = wb.bridge.save
        def interrupt_after_publish(path, data):
            save(path, data)
            if path.parent.name == 'outbox':
                raise OSError('interrupted after queue publication')
        with patch.object(wb.bridge, 'save', side_effect=interrupt_after_publish), self.assertRaisesRegex(OSError, 'interrupted'):
            wb.send(self.project, 'message', attachment_ids=[sent['id']])
        with self.assertRaisesRegex(ValueError, '已用于消息'):
            attachments.discard(self.project, sent['id'])
        finished = {'state': {'phase': 'stopped'}, 'alive': False, 'offset': 0, 'eof': True,
                    'chunk': base64.b64encode(zlib.compress(b'')).decode(), 'stderr': ''}
        with patch.object(wb, 'start_remote'), patch.object(wb, 'rpc', side_effect=[{'queued': True}, finished]):
            wb.watch(self.project)
        self.assertFalse(list((wb.folder(self.project) / 'outbox').glob('*.json')))
        history = [item for item in wb.messages(self.project) if item['kind'] == 'user']
        self.assertEqual([item['attachments'][0]['id'] for item in history], [sent['id']])
        with self.assertRaisesRegex(ValueError, '已用于消息'):
            attachments.discard(self.project, sent['id'])
        self.assertEqual(attachments.get(self.project, sent['id'])[1].read_bytes(), b'message bytes')

    def test_attachments_are_session_bound_and_immutable_while_queued(self):
        file=self.upload('test.txt',b'original');other=sessions.create(self.project)
        with self.assertRaisesRegex(ValueError,'没有找到'):attachments.get(other,file['id'])
        with self.assertRaisesRegex(ValueError,'此会话'):attachments.find(self.project,wb.state(other)['session_id'],file['id'])
        queued={'attachments':attachments.select(self.project,[file['id']])}
        (attachments.path(self.project,file['id'])/'data').write_bytes(b'changed')
        with self.assertRaisesRegex(ValueError,'变化'):attachments.wire(self.project,queued)
        with self.assertRaisesRegex(ValueError,'名称'):self.upload('../outside.txt',b'x')

    def test_file_suggestions_cache_and_gitignore_use_native_project_files(self):
        with patch.object(wb,'rpc',return_value={'files':['src/中文.py','src/other.py','README.md']}) as rpc:
            self.assertEqual(native.file_suggestions(self.project,'中文')['files'],['src/中文.py'])
            native.file_suggestions(self.project,'src/');self.assertEqual(rpc.call_count,1)
        with patch.object(rs,'root_paths',return_value=(self.fixture.base,self.fixture.cloud,self.fixture.base/'control')):
            import subprocess
            subprocess.run(['git','init','-q',str(self.fixture.cloud)],check=True)
            (self.fixture.cloud/'.gitignore').write_text('ignored.txt\n')
            (self.fixture.cloud/'ignored.txt').write_text('ignored')
            result=rs.dispatch({'root':'fixture','op':'project_files'})
        self.assertNotIn('ignored.txt',result['files']);self.assertIn('src/value.txt',result['files'])

    def test_attachment_before_first_native_id_stays_with_original_session(self):
        wb.update_state(self.project,session_id=None,cli_alive=False)
        file=self.upload('first.txt',b'first attachment')
        with patch.object(wb,'ensure_watch'):wb.send(self.project,'',attachment_ids=[file['id']])
        wb.update_state(self.project,session_id=self.sid)
        self.assertEqual(attachments.find(self.project,self.sid,file['id'])[0]['name'],'first.txt')
        wb.update_state(self.project,session_id=str(uuid.uuid4()))
        with self.assertRaisesRegex(ValueError,'另一个会话'):attachments.select(self.project,[file['id']])

    def test_http_binary_preview_and_image_only_messages(self):
        image=self.upload('截图.png',PNG);file=self.upload('note.txt','中文预览🙂'.encode())
        server=ui.ThreadingHTTPServer(('127.0.0.1',0),ui.Handler)
        server.console_credential='fixture-console-credential'
        thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
        base='http://127.0.0.1:'+str(server.server_address[1]);query='?id='+self.project+'&session='+self.sid+'&attachment='
        auth={'X-Wevia-Console':server.console_credential}
        try:
            with urlopen(Request(base+'/api/attachment'+query+image['id'],headers=auth)) as response:
                self.assertEqual(response.read(),PNG);self.assertEqual(response.headers['Content-Type'],'image/png')
            with urlopen(Request(base+'/api/attachment-preview'+query+file['id'],headers=auth)) as response:self.assertEqual(json.load(response)['text'],'中文预览🙂')
            with patch.object(wb,'ensure_watch'):
                payload={'id':self.project,'session':self.sid,'text':'','attachments':[image['id']]}
                headers={**auth,'X-Workspace-Token':ui.CSRF,'Origin':base.replace('http:','https:')}
                with urlopen(Request(base+'/api/message',data=json.dumps(payload).encode(),headers=headers)) as response:
                    self.assertEqual(json.load(response)['attachments'][0]['id'],image['id'])
        finally:server.shutdown();server.server_close();thread.join()

    def image_result(self, raw, identifier='image-tool', append=False):
        event = {'session_id':self.sid,'message':{'content':[{'type':'tool_result','tool_use_id':identifier,
            'content':[{'type':'image','source':{'type':'base64','media_type':'image/png',
                'data':base64.b64encode(raw).decode('ascii')}}]}]}}
        path = wb.folder(self.project)/'stream.jsonl'
        with path.open('ab' if append else 'wb') as stream:
            position=stream.tell()
            stream.write((json.dumps(event)+'\n').encode('utf-8'))
        with activity.database(self.project) as db:
            activity.store_pages(db,self.sid,identifier,'',{'image_offset':position,'image_count':1})
        return path

    def test_tool_image_pages_capture_once_and_preserve_bytes_across_log_append(self):
        raw = PNG + b'fixture' * 22000
        path = self.image_result(raw)
        result = bytearray()
        revision = None
        offset = 0
        with patch.object(activity,'_read_image',wraps=activity._read_image) as reads:
            while True:
                page = activity.tool_image_chunk(self.project,self.sid,'image-tool',0,offset,65536,revision)
                result.extend(base64.b64decode(page['data'],validate=True))
                self.assertEqual(page['revision'],hashlib.sha256(raw).hexdigest())
                with path.open('a',encoding='utf-8') as stream:
                    stream.write('{}\n')
                if not page['more']:
                    break
                offset,revision = page['next_offset'],page['revision']
            self.assertEqual(reads.call_count,1)
        self.assertEqual(bytes(result),raw)
        self.assertNotIn('type',page,'A byte page is not an MCP image block')

    def test_image_first_page_reuses_valid_snapshot_and_recaptures_changed_source(self):
        self.image_result(PNG)
        with patch.object(activity,'_read_image',wraps=activity._read_image) as reads:
            first=activity.tool_image_chunk(self.project,self.sid,'image-tool',0,0,8)
            again=activity.tool_image_chunk(self.project,self.sid,'image-tool',0,0,8)
            self.assertEqual(again,first)
            self.assertEqual(reads.call_count,1)
            self.image_result(PNG+b'replaced')
            changed=activity.tool_image_chunk(self.project,self.sid,'image-tool',0,0,8)
            self.assertNotEqual(changed['revision'],first['revision'])
            self.assertEqual(reads.call_count,2)

    def test_cached_image_page_does_not_wait_for_another_image_capture(self):
        self.image_result(PNG)
        first=activity.tool_image_chunk(self.project,self.sid,'image-tool',0,0,8)
        self.image_result(PNG+b'other','slow-image',append=True)
        entered=threading.Event();release=threading.Event();done=threading.Event()
        errors=[];results={}
        read=activity._read_image
        def slow_read(path,position,session,identifier,index,maximum=None):
            if identifier=='slow-image':
                entered.set()
                if not release.wait(5):raise RuntimeError('capture was not released')
            return read(path,position,session,identifier,index,maximum)
        def capture():
            try:results['cold']=activity.tool_image_chunk(self.project,self.sid,'slow-image',0,0,8)
            except Exception as error:errors.append(error)
        def cached():
            try:results['cached']=activity.tool_image_chunk(self.project,self.sid,'image-tool',0,8,8,first['revision'])
            except Exception as error:errors.append(error)
            finally:done.set()
        with patch.object(activity,'_read_image',side_effect=slow_read):
            cold=threading.Thread(target=capture);cold.start()
            self.assertTrue(entered.wait(2))
            hit=threading.Thread(target=cached);hit.start()
            try:completed_before_release=done.wait(2)
            finally:
                release.set();cold.join(5);hit.join(5)
        self.assertTrue(completed_before_release,'A cached page must not queue behind unrelated JSON/image decoding')
        self.assertFalse(cold.is_alive());self.assertFalse(hit.is_alive())
        self.assertEqual(errors,[])
        self.assertEqual(base64.b64decode(results['cached']['data']),PNG[8:16])

    def test_image_capture_limit_does_not_block_cached_pages_or_browser_reads(self):
        self.image_result(PNG)
        first=activity.tool_image_chunk(self.project,self.sid,'image-tool',0,0,8)
        self.image_result(PNG,'other-image',append=True)
        slots=threading.BoundedSemaphore(1)
        with patch.object(activity,'IMAGE_READS',slots):
            slots.acquire()
            try:
                for invoke in (
                        lambda:activity.tool_image_chunk(self.project,self.sid,'other-image',0),
                        lambda:activity.tool_image(self.project,self.sid,'image-tool',0,2 << 20)):
                    with self.assertRaisesRegex(ValueError,'繁忙'),patch.object(activity,'_read_image') as read:
                        invoke()
                    read.assert_not_called()
                page=activity.tool_image_chunk(self.project,self.sid,'image-tool',0,8,8,first['revision'])
                self.assertEqual(base64.b64decode(page['data']),PNG[8:16])
                self.assertEqual(activity.tool_image(self.project,self.sid,'image-tool',0),(PNG,'image/png'))
            finally:slots.release()
            with patch.object(activity,'_read_image',side_effect=ValueError('synthetic read failure')):
                with self.assertRaisesRegex(ValueError,'synthetic'):
                    activity.tool_image_chunk(self.project,self.sid,'other-image',0)
            self.assertEqual(activity.tool_image_chunk(self.project,self.sid,'other-image',0)['size'],len(PNG))

    def test_image_snapshot_eviction_and_idle_expiry_reject_continuation(self):
        revisions=[]
        with patch.object(activity,'IMAGE_CACHE_BYTES',2*len(PNG)):
            for index in range(3):
                tool='image-'+str(index)
                self.image_result(PNG,tool,append=index>0)
                revisions.append(activity.tool_image_chunk(self.project,self.sid,tool,0,0,8)['revision'])
            with self.assertRaisesRegex(ValueError,'过期'):
                activity.tool_image_chunk(self.project,self.sid,'image-0',0,8,8,revisions[0])
            page=activity.tool_image_chunk(self.project,self.sid,'image-2',0,8,8,revisions[2])
            self.assertEqual(base64.b64decode(page['data']),PNG[8:16])
            expired=activity.time.monotonic()+activity.IMAGE_IDLE_SECONDS+1
            with patch.object(activity.time,'monotonic',return_value=expired):
                with self.assertRaisesRegex(ValueError,'过期'):
                    activity.tool_image_chunk(self.project,self.sid,'image-2',0,8,8,revisions[2])

    def test_late_image_capture_cannot_replace_or_invalidate_newer_snapshot(self):
        for pause in ('after_validation','after_first_reference'):
            with self.subTest(pause=pause):
                with activity.IMAGE_LOCK:activity.IMAGE_CACHE.clear()
                old=PNG+b'old';new=PNG+b'new-longer-image'
                self.image_result(old)
                entered=threading.Event();release=threading.Event();errors=[]
                original_hash=activity.hashlib.sha256
                original_reference=activity._image_reference
                first_reference=True
                def wait():
                    entered.set()
                    if not release.wait(5):raise RuntimeError('old reader was not released')
                def blocked_hash(raw):
                    if pause=='after_validation' and raw==old:wait()
                    return original_hash(raw)
                def blocked_reference(*args):
                    nonlocal first_reference
                    value=original_reference(*args)
                    if pause=='after_first_reference' and threading.current_thread().name=='old-image-reader' and first_reference:
                        first_reference=False;wait()
                    return value
                def capture_old():
                    try:activity.tool_image_chunk(self.project,self.sid,'image-tool',0,0,8)
                    except Exception as error:errors.append(error)
                with patch.object(activity.hashlib,'sha256',side_effect=blocked_hash),patch.object(activity,'_image_reference',side_effect=blocked_reference):
                    reader=threading.Thread(target=capture_old,name='old-image-reader');reader.start()
                    try:
                        self.assertTrue(entered.wait(2))
                        # Appending another result for the same tool changes its
                        # authoritative journal offset while retaining the file.
                        self.image_result(new,append=pause=='after_first_reference')
                        current=activity.tool_image_chunk(self.project,self.sid,'image-tool',0,0,8)
                    finally:release.set();reader.join(5)
                self.assertFalse(reader.is_alive())
                self.assertEqual(len(errors),1)
                self.assertIsInstance(errors[0],ValueError)
                self.assertIn('变化',str(errors[0]))
                page=activity.tool_image_chunk(self.project,self.sid,'image-tool',0,8,8,current['revision'])
                self.assertEqual(base64.b64decode(page['data']),new[8:16])

    def test_tool_image_pages_reject_changed_owner_object_and_expired_snapshot(self):
        self.image_result(PNG)
        first = activity.tool_image_chunk(self.project,self.sid,'image-tool',0,0,8)
        revision = first['revision']
        with self.assertRaisesRegex(ValueError,'revision'):
            activity.tool_image_chunk(self.project,self.sid,'image-tool',0,8,8)
        with self.assertRaisesRegex(ValueError,'没有找到'):
            activity.tool_image_chunk(self.project,str(uuid.uuid4()),'image-tool',0,8,8,revision)
        with self.assertRaisesRegex(ValueError,'版本不匹配'):
            activity.tool_image_chunk(self.project,self.sid,'image-tool',0,8,8,'0'*64)
        with activity.IMAGE_LOCK:
            activity.IMAGE_CACHE.clear()
        with self.assertRaisesRegex(ValueError,'过期'):
            activity.tool_image_chunk(self.project,self.sid,'image-tool',0,8,8,revision)
        first = activity.tool_image_chunk(self.project,self.sid,'image-tool',0,0,8)
        self.image_result(PNG+b'replacement')
        with self.assertRaisesRegex(ValueError,'过期|变化'):
            activity.tool_image_chunk(self.project,self.sid,'image-tool',0,8,8,first['revision'])
        with activity.database(self.project) as db:
            db.execute('DELETE FROM output_meta WHERE session=? AND id=?',(self.sid,'image-tool'))
        with self.assertRaisesRegex(ValueError,'没有找到'):
            activity.tool_image_chunk(self.project,self.sid,'image-tool',0,0,8)

    def test_tool_image_decode_is_bounded_before_base64_allocation(self):
        self.image_result(PNG)
        with patch.object(activity,'IMAGE_BYTES',8),patch.object(activity.base64,'b64decode') as decode:
            with self.assertRaisesRegex(ValueError,'上限'):
                activity.tool_image_chunk(self.project,self.sid,'image-tool',0)
            decode.assert_not_called()

    def test_http_image_reads_and_boolean_refresh_keep_existing_contracts(self):
        image=self.upload('image.png',PNG)
        other=self.upload('note.txt',b'ordinary text')
        large=self.upload('large.png',PNG+b'x'*(2 << 20))
        self.image_result(PNG)
        server=ui.ThreadingHTTPServer(('127.0.0.1',0),ui.Handler)
        server.console_credential='fixture-console-credential'
        thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
        base='http://127.0.0.1:'+str(server.server_address[1])
        query='?id='+self.project+'&session='+self.sid
        def get(path):
            return urlopen(Request(base+path,headers={'X-Wevia-Console':server.console_credential}))
        try:
            with get('/api/attachment-image'+query+'&attachment='+image['id']) as response:
                self.assertEqual(response.read(),PNG)
            for invalid in (other,large):
                with self.assertRaises(HTTPError) as error:
                    get('/api/attachment-image'+query+'&attachment='+invalid['id'])
                self.assertEqual(error.exception.code,400)
                error.exception.close()
            with get('/api/attachment-chunk'+query+'&attachment='+large['id']+'&limit=8') as response:
                page=json.load(response)
                self.assertTrue(page['more']);self.assertEqual(base64.b64decode(page['data']),PNG[:8])
            with get('/api/tool-image-chunk'+query+'&tool=image-tool&limit=8') as response:
                page=json.load(response)
                self.assertEqual(page['size'],len(PNG));self.assertEqual(page['next_offset'],8)
            with patch.object(sessions,'catalog',return_value={'sessions':[]}) as catalog:
                for flag,expected in [('1',True),('true',True),('True',True),('false',False),('0',False)]:
                    with get('/api/sessions?id='+self.project+'&refresh='+flag) as response:
                        self.assertEqual(json.load(response),{'sessions':[]})
                    self.assertEqual(catalog.call_args.kwargs['refresh'],expected)
                class Node:
                    def component_url(self,device,identifier):return base
                def proxy_get(address,path,timeout=15):
                    # The real owner proxy adds this private instance header.
                    # Keep the capability query and backend handler real here.
                    self.assertEqual(address,base)
                    with get(path) as response:return json.load(response)
                with patch.object(wevia_capabilities,'owner_get',side_effect=proxy_get):
                    self.assertEqual(wevia_capabilities.invoke(Node(),'local','agent.claude-code.console','sessions',
                        {'id':self.project,'refresh':True}),{'sessions':[]})
                self.assertTrue(catalog.call_args.kwargs['refresh'])
        finally:
            server.shutdown();server.server_close();thread.join()

    def test_boolean_refresh_reaches_components_that_only_accept_one(self):
        class OldSessions(ui.Handler):
            def do_GET(self):
                query = parse_qs(urlsplit(self.path).query)
                self.send_value(200, {'refreshed':query.get('refresh') == ['1'],
                                      'wire':query.get('refresh')})
        server = ui.ThreadingHTTPServer(('127.0.0.1',0),OldSessions)
        thread = threading.Thread(target=server.serve_forever,daemon=True);thread.start()
        base = 'http://127.0.0.1:'+str(server.server_address[1])
        class Node:
            def component_url(self,device,identifier):return base
        try:
            for flag, wire in [(True,'1'),(False,'0')]:
                result = wevia_capabilities.invoke(Node(),'local','agent.claude-code.console','sessions',
                                                  {'id':self.project,'refresh':flag})
                self.assertEqual(result, {'refreshed':flag, 'wire':[wire]})
        finally:
            server.shutdown();server.server_close();thread.join()


if __name__=='__main__':unittest.main()
