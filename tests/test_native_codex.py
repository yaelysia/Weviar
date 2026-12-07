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
def send(v):
    print(json.dumps(v), flush=True)
def note(method, **params):
    send({'method': method, 'params': {'threadId': thread, 'turnId': turn, **params}})
def finish():
    note('item/completed', item={'type':'agentMessage','text':'合成答复'})
    note('thread/tokenUsage/updated', tokenUsage={'total':{'inputTokens':12},'last':{'inputTokens':2}})
    note('turn/completed', turn={'id':turn, 'status':'completed'})
if sys.argv[1:2] == ['archive']:
    (root/'archived').write_text(sys.argv[2])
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
    assert fields == ['workbench-codex-1', '/workspace', '', '.', '', '1', '0']
    for s in ('workbench-codex-1', '/workspace', '/workspace'):
        sys.stdout.buffer.write(str(len(s)).encode()+b'\n'+s.encode())
    sys.stdout.buffer.flush()
else:
    assert sys.argv[1:] == ['app-server', '--stdio', '--enable', 'default_mode_request_user_input']
for line in sys.stdin:
    m = json.loads(line)
    method = m.get('method')
    if method == 'initialized':
        continue
    if method == 'initialize':
        send({'id':m['id'], 'result':{}})
    elif method == 'thread/start':
        assert m['params']['sandbox'] in ('read-only', 'workspace-write')
        send({'id':m['id'], 'result':{'thread':{'id':thread}}})
    elif method == 'turn/start':
        send({'id':m['id'], 'result':{'turn':{'id':turn}}})
        note('item/started', item={'id':'item', 'type':'fileChange'})
        note('item/fileChange/patchUpdated', itemId='item', changes=[{'path':'sample'}])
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
        package = self.root / 'app/terminal-bin' / ARCH / ('workbench' + SUFFIX)
        package.parent.mkdir(parents=True)
        shutil.copy2(binary, package)
        self.app = self.root / 'app/codex_tasks.py'
        self.request = {'workspace':str(self.root), 'cwd':str(self.root), 'task':'fixture',
                        'project':'fixture', 'skip_git_repo_check':True, 'images':[]}

    def launch(self, device=None):
        (self.target/'request.json').write_text(json.dumps(self.request), encoding='utf-8')
        (self.target/'status.json').write_text(json.dumps({'id':self.target.name,'status':'working'}), encoding='utf-8')
        with patch.object(codex_tasks, '__file__', str(self.app)), patch.object(
                codex_tasks.codex_remote, 'local_cli', return_value=str(self.peer)):
            cmd = codex_tasks.worker_command(self.target, device, managed=True)
        self.assertEqual(cmd[1], 'codex-task')
        child = subprocess.Popen(cmd, env={**os.environ, 'WORKBENCH_CODEX':str(self.peer)})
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
        self.assertEqual((self.root/'archived').read_text(), status['codex_session_id'])
        self.assertFalse(marker.exists())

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
        from codex_remote import frame, read_field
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
