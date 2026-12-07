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
