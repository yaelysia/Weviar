"""Verify native Codex delegation without using a model."""
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch
import uuid

import bridge
import codex_app_server
import codex_remote
import codex_questions
import codex_tasks


class DelegationTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.target = Path(self.temp.name)
        bridge.save(self.target / 'status.json', {'status': 'working'})

    def client(self, writable=True):
        # A process can keep running even after its output has reached EOF.
        child = Mock(stdin=io.StringIO(), stdout=io.StringIO(''))
        client = codex_app_server.Client(child, self.target, io.StringIO(), writable=writable)
        client.thread_id = str(uuid.uuid4())
        self.addCleanup(client.close)
        return client

    def test_worker_observes_eof_even_while_process_is_alive(self):
        client = self.client()
        client.reader.join(1)
        with self.assertRaisesRegex(RuntimeError, '提前关闭输出'):
            client.pump()

    def test_silent_turn_probes_peer_and_recovers_missed_native_completion(self):
        client = self.client()
        turn = {'id': 't', 'status': 'completed', 'items': []}
        with patch.object(client, 'pump', return_value=None), \
                patch.object(codex_app_server.time, 'monotonic', side_effect=[0, 91]), \
                patch.object(client, 'call', side_effect=[{'thread': {'status': {'type': 'idle'}}},
                                                          {'thread': {'turns': [turn]}}]) as call:
            self.assertEqual(client.wait_turn('t'), turn)
            self.assertEqual([op.args[1]['includeTurns'] for op in call.call_args_list], [False, True])
        with patch.object(client, 'pump', return_value=None), \
                patch.object(codex_app_server.time, 'monotonic', side_effect=[0, 91]), \
                patch.object(client, 'call', side_effect=TimeoutError('thread/read')):
            with self.assertRaisesRegex(TimeoutError, 'thread/read'):
                client.wait_turn('t')

    def test_native_approval_roundtrips_via_dashboard(self):
        client = self.client()
        params = {'threadId': client.thread_id, 'itemId': 'file', 'reason': 'fixture'}
        item = {'id': 'file', 'type': 'fileChange', 'changes': [{'path': 'readme', 'diff': '+example'}]}
        client.observe('item/started', {'item': item})
        client.input_request(11, 'item/fileChange/requestApproval', params)
        question, = codex_questions.pending(self.target)
        self.assertEqual(question['details']['item'], item)
        self.assertTrue(codex_questions.dashboard_only(question))
        with self.assertRaises(ValueError):
            codex_questions.answer(self.target, question['id'], {'decision': '允许本次'}, mcp=True)
        self.assertTrue(codex_questions.answer(self.target, question['id'], {'decision': '允许本次'}))
        result = json.loads(codex_questions.response_path(self.target, question['id']).read_bytes())
        client.resolve(question, result)
        self.assertEqual(json.loads(client.child.stdin.getvalue()), {'id': 11, 'result': {'decision': 'accept'}})

        permissions = {'fileSystem': None, 'network': {'enabled': True}}
        client.input_request(12, 'item/permissions/requestApproval', {**params, 'permissions': permissions})
        question, = codex_questions.pending(self.target)
        self.assertTrue(codex_questions.answer(self.target, question['id'], None))
        result = json.loads(codex_questions.response_path(self.target, question['id']).read_bytes())
        self.assertEqual(result, {'permissions': {}, 'scope': 'turn'})

    def test_readonly_delegation_and_foreign_thread_keep_native_denial(self):
        for writable, thread in ((False, None), (True, 'other')):
            with self.subTest(writable=writable):
                client = self.client(writable=writable)
                client.input_request(5, 'item/commandExecution/requestApproval',
                                     {'threadId': thread or client.thread_id, 'command': 'git status'})
                self.assertFalse(client.questions)
                self.assertEqual(json.loads(client.child.stdin.getvalue())['result'], {'decision': 'decline'})

    def test_failed_native_write_retains_question_and_answer(self):
        client = self.client()
        client.input_request(15, 'item/tool/requestUserInput', {'threadId': client.thread_id,
                             'questions': [{'id': 'what', 'question': 'choose'}]})
        item, = client.questions.values()
        codex_questions.answer(self.target, item['id'], {'what': 'yes'})
        response = codex_questions.response_path(self.target, item['id'])
        with patch.object(client, 'send', side_effect=BrokenPipeError):
            with self.assertRaises(BrokenPipeError):
                client.resolve(item, json.loads(response.read_bytes()))
        client.close()
        self.assertTrue(response.is_file())
        self.assertEqual(json.loads((self.target / 'questions.json').read_bytes())[0]['id'], item['id'])

    def test_resume_usage_excludes_the_source_thread(self):
        client = self.client()
        for total, last in ((108, 8), (113, 5)):
            client.observe('thread/tokenUsage/updated', {'tokenUsage': {
                'total': {'inputTokens': total}, 'last': {'inputTokens': last}}})
        self.assertEqual(client.usage, {'inputTokens': 13})
        self.assertEqual(client.thread_usage, {'inputTokens': 113})

    def test_node_cli_uses_binding_for_custom_state_directory(self):
        cli = self.target / 'state elsewhere' / 'agent-bin' / 'workbench'
        cli.parent.mkdir(parents=True)
        cli.touch()
        bridge.save(self.target / 'node-cli-12345.json', {'command': str(cli)})
        with patch('wevia_platform.HOME', self.target), patch.dict(codex_remote.os.environ,
                {'WEVIA_LOOPBACK_PORT': '12345', 'WORKBENCH_NODE_CLI': ''}):
            self.assertEqual(codex_remote.local_cli(), str(cli))

    def test_reused_route_keeps_old_tasks_with_their_original_caller(self):
        job = 'codex_' + '1' * 24
        target = self.target / 'codex-tasks' / job
        bridge.save(target / 'status.json', {'status': 'working', 'caller_session_id': 'original'})
        with patch.object(codex_tasks.wb, 'runtime_folder', return_value=self.target), \
                patch.object(codex_tasks.wb, 'state', return_value={'session_id': 'new'}):
            with self.assertRaisesRegex(ValueError, '当前会话'):
                codex_tasks.cancel('route', job)
            self.assertFalse((target / 'cancel').exists())
            bridge.save(target / 'status.json', {'status': 'completed'})
            self.assertEqual(codex_tasks.path('route', job), target)

    def test_local_non_git_continuation_inherits_the_source_setting(self):
        bridge.save(self.target / 'status.json', {'status': 'completed', 'codex_session_id': str(uuid.uuid4())})
        bridge.save(self.target / 'request.json', {'workspace': str(self.target), 'cwd': str(self.target),
                                                  'skip_git_repo_check': True})
        args = {'session': {'action': 'resume', 'task_id': 'previous'}, 'task': 'continue'}
        with patch.object(codex_tasks, 'path', return_value=self.target):
            self.assertTrue(codex_tasks.request_options('route', self.target, args)['skip_git_repo_check'])
            self.assertFalse(codex_tasks.request_options('route', self.target,
                                                        {**args, 'skip_git_repo_check': False})['skip_git_repo_check'])
