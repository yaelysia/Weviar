"""Exercise the installed Rust server in a synthetic slot with an empty PATH."""
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import shutil
import sys
import socket
import subprocess
import tempfile
import time
import unittest


class NodeFixture:
    def prepare(self, cleanup):
        self.cleanup = cleanup
        tmp = tempfile.TemporaryDirectory()
        self.cleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        self.state = root / 'state'
        self.slot = 'v1.2.3-' + 'a' * 32
        install = self.state / 'updates/versions' / self.slot
        self.app = app = install / 'app'
        app.mkdir(parents=True)
        (app / 'wevia-release.json').write_text('{"version":"1.2.3"}', encoding='utf-8')
        (app / 'nodes.html').write_text('fixture panel', encoding='utf-8')
        exe = 'wevia.exe' if os.name == 'nt' else 'wevia'
        binary = Path(__file__).resolve().parents[1] / 'terminal-prototype/target/release' / exe
        self.exe = shutil.copy2(binary, install / exe)
        self.home = root / 'home'
        self.home.mkdir()
        with socket.socket() as bound:
            bound.bind(('127.0.0.1', 0))
            self.port = bound.getsockname()[1]
        self.origin = f'http://127.0.0.1:{self.port}'

    def start(self, **env_overrides):
        env = {
            **{k: v for k, v in os.environ.items() if not k.startswith('RCLONE_')},
            'HOME': str(self.home), 'USERPROFILE': str(self.home),
            'LOCALAPPDATA': str(self.home), 'APPDATA': str(self.home), 'PATH': str(self.home),
            'WEVIA_CLAUDE_CLI': str(self.home / 'fixture-claude'),
            'WEVIA_CLAUDE_STATE': str(self.state.parent / 'claude-console'),
            'CLAUDE_CONFIG_DIR': str(self.home / '.claude'), 'CODEX_HOME': str(self.home / '.codex'),
            'RCLONE_CONFIG': str(self.home / 'rclone.conf'), 'WEVIA_LOOPBACK_PORT': str(self.port),
            **env_overrides,
        }
        self.child = subprocess.Popen(
            [self.exe, 'serve', '--state', str(self.state)], cwd=self.home, env=env,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        self.cleanup(self.reap)

    def reap(self):
        if self.child.poll() is None:
            (self.state / f'node-stop-{self.child.pid}').touch()
            try:
                self.child.wait(timeout=8)
            except subprocess.TimeoutExpired:
                self.child.kill()
        self.child.wait(timeout=8)

    def request(self, method, path, body=None, headers=None):
        conn = HTTPConnection('127.0.0.1', self.port, timeout=3)
        try:
            conn.request(method, path, body, headers or {})
            res = conn.getresponse()
            return res.status, res.read()
        finally:
            conn.close()

    def await_get(self, path, status, matches=lambda data: True):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline and self.child.poll() is None:
            try:
                code, data = self.request('GET', path)
                if code == status and matches(data):
                    return data
            except OSError:
                pass
            time.sleep(.04)
        raise AssertionError(f'{path} did not return the expected {status} response, exit={self.child.poll()}')

    def action(self, op, token):
        status, body = self.request(
            'POST', '/api/nodes', json.dumps(op),
            {'Content-Type': 'application/json', 'Origin': self.origin, 'X-Workbench-Node': token},
        )
        return status, json.loads(body)

    def transport(self, endpoint):
        ssh = socket.socket()
        self.cleanup(ssh.close)
        ssh.bind(('127.0.0.1', 0))
        ssh.listen(2)
        settings = {'port': ssh.getsockname()[1], 'enabled': True}
        (self.state / 'receiver.json').write_text(json.dumps(settings), encoding='utf-8')
        (self.state / 'ssh_ed25519').write_text('fixture', encoding='utf-8')
        (self.state / 'known_hosts').write_text('# synthetic host-key store\n', encoding='utf-8')
        pigeons = self.state / 'pigeons'
        pigeons.write_text(
            '#!/bin/sh\n'
            'case "$1" in\n'
            '  version) echo "pigeons v0.2.4" ;;\n'
            f'  roost) echo "roost is running! id: {endpoint}"; echo "fixture pid $$"; exec /bin/sleep 60 ;;\n'
            '  *) exit 1 ;;\n'
            'esac\n', encoding='utf-8',
        )
        pigeons.chmod(0o700)

    def serve_agent_component(self):
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
        import errno
        import pwd
        import threading

        capability = 'agent.claude-code.console'
        manifest = Path(__file__).resolve().parents[1] / 'wevia-capabilities.json'
        definition = json.loads(manifest.read_text(encoding='utf-8'))[capability]
        health = {'app': definition['application'], 'owner': pwd.getpwuid(os.getuid()).pw_name,
                  'state': str(self.state.parent / 'claude-console'), 'root': str(self.app),
                  'version': '1.2.3', 'native_history': True}

        class Component(BaseHTTPRequestHandler):
            # The next package test must bind this exact port without reuse.
            # Let each client close its framed response connection first.
            protocol_version = 'HTTP/1.1'

            def do_GET(self):
                if self.path == '/health':
                    result = health
                elif self.path == '/api/projects':
                    result = {'projects': [{'id': 'target-project'}], 'csrf': 'synthetic-token'}
                else:
                    self.send_error(404)
                    return
                payload = json.dumps(result).encode()
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *unused):
                pass

        # The component port is part of the real capability manifest. Never
        # connect to an unrelated service if it already occupies that port.
        try:
            component = ThreadingHTTPServer(('127.0.0.1', definition['port']), Component)
        except OSError as error:
            if error.errno == errno.EADDRINUSE:
                raise unittest.SkipTest('the fixture needs the published Claude component port') from error
            raise
        # server_close waits for the clients' handlers after both nodes exit.
        component.daemon_threads = False

        def check_port_released():
            with socket.socket() as listener:
                listener.bind(component.server_address)

        self.cleanup(check_port_released)
        self.cleanup(component.server_close)
        worker = threading.Thread(target=component.serve_forever)
        worker.start()
        self.cleanup(worker.join)
        self.cleanup(component.shutdown)
        cli = self.home / 'fixture-claude'
        cli.write_text("#!/bin/sh\nif [ \"$1\" = --version ]; then echo fixture; else echo '{\"loggedIn\":true}'; fi\n",
                       encoding='utf-8')
        cli.chmod(0o700)
        return capability

    def forward_to(self, target, sftp_server=None):
        from tests.test_wevia_capabilities import SSH_FIXTURE

        # The two nodes share a loopback address and therefore need different
        # ports. Stand in for ssh -W and translate only the forwarded HTTP Host.
        # Pairings, HTTP authorization, directory exchange and operations run
        # through the release binaries on both ends.
        relay = self.home / 'ssh'
        forward = """from pathlib import Path
import os, pwd, sys
config = Path(sys.argv[sys.argv.index('-F') + 1]).read_text().splitlines()
owner = pwd.getpwuid(os.getuid()).pw_name
if '    HostName ' + 'b' * 64 not in config or '    User ' + owner not in config:
    sys.exit(2)
"""
        forward += f"if '-L' in sys.argv:\n    exec({SSH_FIXTURE!r})\n    sys.exit(0)\n"
        if sftp_server:
            forward += ("if 'storage-helper' in sys.argv[-1]:\n"
                        "    Path(__file__).with_suffix('.helper').touch()\n"
                        "if '-s' in sys.argv and sys.argv[-1] == 'sftp':\n"
                        "    with Path(__file__).with_suffix('.sftp').open('a') as log: log.write('sftp\\n')\n"
                        f"    os.execv({str(sftp_server)!r}, ['sftp-server', '-d', {str(target.home)!r}])\n")
        relay.write_text(f'#!{sys.executable}\nTARGET_PORT = {target.port}\n' + forward + r'''
from http.client import HTTPConnection, parse_headers

if '-W' not in sys.argv:
    sys.exit(2)
trace = Path(__file__).with_suffix('.starts')
with trace.open('a') as log:
    log.write('channel\n')
peer = HTTPConnection('127.0.0.1', TARGET_PORT, timeout=5)
src, dst = sys.stdin.buffer, sys.stdout.buffer
while line := src.readline():
    method, path, _ = line.decode().split()
    headers = parse_headers(src)
    body = src.read(int(headers.get('Content-Length', '0'))) or None
    headers.replace_header('Host', f'127.0.0.1:{TARGET_PORT}')
    peer.request(method, path, body, dict(headers))
    response = peer.getresponse()
    payload = response.read()
    dst.write(f'HTTP/1.1 {response.status} {response.reason}\r\nContent-Length: {len(payload)}\r\n\r\n'.encode())
    dst.write(payload)
    dst.flush()
''', encoding='utf-8')
        relay.chmod(0o700)
        return relay.with_suffix('.starts')


class NativeHttpTest(NodeFixture, unittest.TestCase):
    def setUp(self):
        self.prepare(self.addCleanup)

    @unittest.skipUnless(os.name == 'nt', 'Windows named-pipe management')
    def test_windows_pipe_relay_keeps_http_and_target_checks(self):
        import base64

        # Exercise paths containing cmd metacharacters as well as spaces.
        self.home = self.home / 'profile & !fixture!'
        self.home.mkdir()
        (self.state / 'updates/current.json').write_text(
            json.dumps({'slot': self.slot, 'version': '1.2.3'}), encoding='utf-8')
        self.start()
        info = self.await_get('/api/node-info', 200, lambda body:
                              'node.management.windows-pipe.v2' in json.loads(body)['capabilities'])
        self.assertIn('node.management.windows-pipe.v1', json.loads(info)['capabilities'])
        locator = self.home / 'ClaudeWorkbench' / f'node-management-{self.port}.json'

        script = Path(__file__).resolve().parents[1] / 'terminal-prototype/src/peer_control/owner-pipe.ps1'
        command = script.read_text(encoding='utf-8').replace('__PORT__', str(self.port))
        encoded = base64.b64encode(command.encode('utf-16le')).decode('ascii')
        powershell = Path(os.environ['SystemRoot']) / 'System32/WindowsPowerShell/v1.0/powershell.exe'
        v1 = [powershell, '-NoLogo', '-NoProfile', '-NonInteractive', '-EncodedCommand', encoded]
        v2 = script.with_name('owner-pipe-v2.cmd').read_text().strip().replace('__PORT__', str(self.port))
        env = {**os.environ, 'LOCALAPPDATA': str(self.home), 'USERPROFILE': str(self.home)}

        def relay(cmd, path, method='POST', body=b'', headers=()):
            first = [f'{method} {path} HTTP/1.1', f'Host: 127.0.0.1:{self.port}',
                     'Connection: close', 'X-Wevia-Control: 1', f'Content-Length: {len(body)}', *headers]
            request = ('\r\n'.join(first) + '\r\n\r\n').encode('ascii') + body
            client = subprocess.run(cmd, env=env,
                                    input=request, capture_output=True, timeout=12)
            self.assertEqual(client.returncode, 0, client.stderr)
            self.assertTrue(client.stdout.startswith(b'HTTP/1.1 '), client.stdout[:100])
            status, _, payload = client.stdout.partition(b'\r\n\r\n')
            return int(status.split()[1]), json.loads(payload)

        headers = ('Content-Type: application/json', 'X-Wevia-Management: 1')
        body = json.dumps({'recipient': 'f' * 64, 'account': 'fixture',
                           'operation': 'status', 'params': {}}).encode('ascii')
        for name, cmd in [('v1', v1), ('v2', v2)]:
            with self.subTest(relay=name):
                self.assertEqual(relay(cmd, '/api/node-health', method='GET')[0], 403)
                self.assertEqual(relay(cmd, '/api/node-manage', body=b'{}')[0], 403)
                start = time.perf_counter()
                status, received = relay(cmd, '/api/node-manage', body=body, headers=headers)
                elapsed = (time.perf_counter() - start) * 1000
                self.assertEqual(status, 400, received)
                self.assertIn('身份不匹配', received['error'])
                print(f'Windows management relay {name} (local exec, no SSH): {elapsed:.1f} ms')
        # Windows OpenSSH supports both cmd.exe and a configured PowerShell as
        # the account's default shell; neither should consume or recode the HTTP.
        for shell in [f'cmd.exe /d /c {v2}', [powershell, '-NoProfile', '-NonInteractive', '-Command', v2]]:
            self.assertEqual(relay(shell, '/api/node-manage', body=body, headers=headers)[0], 400)
        # A desktop may redirect LocalAppData while SSH only sets USERPROFILE.
        env.pop('LOCALAPPDATA')
        self.assertEqual(relay(v2, '/api/node-manage', body=body, headers=headers)[0], 400)
        self.reap()
        self.assertFalse(locator.exists())
        native_home = self.home / 'AppData/Local/ClaudeWorkbench'
        self.assertFalse((native_home / locator.name).exists())
        self.assertFalse((native_home / f'Wevia management-{self.port}.exe').exists())

    def check_relay_rejection(self, suffix):
        locator = self.home / 'AppData/Local/ClaudeWorkbench' / f'node-management-{self.port}.json'
        locator.parent.mkdir(parents=True, exist_ok=True)
        locator.write_text(json.dumps({'pipe': suffix}), encoding='utf-8')
        client = subprocess.run([self.exe, '__owner-pipe-relay', str(self.port)],
                                env={**os.environ, 'USERPROFILE': str(self.home)},
                                input=b'fixture', capture_output=True, timeout=8)
        self.assertNotEqual(client.returncode, 0)
        self.assertEqual(client.stdout, b'')
        return client.stderr.decode('utf-8')

    @unittest.skipUnless(os.name == 'nt', 'Windows named-pipe management')
    def test_native_relay_rejects_invalid_locator_without_output(self):
        self.assertIn('定位信息无效', self.check_relay_rejection('a' * 21 + '/'))

    @unittest.skipUnless(os.name == 'nt', 'Windows named-pipe management')
    def test_native_relay_rejects_another_owner_without_output(self):
        import ctypes
        from ctypes import wintypes
        import secrets

        class SecurityAttributes(ctypes.Structure):
            _fields_ = [('size', wintypes.DWORD), ('descriptor', wintypes.LPVOID), ('inherit', wintypes.BOOL)]

        advapi = ctypes.WinDLL('advapi32', use_last_error=True)
        kernel = ctypes.WinDLL('kernel32', use_last_error=True)
        descriptor = wintypes.LPVOID()
        # An elevated runner may assign the Administrators group as owner.
        # The caller still has access, so rejection specifically tests the SID.
        self.assertTrue(advapi.ConvertStringSecurityDescriptorToSecurityDescriptorW(
            'O:BAD:P(A;;GA;;;BA)', 1, ctypes.byref(descriptor), None))
        self.addCleanup(kernel.LocalFree, descriptor)
        security = SecurityAttributes(ctypes.sizeof(SecurityAttributes), descriptor, False)
        suffix = secrets.token_urlsafe(16)
        kernel.CreateNamedPipeW.restype = wintypes.HANDLE
        pipe = kernel.CreateNamedPipeW(r'\\.\pipe\wevia-manage-' + suffix, 3, 8, 1, 1024, 1024,
                                       0, ctypes.byref(security))
        if pipe == wintypes.HANDLE(-1).value:
            err = ctypes.get_last_error()
            if err in (5, 1307, 1314):
                self.skipTest('requires permission to set a different pipe owner')
            raise ctypes.WinError(err)
        self.addCleanup(kernel.CloseHandle, wintypes.HANDLE(pipe))
        self.assertIn('所有者不匹配', self.check_relay_rejection(suffix))

    @unittest.skipUnless(os.name == 'nt', 'Windows exclusive TCP binding')
    def test_exclusive_fixed_port_restarts_after_client_reads_the_complete_response(self):
        self.start()
        self.await_get('/api/node-health', 200)
        with socket.socket() as rival:
            rival.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            with self.assertRaises(OSError):
                rival.bind(('127.0.0.1', self.port))
        # A framed response remains complete even if read after stop begins.
        conn = HTTPConnection('127.0.0.1', self.port, timeout=5)
        try:
            conn.request('GET', '/api/node-health')
            response = conn.getresponse()
            (self.state / f'node-stop-{self.child.pid}').touch()
            time.sleep(.1)
            self.assertEqual(json.loads(response.read())['version'], '1.2.3')
        finally:
            conn.close()
        self.assertEqual(self.child.wait(5), 0)
        self.start()
        self.await_get('/api/node-health', 200)

    def test_trial_activation_control_pool_and_panel_stream(self):
        # A user can offer Codex from ~/.local/bin without having it on PATH or
        # being logged in for delegation. This fixture is never executed.
        local_bin = self.home / '.local/bin'
        local_bin.mkdir(parents=True)
        cli = local_bin / ('codex.exe' if os.name == 'nt' else 'codex')
        cli.write_bytes(b'synthetic CLI')
        cli.chmod(0o700)
        (self.state / 'providers.json').write_text('["agent.codex"]', encoding='utf-8')
        self.start()
        health = json.loads(self.await_get('/api/node-health', 200))
        self.assertEqual(set(health), {'protocol', 'version', 'state_id', 'endpoint'})
        self.assertEqual(self.request('GET', '/api/node-info')[0], 503)
        self.assertEqual(self.request('GET', '/')[0], 503)

        pointer = self.state / 'updates/current.json'
        pointer.write_text(json.dumps({'slot': self.slot, 'version': '1.2.3'}), encoding='utf-8')
        panel = json.loads(self.await_get('/api/nodes', 200))
        csrf = panel['csrf']
        self.assertEqual(self.request('GET', '/'), (200, b'fixture panel'))
        self.assertEqual(self.request('GET', '/', headers={'Host': 'invalid.example'})[0], 403)
        self.assertEqual(self.action({'action': 'exit-node'}, 'invalid')[0], 403)

        self.assertIn('agent.codex', panel['local']['capabilities'])
        self.assertNotIn('agent.codex.delegate', panel['local']['capabilities'])

        def manage(operation):
            status, value = self.action({'action': 'node-manage', 'endpoint': 'local',
                                         'operation': operation, 'params': {}}, csrf)
            self.assertEqual(status, 200, value)
            return value

        status = manage('status')
        self.assertEqual(status['name'], panel['local']['name'])
        self.assertEqual(status['capabilities'], panel['local']['capabilities'])
        self.assertEqual(status['custom_name'], panel['custom_name'])
        self.assertEqual(manage('config'), {
            'peers': [], 'port': panel['local']['ssh_port'], 'running': panel['local']['running'],
            'message': panel['message'], 'busy': panel['busy'],
        })

        ctrl = HTTPConnection('127.0.0.1', self.port, timeout=3)
        self.addCleanup(ctrl.close)
        for _ in range(2):
            ctrl.request('GET', '/api/node-info', headers={'X-Wevia-Control': '1'})
            res = ctrl.getresponse()
            self.assertEqual(json.loads(res.read())['control_version'], 1)
            self.assertFalse(res.will_close)

        stream = HTTPConnection('127.0.0.1', self.port, timeout=8)
        self.addCleanup(stream.close)
        stream.request('GET', '/api/nodes-events')
        events = stream.getresponse()
        self.addCleanup(events.close)
        self.assertEqual(events.status, 200)

        def event(kind):
            while line := events.readline():
                if line == b'event: ' + kind + b'\n':
                    return json.loads(events.readline()[6:])
            self.fail('missing SSE frame')

        self.assertEqual(event(b'snapshot')['csrf'], csrf)
        name = '合成节点'
        self.assertEqual(self.action({'action': 'rename-node', 'name': name}, csrf), (200, {'accepted': True}))
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            patch = event(b'patch')
            if patch.get('custom_name') == name:
                self.assertNotIn('csrf', patch)
                break
        else:
            self.fail('missing renamed panel')
        self.assertEqual(self.action({'action': 'exit-node'}, csrf), (200, {'accepted': True}))
        self.assertEqual(self.child.wait(timeout=12), 0)
        self.assertFalse((self.state / 'node.pid').exists())

    @unittest.skipIf(os.name == 'nt', 'Unix receivers restart with the candidate node')
    def test_candidate_recovers_enabled_receiver_before_promotion(self):
        endpoint = 'b' * 64
        self.transport(endpoint)
        self.start()
        self.await_get('/api/node-health', 200, lambda data: json.loads(data)['endpoint'] == endpoint)
        self.assertEqual(self.request('GET', '/api/nodes')[0], 503)
        lines = (self.state / 'roost.out').read_text(encoding='utf-8').splitlines()
        pid = int(next(s.removeprefix('fixture pid ') for s in lines if s.startswith('fixture pid ')))
        (self.state / f'node-stop-{self.child.pid}').touch()
        self.assertEqual(self.child.wait(timeout=12), 0)
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def pair_nodes(self, target, capability=None, sftp_server=None):
        source_id, target_id = 'a' * 64, 'b' * 64
        for node, endpoint, name in [(target, target_id, 'target'), (self, source_id, 'source')]:
            node.transport(endpoint)
            (node.state / 'device.json').write_text(json.dumps({'name': name}), encoding='utf-8')
            (node.state / 'updates/current.json').write_text(
                json.dumps({'version': '1.2.3', 'slot': node.slot}), encoding='utf-8')
            node.start()
            node.await_get('/api/node-health', 200, lambda data: json.loads(data)['endpoint'] == endpoint)

        if capability:
            target.await_get('/api/node-info', 200, lambda data: capability in json.loads(data)['capabilities'])

        connections = self.forward_to(target, sftp_server)
        panel = json.loads(self.await_get('/api/nodes', 200))
        token = panel['csrf']

        def action(**params):
            code, value = self.action(params, token)
            self.assertEqual(code, 200, value)
            return value

        def manage(endpoint, operation, params=None, connection=None):
            return action(action='node-manage', endpoint=endpoint, operation=operation,
                          params=params or {}, connection=connection)

        owner = manage('local', 'status')['owner']
        action(action='save', endpoint=target_id, ssh_user=owner, name='saved target')

        def connected(data):
            return any(((peer.get('result') or {}).get('node') or {}).get('control_version') == 1
                       for peer in json.loads(data)['peers'])

        paired = json.loads(self.await_get('/api/nodes', 200, connected))
        connection = next(s['connection'] for s in paired['storage_devices'] if s['id'] == 'peer/' + target_id)
        return action, manage, connection, connections

    @unittest.skipUnless(os.name == 'posix', 'Unix test transport executable')
    def test_two_nodes_route_management_storage_records_and_mcp_directory(self):
        target = NodeFixture()
        target.prepare(self.addCleanup)
        capability = target.serve_agent_component()
        source_id, target_id = 'a' * 64, 'b' * 64
        _, manage, connection, connections = self.pair_nodes(target, capability)
        self.assertEqual(manage(target_id, 'status', connection=connection)['name'], 'target')
        manage(target_id, 'rename', {'name': 'renamed target'}, connection)
        self.assertEqual(manage(target_id, 'status', connection=connection)['name'], 'renamed target')
        self.assertEqual(manage('local', 'status')['name'], 'source')

        job = '1' * 32
        records = target.state / 'storage-transfers' / job
        records.mkdir(parents=True)
        (records / 'job.json').write_text(json.dumps({'id': job, 'phase': 'complete'}), encoding='utf-8')
        (records / 'transfer.log').write_text('target result', encoding='utf-8')
        self.assertEqual([row['id'] for row in manage(target_id, 'transfer-list', connection=connection)['jobs']], [job])
        self.assertEqual(manage(target_id, 'transfer-log', {'job': job}, connection)['text'], 'target result')
        self.assertEqual(manage('local', 'transfer-list')['jobs'], [])

        for node in (self, target):
            code, data = node.request('POST', '/mcp', json.dumps({
                'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
                'params': {'name': 'list_capabilities', 'arguments': {}},
            }), {'Content-Type': 'application/json'})
            self.assertEqual(code, 200)
            result = json.loads(data)['result']
            self.assertFalse(result['isError'], result)
            self.assertEqual({d['id'] for d in result['structuredContent']['devices']}, {source_id, target_id})
        # Enter through public MCP on the sender, then use its authenticated
        # component tunnel to read the paired target's synthetic Agent data.
        code, raw = self.request('POST', '/mcp', json.dumps({
            'jsonrpc': '2.0', 'id': 2, 'method': 'tools/call',
            'params': {'name': 'call_capability', 'arguments': {'device': target_id, 'capability': capability,
                                                                'operation': 'projects', 'arguments': {}}},
        }), {'Content-Type': 'application/json'})
        self.assertEqual(code, 200)
        result = json.loads(raw)['result']
        self.assertFalse(result['isError'], result)
        self.assertEqual(result['structuredContent'], {'projects': [{'id': 'target-project'}]})
        self.assertEqual(connections.read_text().splitlines(), ['channel'])

    @unittest.skipUnless(os.name == 'posix' and os.environ.get('WEVIA_TEST_PAIRED_RCLONE'),
                         'runs with the packaged Rclone and Unix OpenSSH SFTP subsystem')
    def test_native_node_browses_and_copies_paired_sftp_bytes(self):
        target = NodeFixture()
        target.prepare(self.addCleanup)
        rclone = Path(os.environ['WEVIA_TEST_PAIRED_RCLONE']).resolve(strict=True)
        sftp_server = next((path for path in map(Path, ['/usr/lib/openssh/sftp-server',
                                                         '/usr/libexec/sftp-server'])
                            if path.is_file()), None)
        self.assertIsNotNone(sftp_server, 'OpenSSH SFTP subsystem is required')
        for node in (self, target):
            (node.home / 'rclone').symlink_to(rclone)
            (node.home / 'rclone.conf').touch()
        action, _, connection, _ = self.pair_nodes(target, capability='storage.peer-transfer.v1', sftp_server=sftp_server)

        directory = target.home / 'shared'
        directory.mkdir()
        payload = b'paired fixture\x00\r\n\xff'
        remote_file = directory / 'source.bin'
        remote_file.write_bytes(payload)
        nested = directory / 'nested'
        nested.mkdir()
        (nested / 'second.bin').write_bytes(b'second entry')
        bound = {'source': 'peer/' + 'b' * 64, 'connection': connection}
        listing = action(action='storage-browse', location={**bound, 'path': str(directory)})
        self.assertEqual({item['name'] for item in listing['entries']}, {'source.bin', 'nested'})
        handshakes = self.home / 'ssh.sftp'
        self.assertEqual(handshakes.read_text().splitlines(), ['sftp'])
        second = action(action='storage-browse', location={**bound, 'path': str(nested)})
        self.assertEqual([item['name'] for item in second['entries']], ['second.bin'])
        self.assertEqual(handshakes.read_text().splitlines(), ['sftp'])

        destination = self.home / 'received'
        destination.mkdir()
        # Resolve the *server's* account-relative directory link for reservations.
        # The Rclone display path and the sender's working directory both differ.
        (target.home / 'shortcut').symlink_to(directory, target_is_directory=True)
        job = action(action='storage-copy', source={**bound, 'path': 'shortcut/source.bin'},
                     destination={'source': 'local', 'path': str(destination)}, directory=False)['job']
        receipt = json.loads((self.state / 'storage-transfers' / job / 'job.json').read_bytes())
        expected = str(remote_file.resolve())
        if sys.platform == 'darwin':
            import unicodedata
            expected = unicodedata.normalize('NFD', expected).casefold()
        self.assertEqual(receipt['source_identity'], ['sftp:' + bound['source'], expected])
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            row = next(row for row in action(action='storage-status')['jobs'] if row['id'] == job)
            if row['phase'] != 'running':
                break
            time.sleep(.05)
        self.assertEqual(row['phase'], 'complete', row.get('error'))
        self.assertGreater(len(handshakes.read_text().splitlines()), 1)
        self.assertEqual((destination / 'source.bin').read_bytes(), payload)
        self.assertEqual(remote_file.read_bytes(), payload)

        # A package-sized directory is otherwise eligible for the archive helper.
        # File-based local backend options must keep uploads on Rclone as well.
        upload = self.home / 'upload'
        upload.mkdir()
        for i in range(128):
            (upload / f'{i}.txt').write_bytes(b'fixture')
        (self.home / 'rclone.conf').write_text('[local]\ntype = local\ncopy_links = true\n')
        job = action(action='storage-copy', source={'source': 'local', 'path': str(upload)},
                     destination={**bound, 'path': str(directory)}, directory=True)['job']
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            row = next(row for row in action(action='storage-status')['jobs'] if row['id'] == job)
            if row['phase'] != 'running':
                break
            time.sleep(.05)
        self.assertEqual(row['phase'], 'complete', row.get('error'))
        self.assertEqual(len(list((directory / upload.name).glob('*.txt'))), 128)
        self.assertFalse((self.home / 'ssh.helper').exists(), 'custom local options require the Rclone path')
