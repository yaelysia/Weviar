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

    def start(self):
        env = {
            **{k: v for k, v in os.environ.items() if not k.startswith('RCLONE_')},
            'HOME': str(self.home), 'USERPROFILE': str(self.home),
            'LOCALAPPDATA': str(self.home), 'APPDATA': str(self.home), 'PATH': str(self.home),
            'WEVIA_CLAUDE_CLI': str(self.home / 'fixture-claude'),
            'WEVIA_CLAUDE_STATE': str(self.state.parent / 'claude-console'),
            'CLAUDE_CONFIG_DIR': str(self.home / '.claude'), 'CODEX_HOME': str(self.home / '.codex'),
            'RCLONE_CONFIG': str(self.home / 'rclone.conf'), 'WEVIA_LOOPBACK_PORT': str(self.port),
            'WORKBENCH_TERMINAL_HOME': str(self.home / 'terminal-fixture'),
        }
        fixture_codex = self.home / 'codex'
        if fixture_codex.is_file():
            env['WORKBENCH_CODEX'] = str(fixture_codex)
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

    def request(self, method, path, body=None, headers=None, timeout=3):
        conn = HTTPConnection('127.0.0.1', self.port, timeout=timeout)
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

    def mcp(self, name, args=None, *, path='/mcp', bearer=None, error=False):
        headers = {'Content-Type': 'application/json'}
        if bearer is not None:
            headers['Authorization'] = 'Bearer ' + bearer
        status, body = self.request('POST', path, json.dumps({
            'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
            'params': {'name': name, 'arguments': args or {}},
        }), headers, timeout=75)
        if status != 200:
            raise AssertionError((status, body))
        result = json.loads(body)['result']
        if result['isError'] != error:
            raise AssertionError(result)
        return result['structuredContent']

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
                  'version': '1.2.3', 'native_history': True, 'native_rename': True,
                  'native_fork': True, 'extended_operations': True, 'github_watch_operations': True}
        import github_events
        from urllib.parse import urlparse, parse_qs
        watch_state = self.state.parent / 'webhook-fixture'
        watch_state.mkdir()
        (watch_state/github_events.CONFIG).write_text(json.dumps({'owner/project':{
            'repository_id':123,'secret':'synthetic-signing-key','events':['pull_request']}}),encoding='utf-8')
        store = github_events.Store(watch_state)
        self.github_store=store

        class Component(BaseHTTPRequestHandler):
            # The next package test must bind this exact port without reuse.
            # Let each client close its framed response connection first.
            protocol_version = 'HTTP/1.1'

            def do_GET(self):
                if self.path == '/health':
                    result = health
                elif self.path == '/api/projects':
                    result = {'projects': [{'id': 'target-project'}], 'csrf': 'synthetic-token'}
                elif self.path == '/api/sessions?id=target-project':
                    result = {'sessions': [{'session_id': 'synthetic-session'}]}
                elif self.path.startswith('/api/tool-image?'):
                    payload = b'\x89PNG\r\n\x1a\nfixture'
                    self.send_response(200)
                    self.send_header('Content-Type', 'image/png')
                    self.send_header('Content-Length', str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    return
                elif self.path.startswith('/api/models?'):
                    result = {'model_catalog': {'models': [{'value':'fixture'}]}}
                elif urlparse(self.path).path in ('/api/github-receiver','/api/github-watches','/api/github-watch','/api/github-watch-events'):
                    path=urlparse(self.path)
                    q=parse_qs(path.query)
                    if path.path=='/api/github-receiver':
                        result={'running':True,**store.public_configuration()}
                    elif path.path=='/api/github-watches':
                        result=store.owner_list(int(q['cursor'][0]),int(q['limit'][0]))
                    elif path.path=='/api/github-watch':
                        result=store.owner_status(q['task_id'][0])
                    else:
                        result=store.owner_events(q['task_id'][0],int(q['offset'][0]),int(q['limit'][0]))
                else:
                    self.send_error(404)
                    return
                payload = json.dumps(result).encode()
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                if self.path == '/api/runtime-apply':
                    valid = (self.headers.get('X-Workspace-Token') == 'synthetic-token' and
                             self.headers.get('Origin') == 'http://' + self.headers.get('Host') and
                             request == {'id':'target-project','session':'synthetic-session',
                                         'settings':{'model':'fixture','effort':'high'}})
                    payload = json.dumps({'runtime':{'applied':request['settings']}} if valid else {'error':'invalid settings'}).encode()
                    self.send_response(200 if valid else 400)
                    self.send_header('Content-Type','application/json')
                    self.send_header('Content-Length',str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    return
                if self.path in ('/api/github-watch','/api/github-watch-owner-cancel','/api/github-receiver-start'):
                    valid=(self.headers.get('X-Workspace-Token')=='synthetic-token'
                           and self.headers.get('Origin')=='http://'+self.headers.get('Host'))
                    if not valid:
                        result={'error':'invalid csrf'}
                    elif self.path=='/api/github-watch':
                        valid=(request.pop('id')=='target-project' and request.pop('session')=='synthetic-session')
                        if valid:
                            receipt=store.submit('fixture-session','synthetic-session',request)
                            result=store.owner_status(receipt['taskId'])
                        else:
                            result={'error':'invalid session'}
                    elif self.path=='/api/github-watch-owner-cancel':
                        result={'accepted':True,'record':store.owner_cancel(request['task_id'])}
                    else:
                        result={'running':True,**store.public_configuration()}
                    payload=json.dumps(result).encode()
                    self.send_response(200 if valid else 400)
                    self.send_header('Content-Type','application/json')
                    self.send_header('Content-Length',str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    return
                if self.path != '/mcp/fixture-session' or self.headers.get('Authorization') != 'Bearer synthetic-session-token':
                    # Frame rejected responses without actively closing the server
                    # socket: on macOS server-side TIME_WAIT blocks the subsequent
                    # package fixture's fixed-port bind even after server_close.
                    self.send_response(401)
                    self.send_header('Content-Length', '0')
                    self.end_headers()
                    return
                method=request.get('method')
                if method=='server/discover':
                    result={'capabilities':{'tools':{}},'_meta':{'wevia/toolsetRevision':'a'*64}}
                elif method=='tools/list':
                    result={'tools':[github_events.TOOL]}
                elif method=='tasks/get':
                    result=store.status('fixture-session','synthetic-session',request['params']['taskId'])
                else:
                    self.send_response(400)
                    self.send_header('Content-Length','0')
                    self.end_headers()
                    return
                payload=json.dumps({'jsonrpc':'2.0','id':request['id'],'result':result}).encode()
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

    def start_terminal_fixture(self):
        # Real account-local persistent service, isolated from other fixtures.
        data = self.home / '.local/share/claude-workbench'
        installed = data / 'terminal/workbench-terminal'
        installed.parent.mkdir(parents=True, mode=0o700)
        helper = data / 'bin/workbench'
        helper.parent.mkdir(parents=True)
        release = Path(__file__).resolve().parents[1] / 'terminal-prototype/target/release'
        shutil.copy2(release / 'workbench-terminal', installed)
        shutil.copy2(release / 'workbench', helper)
        env = {**os.environ, 'HOME': str(self.home), 'SHELL': '/bin/sh',
               'WORKBENCH_TERMINAL_HOME': str(self.home / 'terminal-fixture')}
        server = subprocess.Popen([installed, 'serve'], env=env, cwd=self.home,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        def stop():
            if server.poll() is None:
                server.terminate()
                try:
                    server.wait(5)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait(5)
        self.cleanup(stop)
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if (self.home / 'terminal-fixture/server.info').is_file():
                return
            if server.poll() is not None:
                raise AssertionError(f'terminal fixture exited: {server.returncode}')
            time.sleep(.05)
        raise AssertionError('terminal fixture did not start')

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
        target_env = {'HOME': str(target.home), 'SHELL': '/bin/sh',
                      'WORKBENCH_TERMINAL_HOME': str(target.home / 'terminal-fixture')}
        if (target.home / 'codex').is_file():
            target_env['WORKBENCH_CODEX'] = str(target.home / 'codex')
        helper = str(target.home / '.local/share/claude-workbench/bin/workbench')
        forward += (f"target_env = {{**os.environ, **{target_env!r}}}\n"
                    f"if sys.argv[-1].endswith(' terminal-rpc'):\n    os.execve({helper!r}, [{helper!r}, 'terminal-rpc'], target_env)\n"
                    "if sys.argv[-1] == \"printf raw-fixture; exit 6\":\n"
                    "    os.execve('/bin/sh', ['/bin/sh', '-c', sys.argv[-1]], target_env)\n")
        if sftp_server:
            forward += ("if sys.argv[-2:] == ['-s', 'sftp']:\n"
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

    def test_m0_catalog_and_local_device_without_optional_adapters(self):
        (self.state / 'updates/current.json').write_text(
            json.dumps({'slot': self.slot, 'version': '1.2.3'}), encoding='utf-8')
        self.start()
        self.await_get('/api/nodes', 200)
        code, data = self.request('POST', '/mcp', json.dumps({
            'jsonrpc': '2.0', 'id': 1, 'method': 'tools/list',
        }), {'Content-Type': 'application/json'})
        self.assertEqual(code, 200)
        tools = {tool['name']: tool for tool in json.loads(data)['result']['tools']}
        self.assertEqual(set(tools), {'list_capabilities', 'describe_capability', 'call_capability',
                                    'list_devices', 'get_device_status', 'get_system_resources',
                                    'list_storage_sources', 'browse_files',
                                    'list_claude_projects', 'list_claude_sessions',
                                    'list_agent_providers', 'get_environment', 'list_processes',
                                    'copy_files', 'list_transfers', 'get_transfer_results',
                                    'cancel_transfer', 'get_transfer_log',
                                    'run_command', 'list_terminals', 'create_terminal', 'read_terminal',
                                    'write_terminal', 'close_terminal', 'start_background_command',
                                    'list_tasks', 'get_task', 'get_task_output', 'cancel_task',
                                    'delegate_to_codex', 'list_codex_models', 'list_codex_devices', 'respond_to_task',
                                    'wait_for_github_event'})
        listing = self.mcp('list_devices', {'include': ['resources'], 'paired_only': True})
        self.assertEqual(listing['total'], 1)
        local = listing['devices'][0]
        self.assertTrue(local['local'])
        self.assertEqual(local['connection_state'], 'local')
        self.assertIn('resources', local)
        self.assertEqual(self.mcp('get_device_status', {'device': 'local'})['id'], local['id'])
        resources = self.mcp('get_system_resources', {'device': 'local'})
        self.assertEqual(resources['device'], local['id'])
        self.assertTrue(resources['accepted'])
        self.assertIn('resources', resources)
        sources = self.mcp('list_storage_sources')
        self.assertIn('local', {row['id'] for row in sources['sources']})
        query = self.mcp('list_capabilities', {'query': '云盘容量', 'detail': 'schema', 'limit': 1})
        self.assertEqual(query['matches'][0]['id'], 'storage.cloud.capacity')
        self.assertEqual(set(query['matches'][0]['inputSchema']['required']), {'device', 'remote'})
        schema = self.mcp('describe_capability', {'id': 'storage.directory.browse'})['operations'][0]['inputSchema']
        self.assertEqual(schema, tools['browse_files']['inputSchema'])
        self.assertIn('error', self.mcp('browse_files', {'location': {'source': 'local'}}, error=True))
        self.assertIn('error', self.mcp('call_capability', {'id': 'future.not.implemented'}, error=True))
        code, _ = self.request('POST', '/mcp', json.dumps({
            'jsonrpc': '2.0', 'id': 1, 'method': 'tools/list',
        }), {'Content-Type': 'application/json', 'Origin': 'http://invalid.example'})
        self.assertEqual(code, 403)

    def test_m1_existing_local_management_operations(self):
        (self.state / 'updates/current.json').write_text(
            json.dumps({'slot': self.slot, 'version': '1.2.3'}), encoding='utf-8')
        self.start()
        self.await_get('/api/nodes', 200)

        def capability(id, **arguments):
            return self.mcp('call_capability', {'id': id, 'arguments': arguments})

        status = capability('device.lifecycle.status', device='local')
        self.assertEqual(status['version'], '1.2.3')
        self.assertIn('owner', status)
        self.assertIn('resources', status)
        self.assertIn('tools', self.mcp('get_environment', {'device': 'local'}))
        self.assertIn('processes', self.mcp('list_processes', {'device': 'local', 'query': 'fixture'}))
        self.assertIn('agents', self.mcp('list_agent_providers', {'device': 'local'}))
        self.assertIn('supported', capability('system.power.get', device='local'))
        self.assertEqual(self.mcp('list_transfers', {'device': 'local'})['jobs'], [])
        self.assertTrue(capability('device.lifecycle.rename', device='local', name='M1 fixture')['accepted'])
        self.assertEqual(self.mcp('get_device_status', {'device': 'local'})['name'], 'M1 fixture')
        self.assertTrue(capability('device.connection.set_port', device='local', port=2222)['accepted'])
        config = capability('device.connection.get', device='local')
        self.assertEqual(config['port'], 2222)
        self.assertFalse(config['running'])
        self.assertIn('error', self.mcp('call_capability',
                      {'id': 'system.process.terminate', 'arguments': {
                          'device': 'local', 'pid': 1, 'identity': 'invalid'}}, error=True))
        self.assertIn('error', self.mcp('call_capability',
                      {'id': 'device.lifecycle.rename', 'arguments': {
                          'device': 'local', 'connection': 'stale', 'name': 'wrong'}}, error=True))
        self.assertEqual(self.mcp('get_device_status', {'device': 'local'})['name'], 'M1 fixture')

    @unittest.skipUnless(os.name == 'nt', 'Windows named-pipe management')
    def test_windows_pipe_relay_keeps_http_and_target_checks(self):
        import base64

        (self.state / 'updates/current.json').write_text(
            json.dumps({'slot': self.slot, 'version': '1.2.3'}), encoding='utf-8')
        self.start()
        self.await_get('/api/node-info', 200, lambda body:
                       'node.management.windows-pipe.v1' in json.loads(body)['capabilities'])
        locator = self.home / 'ClaudeWorkbench' / f'node-management-{self.port}.json'

        script = Path(__file__).resolve().parents[1] / 'terminal-prototype/src/peer_control/owner-pipe.ps1'
        command = script.read_text(encoding='utf-8').replace('__PORT__', str(self.port))
        encoded = base64.b64encode(command.encode('utf-16le')).decode('ascii')
        powershell = Path(os.environ['SystemRoot']) / 'System32/WindowsPowerShell/v1.0/powershell.exe'

        def relay(path, method='POST', body=b'', headers=()):
            first = [f'{method} {path} HTTP/1.1', f'Host: 127.0.0.1:{self.port}',
                     'Connection: close', 'X-Wevia-Control: 1', f'Content-Length: {len(body)}', *headers]
            request = ('\r\n'.join(first) + '\r\n\r\n').encode('ascii') + body
            client = subprocess.run([powershell, '-NoLogo', '-NoProfile', '-NonInteractive',
                                     '-EncodedCommand', encoded],
                                    env={**os.environ, 'LOCALAPPDATA': str(self.home)},
                                    input=request, capture_output=True, timeout=12)
            self.assertEqual(client.returncode, 0, client.stderr.decode('ascii', errors='replace'))
            status, _, payload = client.stdout.partition(b'\r\n\r\n')
            return int(status.split()[1]), json.loads(payload)

        headers = ('Content-Type: application/json', 'X-Wevia-Management: 1')
        self.assertEqual(relay('/api/node-health', method='GET')[0], 403)
        self.assertEqual(relay('/api/node-manage', body=b'{}')[0], 403)
        body = json.dumps({'recipient': 'f' * 64, 'account': 'fixture',
                           'operation': 'status', 'params': {}}).encode('ascii')
        status, received = relay('/api/node-manage', body=body, headers=headers)
        self.assertEqual(status, 400, received)
        self.assertIn('身份不匹配', received['error'])
        self.reap()
        self.assertFalse(locator.exists())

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
        health = json.loads(self.await_get('/api/node-info', 200))
        self.assertEqual(set(health), {'protocol', 'version', 'state_id', 'endpoint'})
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
        # Native MCP discovery distinguishes directly paired and gossip-only nodes.
        rows = self.mcp('list_devices', {'paired_only': True, 'include': ['resources']})['devices']
        self.assertEqual({row['id'] for row in rows}, {source_id, target_id})
        remote = self.mcp('get_device_status', {'device': target_id})
        self.assertTrue(remote['paired'])
        self.assertEqual(remote['connection_state'], 'online')
        self.assertEqual(remote['connection'], connection)
        # Bind remote mutations to the connection actually selected by the caller.
        for invalid in ({}, {'connection': 'stale'}):
            self.assertIn('error', self.mcp('call_capability', {
                'id': 'device.lifecycle.rename',
                'arguments': {'device': target_id, 'name': 'wrong', **invalid}}, error=True))
        self.assertEqual(manage(target_id, 'status', connection=connection)['name'], 'renamed target')
        self.assertTrue(self.mcp('call_capability', {
            'id': 'device.lifecycle.rename',
            'arguments': {'device': target_id, 'connection': connection, 'name': 'M1 target'}})['accepted'])
        self.assertEqual(manage(target_id, 'status', connection=connection)['name'], 'M1 target')
        transfers = self.mcp('list_transfers', {'device': target_id})
        self.assertEqual(transfers['owner_device'], target_id)
        self.assertEqual([row['id'] for row in transfers['jobs']], [job])
        self.assertEqual(self.mcp('get_transfer_log', {'device': target_id, 'job': job})['text'], 'target result')
        self.assertIn('error', self.mcp('cancel_transfer', {'owner_device': target_id, 'job': job}, error=True))
        self.assertTrue(self.mcp('cancel_transfer', {'owner_device': target_id, 'job': job,
                                                     'connection': connection})['accepted'])
        self.assertEqual(self.mcp('get_transfer_results', {'owner_device': target_id, 'job': job})['entries'], [])
        transfer = self.mcp('list_tasks', {'owner_device': target_id, 'kind': 'transfer'})['tasks'][0]
        self.assertEqual(transfer['task']['id'], job)
        self.assertEqual(self.mcp('get_task', {'task': transfer['task']})['phase'], 'complete')
        self.assertEqual(self.mcp('get_task_output', {'task': transfer['task'], 'stream': 'log'})['text'], 'target result')
        self.assertNotIn('connection', transfer['task'])
        management = target.state / 'management-jobs/codex'
        management.mkdir(parents=True, exist_ok=True)
        (management / 'status.json').write_text(json.dumps({'id': '2' * 32, 'phase': 'complete'}), encoding='utf-8')
        (management / 'job.log').write_text('synthetic install result', encoding='utf-8')
        jobs = self.mcp('list_tasks', {'owner_device': target_id, 'kind': 'management'})['tasks']
        managed = next(row for row in jobs if row['task']['category'] == 'codex')
        self.assertEqual(managed['operations'], ['get', 'output'])
        self.assertEqual(self.mcp('get_task_output', {'task': managed['task']})['text'], 'synthetic install result')
        (management / 'status.json').write_text(json.dumps({'id': '3' * 32, 'phase': 'complete'}), encoding='utf-8')
        self.assertIn('error', self.mcp('get_task', {'task': managed['task']}, error=True))
        shared = target.mcp('get_device_status', {'device': source_id})
        self.assertEqual(shared['connection_state'], 'unpaired')
        self.assertFalse(shared['paired'])
        self.assertIn('error', target.mcp('get_system_resources', {'device': source_id}, error=True))
        actual = self.mcp('call_capability', {'id': 'system.resources.get', 'arguments': {'device': target_id}})
        self.assertEqual(actual['device'], target_id)
        self.assertTrue(actual['accepted'])
        self.assertIn('resources', actual)
        self.assertEqual(self.mcp('list_claude_projects', {'device': target_id}), {'projects': [{'id': 'target-project'}]})
        args = {'device': target_id, 'id': 'target-project'}
        sessions = self.mcp('list_claude_sessions', args)
        self.assertEqual(sessions, {'sessions': [{'session_id': 'synthetic-session'}]})
        self.assertEqual(sessions, self.mcp('call_capability', {'id': 'agent.claude.sessions', 'arguments': args}))
        import base64
        models = self.mcp('call_capability', {'id':'agent.claude.models','arguments':args})
        self.assertEqual(models['model_catalog']['models'][0]['value'],'fixture')
        values = {**args,'session':'synthetic-session'}
        image = self.mcp('call_capability', {'id':'agent.claude.tool_image','arguments':{**values,'tool':'fixture'}})
        self.assertEqual(image['media_type'],'image/png')
        self.assertEqual(base64.b64decode(image['data']),b'\x89PNG\r\n\x1a\nfixture')
        changed = self.mcp('call_capability', {'id':'agent.claude.runtime_apply','arguments':{
            **values,'settings':{'model':'fixture','effort':'high'}}})
        self.assertEqual(changed['runtime']['applied'],{'model':'fixture','effort':'high'})
        self.assertIn('error',self.mcp('call_capability', {'id':'agent.claude.permission_mode','arguments':{
            **values,'request':{'subtype':'set_permission_mode','mode':'bypassPermissions'}}},error=True))
        # The paired component uses the real SQLite watch store. No watcher
        # is duplicated on the access node or bound to the temporary tunnel.
        receiver=self.mcp('call_capability',{'id':'event.github.receiver_status','arguments':{'device':target_id}})
        self.assertTrue(receiver['running'])
        self.assertNotIn('synthetic-signing-key',json.dumps(receiver))
        watch_args={**values,'connection':connection,'request_id':'a'*32,
                    'repo':'owner/project','event':'pull_request','mode':'continuous'}
        self.assertIn('error',self.mcp('wait_for_github_event',{**watch_args,'connection':'stale'},error=True))
        created=self.mcp('wait_for_github_event',watch_args)
        task=created['task']
        self.assertEqual(task['id'],'github_'+'a'*32)
        self.assertEqual(task['owner_device'],target_id)
        self.assertEqual(created['phase'],'waiting_event')
        self.assertEqual(self.mcp('wait_for_github_event',watch_args)['task'],task)
        self.assertEqual(self.mcp('list_tasks',{'owner_device':target_id,'kind':'github'})['total'],1)
        self.assertEqual(self.mcp('get_task',{'task':task})['record']['matched'],0)
        import uuid
        delivery=str(uuid.uuid4())
        entry=target.github_store.config('owner/project')
        for _ in range(2):
            target.github_store.accept('owner/project',entry,delivery,'pull_request',{'action':'opened','pull_request':{'number':7}})
        page=self.mcp('get_task_output',{'task':task,'limit':1})
        self.assertEqual(page['events'][0]['delivery_id'],delivery)
        self.assertEqual(page['record']['matched'],1)
        self.assertEqual(self.mcp('get_task_output',{'task':task,'offset':page['next_offset']})['events'],[])
        self.assertIn('error',self.mcp('get_task',{'task':{**task,'owner_account':'wrong'}},error=True))
        self.assertIn('error',self.mcp('cancel_task',{'task':task,'connection':'stale'},error=True))
        # The native session Tasks route can still address the same record.
        def session_call(method,params=None):
            message={'jsonrpc':'2.0','id':1,'method':method,'params':params or {}}
            code,data=target.request('POST','/mcp/fixture-session',json.dumps(message),
                {'Content-Type':'application/json','Authorization':'Bearer synthetic-session-token'})
            self.assertEqual(code,200,data)
            return json.loads(data)['result']
        discover=session_call('server/discover')
        self.assertRegex(discover['_meta']['wevia/toolsetRevision'],r'^[a-f0-9]{64}
        message = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
                              'params': {'name': 'list_devices', 'arguments': {}}})
        for bearer in ('', 'Bearer invalid'):
            code, _ = target.request('POST', '/mcp/fixture-session', message,
                                     {'Content-Type': 'application/json', 'Authorization': bearer})
            self.assertEqual(code, 401)
        self.assertEqual(target.mcp('get_device_status', {'device': 'local'},
                                    path='/mcp/fixture-session', bearer='synthetic-session-token')['id'], target_id)
        self.assertEqual(connections.read_text().splitlines(), ['channel'])
        # A shared-only device can be retired on the access node without inventing
        # a pairing; the local retirement must remove it from MCP discovery.
        self.assertTrue(target.mcp('call_capability', {
            'id': 'device.lifecycle.retire',
            'arguments': {'peer': source_id, 'peer_connection': None}})['accepted'])
        self.assertIn('error', target.mcp('get_device_status', {'device': source_id}, error=True))

    @unittest.skipUnless(os.name == 'posix', 'Unix account-local test transport')
    def test_m2_remote_terminal_and_background_survive_control_restart(self):
        import base64
        import uuid
        target = NodeFixture()
        target.prepare(self.addCleanup)
        target.start_terminal_fixture()
        _, _, connection, _ = self.pair_nodes(target)
        device = 'b' * 64
        binding = {'device': device, 'connection': connection}
        short = self.mcp('run_command', {**binding, 'cwd': str(target.home),
                         'command': "printf 'out'; printf 'err' >&2; exit 7"})
        self.assertEqual((short['exit_code'], short['stdout'], short['stderr']), (7, 'out', 'err'))
        self.assertEqual(short['device'], device)
        raw = self.mcp('run_command', {**binding, 'shell': 'ssh', 'command': 'printf raw-fixture; exit 6'})
        self.assertEqual((raw['exit_code'], raw['stdout']), (6, 'raw-fixture'))
        self.assertIn('error', self.mcp('run_command', {'device': device, 'connection': 'stale',
                                                       'command': 'exit 0'}, error=True))

        created = self.mcp('create_terminal', {**binding, 'cwd': str(target.home), 'rows': 24, 'cols': 80})
        session = created['session']['id']
        terminal = {**binding, 'session_id': session, 'owner_account': created['owner_account']}
        try:
            self.assertTrue(self.mcp('write_terminal', {**terminal, 'input': "printf 'PTY-%s\\n' READY\r"})['accepted'])
            deadline = time.monotonic() + 12
            while time.monotonic() < deadline:
                screen = self.mcp('read_terminal', terminal)
                if 'PTY-READY' in screen['text']:
                    break
                time.sleep(.1)
            else:
                self.fail(screen)
            resized = self.mcp('call_capability', {'id': 'terminal.session.resize',
                               'arguments': {**terminal, 'rows': 28, 'cols': 90}})
            self.assertTrue(resized['accepted'])
            screen = self.mcp('read_terminal', terminal)
            self.assertEqual((screen['rows'], screen['cols']), (28, 90))
            self.assertTrue(any(row['id'] == session for row in self.mcp('list_terminals', binding)['sessions']))
        finally:
            self.mcp('close_terminal', terminal)

        def wait(task, condition):
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                result = self.mcp('get_task', {'task': task})
                if condition(result):
                    return result
                time.sleep(.1)
            self.fail(result)

        gate = target.home / 'm2-release'
        args = {**binding, 'cwd': str(target.home), 'request_id': uuid.uuid4().hex,
                'command': "printf started; while [ ! -f m2-release ]; do /bin/sleep .1; done; printf finished; printf stderr >&2",
                'timeout_seconds': 90}
        receipt = self.mcp('start_background_command', args)
        task = receipt['task']
        try:
            self.assertEqual(task['owner_device'], device)
            self.assertEqual(task['id'], args['request_id'])
            self.assertNotIn('connection', task)
            wait(task, lambda row: row['phase'] == 'running')
            self.assertEqual(self.mcp('start_background_command', args)['task'], task)
            self.assertIn('error', self.mcp('start_background_command', {**args, 'command': 'exit 0'}, error=True))
            self.reap()
            self.start()
            self.await_get('/api/nodes', 200)
            self.assertEqual(self.mcp('get_task', {'task': task})['phase'], 'running')
            new_connection = self.mcp('get_device_status', {'device': device})['connection']
            self.assertNotEqual(new_connection, connection)
            self.assertIn('error', self.mcp('cancel_task', {'task': task, 'connection': connection}, error=True))
            gate.touch()
            result = wait(task, lambda row: row['phase'] == 'complete')
            self.assertEqual(result['record']['exit_code'], 0)
            page = self.mcp('get_task_output', {'task': task, 'limit': 7, 'format': 'base64'})
            self.assertEqual(base64.b64decode(page['data']), b'started')
            tail = self.mcp('get_task_output', {'task': task, 'offset': page['next_offset']})
            self.assertEqual(tail['data'], 'finished')
            self.assertEqual(self.mcp('get_task_output', {'task': task, 'stream': 'stderr'})['data'], 'stderr')
            target_tasks = target.mcp('list_tasks', {'owner_device': 'local', 'kind': 'command'})['tasks']
            self.assertEqual(next(row['phase'] for row in target_tasks if row['task']['id'] == task['id']), 'complete')
            # Cancellation is bound to the new current pairing, not the old generation.
            other = self.mcp('start_background_command', {
                'device': device, 'connection': new_connection, 'cwd': str(target.home),
                'request_id': uuid.uuid4().hex, 'command': '/bin/sleep 60', 'timeout_seconds': 70})['task']
            try:
                wait(other, lambda row: row['phase'] == 'running')
                self.assertTrue(self.mcp('cancel_task', {'task': other, 'connection': new_connection})['accepted'])
                self.assertEqual(wait(other, lambda row: row['phase'] == 'cancelled')['phase'], 'cancelled')
            finally:
                target.mcp('cancel_task', {'task': other})
        finally:
            gate.touch()
            target.mcp('cancel_task', {'task': task})

    @unittest.skipUnless(os.name == 'posix', 'Unix account-local test transport')
    def test_m3_owned_codex_survives_caller_restart_with_native_questions(self):
        from tests.test_native_codex import PEER
        import uuid
        target=NodeFixture()
        target.prepare(self.addCleanup)
        fixture=target.home/'codex'
        fixture.write_text(f'#!{sys.executable}\n'+PEER,encoding='utf-8')
        fixture.chmod(0o700)
        (target.home/'scenario').write_text('owned',encoding='utf-8')
        target.start_terminal_fixture()
        _,manage,connection,_=self.pair_nodes(target)
        device='b'*64
        args={'device':device,'connection':connection,'request_id':uuid.uuid4().hex[:24],
              'workspace':str(target.home),'task':'fixture','write':True,'skip_git_repo_check':True}
        model=self.mcp('list_codex_models',{'device':device,'workspace':str(target.home)})
        self.assertEqual(model['models'][0]['slug'],'fixture')
        receipt=self.mcp('delegate_to_codex',args)
        task=receipt['task']
        self.assertEqual(task['owner_device'],device)
        self.assertEqual(task['id'],'codex_'+args['request_id'])
        self.assertNotIn('connection',task)
        actual=target.home/'terminal-fixture/codex-tasks'/task['id']
        self.assertTrue(actual.joinpath('status.json').is_file())
        self.assertFalse((self.home/'terminal-fixture/codex-tasks'/task['id']).exists())

        def wait(predicate):
            end=time.monotonic()+20
            while time.monotonic()<end:
                result=self.mcp('get_task',{'task':task})
                if predicate(result):
                    return result
                if result['phase'] in ('complete','cancelled','error','unknown'):
                    self.fail(result)
                time.sleep(.1)
            self.fail(result)
        try:
            question=wait(lambda r:r['phase']=='waiting_input')['record']['pending'][0]
            self.assertEqual(self.mcp('delegate_to_codex',args)['task'],task)
            local=target.mcp('list_tasks',{'owner_device':'local','kind':'codex'})
            self.assertEqual(local['tasks'][0]['task'],task)
            self.assertEqual(manage(device,'codex-task-list',{'limit':20,'cursor':0},connection)['jobs'][0]['id'],task['id'])
            self.reap()
            self.start()
            self.await_get('/api/nodes',200)
            self.assertEqual(self.mcp('get_task',{'task':task})['phase'],'waiting_input')
            current=self.mcp('get_device_status',{'device':device})['connection']
            self.assertNotEqual(current,connection)
            params={'task':task,'request_id':question['id'],'answers':{'choice':'继续'}}
            self.assertIn('error',self.mcp('respond_to_task',{**params,'connection':connection},error=True))
            self.assertTrue(self.mcp('respond_to_task',{**params,'connection':current})['accepted'])
            approval=wait(lambda r:bool(r['record']['pending']) and r['record']['pending'][0]['id']!=question['id'])['record']['pending'][0]
            self.assertTrue(self.mcp('respond_to_task',{'task':task,'connection':current,
                'request_id':approval['id'],'answers':{'decision':'拒绝'}})['accepted'])
            result=wait(lambda r:r['phase']=='complete')
            self.assertEqual(result['record']['result']['content'][1]['text'],'合成答复')
            self.assertEqual(self.mcp('get_task_output',{'task':task})['data'],'合成答复')
            rows=[json.loads(line) for line in (target.home/'requests.jsonl').read_text(encoding='utf-8').splitlines()]
            self.assertEqual(sum(m.get('method')=='turn/start' for m in rows),1)
            self.assertIn('error',self.mcp('get_task',{'task':{**task,'owner_account':'wrong'}},error=True))
        finally:
            target.mcp('cancel_task',{'task':task})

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
        action, _, connection, _ = self.pair_nodes(target, sftp_server=sftp_server)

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
        source = next(row for row in self.mcp('list_storage_sources')['sources']
                      if row['id'] == bound['source'])
        self.assertEqual(source['connection'], connection)
        args = {'location': {**bound, 'path': str(directory)}}
        mcp_listing = self.mcp('browse_files', args)
        self.assertEqual(mcp_listing['entries'], listing['entries'])
        self.assertEqual(mcp_listing, self.mcp('call_capability',
                         {'id': 'storage.directory.browse', 'arguments': args}))
        self.assertIn('error', self.mcp('browse_files',
                      {'location': {**bound, 'connection': 'stale', 'path': str(directory)}}, error=True))
        handshakes = self.home / 'ssh.sftp'
        self.assertEqual(handshakes.read_text().splitlines(), ['sftp'])
        second = action(action='storage-browse', location={**bound, 'path': str(nested)})
        self.assertEqual([item['name'] for item in second['entries']], ['second.bin'])
        self.assertEqual(handshakes.read_text().splitlines(), ['sftp'])

        destination = self.home / 'received'
        destination.mkdir()
        args = {'source': {**bound, 'path': str(remote_file)},
                'destination': {'source': 'local', 'path': str(destination)}, 'directory': False}
        self.assertIn('error', self.mcp('copy_files', {**args, 'source': {
            'source': bound['source'], 'path': str(remote_file)}}, error=True))
        self.assertIn('error', self.mcp('copy_files', {**args, 'source': {
            **args['source'], 'connection': 'stale'}}, error=True))
        receipt = self.mcp('copy_files', args)
        job = receipt['job']
        self.assertEqual(receipt['owner_device'], 'a' * 64)
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            row = next(row for row in self.mcp('list_transfers', {'device': 'local'})['jobs'] if row['id'] == job)
            if row['phase'] != 'running':
                break
            time.sleep(.05)
        self.assertEqual(row['phase'], 'complete', row.get('error'))
        self.assertGreater(len(handshakes.read_text().splitlines()), 1)
        self.assertEqual((destination / 'source.bin').read_bytes(), payload)
        self.assertEqual(remote_file.read_bytes(), payload)
        results = self.mcp('get_transfer_results', {'owner_device': receipt['owner_device'], 'job': job})
        self.assertEqual(results['job'], job)
        self.assertIsInstance(results['entries'], list)
        self.assertTrue(self.mcp('cancel_transfer', {'owner_device': receipt['owner_device'], 'job': job})['accepted'])
        self.assertEqual((destination / 'source.bin').read_bytes(), payload)
)
        listing=session_call('tools/list',{'_meta':{'io.modelcontextprotocol/protocolVersion':'2026-07-28'}})
        bound=[t for t in listing['tools'] if t['name']=='wait_for_github_event']
        self.assertEqual(len(bound),1)
        self.assertEqual(bound[0]['inputSchema']['required'],['repo','event'])
        self.assertEqual(session_call('tasks/get',{'taskId':task['id']})['status'],'working')
        self.assertTrue(self.mcp('cancel_task',{'task':task,'connection':connection})['accepted'])
        self.assertEqual(session_call('tasks/get',{'taskId':task['id']})['status'],'cancelled')
        # Generic tools on a bound session URL require the real session proof,
        # not merely a header beginning with Bearer.
        message = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
                              'params': {'name': 'list_devices', 'arguments': {}}})
        for bearer in ('', 'Bearer invalid'):
            code, _ = target.request('POST', '/mcp/fixture-session', message,
                                     {'Content-Type': 'application/json', 'Authorization': bearer})
            self.assertEqual(code, 401)
        self.assertEqual(target.mcp('get_device_status', {'device': 'local'},
                                    path='/mcp/fixture-session', bearer='synthetic-session-token')['id'], target_id)
        self.assertEqual(connections.read_text().splitlines(), ['channel'])
        # A shared-only device can be retired on the access node without inventing
        # a pairing; the local retirement must remove it from MCP discovery.
        self.assertTrue(target.mcp('call_capability', {
            'id': 'device.lifecycle.retire',
            'arguments': {'peer': source_id, 'peer_connection': None}})['accepted'])
        self.assertIn('error', target.mcp('get_device_status', {'device': source_id}, error=True))

    @unittest.skipUnless(os.name == 'posix', 'Unix account-local test transport')
    def test_m2_remote_terminal_and_background_survive_control_restart(self):
        import base64
        import uuid
        target = NodeFixture()
        target.prepare(self.addCleanup)
        target.start_terminal_fixture()
        _, _, connection, _ = self.pair_nodes(target)
        device = 'b' * 64
        binding = {'device': device, 'connection': connection}
        short = self.mcp('run_command', {**binding, 'cwd': str(target.home),
                         'command': "printf 'out'; printf 'err' >&2; exit 7"})
        self.assertEqual((short['exit_code'], short['stdout'], short['stderr']), (7, 'out', 'err'))
        self.assertEqual(short['device'], device)
        raw = self.mcp('run_command', {**binding, 'shell': 'ssh', 'command': 'printf raw-fixture; exit 6'})
        self.assertEqual((raw['exit_code'], raw['stdout']), (6, 'raw-fixture'))
        self.assertIn('error', self.mcp('run_command', {'device': device, 'connection': 'stale',
                                                       'command': 'exit 0'}, error=True))

        created = self.mcp('create_terminal', {**binding, 'cwd': str(target.home), 'rows': 24, 'cols': 80})
        session = created['session']['id']
        terminal = {**binding, 'session_id': session, 'owner_account': created['owner_account']}
        try:
            self.assertTrue(self.mcp('write_terminal', {**terminal, 'input': "printf 'PTY-%s\\n' READY\r"})['accepted'])
            deadline = time.monotonic() + 12
            while time.monotonic() < deadline:
                screen = self.mcp('read_terminal', terminal)
                if 'PTY-READY' in screen['text']:
                    break
                time.sleep(.1)
            else:
                self.fail(screen)
            resized = self.mcp('call_capability', {'id': 'terminal.session.resize',
                               'arguments': {**terminal, 'rows': 28, 'cols': 90}})
            self.assertTrue(resized['accepted'])
            screen = self.mcp('read_terminal', terminal)
            self.assertEqual((screen['rows'], screen['cols']), (28, 90))
            self.assertTrue(any(row['id'] == session for row in self.mcp('list_terminals', binding)['sessions']))
        finally:
            self.mcp('close_terminal', terminal)

        def wait(task, condition):
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                result = self.mcp('get_task', {'task': task})
                if condition(result):
                    return result
                time.sleep(.1)
            self.fail(result)

        gate = target.home / 'm2-release'
        args = {**binding, 'cwd': str(target.home), 'request_id': uuid.uuid4().hex,
                'command': "printf started; while [ ! -f m2-release ]; do /bin/sleep .1; done; printf finished; printf stderr >&2",
                'timeout_seconds': 90}
        receipt = self.mcp('start_background_command', args)
        task = receipt['task']
        try:
            self.assertEqual(task['owner_device'], device)
            self.assertEqual(task['id'], args['request_id'])
            self.assertNotIn('connection', task)
            wait(task, lambda row: row['phase'] == 'running')
            self.assertEqual(self.mcp('start_background_command', args)['task'], task)
            self.assertIn('error', self.mcp('start_background_command', {**args, 'command': 'exit 0'}, error=True))
            self.reap()
            self.start()
            self.await_get('/api/nodes', 200)
            self.assertEqual(self.mcp('get_task', {'task': task})['phase'], 'running')
            new_connection = self.mcp('get_device_status', {'device': device})['connection']
            self.assertNotEqual(new_connection, connection)
            self.assertIn('error', self.mcp('cancel_task', {'task': task, 'connection': connection}, error=True))
            gate.touch()
            result = wait(task, lambda row: row['phase'] == 'complete')
            self.assertEqual(result['record']['exit_code'], 0)
            page = self.mcp('get_task_output', {'task': task, 'limit': 7, 'format': 'base64'})
            self.assertEqual(base64.b64decode(page['data']), b'started')
            tail = self.mcp('get_task_output', {'task': task, 'offset': page['next_offset']})
            self.assertEqual(tail['data'], 'finished')
            self.assertEqual(self.mcp('get_task_output', {'task': task, 'stream': 'stderr'})['data'], 'stderr')
            target_tasks = target.mcp('list_tasks', {'owner_device': 'local', 'kind': 'command'})['tasks']
            self.assertEqual(next(row['phase'] for row in target_tasks if row['task']['id'] == task['id']), 'complete')
            # Cancellation is bound to the new current pairing, not the old generation.
            other = self.mcp('start_background_command', {
                'device': device, 'connection': new_connection, 'cwd': str(target.home),
                'request_id': uuid.uuid4().hex, 'command': '/bin/sleep 60', 'timeout_seconds': 70})['task']
            try:
                wait(other, lambda row: row['phase'] == 'running')
                self.assertTrue(self.mcp('cancel_task', {'task': other, 'connection': new_connection})['accepted'])
                self.assertEqual(wait(other, lambda row: row['phase'] == 'cancelled')['phase'], 'cancelled')
            finally:
                target.mcp('cancel_task', {'task': other})
        finally:
            gate.touch()
            target.mcp('cancel_task', {'task': task})

    @unittest.skipUnless(os.name == 'posix', 'Unix account-local test transport')
    def test_m3_owned_codex_survives_caller_restart_with_native_questions(self):
        from tests.test_native_codex import PEER
        import uuid
        target=NodeFixture()
        target.prepare(self.addCleanup)
        fixture=target.home/'codex'
        fixture.write_text(f'#!{sys.executable}\n'+PEER,encoding='utf-8')
        fixture.chmod(0o700)
        (target.home/'scenario').write_text('owned',encoding='utf-8')
        target.start_terminal_fixture()
        _,manage,connection,_=self.pair_nodes(target)
        device='b'*64
        args={'device':device,'connection':connection,'request_id':uuid.uuid4().hex[:24],
              'workspace':str(target.home),'task':'fixture','write':True,'skip_git_repo_check':True}
        model=self.mcp('list_codex_models',{'device':device,'workspace':str(target.home)})
        self.assertEqual(model['models'][0]['slug'],'fixture')
        receipt=self.mcp('delegate_to_codex',args)
        task=receipt['task']
        self.assertEqual(task['owner_device'],device)
        self.assertEqual(task['id'],'codex_'+args['request_id'])
        self.assertNotIn('connection',task)
        actual=target.home/'terminal-fixture/codex-tasks'/task['id']
        self.assertTrue(actual.joinpath('status.json').is_file())
        self.assertFalse((self.home/'terminal-fixture/codex-tasks'/task['id']).exists())

        def wait(predicate):
            end=time.monotonic()+20
            while time.monotonic()<end:
                result=self.mcp('get_task',{'task':task})
                if predicate(result):
                    return result
                if result['phase'] in ('complete','cancelled','error','unknown'):
                    self.fail(result)
                time.sleep(.1)
            self.fail(result)
        try:
            question=wait(lambda r:r['phase']=='waiting_input')['record']['pending'][0]
            self.assertEqual(self.mcp('delegate_to_codex',args)['task'],task)
            local=target.mcp('list_tasks',{'owner_device':'local','kind':'codex'})
            self.assertEqual(local['tasks'][0]['task'],task)
            self.assertEqual(manage(device,'codex-task-list',{'limit':20,'cursor':0},connection)['jobs'][0]['id'],task['id'])
            self.reap()
            self.start()
            self.await_get('/api/nodes',200)
            self.assertEqual(self.mcp('get_task',{'task':task})['phase'],'waiting_input')
            current=self.mcp('get_device_status',{'device':device})['connection']
            self.assertNotEqual(current,connection)
            params={'task':task,'request_id':question['id'],'answers':{'choice':'继续'}}
            self.assertIn('error',self.mcp('respond_to_task',{**params,'connection':connection},error=True))
            self.assertTrue(self.mcp('respond_to_task',{**params,'connection':current})['accepted'])
            approval=wait(lambda r:bool(r['record']['pending']) and r['record']['pending'][0]['id']!=question['id'])['record']['pending'][0]
            self.assertTrue(self.mcp('respond_to_task',{'task':task,'connection':current,
                'request_id':approval['id'],'answers':{'decision':'拒绝'}})['accepted'])
            result=wait(lambda r:r['phase']=='complete')
            self.assertEqual(result['record']['result']['content'][1]['text'],'合成答复')
            self.assertEqual(self.mcp('get_task_output',{'task':task})['data'],'合成答复')
            rows=[json.loads(line) for line in (target.home/'requests.jsonl').read_text(encoding='utf-8').splitlines()]
            self.assertEqual(sum(m.get('method')=='turn/start' for m in rows),1)
            self.assertIn('error',self.mcp('get_task',{'task':{**task,'owner_account':'wrong'}},error=True))
        finally:
            target.mcp('cancel_task',{'task':task})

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
        action, _, connection, _ = self.pair_nodes(target, sftp_server=sftp_server)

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
        source = next(row for row in self.mcp('list_storage_sources')['sources']
                      if row['id'] == bound['source'])
        self.assertEqual(source['connection'], connection)
        args = {'location': {**bound, 'path': str(directory)}}
        mcp_listing = self.mcp('browse_files', args)
        self.assertEqual(mcp_listing['entries'], listing['entries'])
        self.assertEqual(mcp_listing, self.mcp('call_capability',
                         {'id': 'storage.directory.browse', 'arguments': args}))
        self.assertIn('error', self.mcp('browse_files',
                      {'location': {**bound, 'connection': 'stale', 'path': str(directory)}}, error=True))
        handshakes = self.home / 'ssh.sftp'
        self.assertEqual(handshakes.read_text().splitlines(), ['sftp'])
        second = action(action='storage-browse', location={**bound, 'path': str(nested)})
        self.assertEqual([item['name'] for item in second['entries']], ['second.bin'])
        self.assertEqual(handshakes.read_text().splitlines(), ['sftp'])

        destination = self.home / 'received'
        destination.mkdir()
        args = {'source': {**bound, 'path': str(remote_file)},
                'destination': {'source': 'local', 'path': str(destination)}, 'directory': False}
        self.assertIn('error', self.mcp('copy_files', {**args, 'source': {
            'source': bound['source'], 'path': str(remote_file)}}, error=True))
        self.assertIn('error', self.mcp('copy_files', {**args, 'source': {
            **args['source'], 'connection': 'stale'}}, error=True))
        receipt = self.mcp('copy_files', args)
        job = receipt['job']
        self.assertEqual(receipt['owner_device'], 'a' * 64)
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            row = next(row for row in self.mcp('list_transfers', {'device': 'local'})['jobs'] if row['id'] == job)
            if row['phase'] != 'running':
                break
            time.sleep(.05)
        self.assertEqual(row['phase'], 'complete', row.get('error'))
        self.assertGreater(len(handshakes.read_text().splitlines()), 1)
        self.assertEqual((destination / 'source.bin').read_bytes(), payload)
        self.assertEqual(remote_file.read_bytes(), payload)
        results = self.mcp('get_transfer_results', {'owner_device': receipt['owner_device'], 'job': job})
        self.assertEqual(results['job'], job)
        self.assertIsInstance(results['entries'], list)
        self.assertTrue(self.mcp('cancel_transfer', {'owner_device': receipt['owner_device'], 'job': job})['accepted'])
        self.assertEqual((destination / 'source.bin').read_bytes(), payload)
