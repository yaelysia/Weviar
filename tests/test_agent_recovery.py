"""Recover the queued message and surface failures from the native Claude worker."""
import json
from pathlib import Path
import os
import sys
import tempfile
import unittest
from unittest.mock import patch

import bridge
import remote_session as rs
import session_service
import sessions
import workbench as wb
from tests import test_dashboard as fixtures


class RecoveryTest(unittest.TestCase):
    def setUp(self):
        self.fixture = fixtures.WorkbenchCheck()
        self.fixture.setUp()
        self.addCleanup(self.fixture.tearDown)
        self.project = self.fixture.project_id

    def test_durable_outbox_restores_exactly_one_transcript_entry(self):
        with patch.object(wb, 'ensure_watch'), patch.object(wb, 'append', side_effect=OSError('interrupted')):
            item = wb.send(self.project, '保存原始消息')
        self.assertFalse(any(row['id'] == item['id'] for row in wb.messages(self.project)))
        record = wb.read(wb.folder(self.project) / 'outbox' / (item['id'] + '.json'))
        for _ in range(2):
            wb.record_queued_input(self.project, record)
        rows = [row for row in wb.messages(self.project) if row['id'] == item['id']]
        self.assertEqual(rows, [item])

    def test_failed_registration_cleans_new_project_directories(self):
        directory = self.fixture.base / 'another'
        directory.mkdir()
        original = bridge.save
        def fail(path, data):
            if path.name == 'projects.json':
                raise OSError('full')
            original(path, data)
        with patch.object(wb, 'NODE_STATE', str(wb.STATE)), patch.object(bridge, 'save', side_effect=fail):
            with self.assertRaises(OSError):
                wb.register(str(directory), project_id='rollback')
        self.assertFalse((wb.STATE / 'projects/rollback').exists())
        self.assertFalse((wb.STATE / 'workspaces/project-rollback').exists())

    def test_cached_history_refreshes_after_native_changes(self):
        with patch.object(sessions, 'history', side_effect=[{'messages': [1]}, {'messages': [1, 2]}]), \
                patch.object(session_service.time, 'time', return_value=1000):
            self.assertEqual(session_service.initial_history(self.project, 'fixture')['messages'], [1])
        with patch.object(sessions, 'history', return_value={'messages': [1, 2]}), \
                patch.object(session_service.time, 'time', return_value=1061):
            self.assertEqual(session_service.initial_history(self.project, 'fixture')['messages'], [1, 2])

    def test_native_rejected_handshake_ends_worker_and_keeps_input(self):
        control = self.fixture.base / 'control'
        control.mkdir()
        config = {'root': 'fixture', 'mcp_url': 'http://127.0.0.1', 'system_prompt': '', 'session_id': None}
        bridge.save(control/'launch.json', config)
        bridge.save(control/'inbox/message.json', {'id': 'queued', 'text': 'preserve'})
        cli = control / 'reject.py'
        cli.write_text(
            '#!' + sys.executable + '\n'
            'import json, os, sys\n'
            'from pathlib import Path\n'
            'Path(__file__).with_name("reject-pid").write_text(str(os.getpid()))\n'
            'request = json.loads(sys.stdin.readline())\n'
            'Path(__file__).with_name("handshake.json").write_text(json.dumps(request))\n'
            'print(json.dumps({"type":"control_response","response":{"subtype":"error",'
            '"request_id":request["request_id"],"error":"unsupported"}}), flush=True)\n'
            'sys.stdin.read()\n',
            encoding='utf-8')
        if os.name == 'nt':
            cli = control / 'reject.cmd'
            cli.write_text(f'@"{sys.executable}" -u "%~dp0reject.py" %*\n')
        else:
            cli.chmod(0o700)
        try:
            with patch.object(rs, 'root_paths', return_value=(self.fixture.base, self.fixture.workspace, control)), \
                    patch.dict(os.environ, {'WEVIA_CLAUDE_CLI': str(cli)}):
                with self.assertRaisesRegex(RuntimeError, 'unsupported'):
                    rs.worker(control/'launch.json')
        finally:
            if os.name == 'nt' and (control / 'reject-pid').is_file():
                # Closing the job requests descendant termination asynchronously.
                # Wait for the actual interpreter to release its inherited log handles.
                from wevia_windows_process import kernel
                pid = int((control / 'reject-pid').read_text())
                handle = kernel.OpenProcess(0x100000, False, pid)  # SYNCHRONIZE
                if handle:
                    try:
                        self.assertEqual(kernel.WaitForSingleObject(handle, 5000), 0)
                    finally:
                        kernel.CloseHandle(handle)
        state = json.loads((control/'session.json').read_bytes())
        request = json.loads((control/'handshake.json').read_bytes())
        self.assertEqual((request['type'], request['request']['subtype'], request['request_id']),
                         ('control_request', 'initialize', state['initialize_id']))
        self.assertFalse(state['initialized'])
        self.assertEqual((state['phase'], state['error']), ('error', 'unsupported'))
        self.assertIsNotNone(state['returncode'])
        self.assertEqual(json.loads((control/'inbox/message.json').read_bytes()), {'id': 'queued', 'text': 'preserve'})
        self.assertFalse((control/'sent/message.json').exists())
