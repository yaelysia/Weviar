"""Verify native Codex delegation without using a model."""
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import uuid

import bridge
import codex_remote
import codex_tasks


class DelegationTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.target = Path(self.temp.name)
        bridge.save(self.target / 'status.json', {'status': 'working'})

    def test_source_dispatch_uses_bound_native_worker_without_python_fallback(self):
        with patch.object(codex_tasks,'__file__',str(self.target/'codex_tasks.py')), \
             patch.object(codex_remote,'local_cli',return_value=str(self.target/'workbench')):
            self.assertEqual(codex_tasks.worker_command(self.target,None,True),
                             [str(self.target/'workbench'),'codex-task',str(self.target),'managed'])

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
