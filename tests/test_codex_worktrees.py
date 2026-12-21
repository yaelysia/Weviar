"""Exercise Git's real registration and the remote resume handshake."""
import io
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

import codex_delegate

PROTOCOL = 'workbench-codex-1'


def frame(value):
    encoded = value.encode('utf-8')
    return str(len(encoded)).encode('ascii') + b'\n' + encoded


def read_field(stream):
    prefix = stream.readline(10)
    if not re.fullmatch(rb'[0-9]{1,7}\n', prefix) or int(prefix) > 1_048_576:
        raise ValueError('未收到有效的 Workbench Codex 握手')
    count = int(prefix)
    value = stream.read(count)
    if len(value) != count:
        raise ValueError('Workbench Codex 握手中断')
    return value.decode('utf-8')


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
                        fields = [PROTOCOL, str(workspace), str(checkout), '.', '', '0', '0']
                        result = subprocess.run([provider, 'codex-provider', 'serve'],
                                                input=b''.join(map(frame, fields)),
                                                capture_output=True, timeout=10,
                                                env={**os.environ, 'WORKBENCH_CODEX': '/bin/true'})
                        self.assertEqual(result.returncode == 0, registered, result.stderr)
                        if registered:
                            stream = io.BytesIO(result.stdout)
                            self.assertEqual([read_field(stream) for _ in range(3)],
                                             [PROTOCOL, str(checkout), str(checkout)])
