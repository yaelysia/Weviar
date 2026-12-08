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
        self.assertEqual(tools, {tool['name'] for tool in caps.TOOLS} | caps.CODEX_TOOLS)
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
