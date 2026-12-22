"""Exercise the release worker with a synthetic local App Server and paired relay."""
from pathlib import Path
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import codex_tasks
from wevia_platform import ARCH, SUFFIX


PEER = r"""
import json, os, sys
from pathlib import Path
root = Path(__file__).parent
thread = '00000000-0000-4000-8000-000000000001'
turn = 'fixture-turn'
scenario = (root/'scenario').read_text() if (root/'scenario').exists() else ''
source = thread if scenario == 'owned' else '00000000-0000-4000-8000-000000000002'
unarchived = False
def send(v):
    print(json.dumps(v), flush=True)
def note(method, **params):
    send({'method': method, 'params': {'threadId': thread, 'turnId': turn, **params}})
def finish():
    note('item/completed', item={'type':'agentMessage','text':'合成答复'})
    note('thread/tokenUsage/updated', tokenUsage={'total':{'inputTokens':12},'last':{'inputTokens':2}})
    note('turn/completed', turn={'id':turn, 'status':'interrupted' if scenario == 'interrupt' else 'completed'})
if sys.argv[1:2] == ['--version']:
    print('codex-cli 1.2.3')
    sys.exit()
if sys.argv[1:3] == ['debug', 'models']:
    print(json.dumps({'models':[{'slug':'fixture','display_name':'Fixture','visibility':'list',
        'default_reasoning_level':'medium','supported_reasoning_levels':[], 'input_modalities':['text']}] }))
    sys.exit()
if sys.argv[1:2] == ['archive']:
    with (root/'archived').open('a') as f:
        print(sys.argv[2], file=f)
    sys.exit()
if sys.argv[1:2] == ['codex-relay']:
    assert sys.argv[2:4] == ['a'*64, 'fixture']
    def field():
        n = int(sys.stdin.buffer.readline())
        return sys.stdin.buffer.read(n).decode()
    if sys.argv[4] == 'archive':
        (root/'archived').write_text(field())
        sys.exit()
    assert sys.argv[4] == 'serve'
    fields = [field() for _ in range(7)]
    if scenario == 'bad-worktree':
        sys.exit('Target Git HEAD does not match the requested revision')
    assert fields == ['workbench-codex-1', '/workspace', '', '.', '', '1', '0']
    for s in ('workbench-codex-1', '/workspace', '/workspace'):
        sys.stdout.buffer.write(str(len(s)).encode()+b'\n'+s.encode())
    sys.stdout.buffer.flush()
else:
    assert sys.argv[1:5] == ['app-server', '--stdio', '--enable', 'default_mode_request_user_input']
    if scenario == 'project-live':
        assert sys.argv[5:] == ['-c', (root/'mcp-argument').read_text()]
    elif scenario in ('project','unconfirmed-roots'):
        assert sys.argv[5:] == ['-c', 'mcp_servers.wevia={url="http://127.0.0.1:18769/mcp"}']
    else:
        assert not sys.argv[5:]
# App Server stdio uses UTF-8 regardless of the Windows console code page.
for line in sys.stdin.buffer:
    m = json.loads(line.decode('utf-8'))
    method = m.get('method')
    with (root/'requests.jsonl').open('a', encoding='utf-8') as f:
        print(json.dumps(m), file=f)
    if method == 'initialized':
        continue
    if method == 'initialize':
        send({'id':m['id'], 'result':{}})
    elif method == 'account/read':
        send({'id':m['id'],'result':{'account':None,'requiresOpenaiAuth':False}})
    elif method == 'thread/unarchive':
        assert m['params']['threadId'] == source
        unarchived = True
        send({'id':m['id'], 'result':{}})
    elif method in ('thread/resume','thread/fork'):
        assert m['params']['threadId'] == source and m['params']['excludeTurns']
        if not unarchived and scenario != 'active-native':
            send({'id':m['id'], 'error':{'message':f'session {source} is archived.'}})
        else:
            if method == 'thread/resume':
                thread = source
            elif scenario == 'owned':
                thread = '00000000-0000-4000-8000-000000000003'
            send({'id':m['id'], 'result':{'thread':{'id':thread},'runtimeWorkspaceRoots':[] if scenario=='unconfirmed-roots' else m['params']['runtimeWorkspaceRoots']}})
    elif method == 'thread/start':
        assert m['params']['sandbox'] in ('read-only', 'workspace-write')
        send({'id':m['id'], 'result':{'thread':{'id':thread},'runtimeWorkspaceRoots':[] if scenario=='unconfirmed-roots' else m['params']['runtimeWorkspaceRoots']}})
    elif method == 'review/start':
        assert m['params']['target'] == {'type':'baseBranch', 'branch':'main'}
        assert m['params']['delivery'] == 'inline'
        send({'id':m['id'], 'result':{'turn':{'id':turn}}})
        note('turn/completed', turn={'id':turn, 'status':'completed',
             'items':[{'type':'exitedReviewMode','review':'合成审查结果'}]})
    elif method == 'turn/start':
        send({'id':m['id'], 'result':{'turn':{'id':turn}}})
        note('item/started', item={'id':'item', 'type':'fileChange'})
        note('item/fileChange/patchUpdated', itemId='item', changes=[{'path':'sample', **(
            {'diff':'fixture change\\n'*30000} if scenario == 'owned' else {})}])
        if scenario == 'owned':
            send({'id':'question','method':'item/tool/requestUserInput','params':{'threadId':thread,
                'questions':[{'id':'choice','question':'继续？','header':'继续','isOther':False,'isSecret':False,
                              'options':[{'label':'继续','description':'继续执行'}]}]}})
        else:
            send({'id':'rq', 'method':'item/fileChange/requestApproval',
                  'params':{'threadId':thread,'itemId':'item','availableDecisions':['accept','decline']}})
    elif m.get('id') == 'question':
        assert m['result']['answers'] == {'choice':{'answers':['继续']}}
        note('serverRequest/resolved',requestId='question')
        send({'id':'rq', 'method':'item/fileChange/requestApproval',
              'params':{'threadId':thread,'itemId':'item','availableDecisions':['accept','decline']}})
    elif m.get('id') == 'rq':
        assert m['result']['decision'] == 'decline'
        note('serverRequest/resolved', requestId='rq')
        finish()
"""


def command(path):
    if os.name == 'nt':
        path = path.with_suffix('.cmd')
        path.write_text(f'@"{sys.executable}" -I "%~dp0peer.py" %*\r\n')
    else:
        path.write_text(f'#!/bin/sh\nexec {shlex.quote(sys.executable)} -I '
                        f'{shlex.quote(str(path.parent / "peer.py"))} "$@"\n')
        path.chmod(0o700)
    return path


class NativeCodexTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.target = self.root / 'codex_fixture'
        self.target.mkdir()
        (self.root / 'peer.py').write_text(PEER, encoding='utf-8')
        self.peer = command(self.root / 'codex')
        binary = Path(__file__).resolve().parents[1] / 'terminal-prototype/target/release' / ('workbench' + SUFFIX)
        if os.environ.get('WEVIA_TEST_NODE_BINARY'):
            binary = Path(os.environ['WEVIA_TEST_NODE_BINARY']).with_name('workbench' + SUFFIX)
        package = self.root / 'app/terminal-bin' / ARCH / ('workbench' + SUFFIX)
        package.parent.mkdir(parents=True)
        shutil.copy2(binary, package)
        self.app = self.root / 'app/codex_tasks.py'
        self.request = {'workspace':str(self.root), 'cwd':str(self.root), 'task':'fixture',
                        'project':'fixture', 'skip_git_repo_check':True, 'images':[]}

    def launch(self, device=None, *, env=None, lock=None):
        (self.target/'request.json').write_text(json.dumps(self.request), encoding='utf-8')
        (self.target/'status.json').write_text(json.dumps({'id':self.target.name,'status':'working'}), encoding='utf-8')
        with patch.object(codex_tasks, '__file__', str(self.app)), patch.object(
                codex_tasks.codex_remote, 'local_cli', return_value=str(self.peer)):
            cmd = codex_tasks.worker_command(self.target, device, managed=lock is None)
        self.assertEqual(cmd[1], 'codex-task')
        child_env = {**os.environ, 'WORKBENCH_CODEX': str(self.peer), **(env or {})}
        child_options = {}
        if lock is not None:
            child_env['WEVIA_CODEX_RUNNER_FD'] = str(lock.fileno())
            child_options['pass_fds'] = (lock.fileno(),)
        child = subprocess.Popen(cmd, env=child_env, **child_options)
        def cleanup():
            if child.poll() is None:
                (self.target/'cancel').touch()
                try:
                    child.wait(5)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
        self.addCleanup(cleanup)
        return child

    def result(self, child):
        self.assertEqual(child.wait(12), 0)
        return json.loads((self.target/'status.json').read_bytes())

    def test_owner_service_runs_native_questions_approval_resume_fork_and_review(self):
        import base64
        (self.root/'scenario').write_text('owned', encoding='utf-8')
        binary = Path(__file__).resolve().parents[1] / 'terminal-prototype/target/release' / ('workbench' + SUFFIX)
        terminal = binary.with_name('workbench-terminal' + SUFFIX)
        home = self.root / 'owner-terminal'
        env = {**os.environ, 'WORKBENCH_TERMINAL_HOME':str(home), 'WORKBENCH_CODEX':str(self.peer)}
        server = subprocess.Popen([terminal,'serve'], env=env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        def cleanup():
            for path in (home/'codex-tasks').glob('codex_*'):
                (path/'cancel').touch()
            if server.poll() is None:
                server.terminate()
                try:
                    server.wait(5)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()
        self.addCleanup(cleanup)
        deadline = time.monotonic()+10
        while not (home/'server.info').is_file() and server.poll() is None and time.monotonic()<deadline:
            time.sleep(.05)
        self.assertTrue((home/'server.info').is_file())

        def call(op, error=False, **params):
            data = base64.b64encode(json.dumps({'op':op,**params}).encode())
            result = subprocess.run([binary,'terminal-rpc'], input=data, capture_output=True, env=env, timeout=40)
            self.assertEqual(result.returncode,0,result.stderr)
            reply = json.loads(base64.b64decode(result.stdout))
            if error:
                self.assertIn('error',reply)
                return reply['error']
            self.assertIn('value',reply,reply)
            return reply['value']

        def wait(key, predicate):
            end=time.monotonic()+15
            while time.monotonic()<end:
                row=call('codex-get',id=key)
                if predicate(row):
                    return row
                if row['phase'] in ('complete','error','cancelled','unknown'):
                    errors = home/'codex-tasks'/key/'stderr.log'
                    self.fail((row, errors.read_text(encoding='utf-8', errors='replace') if errors.is_file() else ''))
                time.sleep(.05)
            self.fail(row)

        (self.root/'src').mkdir()
        args={**self.request,'request_id':'1'*24,'write':True,'cwd':'src'}
        call('codex-submit',error=True,request_id='0'*24,workspace=str(self.root))
        self.assertFalse((home/'codex-tasks'/('codex_'+'0'*24)).exists())
        first=call('codex-submit',**args)
        key=first['id']
        question=wait(key,lambda row:bool(row['pending']))['pending'][0]
        self.assertEqual(call('codex-submit',**args)['id'],key)
        call('codex-submit',error=True,**{**args,'task':'different'})
        call('codex-respond',error=True,id=key,request_id=question['id'],answers={'choice':'invalid'})
        self.assertTrue(call('codex-respond',id=key,request_id=question['id'],answers={'choice':'继续'})['accepted'])
        approval=wait(key,lambda row:bool(row['pending']) and row['pending'][0]['id']!=question['id'])['pending'][0]
        self.assertIn('approval',approval)
        self.assertTrue(approval['details']['truncated'])
        self.assertEqual(approval['details']['stream'],'events')
        self.assertTrue(call('codex-respond',id=key,request_id=approval['id'],answers={'decision':'拒绝'})['accepted'])
        completed=wait(key,lambda row:row['phase']=='complete')
        self.assertEqual(completed['result']['content'][1]['text'],'合成答复')
        # The answer receipt survives native consumption and rejects changes.
        self.assertTrue(call('codex-respond',id=key,request_id=approval['id'],answers={'decision':'拒绝'})['accepted'])
        call('codex-respond',error=True,id=key,request_id=approval['id'],answers={'decision':'允许本次'})
        result=call('codex-output',id=key,stream='result',format='base64',limit=1)
        self.assertEqual(base64.b64decode(result['data']),'合成答复'.encode()[:1])
        call('codex-output',error=True,id=key,stream='result',offset=result['size']+1)
        self.assertTrue(result['more'])
        self.assertTrue((home/'codex-tasks'/key/'events.jsonl').is_file())
        models=call('codex-models',workspace=str(self.root))
        self.assertEqual(models['models'][0]['slug'],'fixture')
        for digit,action in [('2','resume'),('3','fork')]:
            next_task=call('codex-submit',request_id=digit*24,task='继续',cwd='src',
                           session={'action':action,'task_id':key})['id']
            q=wait(next_task,lambda row:bool(row['pending']))['pending'][0]
            call('codex-respond',id=next_task,request_id=q['id'],answers={'choice':'继续'})
            thread_id=wait(next_task,lambda row:row['phase']=='complete')['codex_session_id']
            self.assertEqual(thread_id==call('codex-get',id=key)['codex_session_id'],action=='resume')
        review=call('codex-submit',request_id='4'*24,workspace=str(self.root),
                    skip_git_repo_check=True,review={'target':'base','ref':'main'})['id']
        self.assertEqual(wait(review,lambda row:row['phase']=='complete')['result']['content'][1]['text'],'合成审查结果')
        running=call('codex-submit',**{**args,'request_id':'5'*24})['id']
        wait(running,lambda row:bool(row['pending']))
        call('codex-cancel',id=running)
        wait(running,lambda row:row['phase']=='cancelled')
        listing=call('codex-list')
        self.assertEqual(listing['total'],5)
        requests=[json.loads(line) for line in (self.root/'requests.jsonl').read_text(encoding='utf-8').splitlines()]
        self.assertEqual(sum(m.get('method')=='turn/start' for m in requests),4)
        self.assertTrue(any(m.get('method')=='thread/resume' for m in requests))
        self.assertTrue(any(m.get('method')=='thread/fork' for m in requests))

        # A caller using MCP with a raw native thread ID must recover its
        # execution-local project association, even without the project page.
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
        import threading
        observed = []
        root_path = str(self.root)
        class ProjectNode(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass
            def do_POST(self):
                rpc = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                observed.append((self.path, rpc['params']['arguments']))
                data = {'project':{'id':'fixture_project'}, 'execution_device':'node_a','mcp_access_device':'node_a',
                        'working_directory':root_path, 'main_directory_id':'dir', 'directories':[]}
                payload = json.dumps({'result':{'isError':False, 'structuredContent':data}}).encode()
                self.send_response(200)
                self.send_header('Content-Length',str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
        node = ThreadingHTTPServer(('127.0.0.1',0), ProjectNode)
        self.addCleanup(node.server_close)
        threading.Thread(target=node.serve_forever,daemon=True).start()
        self.addCleanup(node.shutdown)
        binding = {'id':'fixture_project', 'execution_device':'node_a', 'main_directory':'dir','path':root_path,
                   'mcp_url':f'http://127.0.0.1:{node.server_port}/mcp'}
        source = '00000000-0000-4000-8000-000000000002'
        association = home/'codex-tasks'/'threads'/source/'project.json'
        association.parent.mkdir(parents=True, exist_ok=True)
        association.write_text(json.dumps(binding))
        extra = {'session':{'action':'resume','thread_id':source}}
        error = call('codex-submit', error=True, request_id='6'*24, task='拒绝换目录', workspace=str(self.root/'src'), **extra)
        self.assertIn('原主目录', error)
        (self.root/'scenario').write_text('project-live')
        (self.root/'mcp-argument').write_text('mcp_servers.wevia={url=' + json.dumps(binding['mcp_url']) + '}')
        projected = call('codex-submit', request_id='7'*24, task='原生续接', **extra)
        self.assertEqual(wait(projected['id'], lambda row:row['phase']=='complete')['codex_session_id'], source)
        request = json.loads((home/'codex-tasks'/projected['id']/'request.json').read_bytes())
        stored_binding = request['project_binding'].copy()
        self.assertTrue(os.path.samefile(stored_binding.pop('native_cwd'), self.root))
        self.assertEqual(stored_binding, binding)
        self.assertEqual(request['project_context']['project']['id'], 'fixture_project')
        self.assertEqual(observed, [('/mcp', {'id':'project.workspace.get','arguments':{
            'project_id':'fixture_project','execution_device':'node_a','directory_id':'dir'}})])

        # The fork's native ID must be durable and exclusively owned while
        # it is still waiting for its very first native approval.
        fork = call('codex-submit', request_id='8'*24, task='分叉', write=True,
                    session={'action':'fork','task_id':projected['id']})
        active = wait(fork['id'], lambda row:bool(row['pending']))
        fork_thread = active['codex_session_id']
        self.assertNotEqual(fork_thread, source)
        concurrent = call('codex-submit', request_id='9'*24, task='不可并行续接',
                          session={'action':'resume','thread_id':fork_thread})
        stopped = wait(concurrent['id'], lambda row:row['phase']=='error')
        self.assertIn('已有派单', stopped['error'])
        durable = json.loads((home/'codex-tasks'/fork['id']/'status.json').read_bytes())
        subprocess.run([terminal,'process-stop',durable['worker_key']], env=env, capture_output=True,
                       check=True, timeout=10)
        interrupted = wait(fork['id'], lambda row:row['phase']=='error')
        self.assertEqual(interrupted['codex_session_id'], fork_thread)
        self.assertEqual(interrupted['status'], 'failed')

    def test_missing_reviewer_confirmation_stops_before_turn(self):
        self.request.update(write=True, approvals_reviewer='auto_review')
        status = self.result(self.launch())
        self.assertIn('未确认',status['error'])
        calls=[json.loads(line) for line in (self.root/'requests.jsonl').read_text(encoding='utf-8').splitlines()]
        self.assertFalse(any(row.get('method')=='turn/start' for row in calls))

    def test_local_approval_and_persisted_completion(self):
        self.request['write'] = True
        child = self.launch()
        deadline = time.monotonic()+10
        marker = self.target/'questions.json'
        while not marker.is_file() and child.poll() is None and time.monotonic()<deadline:
            time.sleep(.02)
        question, = json.loads(marker.read_bytes())
        self.assertEqual(question['details']['item']['changes'], [{'path':'sample'}])
        self.assertTrue(codex_tasks.codex_questions.answer(self.target, question['id'], {'decision':'拒绝'}))
        status = self.result(child)
        self.assertEqual(status['status'], 'completed', status.get('error'))
        result = status['result']
        self.assertEqual(result['content'][1]['text'], '合成答复')
        self.assertEqual(json.loads(result['content'][0]['text'])['usage'], {'input_tokens':12})
        self.assertEqual((self.root/'archived').read_text().splitlines(), [status['codex_session_id']])
        self.assertFalse(marker.exists())

    def test_interrupted_provider_keeps_partial_output_and_archives_thread(self):
        (self.root/'scenario').write_text('interrupt')
        status = self.result(self.launch())
        self.assertEqual(status['status'], 'cancelled')
        self.assertEqual((self.target/'result.txt').read_text(encoding='utf-8'), '合成答复')
        self.assertTrue((self.root/'archived').is_file())

    def test_resume_and_fork_restore_archive_and_review_fallback_output(self):
        source = '00000000-0000-4000-8000-000000000002'
        for action in ('resume', 'fork'):
            with self.subTest(action=action):
                self.request.update(session={'action':action}, source_thread=source,
                                    review={'target':'base','ref':'main'})
                status = self.result(self.launch())
                self.assertEqual(status['status'], 'completed', status.get('error'))
                self.assertEqual(status['result']['content'][1]['text'], '合成审查结果')
                thread = status['codex_session_id']
                self.assertEqual(thread == source, action == 'resume')
                self.assertCountEqual((self.root/'archived').read_text().splitlines(), {source, thread})
                (self.root/'archived').unlink()

    def test_project_start_and_resume_use_native_local_roots_and_fresh_context(self):
        (self.root/'scenario').write_text('project', encoding='utf-8')
        extra = self.root / 'second folder'
        extra.mkdir()
        directories = [{'id': 'main', 'device_id': 'a', 'path': str(self.root), 'access': 'local', 'native_available': True},
                       {'id': 'second', 'device_id': 'a', 'path': str(extra), 'access': 'local', 'native_available': True},
                       {'id': 'away', 'device_id': 'b', 'path': '/elsewhere', 'access': 'weviar_mcp'},
                       {'id': 'missing', 'device_id': 'a', 'path': str(self.root/'gone'), 'access': 'local', 'native_available': False}]
        directories.append({**directories[0], 'id':'main_alias', 'path':str(extra/'..')})
        if os.name != 'nt':
            link = self.root / 'linked folder'
            link.symlink_to(extra, target_is_directory=True)
            directories.append({**directories[1], 'id':'second_alias', 'path':str(link)})
        context = {'project': {'id': 'project_fixture', 'name': '首次'}, 'execution_device': 'a',
                   'working_directory': str(self.root), 'directories': directories}
        self.request.update(project_context=context, project_mcp_url='http://127.0.0.1:18769/mcp')
        fragments=[]
        for i, action in enumerate(('start', 'resume', 'resume')):
            if i:
                directories.reverse()
                context['mcp_access_device'] = 'access_device'
                for d in directories:
                    d['storage_location']={'connection':str(i)}
                if i==2:
                    context['project']['name'] = '已更新'
                self.request.update(session={'action': 'resume'}, source_thread='00000000-0000-4000-8000-000000000002')
            status = self.result(self.launch())
            self.assertEqual(status['status'], 'completed', status)
            requests = [json.loads(line) for line in (self.root/'requests.jsonl').read_text(encoding='utf-8').splitlines()]
            thread = next(r for r in reversed(requests) if r.get('method') == 'thread/' + action)
            main_root, extra_root = thread['params']['runtimeWorkspaceRoots']
            self.assertEqual(main_root, thread['params']['cwd'])
            self.assertTrue(os.path.samefile(main_root, self.root))
            self.assertTrue(os.path.samefile(extra_root, extra))
            turn = next(r for r in reversed(requests) if r.get('method') == 'turn/start')
            prompt, = turn['params']['input']
            metadata = turn['params']['additionalContext']['weviar.project']
            fragments.append(metadata)
            data = json.loads(metadata['value'].split('\n',1)[1])
            self.assertEqual(data['project'],context['project'])
            self.assertEqual({d['id'] for d in data['directories']},{d['id'] for d in directories})
            self.assertNotIn('native_available',metadata['value'])
            self.assertEqual(prompt['text'], self.request['task'])
        self.assertEqual(fragments[0],fragments[1])
        self.assertNotEqual(fragments[1],fragments[2])

        (self.root/'scenario').write_text('unconfirmed-roots')
        previous = len(requests)
        self.assertIn('未确认', self.result(self.launch())['error'])
        after = [json.loads(line) for line in (self.root/'requests.jsonl').read_text(encoding='utf-8').splitlines()]
        self.assertFalse(any(row.get('method') == 'turn/start' for row in after[previous:]))

    @unittest.skipIf(os.name == 'nt', 'directory symlink fixture requires Unix')
    def test_project_rejects_retargeted_main_directory_before_starting_model(self):
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
        import threading

        original = self.root / 'original'
        redirected = self.root / 'redirected'
        original.mkdir()
        redirected.mkdir()
        main = self.root / 'main'
        main.symlink_to(original, target_is_directory=True)
        binding = {'id':'fixture_project', 'execution_device':'node_a', 'main_directory':'main',
                   'path':str(main), 'native_cwd':str(main.resolve())}
        context = {'project':{'id':binding['id']}, 'execution_device':'node_a', 'mcp_access_device':'node_a',
                   'working_directory':str(main), 'main_directory_id':'main', 'directories':[
                       {'id':'main', 'path':str(main), 'access':'local', 'native_available':True}]}
        class ProjectNode(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass
            def do_POST(self):
                self.rfile.read(int(self.headers['Content-Length']))
                payload = json.dumps({'result':{'isError':False, 'structuredContent':context}}).encode()
                self.send_response(200)
                self.send_header('Content-Length', str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
        node = ThreadingHTTPServer(('127.0.0.1', 0), ProjectNode)
        self.addCleanup(node.server_close)
        threading.Thread(target=node.serve_forever, daemon=True).start()
        self.addCleanup(node.shutdown)
        binding['mcp_url'] = f'http://127.0.0.1:{node.server_port}/mcp'
        self.request.update(workspace=str(original), cwd=str(original),
                            project_binding=binding, project_mcp_url=binding['mcp_url'])
        (self.root/'scenario').write_text('project-live', encoding='utf-8')
        (self.root/'mcp-argument').write_text('mcp_servers.wevia={url=' + json.dumps(binding['mcp_url']) + '}', encoding='utf-8')
        # The registration text remains unchanged after dispatch, while its
        # filesystem target no longer matches the accepted request's cwd.
        main.unlink()
        main.symlink_to(redirected, target_is_directory=True)
        status = self.result(self.launch())
        self.assertEqual(status['status'], 'failed', status)
        self.assertIn('主目录的实际路径已变化', status['error'])
        self.assertFalse((self.root/'requests.jsonl').exists(), 'must reject before initializing the model')

    def test_explicit_resume_keeps_an_active_external_thread_unarchived(self):
        source = '00000000-0000-4000-8000-000000000002'
        (self.root/'scenario').write_text('active-native', encoding='utf-8')
        self.request.update(session={'action':'resume','thread_id':source}, source_thread=source)
        status = self.result(self.launch())
        self.assertEqual(status['status'], 'completed', status.get('error'))
        self.assertEqual(status['codex_session_id'], source)
        self.assertFalse((self.root/'archived').exists())

    @unittest.skipUnless(sys.platform.startswith('linux'), 'Linux WSL compatibility')
    def test_windows_cli_uses_translated_paths_but_preserves_local_task_directory(self):
        self.peer.rename(self.root/'codex.exe')
        converter = self.root/'wslpath'
        converter.write_text('#!/bin/sh\nprintf "windows:%s\\n" "$2"\n')
        converter.chmod(0o700)
        img = self.root/'fixture.png'
        img.touch()
        self.request.update(images=[str(img)], ephemeral=True, model='fixture-model',
                            output_schema={'type':'object'}, reasoning_effort='low')
        status = self.result(self.launch(env={'WORKBENCH_CODEX':'', 'HOME':str(self.root),
                                             'NVM_DIR':str(self.root), 'PATH':str(self.root)}))
        self.assertEqual(status['status'], 'completed', status.get('error'))
        self.assertNotIn('codex_session_id', status)
        self.assertFalse((self.root/'archived').exists())
        self.assertEqual(json.loads(status['result']['content'][0]['text'])['cwd'],str(self.root))
        rows = [json.loads(v) for v in (self.root/'requests.jsonl').read_text().splitlines()]
        settings, = [v['params'] for v in rows if v.get('method') == 'thread/start']
        self.assertEqual(settings['cwd'], 'windows:' + str(self.root))
        self.assertEqual(settings['runtimeWorkspaceRoots'], [settings['cwd']])
        turn, = [v['params'] for v in rows if v.get('method') == 'turn/start']
        self.assertEqual(turn['input'][1], {'type':'localImage','path':'windows:' + str(img)})
        self.assertEqual(turn['outputSchema'], {'type':'object'})
        self.assertEqual(turn['effort'], 'low')

    @unittest.skipUnless(sys.platform.startswith('linux'), 'Linux WSL compatibility')
    def test_paired_windows_provider_accepts_cwd_from_previous_handshake(self):
        from tests.test_codex_worktrees import frame, read_field
        from io import BytesIO
        self.peer.rename(self.root/'codex.exe')
        converter = self.root/'wslpath'
        converter.write_text("#!/bin/sh\ncase \"$1\" in\n"
                             "  -w) printf 'C:%s\\n' \"$2\";;\n"
                             "  -u) printf '%s\\n' \"${2#C:}\";;\nesac\n")
        converter.chmod(0o700)
        cwd = self.root/'project'
        cwd.mkdir()
        img = cwd/'input.png'
        img.touch()
        binary = self.app.parent / 'terminal-bin' / ARCH / ('workbench' + SUFFIX)
        env = {**os.environ,'WORKBENCH_CODEX':str(self.root/'codex.exe'),'PATH':str(self.root)}
        for requested in ('project', 'C:' + str(cwd)):
            inputs = ['workbench-codex-1', str(self.root), '', requested, '', '1', '1', str(img)]
            reply = subprocess.run([binary, 'codex-provider','serve'], input=b''.join(map(frame,inputs)),
                                   capture_output=True, timeout=8, env=env)
            self.assertEqual(reply.returncode, 0, reply.stderr)
            header = BytesIO(reply.stdout)
            self.assertEqual([read_field(header) for _ in range(4)],
                             ['workbench-codex-1', str(self.root), 'C:' + str(cwd), 'C:' + str(img)])

    @unittest.skipUnless(os.name == 'nt', 'Windows executable lookup')
    def test_windows_npm_shim_prefers_launchable_wrapper(self):
        (self.root/'codex').write_text('#!/bin/sh\n')
        (self.root/'peer.py').write_text('print("fixture-version")\n')
        binary = self.app.parent / 'terminal-bin' / ARCH / ('workbench' + SUFFIX)
        for setting in ('codex', str(self.root/'codex')):
            probe = subprocess.run([binary, 'codex-provider', 'cli-info'], capture_output=True, check=True,
                                   timeout=8, env={**os.environ,'WORKBENCH_CODEX':setting,'PATH':str(self.root)})
            cli, version = probe.stdout.split(b'\0',1)
            self.assertEqual(Path(os.fsdecode(cli)), self.peer)
            self.assertEqual(version.strip(), b'fixture-version')

    @unittest.skipUnless(sys.platform.startswith('linux'), 'Linux descriptor inspection')
    def test_inherited_runner_lock_only_belongs_to_the_worker(self):
        script = self.root/'peer.py'
        script.write_text("import os\nfrom pathlib import Path\n"
                          "fds = Path('/proc/self/fd').iterdir()\n"
                          "assert not any(str(p.resolve()).endswith('runner.lock') for p in fds)\n"
                          + PEER, encoding='utf-8')
        with codex_tasks.wb.job_lock(self.target) as lock:
            child = self.launch(lock=lock)
        status = self.result(child)
        self.assertEqual(status['status'], 'completed', status.get('error'))

    def test_paired_handshake_failure_reports_remote_reason(self):
        peer = {'id':'a'*64,'account':'fixture','name':'fixture'}
        self.request.update(execution_device=peer, workspace='/workspace', cwd='.')
        (self.root/'scenario').write_text('bad-worktree')
        status = self.result(self.launch(peer))
        self.assertEqual(status['status'], 'failed')
        self.assertIn('Target Git HEAD does not match', status['error'])

    def test_readonly_paired_task_uses_relay_and_returned_workspace(self):
        peer = {'id':'a'*64,'account':'fixture','name':'fixture'}
        self.request.update(execution_device=peer, workspace='/workspace', cwd='.')
        status = self.result(self.launch(peer))
        self.assertEqual(status['status'], 'completed', status.get('error'))
        self.assertEqual(status['worktree'], '/workspace')
        self.assertEqual(status['cwd'], '/workspace')
        self.assertFalse((self.target/'questions.json').exists())

    def test_disconnecting_from_a_quiet_execution_provider_ends_its_process_tree(self):
        import socket
        from tests.test_codex_worktrees import frame, read_field
        (self.root/'listener.py').write_text(
            'import socket,time\nfrom pathlib import Path\n'
            'server=socket.socket()\nserver.bind(("127.0.0.1",0))\nserver.listen()\n'
            'Path(__file__).with_name("started").write_text(str(server.getsockname()[1]))\ntime.sleep(10)\n')
        (self.root/'peer.py').write_text(
            'from pathlib import Path\nimport subprocess,sys,time\n'
            'subprocess.Popen([sys.executable,"-I",str(Path(__file__).with_name("listener.py"))])\ntime.sleep(10)\n')
        binary = self.app.parent / 'terminal-bin' / ARCH / ('workbench' + SUFFIX)
        child = subprocess.Popen([str(binary),'codex-provider','serve'],
                                 env={**os.environ,'WORKBENCH_CODEX':str(self.peer)},stdin=subprocess.PIPE,stdout=subprocess.PIPE,
                                 stderr=subprocess.DEVNULL)
        try:
            for field in ['workbench-codex-1',str(self.root),'','.','','1','0']:
                child.stdin.write(frame(field))
            child.stdin.flush()
            self.assertEqual(read_field(child.stdout),'workbench-codex-1')
            self.assertTrue(self.root.samefile(read_field(child.stdout)))
            self.assertTrue(self.root.samefile(read_field(child.stdout)))
            until=time.monotonic()+5
            while not (self.root/'started').exists() and child.poll() is None and time.monotonic()<until:
                time.sleep(.02)
            self.assertTrue((self.root/'started').exists())
            child.stdin.close()
            self.assertNotEqual(child.wait(timeout=4),0)
            port = int((self.root/'started').read_text())
            with socket.socket() as probe:
                probe.settimeout(1)
                self.assertNotEqual(probe.connect_ex(('127.0.0.1',port)), 0)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
            child.stdin.close()
            child.stdout.close()

    def test_precancelled_task_does_not_launch_the_provider(self):
        (self.target/'cancel').touch()
        self.assertEqual(self.result(self.launch())['status'], 'cancelled')
        self.assertFalse((self.target/'events.jsonl').exists())

class NativeManagementJobTest(unittest.TestCase):
    @unittest.skipUnless(os.name == 'posix', 'nvm service environment')
    def test_codex_install_reports_version_with_provider_nvm_environment(self):
        worker = Path(__file__).resolve().parents[1] / 'terminal-prototype/target/release/workbench'
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            provider = root/'.local/share/claude-workbench/bin/workbench'
            provider.parent.mkdir(parents=True)
            shutil.copy2(worker, provider)
            tools = root/'tools'
            tools.mkdir()
            nvm = root/'.nvm'
            nvm_bin = nvm/'bin'
            nvm_bin.mkdir(parents=True)
            (nvm/'nvm.sh').write_text('nvm() { printf "%s\\n" "$NVM_DIR/bin/node"; }\n')
            (tools/'bash').symlink_to(shutil.which('bash'))
            node = nvm_bin/'node'
            node.write_text('#!/bin/sh\nprintf "nvm-fixture-version\\n"\n')
            node.chmod(0o700)
            npm = tools/'npm'
            npm.write_text('#!/bin/sh\nprintf "#!/usr/bin/env node\\n" > "$NVM_DIR/bin/codex"\n'
                           '/bin/chmod 700 "$NVM_DIR/bin/codex"\n')
            npm.chmod(0o700)
            job = root/'management-jobs/codex'
            job.mkdir(parents=True)
            record = {'id':'fixture-job','phase':'queued','action':'install'}
            (job/'status.json').write_text(json.dumps(record))
            env = {**os.environ, 'WORKBENCH_CODEX':'','HOME':str(root),'NVM_DIR':str(nvm),'PATH':str(tools)}
            subprocess.run([worker,'manage-job',root,root,'codex',record['id'],'install'],
                           env=env, timeout=10, check=True)
            value = json.loads((job/'status.json').read_bytes())
            self.assertEqual(value.get('phase'), 'complete', value.get('message'))
            self.assertEqual(value['version'], 'nvm-fixture-version')

    def test_detached_agent_update_uses_the_selected_cli_and_records_its_version(self):
        worker = Path(__file__).resolve().parents[1] / 'terminal-prototype/target/release' / ('workbench' + SUFFIX)
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            job = root / 'management-jobs/claude-code'
            job.mkdir(parents=True)
            arguments = root / 'calls'
            (root / 'peer.py').write_text(
                'import sys\nfrom pathlib import Path\n'
                'with Path(__file__).with_name("calls").open("a") as out: print(sys.argv[1:], file=out)\n'
                'print("fixture-version")\n', encoding='utf-8')
            cli = command(root / 'fixture-cli')
            record = {'id':'synthetic-job','phase':'queued','action':'update'}
            (job/'status.json').write_text(json.dumps(record), encoding='utf-8')
            cmd = [str(worker),'manage-job',str(root),str(root),'claude-code',record['id'],'update']
            env = {**os.environ, 'WEVIA_CLAUDE_CLI':str(cli)}
            subprocess.run(cmd, env=env, timeout=10, check=True)
            value = json.loads((job/'status.json').read_bytes())
            self.assertEqual(value.get('phase'), 'complete', value.get('message'))
            self.assertEqual(value['version'], 'fixture-version')
            subprocess.run(cmd, env=env, timeout=10, check=True)
            self.assertEqual(arguments.read_text().splitlines(), ["['update']", "['--version']"])


class NativeJournalTest(unittest.TestCase):
    def test_partial_row_is_indexed_once_only_after_the_newline_arrives(self):
        import activity
        import wevia_native_system as native
        import wevia_native_journal as journal
        path = Path(__file__).resolve().parents[1] / 'terminal-prototype/target/release' / native.LIBRARY_NAME
        lib = native.bind(path)
        with tempfile.TemporaryFile() as log, patch.object(native, 'library', return_value=lib):
            prefix = b'{"type":"stream_event","session_id":"fixture"}\n'
            first = b'{"type":"tool_progress","tool_use_id":"one"}\n'
            log.write(prefix + first + b'{"type":"user"')
            log.flush()
            end = log.tell()
            batch = list(journal.activity_events(log, 0, end))
            records, offset = batch[-1]
            self.assertEqual(records, [[len(prefix),'fixture',{'type':'tool_progress','tool_use_id':'one'}]])
            self.assertEqual(offset, len(prefix)+len(first))
            log.seek(end)
            log.write(b'}\n')
            log.flush()
            data, new_offset = list(journal.activity_events(log, offset, log.tell()))[-1]
            self.assertEqual(data, [[offset,None,{'type':'user'}]])
            with patch.object(native, 'library', return_value=None):
                self.assertIsNone(journal.activity_events(log, 0, new_offset))
            self.assertEqual(list(activity.source_events(log, offset, new_offset))[0][1], new_offset)


class NativeTaskStateTest(unittest.TestCase):
    def setUp(self):
        import bridge
        import wevia_native_system as native

        root = Path(__file__).resolve().parents[1]
        lib = native.bind(root / 'terminal-prototype/target/release' / native.LIBRARY_NAME)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.folder = Path(tmp.name)
        self.id = 'codex_' + '2' * 24
        self.target = self.folder / 'codex-tasks' / self.id
        self.target.mkdir(parents=True)
        self.state = {'session_id': 'fixture-session'}
        for patched in (patch.object(native, 'library', return_value=lib),
                        patch.object(codex_tasks.wb, 'runtime_folder', return_value=self.folder),
                        patch.object(codex_tasks.wb, 'state', return_value=self.state),
                        patch.object(codex_tasks.wb.live, 'notify')):
            patched.start()
            self.addCleanup(patched.stop)
        self.record = {'id': self.id, 'status': 'working', 'name': '合成任务',
                       'caller_session_id': self.state['session_id'], 'created_at': 'fixture'}
        bridge.save(self.target / 'status.json', self.record)

    def test_locked_worker_handoff_receipt_retry_and_session_bound_cancel(self):
        import bridge
        qid = 'a' * 32
        private = {'id': 'b' * 32, 'questions': [{'id': 'secret', 'isSecret': True}], 'blocking': True}
        item = {'id': qid, 'questions': [{'id': 'scope', 'question': '范围'}], 'blocking': True}
        bridge.save(self.target / 'questions.json', [private, item])
        route = 'fixture'
        with codex_tasks.wb.job_lock(self.target):
            result = codex_tasks.ticket_status(route, self.id)
            question = json.loads(result['result']['content'][0]['text'])
            self.assertEqual(question['request_id'], qid)
            self.assertEqual(codex_tasks.status(route, self.id)['status'], 'working')
            self.assertEqual(len(codex_tasks.questions_for(route)), 2)
            answer = {'task_id': self.id, 'request_id': qid, 'answers': {'scope': '网站😀/\x7f'}}
            stage = codex_tasks.answer_tool(route, answer)
            receipt = json.loads((self.target / f'issued-{qid}.json').read_bytes())
            self.assertEqual(receipt['answer_key'], codex_tasks.codex_questions.answer_key(answer['answers']))
            self.assertEqual(stage['taskId'], self.id + '_' + qid)
            self.assertEqual(codex_tasks.answer_tool(route, answer)['taskId'], stage['taskId'])
            with self.assertRaises(ValueError):
                codex_tasks.answer_tool(route, {**answer, 'answers': {'scope': '其他'}})
            self.assertIn('协作台', codex_tasks.ticket_status(route, stage['taskId'])['statusMessage'])
            self.assertEqual(codex_tasks.ticket_status(route, self.id)['result'], result['result'])
            with self.assertRaises(ValueError):
                codex_tasks.answer_tool(route, {**answer, 'request_id': private['id']})
            self.state['session_id'] = 'another-session'
            for operation in (codex_tasks.status, codex_tasks.cancel, codex_tasks.ticket_path):
                with self.assertRaisesRegex(ValueError, '当前会话'):
                    operation(route, self.id)
            self.assertEqual(codex_tasks.questions_for(route), [])
            self.assertFalse((self.target / 'cancel').exists())
            self.state['session_id'] = self.record['caller_session_id']
            codex_tasks.cancel(route, stage['taskId'])
            self.assertTrue((self.target / 'cancel').exists())
            codex_tasks.answer(route, self.id, private['id'], None)
            self.assertEqual(codex_tasks.questions_for(route), [])

    def test_dashboard_retry_finishes_an_issued_receipt_without_an_answer_file(self):
        import bridge
        qid = 'c' * 32
        answer = {'scope':'原回答'}
        bridge.save(self.target / 'questions.json', [{'id':qid, 'questions':[{'id':'scope','question':'范围'}]}])
        bridge.save(self.target / f'issued-{qid}.json',
                    {'id':qid, 'answer_key':codex_tasks.codex_questions.answer_key(answer)})
        with codex_tasks.wb.job_lock(self.target):
            with self.assertRaises(ValueError):
                codex_tasks.answer('fixture', self.id, qid, {'scope':'其他回答'})
            destination = self.target / f'answer-{qid}.json'
            self.assertFalse(destination.exists())
            codex_tasks.answer('fixture', self.id, qid, answer)
            self.assertEqual(json.loads(destination.read_bytes()), {'answers':{'scope':{'answers':['原回答']}}})
            with self.assertRaises(ValueError):
                codex_tasks.answer('fixture', self.id, qid, answer)

    def test_manager_status_errors_leave_working_record_available_for_retry(self):
        import bridge
        import wevia_process

        bridge.save(self.target / 'status.json', {**self.record, 'manager': 'wevia'})
        with patch.object(wevia_process, 'call', side_effect=[RuntimeError('fixture unavailable'),
                                                             {'running': True}, {'running': False}]) as service:
            with self.assertRaisesRegex(RuntimeError, 'fixture unavailable'):
                codex_tasks.status('fixture', self.id)
            self.assertEqual(codex_tasks.status('fixture', self.id)['status'], 'working')
            self.assertEqual(codex_tasks.status('fixture', self.id)['status'], 'failed')
            self.assertEqual(codex_tasks.status('fixture', self.id)['status'], 'failed')
            self.assertEqual(service.call_count, 3)

    def test_cached_model_catalog_keeps_only_list_fields_on_both_routes(self):
        hidden = 'synthetic-instructions-' * 5000
        data = {'models': [{'slug': 'first', 'visibility': 'list', 'default_reasoning_level': None,
                            'input_modalities': ['text'], 'base_instructions': hidden},
                           {'slug': 'internal', 'visibility': 'hide', 'base_instructions': hidden}]}
        source = json.dumps(data).encode()
        cli = 'fixture-catalog'
        answered = subprocess.CompletedProcess([cli], 0, stdout=source, stderr=b'')
        expected = [{'slug': 'first', 'input_modalities': ['text'], 'default_reasoning_level': None}]
        local = codex_tasks.read_local_models
        remote = codex_tasks.codex_remote.read_models
        for fetch in (local, remote):
            fetch.cache_clear()
            self.addCleanup(fetch.cache_clear)
        with patch.object(subprocess, 'run', return_value=answered) as run:
            first = local(cli, self.folder, (), (), 1)
            self.assertEqual(local(cli, self.folder, (), (), 1), first)
            self.assertEqual(run.call_count, 1)
            self.assertEqual(json.loads(first[1]), expected)
            self.assertLess(len(first[1]), 100)
            answered.stdout = b'cli_catalog\n' + source
            self.assertEqual(remote((cli,), 1), first)
            self.assertEqual(remote((cli,), 1), first)
            self.assertEqual(run.call_count, 2)

    def test_managed_service_uses_bound_directory_and_never_replays_uncertain_start(self):
        import hashlib
        import socket
        import threading
        import wevia_process

        env = {'WEVIA_CLAUDE_STATE': str(self.folder), 'WEVIA_SESSION_PROGRAM': 'unused-fixture-client'}
        home = self.folder / 'managed-sessions'
        home.mkdir(mode=0o700)
        key = hashlib.sha256(os.fsencode(self.target.resolve())).hexdigest()[:16]
        listen = socket.socket()
        self.addCleanup(listen.close)
        listen.bind(('127.0.0.1', 0))
        listen.listen(3)
        listen.settimeout(3)
        port = listen.getsockname()[1]
        (home / 'server.info').write_text(f'{port} fixture\n', encoding='utf-8')
        seen = []
        errors = []

        def responder():
            try:
                for op in ('ping', 'process-status', 'process-start'):
                    conn, _ = listen.accept()
                    with conn, conn.makefile('rb') as stream:
                        def frame():
                            return stream.read(int.from_bytes(stream.read(4), 'big'))
                        seen.append(frame())
                        if op == 'process-start':
                            seen.append(frame())
                            return  # Request accepted, response lost.
                        body = b'+1' if op == 'ping' else b'+{"running":true}'
                        conn.sendall(len(body).to_bytes(4, 'big') + body)
            except OSError as exc:
                errors.append(exc)

        peer = threading.Thread(target=responder)
        peer.start()
        self.addCleanup(peer.join, 4)
        with patch.dict(os.environ, env), patch.object(subprocess, 'run', side_effect=AssertionError('unexpected CLI')):
            wevia_process.ensure()
            self.assertEqual(wevia_process.call('process-status', self.target), {'running': True})
            with self.assertRaises(RuntimeError):
                wevia_process.call('process-start', self.target, b'fixture\0argv')
        peer.join(4)
        self.assertFalse(peer.is_alive())
        self.assertFalse(errors)
        self.assertEqual(seen, [b'fixture ping  1', f'fixture process-status {key} 1'.encode(),
                                f'fixture process-start {key} 1'.encode(), b'fixture\0argv'])
