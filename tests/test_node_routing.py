"""Regression coverage for node routing, account selection and terminal discovery."""
from concurrent.futures import Future
from io import BytesIO, StringIO
import json
import sys
from pathlib import Path
import tempfile
from threading import Event, Lock, Thread
import unittest
from urllib.error import HTTPError
from unittest.mock import Mock, patch

import wevia_capabilities as capabilities
import wevia_directory as directory
import wevia_platform
import workbench_node as wb
from tests.ports import loopback_request


class NodeRoutingTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.node = wb.Node(self.root, restore=False)
        self.addCleanup(self.node.executor.shutdown)

    def test_recheck_drains_queue_and_forget_removes_pending_peer(self):
        peers = [str(i) * 64 for i in range(6)]
        self.node.peers = {ep: {'endpoint': ep, 'ssh_user': 'me'} for ep in peers}
        with patch.object(self.node.executor, 'submit', side_effect=lambda *_: Future()):
            self.node.operate({'action': 'recheck'})
            self.assertEqual(list(self.node.jobs), peers[:4])
            self.assertEqual(list(self.node.pending_checks), peers[4:])
            self.node.operate({'action': 'forget', 'endpoint': peers[-1]})
            self.node.jobs[peers[0]].set_result({'node': None})
            self.node.receive()
            self.assertIn(peers[4], self.node.jobs)
            self.assertFalse(self.node.pending_checks)

    def test_state_matches_current_listener_and_legacy_pid_marker(self):
        state = self.root
        with patch.object(wb.wevia_update, 'health') as health, patch.object(wb.wevia_update, 'launch_node') as launch, \
                patch.object(wb.webbrowser, 'open') as browser, patch('sys.stdout', new_callable=StringIO):
            health.return_value = {'protocol': 1, 'state_id': wb.state_id(state / 'different')}
            with self.assertRaisesRegex(RuntimeError, '其他状态目录'):
                wb.start(state, open_browser=True)
            browser.assert_not_called()
            health.return_value = {'protocol': 1, 'state_id': wb.state_id(state)}
            wb.start(state, open_browser=True)
            browser.assert_called_once()
            health.return_value = {'protocol': 1}
            (state / 'node.pid').write_text('42')
            wb.start(state)
            launch.assert_not_called()

    def test_panel_exit_stops_node_and_receiver_preserves_receiver_settings(self):
        receiver = self.node.roost = Mock()
        receiver.poll.return_value = None
        self.node.claude_at = float('inf')
        settings = {'enabled': True, 'port': 22}
        wb.save(self.root / 'receiver.json', settings)
        wb.save(self.root / 'roost.pid', 42)
        worker = Mock()
        worker.poll.return_value = None
        self.node.update_job = ('update-install', worker)

        with wb.NodeServer(('127.0.0.1', 0), wb.Handler) as server:
            port = server.server_port
            origin = f'http://127.0.0.1:{port}'

            def request_exit(source, token):
                headers = {'Origin': source, 'Content-Type': 'application/json', 'X-Workbench-Node': token}
                status, response, _ = loopback_request(port, 'POST', '/api/nodes', '{"action":"exit-node"}', headers)
                return status, json.loads(response)

            exited = Future()

            def serve():
                try:
                    wb.serve(self.root)
                except SystemExit as error:
                    exited.set_result(error.code)
                except Exception as error:
                    exited.set_exception(error)

            with patch.object(wb, 'NodeServer', return_value=server), patch.object(wb, 'Node', return_value=self.node), \
                    patch.object(wb, 'PORT', port), patch.object(wb, 'ORIGIN', origin), patch.object(wb, 'WINDOWS', True), \
                    patch.object(wb, 'signal'), patch.object(wb, 'install_node_components'):
                thread = Thread(target=serve, daemon=True)
                thread.start()
                try:
                    self.assertEqual(request_exit('http://example.invalid', self.node.csrf)[0], 403)
                    self.assertEqual(request_exit(origin, 'wrong-token')[0], 403)
                    status, body = request_exit(origin, self.node.csrf)
                    self.assertEqual(status, 400)
                    self.assertIn('正在安装更新', body['error'])
                    self.assertFalse(self.node.exit_requested)

                    worker.poll.return_value = 0
                    self.assertEqual(request_exit(origin, self.node.csrf), (200, {'accepted': True}))
                    self.assertEqual(exited.result(timeout=3), 0)
                finally:
                    if thread.is_alive() and not exited.done():
                        wb.stop_marker(self.root, wb.os.getpid()).touch()
                    thread.join(timeout=3)

        receiver.terminate.assert_called_once()
        receiver.wait.assert_called_once_with(timeout=3)
        self.assertFalse((self.root / 'node.pid').exists())
        self.assertFalse((self.root / 'roost.pid').exists())
        self.assertEqual(wb.load(self.root / 'receiver.json', {}), settings)

    def test_terminal_capability_tracks_service_and_upgrade_preserves_sessions(self):
        program = self.root / 'terminal' / 'workbench-terminal'
        source = self.root / 'terminal-bin' / wb.ARCH / program.name
        source.parent.mkdir(parents=True)
        source.write_bytes(b'new')
        program.parent.mkdir()
        program.write_bytes(b'old')
        with patch.object(wb, 'ROOT', self.root), patch.object(wb, 'TERMINAL_HOME', program.parent), \
                patch.object(wb, 'TERMINAL_PROGRAM', program), patch.object(wb.subprocess, 'run') as run, \
                patch.object(wb.wevia_codex_probe, 'ready', return_value=False), \
                patch.object(capabilities, 'component_ready', return_value=False):
            wb.start_terminal_service()
            self.assertEqual(program.read_bytes(), b'new')
            self.assertEqual(run.call_args.args[0], [str(program), 'ensure'])
            source.write_bytes(b'next')
            source.chmod(0o700)
            with patch.object(wb, 'WINDOWS', True), patch.object(wb, 'atomic', side_effect=PermissionError):
                wb.start_terminal_service()
            self.assertEqual(run.call_args.args[0], [str(source), 'ensure'])
            self.assertEqual(program.read_bytes(), b'new')
            for status in (1, 0):
                run.return_value.returncode = status
                self.node.codex_probe_until = 0
                self.node.probe_agents()
                self.node.agent_probe_job.result(timeout=2)
                self.assertEqual(run.call_args.args[0], [str(source), 'service-info'])
                self.assertEqual(wb.TERMINAL_SESSIONS in self.node.local()['capabilities'], status == 0)

    def test_windows_uses_pinned_transport_asset_for_native_and_emulated_x64(self):
        for machine in ('AMD64', 'ARM64'):
            with self.subTest(machine=machine), patch.object(wb.platform, 'machine', return_value=machine), \
                    patch.object(wb.platform, 'system', return_value='Windows'), patch.object(wb, 'WINDOWS', True), \
                    patch.object(wb, 'urlopen', side_effect=OSError('fixture')) as request:
                with self.assertRaisesRegex(OSError, 'fixture'):
                    self.node.setup_transport()
                self.assertTrue(request.call_args.args[0].endswith('-windows-x86_64.zip'))
        with patch.object(wevia_platform, 'WINDOWS', True):
            self.assertEqual(wevia_platform.shell_command(["A B", "user's state"]), "& 'A B' 'user''s state'")


    def test_installed_transport_checks_version_before_reuse(self):
        self.node.binary.touch()
        self.node.identity.touch()
        with patch.object(wb.subprocess, 'run', return_value=Mock(returncode=0, stdout='pigeons v0.2.4')) as version, \
                patch.object(wb, 'urlopen') as download:
            self.node.setup_transport()
            self.node.setup_transport()
            version.assert_called_once()
            self.assertEqual(version.call_args.args[0][-1], 'version')
            download.assert_not_called()
        self.node.transport_version = None
        with patch.object(wb.subprocess, 'run', return_value=Mock(returncode=0, stdout='pigeons v0.1.0')), \
                patch.object(wb, 'urlopen', side_effect=OSError('download started')):
            with self.assertRaisesRegex(OSError, 'download started'):
                self.node.setup_transport()

    def test_mcp_reports_release_version_and_tunnel_failures_as_tool_results(self):
        for method, path in [('initialize', 'serverInfo'), ('server/discover', '_meta')]:
            result = capabilities.rpc(self.node, {'method': method, 'id': 1})['result'][path]
            info = result.get('io.modelcontextprotocol/serverInfo', result)
            self.assertEqual(info['version'], wb.VERSION)
        args = {'device': 'local', 'capability': capabilities.CLAUDE, 'operation': 'projects'}
        with patch.object(self.node, 'component_url', side_effect=RuntimeError('tunnel unavailable')):
            result = capabilities.rpc(self.node, {'method': 'tools/call', 'id': 1,
                'params': {'name': 'call_capability', 'arguments': args}})['result']
        self.assertTrue(result['isError'])
        self.assertEqual(result['structuredContent']['error'], 'tunnel unavailable')

    def test_nondefault_control_port_and_windows_owner_pipe_do_not_replay(self):
        endpoint = 'a' * 64
        peer = self.node.peers[endpoint] = {'endpoint': endpoint, 'ssh_user': 'alice', 'control_port': 24111}
        info = {'protocol': 1, 'endpoint': endpoint, 'name': 'PC', 'platform': 'windows',
                'capabilities': [wb.wevia_peer_control.WINDOWS_PIPE], 'control_version': 1}
        with patch.object(self.node, 'ssh_command', return_value=['ssh', '-tt', 'peer']), \
                patch.object(self.node.peer_control, 'channel') as channel, \
                patch.object(wb.subprocess, 'run') as get:
            channel.return_value.request.side_effect = wb.wevia_peer_control.ConnectionLost
            get.return_value = Mock(returncode=0, stdout=json.dumps(info), stderr=b'')
            peer['result'] = self.node.probe(endpoint, 'alice')
            self.assertEqual(channel.return_value.request.call_args.args[1], 24111)
            self.assertIn('127.0.0.1:24111/api/node-info', get.call_args.args[0][-1])
            self.assertEqual(peer['result']['node']['control_version'], 1)
            # A previously identified Windows peer skips the Unix relay.
            get.return_value.stdout = json.dumps({**info, 'capabilities': []})
            unsupported = self.node.probe(endpoint, 'alice')
            channel.return_value.request.assert_called_once()
            self.assertNotIn('control_version', unsupported['node'])
            self.assertIn('仅能探测', unsupported['message'])

        script = self.root / 'pipe.py'
        script.write_text(r"""
import json, sys
from pathlib import Path
header, body = sys.stdin.buffer.read().split(b'\r\n\r\n')
assert b'Connection: close' in header and b'Host: 127.0.0.1:24111' in header
assert 'StrictHostKeyChecking=yes' in sys.argv and sys.argv[-1].endswith('__owner-pipe-relay 24111')
with Path(__file__).with_suffix('.log').open('a') as log:
    print(json.loads(body)['operation'], file=log)
if json.loads(body)['operation'] == 'status':
    sys.stdout.buffer.write(b'HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}')
""", encoding='utf-8')
        command = [sys.executable, '-B', str(script), '-tt', 'peer']
        def invoke(operation):
            return self.node.control_request(endpoint, 'alice', '/api/node-manage',
                                             {'operation': operation}, native=command, timeout=5)
        self.addCleanup(self.node.windows_control.close)
        self.assertEqual(invoke('status')[:2], (200, {}))
        with self.assertRaises(wb.wevia_peer_control.ConnectionLost):
            invoke('rename')
        self.assertEqual(script.with_suffix('.log').read_text().splitlines(), ['status', 'rename'])
        peer['control_port'] = '24111'
        with self.assertRaisesRegex(ValueError, '控制端口'):
            invoke('status')

    def test_invalid_peer_metadata_stays_ssh_only(self):
        endpoint = 'a' * 64
        info = {'protocol': 1, 'endpoint': endpoint, 'name': 'peer', 'platform': 'linux', 'capabilities': 'wrong type'}
        with patch.object(self.node, 'control_request', side_effect=wb.wevia_peer_control.ConnectionLost), \
                patch.object(self.node, 'ssh_command', return_value=['ssh', '-tt', 'peer']), \
                patch.object(wb.subprocess, 'run', return_value=Mock(returncode=0, stdout=json.dumps(info), stderr=b'')):
            result = self.node.probe(endpoint, 'alice')
        self.assertIsNone(result['node'])
        self.assertTrue(result['ssh_connected'])

    def test_local_and_cached_component_use_current_account(self):
        endpoint = 'a' * 64
        peer = self.node.peers[endpoint] = {
            'ssh_user': 'alice', 'result': {'node': {'capabilities': [capabilities.CLAUDE]}}}

        def cached(port):
            return {'starter': Lock(), 'closed': Event(), 'instance': 'running',
                    'proxy': Mock(url=f'http://127.0.0.1:{port}')}
        generation = self.node.storage.peer_connection(endpoint, peer)
        self.node.component_tunnels[('local', 'local', capabilities.CLAUDE)] = cached(10000)
        self.node.component_tunnels[(endpoint, generation, capabilities.CLAUDE)] = remote = cached(10001)
        stale = remote['proxy']
        with patch.object(self.node, 'local', return_value={'endpoint': 'b' * 64}), \
                patch.object(wb.wevia_loopback, 'account_name', return_value='bob'), \
                patch('wevia_console.read_descriptor', return_value={'instance': 'running'}), \
                patch.object(capabilities, 'component_ready', return_value=True) as ready:
            self.node.component_url('local', capabilities.CLAUDE)
            self.assertEqual(ready.call_args.args[-1], 'bob')
            self.node.component_url(endpoint, capabilities.CLAUDE)
            self.assertEqual(ready.call_args.args[-1], 'alice')
            ready.return_value = False
            with patch.object(self.node, 'ssh_command', side_effect=ValueError('new connection')):
                with self.assertRaisesRegex(ValueError, 'new connection'):
                    self.node.component_url(endpoint, capabilities.CLAUDE)
            stale.close.assert_called_once()
            self.assertIsNone(remote['proxy'])

    def test_close_during_proxy_creation_releases_unregistered_handle_once(self):
        proxy = Mock()
        def create(*args, **kwargs):
            self.node.close_peer_components()
            return proxy
        with patch.object(self.node, 'local', return_value={'endpoint': 'b'*64}), \
                patch('wevia_console.read_descriptor', return_value={'instance': 'running'}), \
                patch('wevia_console.Proxy', side_effect=create):
            with self.assertRaisesRegex(ValueError, '设备连接已变化'):
                self.node.component_url('local', capabilities.CLAUDE)
        self.node.close_peer_components()
        proxy.close.assert_called_once()
        self.assertFalse(self.node.component_tunnels)


    def test_node_service_recovers_receiver_and_keeps_last_verified_capabilities(self):
        ep = 'a' * 64
        self.node.receiver_enabled = True
        self.node.claude_at = float('inf')
        self.node.exchange_at = float('inf')
        with patch.object(self.node.executor, 'submit', return_value=Future()) as submit:
            self.node.directory_tick()
            submit.assert_called_once_with(self.node.start_receiver, self.node.listen_port)
            self.node.directory_tick()
            self.assertEqual(submit.call_count, 1)
        self.node.control = None
        node = {'platform': 'linux', 'name': 'paired', 'capabilities': ['terminal.sessions']}
        self.node.peers[ep] = {'endpoint': ep, 'ssh_user': 'alice', 'last_node': node}
        self.node.peers['b' * 64] = {'endpoint':'b' * 64, 'ssh_user':'', 'name':'mobile'}
        failed = Future()
        failed.set_exception(OSError('connection interrupted'))
        self.node.jobs[ep] = failed
        self.node.receive()
        self.assertIsNone(self.node.peers[ep]['result'])
        saved = (self.root / 'agent-devices.tsv').read_text()
        self.assertIn('terminal.sessions', saved)
        self.assertIn('paired', saved)
        self.assertNotIn('mobile', saved)

    def test_corrupt_state_and_invalid_peer_rows_do_not_block_startup(self):
        broken = self.root / 'directory.json'
        broken.write_text('{')
        wb.save(self.root / 'nodes.json', [{'bad': 'row'}, {'endpoint': 'a' * 64, 'ssh_user': 'alice',
                                                            'last_checked': 'invalid'}])
        node = wb.Node(self.root, restore=False)
        self.addCleanup(node.executor.shutdown)
        self.assertEqual(list(node.peers), ['a' * 64])
        self.assertIsNone(node.peers['a' * 64]['last_checked'])
        self.assertEqual(next(self.root.glob('directory.json.invalid-*')).read_text(), '{')

    def test_direct_identity_replaces_stale_gossip_and_recovers_local_revision(self):
        own, peer = 'a' * 64, 'b' * 64
        node = {'platform': 'linux', 'name': 'owner', 'capabilities': []}
        local = {**node, 'endpoint': own}
        self.node.peers[peer] = {'last_node': node}
        self.node.directory_rows(local)
        ahead = self.node.directory[own]['revision'] + 10
        records = [{**node, 'name': 'old', 'id': own, 'revision': ahead},
                   {**node, 'name': 'forwarded', 'id': peer, 'revision': ahead}]
        self.node.directory_rows(local, records, direct=(peer, node))
        self.assertEqual(self.node.directory[own]['revision'], ahead + 1)
        self.assertEqual(self.node.directory[peer]['name'], 'owner')
        self.node.directory_rows(local, [{**records[1], 'revision': ahead + 5}])
        self.assertEqual(self.node.directory[peer]['name'], 'owner')

    def test_mcp_documentation_and_component_business_error(self):
        request = {'method': 'tools/call', 'id': 1, 'params': {'name': 'describe_capability',
                   'arguments': {'capability': capabilities.CLAUDE}}}
        ops = capabilities.rpc(self.node, request)['result']['structuredContent']['operations']
        response = ops['respond']['inputSchema']['properties']['response']
        self.assertIn('updatedInput', response['properties'])
        self.assertEqual(ops['history']['inputSchema']['properties']['offset']['type'], 'integer')
        failure = HTTPError('http://localhost', 400, 'Bad Request', {}, BytesIO(b'{"error":"missing project"}'))
        with patch.object(capabilities, 'owner_get', side_effect=failure):
            with self.assertRaisesRegex(ValueError, 'missing project'):
                capabilities.component_json('http://127.0.0.1:1', '/api/projects')

    def test_directory_can_publish_self_after_learning_a_full_snapshot(self):
        node = {'name': 'peer', 'platform': 'linux', 'capabilities': []}
        with patch.object(directory, 'LIMIT', 2):
            rows = {}
            directory.merge(rows, [{**node, 'revision': i, 'id': str(i) * 64} for i in (1, 2)])
            self.assertTrue(directory.publish(rows, {**node, 'endpoint': '3' * 64}))
            self.assertEqual(set(rows), {'2' * 64, '3' * 64})
            self.assertTrue(directory.merge({}, list(rows.values())))
