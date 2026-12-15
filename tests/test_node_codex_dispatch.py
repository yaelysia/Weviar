"""Authenticated node MCP discovery, task dispatch and detached worker ownership."""
from http.server import ThreadingHTTPServer
import json
import os
import subprocess
import sys
import threading
import unittest
from unittest.mock import Mock, patch
from urllib.error import HTTPError
import uuid

import dashboard
import wevia_capabilities as caps
import wevia_process
import workbench as wb
from tests import test_dashboard as fixtures


class NodeDispatchTest(unittest.TestCase):
    def setUp(self):
        fixture = fixtures.WorkbenchCheck()
        fixture.setUp()
        self.addCleanup(fixture.tearDown)
        self.fixture = fixture
        self.route = wb.sessions.create(fixture.project_id)
        self.other = wb.sessions.create(fixture.project_id)
        ctx = patch.object(wb, 'NODE_STATE', str(wb.STATE))
        ctx.start()
        self.addCleanup(ctx.stop)
        server = ThreadingHTTPServer(('127.0.0.1', 0), dashboard.OwnerHandler)
        self.addCleanup(server.server_close)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        self.node = Mock()
        self.node.component_url.return_value = 'http://127.0.0.1:' + str(server.server_port)

    def request(self, method, route=None, key=None, **params):
        route = route or self.route
        message = {'jsonrpc': '2.0', 'id': 1, 'method': method, 'params': {'_meta': fixtures.META, **params}}
        bearer = 'Bearer ' + (key if key is not None else wb.token(route))
        return caps.session_rpc(self.node, route, bearer, message)

    def test_python_session_revision_and_notification_authentication(self):
        with patch.object(caps.wevia_native_system, 'library', return_value=None):
            public = caps.rpc(self.node, {'id': 1, 'method': 'server/discover'})['result']['_meta']
            first = self.request('server/discover')['result']['_meta']['wevia/toolsetRevision']
            self.assertRegex(first, r'^[0-9a-f]{64}$')
            self.assertNotEqual(public['wevia/toolsetRevision'], first)
            with patch.object(dashboard, 'session_toolset_revision', return_value='f' * 64):
                self.assertNotEqual(self.request('server/discover')['result']['_meta']['wevia/toolsetRevision'], first)
            message = {'jsonrpc': '2.0', 'method': 'notifications/initialized'}
            self.assertIsNone(caps.session_rpc(self.node, self.route, 'Bearer ' + wb.token(self.route), message))
            with self.assertRaises(HTTPError) as invalid:
                caps.session_rpc(self.node, self.route, 'Bearer ' + wb.token(self.other), message)
            self.assertEqual(invalid.exception.code, 401)
            invalid.exception.close()

        for params in ([], {'_meta': None}, {'_meta': {'io.modelcontextprotocol/clientCapabilities': []}}):
            reply = dashboard.rpc_response(self.route, {'id': 1, 'method': 'tools/list', 'params': params})
            self.assertEqual(reply['error']['code'], -32602)
        with patch.object(dashboard.codex_tasks, 'submit') as submit:
            message = {'method': 'tools/call', 'params': {'name': 'delegate_to_codex', '_meta': fixtures.META}}
            self.assertIsNone(dashboard.rpc_response(self.route, message))
            submit.assert_not_called()

    def test_discover_and_validate_session_before_exposing_tasks(self):
        self.assertIn(dashboard.TASKS, self.request('server/discover')['result']['capabilities']['extensions'])
        tools = {tool['name'] for tool in self.request('tools/list')['result']['tools']}
        self.assertEqual(tools, {tool['name'] for tool in caps.TOOLS} | caps.SESSION_TOOLS)
        public = caps.rpc(self.node, {'method': 'tools/list', 'id': 1})
        self.assertNotIn('delegate_to_codex', {tool['name'] for tool in public['result']['tools']})
        # The generic path of the legacy Python adapter must authenticate
        # exactly like the existing session-private Codex path.
        with self.assertRaises(HTTPError) as invalid:
            self.request('tools/call', key=wb.token(self.other), name='list_capabilities', arguments={})
        self.assertEqual(invalid.exception.code, 401)
        invalid.exception.close()
        old_key = wb.token(self.route)
        for stale in (wb.token(self.other), old_key):
            wb.update_state(self.route, session_id=str(uuid.uuid4()))
            with self.assertRaises(HTTPError) as error:
                self.request('tools/call', key=stale, name='delegate_to_codex', arguments={'task': 'test'})
            self.assertEqual(error.exception.code, 401)
            error.exception.close()

    def test_github_owner_and_session_ticket_use_same_signed_receiver_and_database(self):
        import github_events as github
        import hashlib
        import hmac
        from http.client import HTTPConnection
        config={'repository_id':321,'secret':'fixture-signing-key','events':['issues']}
        (wb.STATE/github.CONFIG).write_text(json.dumps({'owner/project':config}),encoding='utf-8')
        session=wb.state(self.route)['session_id']
        # Register on the owner endpoint without a browser, running CLI or PTY.
        wb.update_state(self.route,native={},phase='stopped',cli_alive=False)
        receiver=github.receiver(wb.STATE,0)
        self.addCleanup(receiver.server_close)
        thread=threading.Thread(target=receiver.serve_forever,daemon=True)
        thread.start()
        self.addCleanup(receiver.shutdown)
        base=self.node.component_url.return_value
        from urllib.request import Request
        def owner(operation, arguments=None, credential=dashboard.GITHUB_OWNER_TOKEN):
            body = json.dumps({'operation':operation,'arguments':arguments or {}}).encode()
            request = Request(base+'/api/github-owner', data=body,
                              headers={'Content-Type':'application/json','X-Wevia-Github-Owner':credential})
            with caps.NO_PROXY.open(request) as response:
                return json.load(response)
        with self.assertRaises(HTTPError) as rejected:
            owner('list', credential=dashboard.CSRF)
        self.assertEqual(rejected.exception.code, 403)
        rejected.exception.close()
        with patch.object(dashboard,'GITHUB_RECEIVER',receiver):
            health=owner('receiver_status')
            self.assertTrue(health['running'])
            self.assertNotIn(config['secret'],json.dumps(health))
            args={'id':self.fixture.project_id,'session':session,'request_id':'b'*32,
                  'repo':'owner/project','event':'issues','issue_number':7,'actions':['closed']}
            row=owner('watch',args)
            self.assertEqual(row['id'],'github_'+'b'*32)
            self.assertEqual(owner('watch',args)['id'],row['id'])
            ticket=self.request('tasks/get',taskId=row['id'])['result']
            self.assertEqual(ticket['status'],'working')
            self.assertEqual(self.request('tasks/get',route=self.other,taskId=row['id'])['error']['code'],-32602)
            payload=json.dumps({'repository':{'id':321,'full_name':'owner/project'},'action':'closed','issue':{'number':7}}).encode()
            delivery=str(uuid.uuid4())
            def deliver(secret):
                client=HTTPConnection('127.0.0.1',receiver.server_port,timeout=3)
                try:
                    client.request('POST','/github/webhooks/owner/project',payload,{
                        'Content-Type':'application/json','X-GitHub-Event':'issues','X-GitHub-Delivery':delivery,
                        'X-Hub-Signature-256':'sha256='+hmac.new(secret.encode(),payload,hashlib.sha256).hexdigest()})
                    result=client.getresponse()
                    result.read()
                    return result.status
                finally:
                    client.close()
            self.assertEqual(deliver('bad-key'),401)
            self.assertEqual(deliver(config['secret']),204)
            self.assertEqual(deliver(config['secret']),204)
            self.assertEqual(wb.state(self.route)['phase'],'stopped')
            row=owner('get',{'task_id':row['id']})
            self.assertEqual((row['phase'],row['outcome'],row['matched']),('complete','matched',1))
            page=owner('events',{'task_id':row['id']})
            self.assertEqual(page['events'][0]['delivery_id'],delivery)
            ticket=self.request('tasks/get',taskId=row['id'])['result']
            self.assertEqual(json.loads(ticket['result']['content'][0]['text'])['issue']['number'],7)
            self.assertEqual(owner('list')['total'],1)
            with patch.object(dashboard, 'GITHUB_RECEIVER', None), patch.object(dashboard, 'ensure_github_receiver') as start:
                self.assertEqual(owner('watch', args)['id'], row['id'])
                start.assert_not_called()
            with patch.object(wb, 'state', return_value={'session_id':'replacement','native':{'github_event_watch':True}}):
                with self.assertRaisesRegex(ValueError, '会话已变化'):
                    dashboard.submit_github_watch(self.route, {k: v for k, v in {**args, 'request_id':'c'*32}.items()
                                                            if k not in ('id','session')}, expected_session=session)
            self.assertEqual(owner('list')['total'], 1)


    def test_managed_dispatch_from_http_to_native_stdio_and_back(self):
        # This fake App Server returns the actual thread policy selected by the worker.
        script = self.fixture.base / 'server.py'
        script.write_text("""import json, sys, uuid
thread_id = str(uuid.uuid4())
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get('method')
    if 'id' not in msg:
        continue
    result = {}
    if method == 'thread/start':
        policy = msg['params']
        result = {'thread': {'id': thread_id}}
    if method == 'turn/start':
        result = {'turn': {'id': 'one'}}
    print(json.dumps({'id': msg['id'], 'result': result}), flush=True)
    if method == 'turn/start':
        item = {'type': 'agentMessage', 'text': json.dumps(policy)}
        turn = {'id': 'one', 'status': 'completed', 'items': [item]}
        print(json.dumps({'method': 'turn/completed', 'params': {'threadId': thread_id, 'turnId': 'one', 'turn': turn}}), flush=True)
""", encoding='utf-8')
        cli = self.fixture.base / ('codex.cmd' if os.name == 'nt' else 'codex')
        if os.name == 'nt':
            cli.write_text(f'@"{sys.executable}" "{script}" %*\n')
        else:
            cli.write_text(f'#!{sys.executable}\n' + script.read_text())
            cli.chmod(0o700)
        children = []
        def start(cwd, target, log_file, args, *, program=None):
            with log_file.open('wb') as log:
                child = subprocess.Popen([program or sys.executable, *args], cwd=cwd, stdout=log, stderr=log)
            children.append(child)
            self.addCleanup(child.wait, 5)
        env = {'WEVIA_SESSION_PROGRAM': 'test', 'WEVIA_CLAUDE_STATE': str(wb.STATE), 'WORKBENCH_CODEX': str(cli)}
        with patch.dict(os.environ, env), patch.object(wevia_process, 'ensure'), \
                patch.object(wevia_process, 'start_command', side_effect=start), \
                patch.object(wevia_process, 'call', side_effect=lambda *args: {'running': children[0].poll() is None}):
            created = self.request('tools/call', name='delegate_to_codex',
                                   arguments={'task': 'check', 'skip_git_repo_check': True, 'ephemeral': True})
            self.assertIn('taskId', created['result'], created['result'])
            task = created['result']['taskId']
            self.assertEqual(self.request('tasks/get', route=self.other, taskId=task)['error']['code'], -32602)
            children[0].wait(8)
            result = self.request('tasks/get', taskId=task)['result']
            self.assertEqual(result['status'], 'completed', result)
            self.assertFalse(result['result']['isError'])
            policy = json.loads(result['result']['content'][1]['text'])
            self.assertEqual(policy['cwd'], str(self.fixture.workspace.resolve()))
            self.assertEqual((policy['sandbox'], policy['approvalPolicy']), ('read-only', 'never'))


    def test_attachment_chunk_reads_existing_session_attachment(self):
        import attachments
        import base64
        import wevia_console
        from urllib.parse import urlencode

        data = b'\x00\xffWevia\x01'
        uploaded = attachments.upload(self.route, 'fixture.bin', base64.b64encode(data).decode('ascii'))
        identity = wevia_console.Identity(wb.STATE)
        self.addCleanup(identity.close)
        server = dashboard.TLSConsoleServer(('127.0.0.1', 0), identity)
        self.addCleanup(server.server_close)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        proxy = wevia_console.Proxy(identity.publish(server.server_port))
        self.addCleanup(proxy.close)
        base = proxy.url
        params = {'id': self.fixture.project_id, 'session': wb.state(self.route)['session_id'],
                  'attachment': uploaded['id'], 'offset': 0, 'limit': 3}

        def read(**changes):
            return caps.component_json(base, '/api/attachment-chunk?' + urlencode({**params, **changes}))

        first = read()
        self.assertEqual(first['attachment']['id'], uploaded['id'])
        self.assertEqual((first['next_offset'], first['more'], first['size']), (3, True, len(data)))
        last = read(offset=first['next_offset'], limit=65536)
        self.assertEqual(base64.b64decode(first['data']) + base64.b64decode(last['data']), data)
        self.assertFalse(last['more'])
        with self.assertRaises(ValueError):
            read(session=wb.state(self.other)['session_id'])
        with self.assertRaises(ValueError):
            read(offset=len(data) + 1)
        with self.assertRaises(ValueError):
            read(limit=65537)
        models = caps.component_json(base, '/api/models?' + urlencode({'id': self.fixture.project_id}))
        self.assertIn('model_catalog', models)

    def test_owned_session_ticket_keeps_only_reference_and_uses_owner_api(self):
        import codex_tasks
        import codex_owned
        request_id='1'*24
        workspace=self.fixture.workspace
        subprocess.run(['git','init','-q',str(workspace)],check=True)
        subprocess.run(['git','-C',str(workspace),'-c','user.name=Fixture','-c','user.email=test@example.invalid',
                        'commit','--allow-empty','-qm','fixture'],check=True)
        checkout=self.fixture.base/'linked'
        subprocess.run(['git','-C',str(workspace),'worktree','add','-q','--detach',str(checkout)],check=True)
        params={'task':'fixture','worktree':os.path.relpath(checkout,workspace),'request_id':request_id}
        ticket='codex_'+request_id
        ref={'kind':'codex','owner_device':'a'*64,'owner_account':'fixture'}
        question={'id':'b'*32,'questions':[{'id':'q','question':'继续？'}],'blocking':True}
        state={'name':'Codex','status':'working','stage':'执行中','phase':'waiting_input',
               'created_at':wb.now(),'updated_at':wb.now(),'pending':[question]}
        calls=[]
        unavailable=[False]

        def node_call(name,args,**kwargs):
            calls.append((name,args))
            if name=='get_device_status':
                return {'id':ref['owner_device'],'ssh_account':'fixture','name':'fixture','local':True,
                        'capabilities':['agent.codex.owned.v1']}
            if name=='call_capability':
                self.assertEqual(args['id'],'agent.codex.submit')
                self.assertEqual(args['arguments']['workspace'],str(checkout.resolve()))
                self.assertNotIn('worktree',args['arguments'])
                owner_key=args['arguments']['request_id']
                self.assertRegex(owner_key,r'^[0-9a-f]{24}$')
                self.assertNotEqual(owner_key,request_id)
                ref['id']='codex_'+owner_key
                state['id']=ref['id']
                return {'task':ref.copy(),'record':state.copy()}
            if name=='get_task':
                self.assertEqual(args['task'],ref)
                if unavailable[0]:
                    raise OSError('fixture disconnected')
                return {'task':ref,'record':state.copy()}
            if name=='respond_to_task':
                self.assertEqual(args,{'task':ref,'request_id':question['id'],'answers':{'q':'继续'}})
                state.update(status='completed',phase='complete',stage='结束',pending=[],
                             result={'resultType':'complete','isError':False,'content':[
                                 {'type':'text','text':json.dumps({'task_id':ref['id']})}, {'type':'text','text':'done'}]})
                return {'accepted':True}
            if name=='get_task_output':
                self.assertEqual(args['task'],ref)
                if args['offset']>4:
                    raise ValueError('输出位置超出已有内容')
                return {'data':'ZG9uZQ==','offset':0,'next_offset':4,'size':4,'more':False,'status':'completed'}
            if name=='cancel_task':
                self.assertEqual(args['task'],ref)
                return {'accepted':True}
            self.fail((name,args))

        with patch.dict(os.environ,{'WEVIA_CODEX_OWNER':'1'}), \
                patch.object(codex_owned,'mcp',side_effect=node_call), \
                patch.object(wevia_process,'start_command',side_effect=AssertionError('caller must not launch Worker')):
            created=self.request('tools/call',name='delegate_to_codex',arguments=params)['result']
            self.assertEqual(created['taskId'],ticket)
            target=codex_tasks.path(self.route,ticket)
            self.assertEqual(json.loads((target/'status.json').read_bytes())['owner_ref'],ref)
            self.assertFalse((target/'events.jsonl').exists())
            self.assertEqual(self.request('tasks/get',route=self.other,taskId=ticket)['error']['code'],-32602)
            unavailable[0]=True
            uncertain=self.request('tasks/get',taskId=ticket)['result']
            self.assertEqual(uncertain['status'],'working')
            self.assertIn('待确认',uncertain['statusMessage'])
            unavailable[0]=False
            state['pending']=[{**question,'id':'invalid'}]
            bad=self.request('tasks/get',taskId=ticket)
            self.assertIn('无效的 Codex 提问 ID',bad['error']['message'])
            self.assertFalse((target/'handoff-initial.json').exists())
            state['pending']=[question]
            handoff=self.request('tasks/get',taskId=ticket)['result']
            payload=json.loads(handoff['result']['content'][0]['text'])
            self.assertEqual(payload['request_id'],question['id'])
            answer=self.request('tools/call',name='answer_codex_question',arguments={
                'task_id':ticket,'request_id':question['id'],'answers':{'q':'继续'}})['result']
            self.assertEqual(answer['taskId'],ticket+'_'+question['id'])
            result=self.request('tasks/get',taskId=answer['taskId'])['result']
            summary, reply = result['result']['content']
            self.assertEqual(json.loads(summary['text'])['task_id'], ticket)
            self.assertEqual(reply['text'], 'done')
            out=self.request('tools/call',name='get_codex_output',arguments={'task_id':ticket})['result']
            self.assertEqual(json.loads(out['content'][0]['text'])['text'],'done')
            eof=self.request('tools/call',name='get_codex_output',arguments={'task_id':ticket,'offset':99})['result']
            self.assertEqual(json.loads(eof['content'][0]['text'])['next_offset'],4)
            self.assertEqual(json.loads((target/'status.json').read_bytes())['status'],'working')
            self.assertFalse((target/'result.txt').exists())
            self.request('tasks/cancel',taskId=ticket)

            same=self.request('tools/call',name='delegate_to_codex',arguments=params)['result']
            self.assertEqual(same['owner_ref'],created['owner_ref'])
            other=self.request('tools/call',route=self.other,name='delegate_to_codex',arguments=params)['result']
            self.assertEqual(other['taskId'],ticket)
            self.assertNotEqual(other['owner_ref'],created['owner_ref'])

    def test_owned_question_poll_rotates_when_more_than_four_tasks_need_refresh(self):
        import codex_owned
        base = wb.runtime_folder(self.route) / 'codex-tasks'
        session = wb.state(self.route)['session_id']
        for i in range(6):
            target = base / ('codex_' + f'{i:024x}')
            target.mkdir(parents=True)
            (target/'status.json').write_text(json.dumps({'owner_ref':{}, 'caller_session_id':session}))
        with patch.object(codex_owned, '_QUESTION_ACTIVE', set()), \
                patch.object(codex_owned, '_QUESTION_CURSOR', codex_owned.OrderedDict()), \
                patch.object(codex_owned.threading, 'Thread') as launch:
            codex_owned.questions_for(self.route)
            first = set(codex_owned._QUESTION_ACTIVE)
            self.assertEqual(len(first), 4)
            codex_owned._QUESTION_ACTIVE.clear()
            codex_owned.questions_for(self.route)
            self.assertEqual(len(first | codex_owned._QUESTION_ACTIVE), 6)
            self.assertEqual(launch.call_count, 8)
