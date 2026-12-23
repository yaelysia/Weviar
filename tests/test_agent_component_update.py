from pathlib import Path
import os
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import wevia_capabilities as caps
import wevia_claude as cc
import wevia_console
from wevia_update import VERSION


class ComponentUpdateTest(unittest.TestCase):
    def test_startup_reports_current_bind_failure_without_forwarding_private_logs(self):
        with tempfile.TemporaryDirectory() as root:
            log = Path(root)/'dashboard.log'
            log.write_bytes(b'owner-bind-failed 18776 10048\n')
            start = log.stat().st_size
            self.assertNotIn('10048',cc.startup_failure(log,start))
            with log.open('ab') as stream:
                stream.write(b'owner-bind-failed 18776 10013\r\nprivate traceback\n')
            reason = cc.startup_failure(log,start)
            self.assertIn('18776',reason)
            self.assertIn('10013',reason)
            self.assertNotIn('private',reason)

    def test_pre_tls_dashboard_without_descriptor_is_stopped_by_exact_managed_identity(self):
        import wevia_process
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            state, program = root/'state', root/'worker'
            state.mkdir()
            program.touch()
            (state/'dashboard.pid').write_text('42', encoding='utf-8')
            expected = {'app':'wevia-claude', 'owner':'node', 'root':str(cc.ROOT),
                        'state':str(state), 'version':VERSION}
            for managed, actions in (({'running':True,'pid':42}, ['stop','start']),
                                     ({'running':False}, ['start']),
                                     ({'running':True,'pid':43}, [])):
                with self.subTest(managed=managed), \
                        patch.object(cc.getpass, 'getuser', return_value='node'), \
                        patch.object(wevia_console, 'health', side_effect=[FileNotFoundError(), expected]), \
                        patch.object(wevia_process, 'call', return_value=managed) as status, \
                        patch.object(cc.subprocess, 'run', return_value=subprocess.CompletedProcess([],0)) as run:
                    result = cc.ensure_dashboard(state, program, 'fixture', 'fixture-cli')
                    self.assertEqual(result['ready'], bool(actions))
                    self.assertEqual([call.args[0][-1] for call in run.call_args_list], actions)
                    self.assertEqual(status.call_args.args, ('process-status', state))

    def test_same_release_rebinds_dashboard_to_current_codex_owner_port(self):
        with tempfile.TemporaryDirectory() as root:
            state, program = Path(root).resolve() / 'state', Path(root).resolve() / 'worker'
            program.touch()
            current = {'app':'wevia-claude', 'owner':'node', 'root':str(cc.ROOT),
                       'version':VERSION, 'state':str(state)}
            bound = {**current, 'codex_owner_port':18771}
            for old in (current, {**current, 'codex_owner_port':18770}, bound):
                with self.subTest(old=old), patch.dict(os.environ, {'WEVIA_CODEX_OWNER':'1','WEVIA_LOOPBACK_PORT':'18771'}), \
                        patch.object(cc.getpass, 'getuser', return_value='node'), \
                        patch.object(wevia_console, 'health', side_effect=[old,bound]), \
                        patch.object(cc.subprocess, 'run', return_value=subprocess.CompletedProcess([],0)) as run:
                    self.assertTrue(cc.ensure_dashboard(state,program,'fixture','fixture-cli')['ready'])
                    self.assertEqual([c.args[0][-1] for c in run.call_args_list], [] if old==bound else ['stop','start'])

    def test_old_managed_dashboard_restarts_separately_from_sessions(self):
        with tempfile.TemporaryDirectory() as root:
            state, program = Path(root).resolve() / 'state', Path(root).resolve() / 'worker'
            program.touch()
            import wevia_process
            state.mkdir()
            (state / 'dashboard.pid').write_text('42', encoding='utf-8')
            old = {'app': 'wevia-claude', 'root': str(Path(root).resolve() / 'previous'), 'owner': 'node'}
            new = {**old, 'root': str(cc.ROOT), 'version': VERSION, 'state': str(state.resolve())}
            def cmd(args, **kwargs):
                output = {'--version': '2.0', 'status': '{"loggedIn":true}'}.get(args[-1], '')
                return subprocess.CompletedProcess(args, 0, output, '')
            with patch.object(cc, 'cli_path', return_value='claude'), patch.object(cc.getpass, 'getuser', return_value='node'), \
                    patch.object(wevia_process, 'call', return_value={'running':True, 'pid':42}) as managed, \
                    patch.object(wevia_console, 'health', side_effect=[old, new]), \
                    patch.object(cc.subprocess, 'run', side_effect=cmd) as run:
                self.assertTrue(cc.discover(state, program, node_state=Path(root) / 'node')['ready'])
                self.assertEqual(managed.call_args.args, ('process-status', state))
                self.assertEqual([record.args[0][-1] for record in run.call_args_list], ['--version', 'status', 'stop', 'start'])
                self.assertEqual(run.call_args_list[-2].kwargs['env']['WEVIA_CLAUDE_STATE'], str(state.resolve()))
                self.assertEqual(run.call_args_list[-1].kwargs['env']['WEVIA_NODE_STATE_DIR'], str((Path(root) / 'node').resolve()))

    def test_missing_or_mismatched_dashboard_state_cannot_be_adopted(self):
        import wevia_process
        with tempfile.TemporaryDirectory() as root:
            state, program = Path(root).resolve() / 'state', Path(root).resolve() / 'worker'
            state.mkdir()
            program.touch()
            (state / 'dashboard.pid').write_text('42', encoding='utf-8')
            health = {'app':'wevia-claude','owner':'node','root':str(cc.ROOT),'version':VERSION}
            for record in (health, {**health,'state':str(state.parent)}):
                with patch.object(cc.getpass, 'getuser', return_value='node'), \
                        patch.object(wevia_console,'health',return_value=record), \
                        patch.object(wevia_process,'call',return_value={'running':True,'pid':43}), \
                        patch.object(cc.subprocess,'run') as start:
                    result=cc.ensure_dashboard(state,program,'fixture','fixture-cli')
                    self.assertFalse(result['ready'])
                    start.assert_not_called()

    def test_launch_timeout_adopts_only_the_expected_managed_component(self):
        with tempfile.TemporaryDirectory() as root:
            state, program = Path(root).resolve() / 'state', Path(root).resolve() / 'worker'
            program.touch()
            def cmd(args, **kwargs):
                if args[-1] == 'start':
                    raise subprocess.TimeoutExpired(args, 20)
                output = {'--version': '2.0', 'status': '{"loggedIn":true}'}[args[-1]]
                return subprocess.CompletedProcess(args, 0, output, '')
            expected = {'app': 'wevia-claude', 'root': str(cc.ROOT), 'owner': 'node', 'version': VERSION,
                        'state': str(state), 'native_history': True}
            for health, ready in ((expected, True), ({**expected, 'state': '/different'}, False)):
                with patch.object(cc, 'cli_path', return_value='claude'), patch.object(cc.getpass, 'getuser', return_value='node'), \
                        patch.object(wevia_console, 'health', side_effect=[OSError(), health, health]), \
                        patch.object(cc.subprocess, 'run', side_effect=cmd):
                    self.assertIs(cc.discover(state, program)['ready'], ready)

    def test_dashboard_health_ignores_proxy_and_loopback_reverse_dns(self):
        import os
        import socket
        import threading
        import dashboard
        with tempfile.TemporaryDirectory() as temporary, \
                patch.object(socket, 'getfqdn', side_effect=AssertionError('unexpected DNS')), \
                patch.dict(os.environ, {'http_proxy': 'http://127.0.0.1:1', 'https_proxy': 'http://127.0.0.1:1', 'no_proxy': ''}), \
                patch.object(dashboard.wb, 'NODE_STATE', None), patch.object(dashboard, 'STATE', Path(temporary).resolve()):
            identity = wevia_console.Identity(Path(temporary).resolve())
            try:
                try:server = dashboard.TLSConsoleServer(('127.0.0.1', 0), identity)
                except PermissionError:self.skipTest('OS sockets are unavailable in this runner')
                with server:
                    identity.publish(server.server_port)
                    threading.Thread(target=server.serve_forever, daemon=True).start()
                    try:dashboard.dashboard_health(1)
                    finally:server.shutdown()
            finally:
                identity.close()

    def test_local_version_check_does_not_restrict_paired_older_nodes(self):
        old = {'app': 'wevia-claude', 'root': '/different', 'owner': 'node'}
        with patch.object(caps, 'component_json', return_value=old):
            self.assertFalse(caps.component_ready(f'http://127.0.0.1:{cc.PORT}', caps.CLAUDE, 'node'))
            self.assertTrue(caps.component_ready('http://127.0.0.1:12346', caps.CLAUDE, 'node'))

    def test_console_display_name_comes_from_explicit_node_state(self):
        import json
        import os
        import socket
        import dashboard
        with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, {'WEVIA_NODE_STATE_DIR': root}), \
                patch.object(socket, 'gethostname', return_value='fallback'):
            path = Path(root) / 'device.json'
            self.assertEqual(dashboard.execution_device_name(), 'fallback')
            path.write_text(json.dumps({'name': '织域设备 <A>'}), encoding='utf-8')
            self.assertEqual(dashboard.execution_device_name(), '织域设备 <A>')
            path.write_text('broken', encoding='utf-8')
            self.assertEqual(dashboard.execution_device_name(), 'fallback')
