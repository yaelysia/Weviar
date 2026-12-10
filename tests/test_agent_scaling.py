"""Bounded regressions for route snapshots, reverse history and Git ref checks."""
import copy
import json
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch

import bridge
import git_history as git
import workbench as wb


class AgentScalingTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)

    def test_reconcile_shares_one_route_table_and_refreshes_next_round(self):
        state = self.base / 'state'
        project = state / 'projects' / 'p'
        project.mkdir(parents=True)
        routes = {f'v_{i:032x}': {'project_id': 'p'} for i in range(100)}
        for route in routes:
            (project / 'sessions' / route).mkdir(parents=True)
        bridge.save(state / 'session-routes.json', routes)
        original = copy.deepcopy
        with patch.object(wb, 'STATE', state), patch.object(wb, 'projects', return_value=[{'id': 'p'}]):
            for count in (100, 101):
                if count == 101:
                    route = f'v_{100:032x}'
                    routes[route] = {'project_id': 'p'}
                    (project / 'sessions' / route).mkdir()
                    bridge.save(state / 'session-routes.json', routes)
                copies = []
                def copied(value, *args, **kwargs):
                    if value == routes:
                        copies.append(len(value))
                    return original(value, *args, **kwargs)
                with patch.object(wb.copy, 'deepcopy', side_effect=copied), patch.object(wb, 'state', wraps=wb.state) as read:
                    wb.reconcile_connections()
                    self.assertEqual(copies, [count])
                    self.assertEqual(read.call_count, count + 1)
            self.assertIsNone(wb.READ_SCOPE.get())

    def test_reconcile_keeps_state_writes_fresh_and_thread_scope_separate(self):
        project = self.base / 'projects' / 'p'
        project.mkdir(parents=True)
        bridge.save(project / 'state.json', {'phase': 'queued', 'prepared': True})
        scopes = []
        def watch(route):
            wb.update_state(route, previous_write=True)
            wb.update_state(route, next_write=True)
            thread = threading.Thread(target=lambda: scopes.append(wb.READ_SCOPE.get()))
            thread.start(); thread.join()
        with patch.object(wb, 'STATE', self.base), patch.object(wb, 'projects', return_value=[{'id': 'p'}]), \
                patch.object(wb, 'WATCHERS', {}), patch.object(wb, 'ensure_watch', side_effect=watch), \
                patch.object(wb, 'ensure_tunnel', return_value=False):
            wb.reconcile_connections()
            self.assertTrue(wb.state('p')['previous_write'])
            self.assertTrue(wb.state('p')['next_write'])
        self.assertEqual(scopes, [None])

    def test_reverse_history_preserves_valid_records_across_chunks(self):
        path = self.base / 'messages.jsonl'
        rows = [{'id': i, 'text': '中🙂' * size} for i, size in enumerate((1, 20000, 300000, 2))]
        records = [json.dumps(row, ensure_ascii=False).encode() for row in rows]
        for end in (b'', b'\n', b'\n{"partial":'):
            path.write_bytes(b'bad\n\n' + b'\n'.join(records) + end)
            with patch.object(wb, 'folder', return_value=self.base):
                for limit in (1, 2, 4, 10):
                    self.assertEqual(wb.messages('p', limit), rows[-limit:])
        path.write_bytes(b'')
        with patch.object(wb, 'folder', return_value=self.base):
            self.assertEqual(wb.messages('p'), [])

    def test_reverse_history_does_not_read_after_initial_eof(self):
        path = self.base / 'messages.jsonl'
        first, later = {'id': 1}, {'id': 2}
        path.write_bytes(json.dumps(first).encode() + b'\n')
        original = Path.open
        class AppendOnRead:
            def __init__(self, file): self.file = file; self.appended = False
            def __enter__(self): return self
            def __exit__(self, *args): self.file.close()
            def seek(self, *args): return self.file.seek(*args)
            def read(self, size):
                if not self.appended:
                    with original(path, 'ab') as out: out.write(json.dumps(later).encode() + b'\n')
                    self.appended = True
                return self.file.read(size)
        def opened(target, *args, **kwargs):
            file = original(target, *args, **kwargs)
            return AppendOnRead(file) if target == path and args == ('rb',) else file
        with patch.object(wb, 'folder', return_value=self.base), patch.object(Path, 'open', opened):
            self.assertEqual(wb.messages('p'), [first])


class GitImportRefsTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.repo = Path(self.temp.name) / 'repo'
        self.repo.mkdir()
        git.run(self.repo, 'init', '-q')
        git.run(self.repo, 'config', 'user.name', 'Fixture')
        git.run(self.repo, 'config', 'user.email', 'fixture@example.invalid')
        git.run(self.repo, 'commit', '--allow-empty', '-qm', 'fixture')
        self.oid = git.output(self.repo, 'rev-parse', 'HEAD')
        git.run(self.repo, 'tag', 'ordinary')
        git.run(self.repo, 'tag', '-am', 'fixture tag', 'annotated')
        git.run(self.repo, 'update-ref', 'refs/workbench/local-HEAD', self.oid)
        git.run(self.repo, 'pack-refs', '--all')

    def test_existing_packed_annotated_mixed_refs_use_one_process(self):
        refs = ['refs/tags/ordinary', 'refs/tags/annotated', 'refs/workbench/local-HEAD']
        with patch.object(git, 'run', wraps=git.run) as run:
            git.check_import_refs(self.repo, refs + [refs[0]])
            self.assertEqual(run.call_count, 1)
            self.assertEqual(run.call_args.args[1], 'for-each-ref')
        worktree = self.repo.parent / 'linked'
        git.run(self.repo, 'worktree', 'add', '--detach', str(worktree), self.oid)
        git.check_import_refs(worktree, refs)

    def test_valid_and_dangling_symbolic_destinations_are_rejected(self):
        for name, target in (('valid', 'refs/tags/ordinary'), ('dangling', 'refs/heads/missing')):
            ref = 'refs/tags/' + name
            git.run(self.repo, 'symbolic-ref', ref, target)
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, '符号引用'):
                git.check_import_refs(self.repo, ['refs/tags/annotated', ref])
            self.assertEqual(git.output(self.repo, 'rev-parse', 'HEAD'), self.oid)
            self.assertEqual(git.output(self.repo, 'symbolic-ref', ref), target)

    def test_new_refs_fall_back_and_invalid_prefixes_never_run_git(self):
        with patch.object(git, 'run', wraps=git.run) as run:
            git.check_import_refs(self.repo, ['refs/tags/new-a', 'refs/tags/new-b'])
            self.assertEqual(run.call_count, 3)
        with patch.object(git, 'run') as run:
            git.check_import_refs(self.repo, [])
            with self.assertRaisesRegex(ValueError, '无效'):
                git.check_import_refs(self.repo, ['refs/heads/not-allowed'])
            run.assert_not_called()
        with patch.object(git, 'run', side_effect=RuntimeError('scan failed')) as run:
            with self.assertRaisesRegex(RuntimeError, 'scan failed'):
                git.check_import_refs(self.repo, ['refs/tags/ordinary', 'refs/tags/annotated'])
            self.assertEqual(run.call_count, 1)


if __name__ == '__main__': unittest.main()
