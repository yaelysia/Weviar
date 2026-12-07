"""Exercise Git's real registration and the remote resume handshake."""
import io
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

import codex_delegate
import codex_remote


class CodexWorktreeTest(unittest.TestCase):
    def test_only_registered_worktrees_can_be_selected_for_dispatch(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            linked_name = '关联 worktree' if os.name == 'nt' else '关联 worktree\n第二行\n'
            main, linked, unrelated = (root / name for name in ('main', linked_name, 'other'))
            subprocess.run(['git', 'init', '-q', str(main)], check=True)
            subprocess.run(['git', '-C', str(main), '-c', 'user.name=Fixture', '-c', 'user.email=test@example.invalid',
                            'commit', '--allow-empty', '-qm', 'fixture'], check=True)
            subprocess.run(['git', '-C', str(main), 'worktree', 'add', '-q', '--detach', str(linked)], check=True)
            subprocess.run(['git', 'init', '-q', str(unrelated)], check=True)
            copied = root / 'copied'
            copied.mkdir()
            (copied / '.git').write_bytes((linked / '.git').read_bytes())
            nested = linked / 'child'
            nested.mkdir()
            ordinary = root / 'ordinary'
            ordinary.mkdir()
            for workspace, checkout, registered in ((main, linked, True), (linked, main, True),
                                                     (main, copied, False), (linked, unrelated, False),
                                                     (main, nested, False), (main, ordinary, False)):
                with self.subTest(workspace=workspace, checkout=checkout):
                    if registered:
                        self.assertEqual(codex_delegate.worktree_path(workspace, str(checkout)), checkout)
                    else:
                        with self.assertRaises(ValueError):
                            codex_delegate.worktree_path(workspace, str(checkout))
                    provider = os.environ.get('WEVIA_TEST_CODEX_PROVIDER')
                    if provider:
                        fields = [codex_remote.PROTOCOL, str(workspace), str(checkout), '.', '', '0', '0']
                        result = subprocess.run([provider, 'codex-provider', 'serve'],
                                                input=b''.join(map(codex_remote.frame, fields)),
                                                capture_output=True, timeout=10,
                                                env={**os.environ, 'WORKBENCH_CODEX': '/bin/true'})
                        self.assertEqual(result.returncode == 0, registered, result.stderr)
                        if registered:
                            stream = io.BytesIO(result.stdout)
                            self.assertEqual([codex_remote.read_field(stream) for _ in range(3)],
                                             [codex_remote.PROTOCOL, str(checkout), str(checkout)])

    def test_resume_validates_the_saved_checkout_against_original_remote_project(self):
        with tempfile.TemporaryDirectory() as temp:
            stdout = io.BytesIO(b''.join(map(codex_remote.frame, [codex_remote.PROTOCOL, '/linked', '/linked/src'])))
            child = Mock(stdout=Mock(buffer=stdout), stdin=Mock(buffer=io.BytesIO()))
            request = {'execution_device': {'name': 'peer'}, 'workspace': '/project', 'cwd': 'src',
                       'images': [], 'previous_checkout': '/linked', 'previous_cwd': '/linked/src'}
            with patch.object(codex_remote, 'relay', return_value=['fixture']), \
                    patch.object(codex_remote.wevia_process, 'start_agent', return_value=child):
                _, checkout, cwd, images = codex_remote.launch(Path(temp), request, None)
            self.assertEqual((checkout, cwd, images), ('/linked', '/linked/src', []))
            child.stdin.buffer.seek(0)
            fields = [codex_remote.read_field(child.stdin.buffer) for _ in range(4)]
            self.assertEqual(fields, [codex_remote.PROTOCOL, '/project', '/linked', '/linked/src'])
