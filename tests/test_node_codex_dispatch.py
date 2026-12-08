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
        server = ThreadingHTTPServer(('127.0.0.1', 0), dashboard.Handler)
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
        wb.update_state(self.route,native={'github_event_watch':True},phase='idle',cli_alive=True)
        receiver=github.receiver(wb.STATE,0)
        self.addCleanup(receiver.server_close)
        thread=threading.Thread(target=receiver.serve_forever,daemon=True)
        thread.start()
        self.addCleanup(receiver.shutdown)
        base=self.node.component_url.return_value
        csrf=caps.component_json(base,'/api/projects')['csrf']
        with patch.object(dashboard,'GITHUB_RECEIVER',receiver):
            health=caps.component_json(base,'/api/github-receiver')
            self.assertTrue(health['running'])
            self.assertNotIn(config['secret'],json.dumps(health))
            args={'id':self.fixture.project_id,'session':session,'request_id':'b'*32,
                  'repo':'owner/project','event':'issues','issue_number':7,'actions':['closed']}
            row=caps.component_json(base,'/api/github-watch',args,csrf)
            self.assertEqual(row['id'],'github_'+'b'*32)
            self.assertEqual(caps.component_json(base,'/api/github-watch',args,csrf)['id'],row['id'])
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
            row=caps.component_json(base,'/api/github-watch?task_id='+row['id'])
            self.assertEqual((row['phase'],row['outcome'],row['matched']),('complete','matched',1))
            page=caps.component_json(base,'/api/github-watch-events?task_id='+row['id'])
            self.assertEqual(page['events'][0]['delivery_id'],delivery)
            ticket=self.request('tasks/get',taskId=row['id'])['result']
            self.assertEqual(json.loads(ticket['result']['content'][0]['text'])['issue']['number'],7)
            self.assertEqual(caps.component_json(base,'/api/github-watches')['total'],1)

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
        from urllib.parse import urlencode

        data = b'\x00\xffWevia\x01'
        uploaded = attachments.upload(self.route, 'fixture.bin', base64.b64encode(data).decode('ascii'))
        base = self.node.component_url.return_value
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
        ref={'kind':'codex','owner_device':'a'*64,'owner_account':'fixture','id':'codex_'+request_id}
        question={'id':'b'*32,'questions':[{'id':'q','question':'继续？'}],'blocking':True}
        state={'id':ref['id'],'name':'Codex','status':'working','stage':'执行中','phase':'waiting_input',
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
                self.assertEqual(args['arguments']['request_id'],request_id)
                return {'task':ref,'record':state.copy()}
            if name=='get_task':
                self.assertEqual(args['task'],ref)
                if unavailable[0]:
                    raise OSError('fixture disconnected')
                return {'task':ref,'record':state.copy()}
            if name=='respond_to_task':
                self.assertEqual(args,{'task':ref,'request_id':question['id'],'answers':{'q':'继续'}})
                state.update(status='completed',phase='complete',stage='结束',pending=[],
                             result={'resultType':'complete','isError':False,'content':[{'type':'text','text':'done'}]})
                return {'accepted':True}
            if name=='get_task_output':
                self.assertEqual(args['task'],ref)
                return {'data':'ZG9uZQ==','offset':0,'next_offset':4,'size':4,'more':False,'status':'completed'}
            if name=='cancel_task':
                self.assertEqual(args['task'],ref)
                return {'accepted':True}
            self.fail((name,args))

        with patch.dict(os.environ,{'WEVIA_CODEX_OWNER':'1'}), \
                patch.object(codex_owned,'mcp',side_effect=node_call), \
                patch.object(wevia_process,'start_command',side_effect=AssertionError('caller must not launch Worker')):
            created=self.request('tools/call',name='delegate_to_codex',
                                arguments={'task':'fixture','skip_git_repo_check':True,'request_id':request_id})['result']
            self.assertEqual(created['taskId'],ref['id'])
            target=codex_tasks.path(self.route,ref['id'])
            self.assertEqual(json.loads((target/'status.json').read_bytes())['owner_ref'],ref)
            self.assertFalse((target/'events.jsonl').exists())
            self.assertEqual(self.request('tasks/get',route=self.other,taskId=ref['id'])['error']['code'],-32602)
            unavailable[0]=True
            uncertain=self.request('tasks/get',taskId=ref['id'])['result']
            self.assertEqual(uncertain['status'],'working')
            self.assertIn('待确认',uncertain['statusMessage'])
            unavailable[0]=False
            handoff=self.request('tasks/get',taskId=ref['id'])['result']
            payload=json.loads(handoff['result']['content'][0]['text'])
            self.assertEqual(payload['request_id'],question['id'])
            answer=self.request('tools/call',name='answer_codex_question',arguments={
                'task_id':ref['id'],'request_id':question['id'],'answers':{'q':'继续'}})['result']
            self.assertEqual(answer['taskId'],ref['id']+'_'+question['id'])
            result=self.request('tasks/get',taskId=answer['taskId'])['result']
            self.assertEqual(result['result']['content'][0]['text'],'done')
            out=self.request('tools/call',name='get_codex_output',arguments={'task_id':ref['id']})['result']
            self.assertEqual(json.loads(out['content'][0]['text'])['text'],'done')
            self.assertEqual(json.loads((target/'status.json').read_bytes())['status'],'working')
            self.assertFalse((target/'result.txt').exists())
            self.request('tasks/cancel',taskId=ref['id'])
