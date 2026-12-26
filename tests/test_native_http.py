"""Exercise the installed Rust server in a synthetic slot with an empty PATH."""
from http.client import HTTPConnection, HTTPException
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import sys
import socket
import subprocess
import tempfile
import threading
import time
import unittest

from tests.ports import free_port


class FixtureHandler(BaseHTTPRequestHandler):
    @classmethod
    def serve(cls, test):
        server = ThreadingHTTPServer(('127.0.0.1', 0), cls)
        test.addCleanup(server.server_close)
        # shutdown() would wait forever if the serving thread failed to start.
        threading.Thread(target=server.serve_forever, daemon=True).start()
        test.addCleanup(server.shutdown)
        return f'http://127.0.0.1:{server.server_port}'

    def read_body(self):
        return self.rfile.read(int(self.headers['Content-Length']))

    def send_body(self, status, body=b'', content_type=None):
        # Frame even empty rejections so persistent clients can read the next response.
        self.send_response(status)
        if content_type:
            self.send_header('Content-Type', content_type)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        if body:
            self.wfile.write(body)


class NodeFixture:
    def prepare(self, cleanup):
        self.cleanup = cleanup
        tmp = tempfile.TemporaryDirectory()
        self.cleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        self.state = root / 'state'
        self.node_log = root / 'node-process.log'
        # Registered before start(): stop every node first, then cancel its
        # detached copies before removing the isolated installation directory.
        self.cleanup(self.cancel_transfers)
        self.slot = 'v1.2.3-' + 'a' * 32
        install = self.state / 'updates/versions' / self.slot
        self.app = app = install / 'app'
        app.mkdir(parents=True)
        (app / 'wevia-release.json').write_text('{"version":"1.2.3"}', encoding='utf-8')
        (app / 'nodes.html').write_text('fixture panel', encoding='utf-8')
        exe = 'wevia.exe' if os.name == 'nt' else 'wevia'
        binary = Path(os.environ.get('WEVIA_TEST_NODE_BINARY') or
                      Path(__file__).resolve().parents[1] / 'terminal-prototype/target/release' / exe)
        self.exe = shutil.copy2(binary, install / exe)
        self.home = root / 'home'
        self.home.mkdir()
        self.port = free_port()
        self.origin = f'http://127.0.0.1:{self.port}'

    def activate(self):
        (self.state / 'updates/current.json').write_text(
            json.dumps({'slot': self.slot, 'version': '1.2.3'}), encoding='utf-8')

    def start(self, *, process_umask=None, **env_overrides):
        env = {
            **{k: v for k, v in os.environ.items() if not k.startswith('RCLONE_')},
            'HOME': str(self.home), 'USERPROFILE': str(self.home),
            'LOCALAPPDATA': str(self.home), 'APPDATA': str(self.home), 'PATH': str(self.home),
            'WEVIA_CLAUDE_CLI': str(self.home / 'fixture-claude'),
            'WEVIA_CLAUDE_STATE': str(self.state.parent / 'claude-console'),
            'CLAUDE_CONFIG_DIR': str(self.home / '.claude'), 'CODEX_HOME': str(self.home / '.codex'),
            'RCLONE_CONFIG': str(self.home / 'rclone.conf'), 'WEVIA_LOOPBACK_PORT': str(self.port),
            'WORKBENCH_TERMINAL_HOME': str(self.home / 'terminal-fixture'),
            **env_overrides,
        }
        fixture_codex = self.home / 'codex'
        if fixture_codex.is_file():
            env['WORKBENCH_CODEX'] = str(fixture_codex)
        with self.node_log.open('ab') as log:
            self.child = subprocess.Popen(
                [self.exe, 'serve', '--state', str(self.state)], cwd=self.home, env=env,
                stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                **({"umask": process_umask} if process_umask is not None else {}),
            )
        child = self.child
        self.cleanup(lambda: self.reap(child))

    def reap(self, child=None):
        child = child or self.child
        if child.poll() is None:
            (self.state / f'node-stop-{child.pid}').touch()
            try:
                child.wait(timeout=8)
            except subprocess.TimeoutExpired:
                child.kill()
        child.wait(timeout=8)

    def cancel_transfers(self):
        jobs = set(self.state.glob('storage-transfers/*'))
        if not jobs:
            return
        if os.name == 'nt':
            import wevia_windows_lock as fcntl
        else:
            import fcntl
        # This is final fixture cleanup, not an API assertion. The marker also
        # works when HTTP is broken or a test deliberately corrupts job.json.
        for job in jobs:
            (job / 'cancel').touch()
        deadline = time.monotonic() + 12
        while jobs and time.monotonic() < deadline:
            for job in tuple(jobs):
                try:
                    with (job / 'worker.lock').open('a+b') as lock:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        try:
                            row = json.loads((job / 'job.json').read_bytes())
                        except (OSError, ValueError):
                            row = {}
                        if not isinstance(row, dict):
                            row = {}
                        # A spawned worker may not have acquired its lock yet.
                        # Once started, a free lock proves it has exited its
                        # transfer routine even if its receipt is unreadable.
                        if row.get('phase') != 'running' or row.get('started'):
                            jobs.remove(job)
                except BlockingIOError:
                    pass
            if jobs:
                time.sleep(.05)
        if jobs:
            raise AssertionError(f'detached copy workers did not stop: {sorted(p.name for p in jobs)}\n'
                                 + self.diagnostics())
        if os.name == 'nt':
            # The worker releases its lock just before process exit. Wait for
            # Windows to release this fixture's executable before rmtree, using
            # the same cleanup deadline rather than a second timeout budget.
            while True:
                try:
                    Path(self.exe).unlink(missing_ok=True)
                    break
                except PermissionError as error:
                    if error.winerror not in (5, 32) or time.monotonic() >= deadline:
                        raise
                    time.sleep(.05)

    def diagnostics(self):
        paths = [self.node_log, self.state / 'nodes.log']
        for job in sorted(self.state.glob('storage-transfers/*'))[-4:]:
            paths.extend((job / 'job.json', job / 'transfer.log'))
        output = []
        for path in paths:
            try:
                with path.open('rb') as log:
                    log.seek(0, os.SEEK_END)
                    log.seek(max(0, log.tell() - 4096))
                    tail = log.read().decode('utf-8', errors='replace')
            except OSError:
                continue
            if tail:
                output.append(f'--- {path.relative_to(self.state.parent)} ---\n{tail}')
        return '\n'.join(output) or '(no node or transfer output)'

    def request(self, method, path, body=None, headers=None, timeout=3):
        conn = HTTPConnection('127.0.0.1', self.port, timeout=timeout)
        try:
            conn.request(method, path, body, headers or {})
            res = conn.getresponse()
            return res.status, res.read()
        except (OSError, HTTPException) as error:
            if hasattr(error, 'add_note'):
                error.add_note(f'{method} {path}, node exit={self.child.poll()}\n{self.diagnostics()}')
            raise
        finally:
            conn.close()

    def await_get(self, path, status, matches=lambda data: True):
        deadline = time.monotonic() + 12
        last = 'no response'
        while time.monotonic() < deadline and self.child.poll() is None:
            try:
                code, data = self.request('GET', path)
                if code == status and matches(data):
                    return data
                last = f'{code}: {data[:512]!r}'
            except (OSError, HTTPException) as error:
                last = repr(error)
            time.sleep(.04)
        raise AssertionError(f'{path} did not return the expected {status} response, '
                             f'exit={self.child.poll()}, last={last}\n{self.diagnostics()}')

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

    def raw_action(self, op, token, *, timeout=3):
        return self.request(
            'POST', '/api/nodes', json.dumps(op),
            {'Content-Type': 'application/json', 'Origin': self.origin, 'X-Workbench-Node': token},
            timeout=timeout,
        )

    def action(self, op, token, *, timeout=3):
        status, body = self.raw_action(op, token, timeout=timeout)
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
        import pwd

        capability = 'agent.claude-code.console'
        manifest = Path(__file__).resolve().parents[1] / 'wevia-capabilities.json'
        definition = json.loads(manifest.read_text(encoding='utf-8'))[capability]
        health = {'app': definition['application'], 'owner': pwd.getpwuid(os.getuid()).pw_name,
                  'state': str(self.state.parent / 'claude-console'), 'root': str(self.app),
                  'version': '1.2.3', 'codex_owner_port': self.port, 'native_history': True, 'native_rename': True,
                  'native_fork': True, 'extended_operations': True, 'github_watch_operations': True}
        import github_events
        watch_state = self.state.parent / 'webhook-fixture'
        watch_state.mkdir()
        (watch_state/github_events.CONFIG).write_text(json.dumps({'owner/project':{
            'repository_id':123,'secret':'synthetic-signing-key','events':['pull_request']}}),encoding='utf-8')
        store = github_events.Store(watch_state)
        self.github_store=store
        console_state = self.state.parent / 'claude-console'
        console_state.mkdir(exist_ok=True)
        (console_state / 'github-owner.json').write_text(json.dumps('synthetic-owner'),encoding='utf-8')

        import wevia_console
        from unittest.mock import patch
        with patch.dict(os.environ, {'HOME':str(self.home), 'USERPROFILE':str(self.home)}):
            identity=wevia_console.Identity(console_state)
        self.cleanup(identity.close)

        class Component(FixtureHandler):
            # Let each client close its framed response connection first.
            protocol_version = 'HTTP/1.1'

            def send_json(self, result, *, valid=True):
                self.send_body(200 if valid else 400, json.dumps(result).encode(), 'application/json')

            def do_GET(self):
                if self.headers.get('X-Wevia-Console') != getattr(self.server, 'console_credential', 'missing'):
                    return self.send_body(403)
                if self.path == '/health':
                    result = health
                elif self.path == '/api/projects':
                    result = {'projects': [{'id': 'target-project'}], 'csrf': 'synthetic-token'}
                elif self.path in ('/api/sessions?id=target-project','/api/sessions?id=target-project&refresh=0'):
                    result = {'sessions': [{'session_id': 'synthetic-session'}]}
                elif self.path.startswith('/api/tool-image?'):
                    return self.send_body(200, b'\x89PNG\r\n\x1a\nfixture', 'image/png')
                elif self.path.startswith('/api/models?'):
                    result = {'model_catalog': {'models': [{'value':'fixture'}]}}
                else:
                    return self.send_error(404)
                self.send_json(result)

            def do_POST(self):
                request = json.loads(self.read_body())
                if self.path == '/api/agent-configure':
                    valid=(self.headers.get('X-Workspace-Token')=='synthetic-token' and
                           request=={'id':'target-project','session':'synthetic-session','model':'fixture','effort':'low','mode':'plan'})
                    return self.send_body(200 if valid else 400, json.dumps({'ok': valid}).encode())
                if self.path == '/api/runtime-apply':
                    valid = (self.headers.get('X-Workspace-Token') == 'synthetic-token' and
                             self.headers.get('Origin') == 'https://' + self.headers.get('Host') and
                             request == {'id':'target-project','session':'synthetic-session',
                                         'settings':{'model':'fixture','effort':'high'}})
                    result = {'runtime': {'applied': request['settings']}} if valid else {'error': 'invalid settings'}
                    return self.send_json(result, valid=valid)
                if self.path == '/api/github-owner':
                    valid = self.headers.get('X-Wevia-Github-Owner') == 'synthetic-owner'
                    args = request['arguments']
                    operation = request['operation']
                    if not valid:
                        result = {'error': 'invalid owner token'}
                    elif operation == 'watch':
                        valid = args.pop('id') == 'target-project' and args.pop('session') == 'synthetic-session'
                        if valid:
                            receipt = store.submit('fixture-session', 'synthetic-session', args)
                            result = store.owner_status(receipt['taskId'])
                        else:
                            result = {'error': 'invalid session'}
                    elif operation in ('task_session', 'task_notice'):
                        valid = args['session'] == 'synthetic-session'
                        result = {'session': args['session']} if valid else {'error': 'invalid session'}
                        if valid and operation == 'task_notice':
                            store.notify('fixture-session', args['session'], args['event']['task']['id'], args['note'], args['event'])
                    elif operation == 'cancel':
                        result = {'accepted': True, 'record': store.owner_cancel(args['task_id'])}
                    elif operation == 'list':
                        result = store.owner_list(args['cursor'], args['limit'])
                    elif operation == 'get':
                        result = store.owner_status(args['task_id'])
                    elif operation == 'events':
                        result = store.owner_events(args['task_id'], args['offset'], args['limit'])
                    else:
                        result = {'running': True, **store.public_configuration()}
                    return self.send_json(result, valid=valid)
                if self.path != '/mcp/fixture-session' or self.headers.get('Authorization') != 'Bearer synthetic-session-token':
                    return self.send_body(401)
                method=request.get('method')
                if method=='server/discover':
                    result={'capabilities':{'tools':{}},'_meta':{'wevia/toolsetRevision':'a'*64}}
                elif method=='tools/list':
                    import codex_tasks
                    result={'tools':[github_events.TOOL,codex_tasks.TOOL]}
                elif method=='tasks/get':
                    result=store.status('fixture-session','synthetic-session',request['params']['taskId'])
                elif method=='tools/call' and request['params']['name']=='wait_for_github_event':
                    result=store.submit('fixture-session','synthetic-session',request['params']['arguments'])
                else:
                    return self.send_body(400)
                self.send_json({'jsonrpc': '2.0', 'id': request['id'], 'result': result})

            def log_message(self, *unused):
                pass

        # A non-default port exercises descriptor routing on fresh and cached
        # connections without depending on the host's installed console.
        import dashboard
        secure=dashboard.TLSConsoleServer(('127.0.0.1',0),identity)
        secure.RequestHandlerClass=Component
        component = ThreadingHTTPServer(('127.0.0.1', 0), Component)
        self.cleanup(component.server_close)
        identity.value['owner_port'] = component.server_port
        identity.publish(secure.server_port)
        self.cleanup(secure.server_close)
        secure_thread=threading.Thread(target=secure.serve_forever,daemon=True);secure_thread.start()
        self.cleanup(secure_thread.join);self.cleanup(secure.shutdown)

        # server_close waits for the clients' handlers after both nodes exit.
        component.daemon_threads = False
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

    def forward_to(self, target, sftp_server=None, *, endpoint='b' * 64):
        # The two nodes share a loopback address and therefore need different
        # ports. Execute the real owner relay with the target's private home;
        # console traffic uses raw stdio so its TLS authentication stays intact.
        # Pairings, HTTP authorization, directory exchange and operations run
        # through the release binaries on both ends.
        relay = self.home / 'ssh'
        forward = f"""from pathlib import Path
import os, pwd, sys
config = Path(sys.argv[sys.argv.index('-F') + 1]).read_text().splitlines()
owner = pwd.getpwuid(os.getuid()).pw_name
if '    HostName ' + {endpoint!r} not in config or '    User ' + owner not in config:
    sys.exit(2)
"""
        target_env = {'HOME': str(target.home), 'SHELL': '/bin/sh',
                      'WORKBENCH_TERMINAL_HOME': str(target.home / 'terminal-fixture')}
        if (target.home / 'codex').is_file():
            target_env['WORKBENCH_CODEX'] = str(target.home / 'codex')
        helper = str(target.home / '.local/share/claude-workbench/bin/workbench')
        forward += (f"target_env = {{**os.environ, **{target_env!r}}}\n"
                    f"helper = {helper!r}\n"
                    "if sys.argv[-1].endswith(' terminal-rpc'):\n"
                    "    import subprocess, tempfile\n"
                    "    request = tempfile.TemporaryFile()\n"
                    "    request.write(sys.stdin.buffer.read())\n"
                    "    request.seek(0)\n"
                    "    drop = Path(__file__).with_suffix('.drop')\n"
                    "    if drop.exists():  # the connection breaks after the request was executed\n"
                    "        if not drop.stat().st_size: drop.unlink()\n"
                    "        subprocess.run([helper, 'terminal-rpc'], stdin=request, stdout=subprocess.DEVNULL, env=target_env)\n"
                    "        sys.exit(255)\n"
                    "    os.dup2(request.fileno(), 0)\n"
                    "    os.execve(helper, [helper, 'terminal-rpc'], target_env)\n"
                    "if sys.argv[-1] == \"printf raw-fixture; exit 6\":\n"
                    "    os.execve('/bin/sh', ['/bin/sh', '-c', sys.argv[-1]], target_env)\n")
        if sftp_server:
            forward += ("if 'storage-helper' in sys.argv[-1]:\n"
                        "    Path(__file__).with_suffix('.helper').touch()\n"
                        "if '-s' in sys.argv and sys.argv[-1] == 'sftp':\n"
                        "    with Path(__file__).with_suffix('.sftp').open('a') as log: log.write('sftp\\n')\n"
                        f"    os.execv({str(sftp_server)!r}, ['sftp-server', '-d', {str(target.home)!r}])\n")
        forward += f"native={str(target.exe)!r}\n"
        relay.write_text(f'#!{sys.executable}\nTARGET_PORT = {target.port}\n' + forward + r'''
if '__console-descriptor' in sys.argv[-1]:
    os.execve(native,[native,'__console-descriptor',str(TARGET_PORT)],target_env)
if '__owner-relay' in sys.argv[-1]:
    with Path(__file__).with_suffix('.starts').open('a') as log:log.write('channel\n')
    os.execve(native,[native,'__owner-relay',str(TARGET_PORT)],target_env)
if '-W' not in sys.argv:
    sys.exit(2)
import socket,threading
port=int(sys.argv[sys.argv.index('-W')+1].rsplit(':',1)[1])
channel=socket.create_connection(('127.0.0.1',port))
def input_to_socket():
    try:
        while data:=os.read(0,65536):channel.sendall(data)
        channel.shutdown(socket.SHUT_WR)
    except OSError:pass
threading.Thread(target=input_to_socket,daemon=True).start()
while data:=channel.recv(65536):
    sys.stdout.buffer.write(data);sys.stdout.buffer.flush()
''', encoding='utf-8')
        relay.chmod(0o700)
        return relay.with_suffix('.starts')


@unittest.skipUnless(os.name == 'nt', 'Windows SSH terminal wrapper')
class WindowsTerminalRpcTest(unittest.TestCase):
    def test_helper_receives_input_before_ssh_eof(self):
        script = Path(__file__).resolve().parents[1] / 'terminal-prototype/src/peer_control/helper.cmd'
        # Substitute only the executable. The synthetic reader must see the first
        # chunk while SSH still holds stdin open, then receive the rest verbatim.
        line = script.read_text(encoding='ascii').strip().replace('__OPERATION__', 'terminal-rpc')
        self.assertIn('&&workbench.exe terminal-rpc', line)
        line = line.replace('workbench.exe', 'workbench.cmd')
        # Windows OpenSSH hands the line to cmd.exe or to a configured PowerShell.
        # PowerShell reports every failure of a native program as 1.
        for shell, code in ((f'cmd.exe /c "{line}"', 7), (['powershell.exe', '-NoProfile', '-c', line], 1)):
            with self.subTest(shell=shell), tempfile.TemporaryDirectory() as tmp:
                self.relay(Path(tmp) / '项目 & (100%) !fixture!', shell, code)

    def relay(self, home, shell, code):
        root = home / 'ClaudeWorkbench/bin'
        root.mkdir(parents=True)
        (root / 'workbench.cmd').write_text('@"%TEST_RPC_READER%" %*\n', encoding='ascii')
        (root / 'terminal-rpc').write_text(
            "import pathlib, sys\n"
            "head = sys.stdin.buffer.read(4)\n"
            "pathlib.Path('ready').touch()\n"
            "sys.stdout.buffer.write(head + sys.stdin.buffer.read())\n"
            "sys.exit(7)\n", encoding='ascii')
        with subprocess.Popen(shell, env={**os.environ, 'TEST_RPC_READER': sys.executable, 'LOCALAPPDATA': str(home)},
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            proc.stdin.write(b'QUJD')
            proc.stdin.flush()
            deadline = time.monotonic() + 8
            while not (root / 'ready').exists() and time.monotonic() < deadline and proc.poll() is None:
                time.sleep(.03)
            ready = (root / 'ready').exists()
            tail = b'ZGVm' * 11000
            stdout, stderr = proc.communicate(tail, timeout=10)
            self.assertTrue(ready, stderr)
            self.assertEqual(stdout, b'QUJD' + tail)
            self.assertEqual(proc.returncode, code, stderr)


class NodeFixtureCleanupTest(unittest.TestCase):
    def test_non_object_receipts_do_not_skip_other_workers(self):
        worker = '''
import os, sys, time
from pathlib import Path
if os.name == 'nt':
    import wevia_windows_lock as fcntl
else:
    import fcntl
job = Path(sys.argv[1])
with (job / 'worker.lock').open('a+b') as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    (job / 'ready').touch()
    while not (job / 'cancel').exists():
        time.sleep(.01)
    time.sleep(float(sys.argv[2]))
    (job / 'done').touch()
'''
        for receipt in ('null', '[]'):
            with self.subTest(receipt=receipt), tempfile.TemporaryDirectory() as tmp:
                fixture = NodeFixture()
                fixture.state = Path(tmp) / 'state'
                fixture.node_log = Path(tmp) / 'node.log'
                fixture.exe = Path(tmp) / 'fixture.exe'
                fixture.exe.touch()
                jobs, children = [], []
                try:
                    for index, payload, delay in [(1, receipt, .02), (2, '{"phase":"running","started":true}', .15)]:
                        job = fixture.state / 'storage-transfers' / f'{index:032x}'
                        job.mkdir(parents=True)
                        (job / 'job.json').write_text(payload, encoding='utf-8')
                        jobs.append(job)
                        children.append(subprocess.Popen(
                            [sys.executable, '-B', '-c', worker, str(job), str(delay)],
                            cwd=Path(__file__).resolve().parents[1], stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL,
                        ))
                    deadline = time.monotonic() + 5
                    while not all((job / 'ready').exists() for job in jobs):
                        self.assertLess(time.monotonic(), deadline, 'workers did not acquire their locks')
                        self.assertTrue(all(child.poll() is None for child in children))
                        time.sleep(.01)
                    fixture.cancel_transfers()
                    self.assertTrue(all((job / 'done').exists() for job in jobs),
                                    'cleanup returned while a worker still held its lock')
                finally:
                    for job in jobs:
                        (job / 'cancel').touch()
                    for child in children:
                        try:
                            child.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            child.kill()
                            child.wait(timeout=5)
                self.assertTrue(all(child.returncode == 0 for child in children))


class NativeHttpTest(NodeFixture, unittest.TestCase):
    def setUp(self):
        self.prepare(self.addCleanup)

    def test_inbox_keeps_old_unread_and_pages_by_message_time(self):
        import base64
        self.activate()
        self.start()
        csrf = json.loads(self.await_get('/api/nodes', 200))['csrf']
        profile = dict(endpoint='1' * 64, member='2' * 64, incarnation='3' * 32)
        key = 'ssh-ed25519 ' + base64.b64encode(b'\0\0\0\x0bssh-ed25519\0\0\0\x20' + b'b' * 32).decode()
        (self.state / 'mesh').mkdir(exist_ok=True)
        (self.state / 'mesh/profile.json').write_text(json.dumps(
            dict(**profile, name='fixture', ssh_user='user', public_key=key, host_keys=[key])))
        folder = self.state / 'native-content'
        folder.mkdir(exist_ok=True)
        for i in range(201):
            item = f'{i:064x}'
            path = folder / (item + '.json')
            row = dict(item_id=item, request_id=f'{i:032x}', read=i != 0,
                       sender=dict(profile, endpoint=('4' if i else '5') * 64),
                       recipient=profile, received_at_ms=(i + 1) * 1000, item=dict(kind='text', text='t' * 500))
            path.write_text(json.dumps(row))
            os.utime(path, (1700000000 + i,) * 2)
            if i in (11, 200):
                status, res = self.action(dict(action='messages-list'), csrf)
                self.assertEqual(status, 200)
                page = res['messages']
                self.assertEqual(sum(not m['read'] for m in page), 1)
                self.assertEqual(sum(t['unread'] for t in res['threads']), 1)
                status, unchanged = self.action(dict(action='messages-list', if_revision=res['revision']), csrf)
                self.assertEqual((status, unchanged), (200, {'unchanged': True}))
        # Rewriting an old receipt must not move its message to the front.
        os.utime(folder / (f'{1:064x}.json'), None)
        status, changed = self.action(dict(action='messages-list', if_revision=res['revision']), csrf)
        self.assertEqual(status, 200)
        self.assertNotEqual(changed['revision'], res['revision'])
        self.assertEqual(changed['messages'], page)
        peer = page[-1]['peer']
        ids = []
        while page:
            ids.extend(m['id'] for m in reversed(page) if m['peer'] == peer)
            first = next(m for m in page if m['peer'] == peer)
            code, data = self.action(dict(action='messages-list', peer=peer, owner=res['owner'],
                                          before=dict(time=first['time'], id=first['id'])), csrf)
            self.assertEqual(code, 200)
            page = data['messages']
        self.assertEqual(ids, [f'{n:064x}' for n in range(200, 0, -1)])

    def test_m0_catalog_and_local_device_without_optional_adapters(self):
        self.activate()
        self.start()
        self.await_get('/api/nodes', 200)
        code, data = self.request('POST', '/mcp', json.dumps({
            'jsonrpc': '2.0', 'id': 1, 'method': 'tools/list',
        }), {'Content-Type': 'application/json'})
        self.assertEqual(code, 200)
        tools = {tool['name']: tool for tool in json.loads(data)['result']['tools']}
        self.assertEqual(set(tools), {'list_capabilities', 'describe_capability', 'call_capability',
                                    'list_devices', 'get_device_status', 'get_system_resources',
                                    'list_storage_sources', 'browse_files', 'get_file_info', 'read_file',
                                    'list_claude_projects', 'list_claude_sessions',
                                    'list_projects', 'get_project_workspace', 'create_project',
                                    'add_project_directory', 'create_directory',
                                    'list_agent_providers', 'get_environment', 'list_processes',
                                    'copy_files', 'list_transfers', 'get_transfer_results',
                                    'cancel_transfer', 'get_transfer_log',
                                    'run_command', 'list_terminal_shells', 'list_terminals', 'create_terminal', 'read_terminal',
                                    'write_terminal', 'close_terminal', 'start_background_command',
                                    'list_tasks', 'get_task', 'get_task_output', 'cancel_task',
                                    'delegate_to_codex', 'list_codex_models', 'list_codex_devices', 'respond_to_task',
                                    'list_project_agent_sessions', 'open_project_claude_session',
                                    'send_claude_message', 'get_claude_session', 'respond_to_claude', 'interrupt_claude',
                                    'wait_for_github_event'})
        self.assertTrue(tools['list_terminal_shells']['annotations']['readOnlyHint'])
        self.assertIn('wsl_distribution', tools['create_terminal']['inputSchema']['properties'])
        shells = self.mcp('list_terminal_shells', {'device': 'local'})
        self.assertTrue(shells['native'])
        self.assertIsInstance(shells['wsl_distributions'], list)
        self.assertFalse(shells['persistent_wsl'])  # No terminal service in this fixture.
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
        schema = self.mcp('describe_capability', {'id': 'storage.file.read'})['operations'][0]['inputSchema']
        self.assertEqual(schema, tools['read_file']['inputSchema'])
        self.assertIn('error', self.mcp('browse_files', {'location': {'source': 'local'}}, error=True))
        self.assertIn('error', self.mcp('call_capability', {'id': 'future.not.implemented'}, error=True))
        code, _ = self.request('POST', '/mcp', json.dumps({
            'jsonrpc': '2.0', 'id': 1, 'method': 'tools/list',
        }), {'Content-Type': 'application/json', 'Origin': 'http://invalid.example'})
        self.assertEqual(code, 403)

    def test_brief_directory_and_explicit_structured_result_are_independent(self):
        self.activate()
        self.start()
        self.await_get('/api/nodes', 200)
        def call(params):
            code, raw = self.request('POST', '/mcp', json.dumps({
                'jsonrpc':'2.0', 'id':1, 'method':'tools/call', 'params':params,
            }), {'Content-Type':'application/json'})
            self.assertEqual(code, 200)
            return json.loads(raw)['result']
        args = {'detail':'brief'}
        direct = call({'name':'list_devices','arguments':args})
        self.assertFalse(direct['isError'])
        self.assertEqual(json.loads(direct['content'][0]['text']),direct['structuredContent'])
        self.assertNotIn('capabilities',direct['structuredContent']['devices'][0])
        meta = {'wevia/resultMode':'structured'}
        generic = call({'name':'call_capability','arguments':{'id':'device.directory.list','arguments':args},'_meta':meta})
        self.assertEqual(generic['content'],[])
        self.assertEqual(generic['structuredContent'],direct['structuredContent'])
        full = call({'name':'list_devices','arguments':{},'_meta':meta})
        self.assertIn('capabilities',full['structuredContent']['devices'][0])
        self.assertEqual(full['content'],[])
        bad = call({'name':'list_devices','arguments':{'detail':'invalid'},'_meta':meta})
        self.assertTrue(bad['isError'])
        self.assertEqual(bad['content'][0]['type'],'text')

    def test_m1_existing_local_management_operations(self):
        self.activate()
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

        # Exercise paths containing cmd metacharacters as well as spaces.
        self.home = self.home / 'profile & !fixture!'
        self.home.mkdir()
        self.activate()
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
        # Full v2 frames must carry the common 4 MiB UTF-8 body contract. The
        # synthetic recipient is intentionally wrong: no operation is executed.
        large = json.dumps({'recipient':'f'*64,'account':'fixture','operation':'status',
                            'params':{'text':'中'*524288}},ensure_ascii=False).encode()
        status, received = relay(v2, '/api/node-manage', body=large, headers=headers)
        self.assertEqual(status,400);self.assertIn('身份不匹配',received['error'])
        empty = json.dumps({'recipient':'f'*64,'account':'fixture','operation':'status',
                            'params':{'text':''}},separators=(',',':')).encode()
        exact = empty[:-3]+b'x'*(4*1024*1024-len(empty))+empty[-3:]
        self.assertEqual(len(exact),4*1024*1024)
        status, received = relay(v2, '/api/node-manage', body=exact, headers=headers)
        self.assertEqual(status,400);self.assertIn('身份不匹配',received['error'])
        status, received = relay(v2, '/api/node-manage', body=exact+b' ', headers=headers)
        self.assertEqual(status,400);self.assertIn('正文超过 4 MiB',received['error'])
        # A desktop may redirect LocalAppData while SSH only sets USERPROFILE.
        env.pop('LOCALAPPDATA')
        self.assertEqual(relay(v2, '/api/node-manage', body=body, headers=headers)[0], 400)
        self.reap()
        self.assertFalse(locator.exists())
        native_home = self.home / 'AppData/Local/ClaudeWorkbench'
        self.assertFalse((native_home / locator.name).exists())
        self.assertFalse((native_home / f'Wevia management-{self.port}.exe').exists())

    @unittest.skipUnless(os.name == 'nt', 'Windows persistent named-pipe management')
    def test_windows_forward_relay_authenticates_and_reuses_http_connection(self):
        import base64
        import hmac
        import secrets
        from wevia_loopback import account_name

        owner = account_name()

        # A local synthetic receiver supplies a deterministic node identity;
        # no real network access or production account configuration is needed.
        fixture = Path(__file__).resolve().parent / 'fixtures/native-update-release.rs'
        subprocess.run(['rustc', str(fixture), '-o', str(self.state / 'pigeons.exe')],
                       check=True, capture_output=True)
        (self.state / 'ssh_ed25519').write_text('fixture', encoding='utf-8')
        (self.state / 'receiver.json').write_text(json.dumps({
            'enabled': False, 'port': 22, 'member_gateway': True}), encoding='utf-8')
        self.activate()
        self.start(WEVIA_TEST_FIXTURES=str(self.home))
        capability = 'node.management.windows-forward.v1'
        info = json.loads(self.await_get('/api/node-info', 200, lambda raw:
            json.loads(raw)['endpoint'] == 'a' * 64 and capability in json.loads(raw)['capabilities']))
        script = Path(__file__).resolve().parents[1] / 'terminal-prototype/src/peer_control/owner-pipe-v2.cmd'
        helper = script.read_text().strip().replace('__PORT__', str(self.port)).replace(
            '__owner-pipe-relay', '__owner-pipe-info')
        # Match the production client's descriptor lookup, including the cmd
        # wrapper and the USERPROFILE-only SSH environment.
        env = {**os.environ, 'USERPROFILE': str(self.home)}
        env.pop('LOCALAPPDATA', None)
        result = subprocess.run(helper, env=env, capture_output=True, timeout=12)
        self.assertEqual(result.returncode, 0, result.stderr)
        descriptor = json.loads(result.stdout)
        token = base64.urlsafe_b64decode(descriptor['token'] + '=')

        def handshake(valid=True):
            sock = socket.create_connection(('127.0.0.1', descriptor['port']), timeout=5)
            try:
                nonce = secrets.token_bytes(32)
                sock.sendall(b'WVP1' + nonce)
                def read_exact(size):
                    data = bytearray()
                    while len(data) < size:
                        chunk = sock.recv(size - len(data))
                        if not chunk:
                            raise EOFError('forward handshake closed early')
                        data.extend(chunk)
                    return bytes(data)
                server = read_exact(32)
                proof = read_exact(32)
                self.assertTrue(hmac.compare_digest(proof, hmac.digest(
                    token, b'WVP1S' + nonce + server, 'sha256')))
                sock.sendall(hmac.digest(token, b'WVP1C' + nonce + server, 'sha256')
                             if valid else bytes(32))
                if valid:
                    self.assertEqual(read_exact(4), b'WVP1')
                    return sock
                try:
                    self.assertEqual(sock.recv(1), b'')
                except ConnectionResetError:
                    pass
                sock.close()
            except BaseException:
                sock.close()
                raise

        handshake(False)
        conn = HTTPConnection('127.0.0.1', self.port, timeout=5)
        self.addCleanup(conn.close)
        conn.sock = handshake()
        original = conn.sock
        headers = {'Content-Type': 'application/json', 'X-Wevia-Management': '1',
                   'X-Wevia-Control': '1', 'Connection': 'keep-alive'}
        def manage(operation, params=None):
            conn.request('POST', '/api/node-manage', json.dumps({
                'recipient': info['endpoint'], 'account': owner,
                'operation': operation, 'params': params or {}}), headers)
            reply = conn.getresponse()
            data = json.loads(reply.read())
            self.assertEqual(reply.status, 200, data)
            self.assertFalse(reply.will_close)
            self.assertIs(conn.sock, original)
            self.assertEqual(data['endpoint'], info['endpoint'])
            return data['result']

        self.assertIn('node.management.windows-probe.v1', info['capabilities'])
        third = dict(id='c'*64, name='third member', platform='windows', capabilities=[], revision=1)
        digests = []
        for devices in ([third], []):
            conn.request('GET', '/api/node-info', headers=headers)
            reply = conn.getresponse()
            current = json.loads(reply.read())
            self.assertEqual(current['endpoint'], info['endpoint'])
            digests.append(current['directory_digest'])
            self.assertIs(conn.sock, original)
            conn.request('POST', '/api/directory', json.dumps({
                'recipient': info['endpoint'], 'devices': devices}), headers)
            reply = conn.getresponse()
            directory = json.loads(reply.read())
            self.assertEqual(directory['endpoint'], info['endpoint'])
            self.assertIn(third, directory['devices'])
            self.assertIs(conn.sock, original)
        self.assertNotEqual(*digests)
        manage('status')
        manage('rename', {'name': 'resident fixture'})
        self.assertEqual(manage('status')['name'], 'resident fixture')
        conn.request('GET', '/api/node-health', headers={'Connection': 'keep-alive'})
        denied = conn.getresponse()
        self.assertEqual(denied.status, 403)
        denied.read()
        conn.close()
        self.reap()
        locator = self.home / 'AppData/Local/ClaudeWorkbench/console-runtime' / (
            f'node-management-forward-{self.port}.json')
        self.assertFalse(locator.exists())

    def check_relay_rejection(self, suffix):
        locator = self.home / 'AppData/Local/ClaudeWorkbench' / f'node-management-{self.port}.json'
        locator.parent.mkdir(parents=True, exist_ok=True)
        locator.write_text(json.dumps({'pipe': suffix}), encoding='utf-8')
        client = subprocess.run([self.exe, '__owner-pipe-relay', str(self.port)],
                                env={**os.environ, 'USERPROFILE': str(self.home)},
                                input=(f'POST /api/node-manage HTTP/1.1\r\nHost: 127.0.0.1:{self.port}\r\n'
                                       'Content-Length: 2\r\n\r\n{}').encode('ascii'),
                                capture_output=True, timeout=8)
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
        self.assertEqual(set(health) - {'mesh_ingress'}, {'protocol', 'version', 'state_id', 'endpoint'})
        self.assertFalse(health.get('mesh_ingress'))
        self.assertEqual(self.request('GET', '/api/node-info')[0], 503)
        self.assertEqual(self.request('GET', '/')[0], 503)

        self.activate()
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
            'ssh_enabled': panel['local']['ssh_enabled'],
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
        import pwd
        source_id, target_id = 'a' * 64, 'b' * 64
        connections = self.forward_to(target, sftp_server)
        # Old trusted connections must exist on disk before the first upgraded
        # launch. A later write is outside the migration snapshot.
        (self.state / 'nodes.json').write_text(json.dumps([{
            'endpoint': target_id, 'ssh_user': pwd.getpwuid(os.getuid()).pw_name, 'name': 'saved target', 'control_port': target.port
        }]), encoding='utf-8')
        for node, endpoint, name in [(target, target_id, 'target'), (self, source_id, 'source')]:
            node.transport(endpoint)
            (node.state / 'device.json').write_text(json.dumps({'name': name}), encoding='utf-8')
            node.activate()
            node.start()
            node.await_get('/api/node-health', 200, lambda data: json.loads(data)['endpoint'] == endpoint)

            # The source starts probing records restored from disk immediately.
            # Publish the target's component before that first sample is taken.
            if node is target and capability:
                target.await_get('/api/node-info', 200, lambda data: capability in json.loads(data)['capabilities'])

        panel = json.loads(self.await_get('/api/nodes', 200))
        token = panel['csrf']

        def action(**params):
            code, value = self.action(params, token)
            self.assertEqual(code, 200, value)
            return value

        def manage(endpoint, operation, params=None, connection=None):
            return action(action='node-manage', endpoint=endpoint, operation=operation,
                          params=params or {}, connection=connection)

        def connected(data):
            for peer in json.loads(data)['peers']:
                info = (peer.get('result') or {}).get('node') or {}
                if (peer['endpoint'] == target_id and info.get('control_version') == 1
                        and (not capability or capability in info.get('capabilities', []))):
                    return True
            return False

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
        # Discovery owns one persistent channel; management opens its own
        # channel once and reuses it for both reads and writes.
        self.assertEqual(connections.read_text().splitlines(), ['channel'])
        self.assertEqual(manage(target_id, 'status', connection=connection)['name'], 'target')
        self.assertEqual(connections.read_text().splitlines(), ['channel', 'channel'])
        manage(target_id, 'rename', {'name': 'renamed target'}, connection)
        self.assertEqual(manage(target_id, 'status', connection=connection)['name'], 'renamed target')
        self.assertEqual(connections.read_text().splitlines(), ['channel', 'channel'])
        self.assertEqual(manage('local', 'status')['name'], 'source')
        local_cc = next(a for a in manage('local','agent-info')['agents'] if a['id']=='claude-code')
        self.assertFalse(local_cc['ready'])
        self.assertTrue(local_cc['diagnostic']['label'])

        job = '1' * 32
        records = target.state / 'storage-transfers' / job
        records.mkdir(parents=True)
        (records / 'job.json').write_text(json.dumps({'id': job, 'phase': 'complete'}), encoding='utf-8')
        (records / 'transfer.log').write_text('target result', encoding='utf-8')
        self.assertEqual([row['id'] for row in manage(target_id, 'transfer-list', connection=connection)['jobs']], [job])
        self.assertEqual(manage(target_id, 'transfer-log', {'job': job}, connection)['text'], 'target result')
        # D5 owner bindings must not make old management clients or tasks
        # from nodes that never joined the mesh require a MemberRef.
        self.assertEqual(manage(target_id, 'transfer-get', {'job': job}, connection)['phase'], 'complete')
        self.assertEqual(manage(target_id, 'transfer-results', {'job': job, 'offset': 0}, connection)['entries'], [])
        self.assertTrue(manage(target_id, 'transfer-cancel', {'job': job}, connection)['accepted'])
        self.assertEqual(manage('local', 'transfer-list')['jobs'], [])

        for node in (self, target):
            code, data = node.request('POST', '/mcp', json.dumps({
                'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
                'params': {'name': 'list_capabilities', 'arguments': {}},
            }), {'Content-Type': 'application/json'})
            self.assertEqual(code, 200)
            result = json.loads(data)['result']
            self.assertFalse(result['isError'], result)
            self.assertEqual({d['id'] for d in result['structuredContent']['devices']},
                             {source_id, target_id} if node is self else {target_id})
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
        unbound = dict(transfer['task'])
        unbound.pop('owner_account')
        self.assertIn('error', self.mcp('get_task', {'task': unbound}, error=True))
        self.assertIn('error', self.mcp('get_task_output', {'task': {**unbound, 'owner_account': 'wrong'}}, error=True))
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
        self.assertIn('error', target.mcp('get_device_status', {'device': source_id}, error=True))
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
        settings = {**values, 'settings': {'model':'fixture','effort':'high'}}
        for invalid in ({}, {'connection':'stale'}):
            self.assertIn('error', self.mcp('call_capability', {'id':'agent.claude.runtime_apply',
                'arguments':{**settings, **invalid}}, error=True))
        changed = self.mcp('call_capability', {'id':'agent.claude.runtime_apply',
            'arguments':{**settings, 'connection':connection}})
        self.assertEqual(changed['runtime']['applied'],{'model':'fixture','effort':'high'})
        self.assertIn('error',self.mcp('call_capability', {'id':'agent.claude.permission_mode','arguments':{
            **values,'connection':connection,'request':{'subtype':'set_permission_mode','mode':'bypassPermissions'}}},error=True))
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
        self.assertRegex(discover['_meta']['wevia/toolsetRevision'],r'^[a-f0-9]{64}$')
        plain_meta={'io.modelcontextprotocol/protocolVersion':'2026-07-28'}
        ticket_meta={**plain_meta,'io.modelcontextprotocol/clientCapabilities':{
            'extensions':{'io.modelcontextprotocol/tasks':{}}}}
        # Same bound session, two different negotiated tool contracts.
        listing=session_call('tools/list',{'_meta':plain_meta})
        codex=[t for t in listing['tools'] if t['name']=='delegate_to_codex']
        self.assertEqual(len(codex),1)
        self.assertIn('weviar_project',codex[0]['inputSchema']['properties'])
        direct=[t for t in listing['tools'] if t['name']=='wait_for_github_event']
        self.assertEqual(len(direct),1)
        self.assertEqual(set(direct[0]['inputSchema']['required']),{'device','id','session','request_id','repo','event'})
        local_args={k:v for k,v in watch_args.items() if k!='connection'}
        local_args['device']='local'
        direct_call=session_call('tools/call',{'_meta':plain_meta,'name':'wait_for_github_event','arguments':local_args})
        self.assertFalse(direct_call['isError'],direct_call)
        self.assertEqual(direct_call['structuredContent']['task'],task)
        listing=session_call('tools/list',{'_meta':ticket_meta})
        codex=[t for t in listing['tools'] if t['name']=='delegate_to_codex']
        self.assertEqual(len(codex),1)
        self.assertNotIn('weviar_project',codex[0]['inputSchema']['properties'])
        bound=[t for t in listing['tools'] if t['name']=='wait_for_github_event']
        self.assertEqual(len(bound),1)
        self.assertEqual(bound[0]['inputSchema']['required'],['repo','event'])
        ticket_args={k:v for k,v in local_args.items() if k not in ('device','id','session')}
        ticket=session_call('tools/call',{'_meta':ticket_meta,'name':'wait_for_github_event','arguments':ticket_args})
        self.assertEqual(ticket['taskId'],task['id'])
        self.assertEqual(session_call('tasks/get',{'_meta':ticket_meta,'taskId':task['id']})['status'],'working')
        self.assertTrue(self.mcp('cancel_task',{'task':task,'connection':connection})['accepted'])
        self.assertEqual(session_call('tasks/get',{'_meta':ticket_meta,'taskId':task['id']})['status'],'cancelled')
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
        # Application errors deliberately close the node HTTP connection. A
        # later read can reconnect; successful hot operations must then reuse it.
        established = connections.read_text().splitlines()
        for _ in range(3):
            self.assertEqual(manage(target_id, 'status', connection=connection)['name'], 'M1 target')
        self.assertEqual(connections.read_text().splitlines(), established)
        # Member management belongs to the panel, including on managed sessions.
        for op in ('device.connection.pair', 'device.connection.unpair', 'device.connection.authorize_key',
                   'device.lifecycle.invite', 'device.lifecycle.retire', 'device.lifecycle.replace'):
            self.assertIn('error', target.mcp('call_capability', {'id': op, 'arguments': {}}, error=True))

    @unittest.skipUnless(os.name == 'posix', 'Unix account-local test transport')
    def test_project_panel_creates_terminal_in_selected_peer_directory(self):
        target = NodeFixture()
        target.prepare(self.addCleanup)
        target.start_terminal_fixture()
        action, _, connection, _ = self.pair_nodes(target)
        device = 'b' * 64
        directory = target.home / 'project with spaces'
        directory.mkdir()
        created = action(action='terminal-new', endpoint=device, connection=connection, cwd=str(directory))
        session = {'device': device, 'connection': connection, 'session_id': created['session']['id'],
                   'owner_account': created['owner_account']}
        try:
            self.mcp('write_terminal', {**session, 'input': "pwd > panel-cwd.txt\r"})
            marker = directory / 'panel-cwd.txt'
            deadline = time.monotonic() + 6
            while time.monotonic() < deadline:
                if marker.exists() and marker.read_text().strip() == str(directory):
                    break
                time.sleep(.05)
            else:
                self.fail('终端未在项目登记的远端目录中执行')
        finally:
            self.mcp('close_terminal', session)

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
        self.assertEqual(short, {'phase': 'error', 'exit_code': 7, 'stdout': 'out', 'stderr': 'err'})
        full = self.mcp('run_command', {**binding, 'command': 'exit 0', 'detail': 'full'})
        self.assertEqual((full['device'], full['connection'], full['stdout'], full['stdout_truncated']), (device, connection, '', False))
        raw = self.mcp('run_command', {**binding, 'shell': 'ssh', 'command': 'printf raw-fixture; exit 6'})
        self.assertEqual((raw['exit_code'], raw['stdout']), (6, 'raw-fixture'))
        self.assertIn('error', self.mcp('run_command', {'device': device, 'connection': 'stale',
                                                       'command': 'exit 0'}, error=True))

        created = self.mcp('create_terminal', {**binding, 'cwd': str(target.home), 'rows': 24, 'cols': 80})
        session = created['session']['id']
        terminal = {**binding, 'session_id': session, 'owner_account': created['owner_account']}
        try:
            self.assertIn('error', self.mcp('read_terminal', {**binding, 'session_id': session}, error=True))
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
    def test_commands_report_back_after_lost_replies_and_a_node_restart(self):
        import uuid
        from wevia_platform import ARCH
        target = NodeFixture()
        target.prepare(self.addCleanup)
        target.start_terminal_fixture()
        self.start_terminal_fixture()
        worker = self.app / 'terminal-bin' / ARCH / 'workbench'
        worker.parent.mkdir(parents=True)
        shutil.copy2(self.home / '.local/share/claude-workbench/bin/workbench', worker)
        self.serve_agent_component()
        # The target offers this only after asking its installed helper.
        _, _, connection, _ = self.pair_nodes(target, 'terminal.command.v2')
        # Names and the short connection of the brief listing are enough.
        row = next(row for row in self.mcp('list_devices', {'detail': 'brief'})['devices'] if row['name'] == 'target')
        self.assertTrue(connection.startswith(row['connection']) and row['connection'] != connection)
        remote = {'device': 'Target', 'connection': row['connection']}
        script = "echo run >> runs\nprintf '%s' \"it's $HOME\"\nexit 3\n"
        (self.home / 'ssh.drop').touch()
        self.assertEqual(self.mcp('run_command', {**remote, 'shell': 'bash', 'cwd': str(target.home), 'command': script}),
                         {'phase': 'error', 'exit_code': 3, 'stdout': f"it's {target.home}"})
        self.assertFalse((self.home / 'ssh.drop').exists())
        self.assertEqual((target.home / 'runs').read_text(), 'run\n')
        # Lose every reply including the retries. The receipt must still
        # identify a single execution and support the advertised reads.
        drop = self.home / 'ssh.drop'
        drop.write_bytes(b'all')
        try:
            lost = self.mcp('run_command', {**remote, 'shell': 'bash', 'cwd': str(target.home), 'command': script})
        finally:
            drop.unlink(missing_ok=True)
        self.assertEqual(lost['phase'], 'unknown')
        recovered = self.mcp('get_task', {'task': lost['task']})
        self.assertEqual(recovered['record']['exit_code'], 3)
        self.assertEqual(recovered['operations'], ['get', 'output'])
        self.assertEqual((target.home / 'runs').read_text(), 'run\nrun\n')
        self.assertIn('error', self.mcp('run_command', {'device': 'missing', 'command': 'exit 0'}, error=True))

        gate = 'while [ ! -f notice-release ]; do /bin/sleep .1; done; printf finished; exit 4'
        notify = {'notify_session': 'synthetic-session', 'notify_note': 'continue here', 'command': gate}
        refused = uuid.uuid4().hex
        self.assertIn('error', self.mcp('start_background_command', {**remote, **notify, 'cwd': str(target.home),
            'notify_session': 'unknown-session', 'request_id': refused}, error=True))
        self.assertFalse((target.home / 'terminal-fixture/command-jobs' / refused).exists())
        tasks = []
        shared_id = uuid.uuid4().hex
        for binding, home in ((remote, target.home), ({'device': 'local'}, self.home)):
            args = {**binding, **notify, 'cwd': str(home), 'request_id': shared_id}
            receipt = self.mcp('start_background_command', args)
            self.assertEqual(receipt.get('notify'), 'registered', receipt)
            tasks.append(receipt['task'])
        pending = self.state / 'task-notices'
        self.assertCountEqual([json.loads(path.read_text(encoding='utf-8'))['task'] for path in pending.glob('*.json')], tasks)
        self.reap()
        self.start()
        self.await_get('/api/nodes', 200)
        self.assertIsNone(self.github_store.claim('fixture-session', 'synthetic-session'))
        for home in (target.home, self.home):
            (home / 'notice-release').touch()
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline and any(pending.iterdir()):
            time.sleep(.1)
        self.assertEqual(list(pending.iterdir()), [])
        # A retry can already see a final job. Registration must still work
        # without duplicating either device's original delivery.
        replay = self.mcp('start_background_command', args)
        self.assertEqual((replay['phase'], replay.get('notify')), ('error', 'registered'))
        while time.monotonic() < deadline and any(pending.iterdir()):
            time.sleep(.1)
        self.assertEqual(list(pending.iterdir()), [])
        events = []
        while claim := self.github_store.claim('fixture-session', 'synthetic-session'):
            events += self.github_store.members(claim['seq'])
            self.github_store.sent(claim['seq'])
        self.assertCountEqual([event['task'] for event in events], tasks)
        for event in events:
            self.assertEqual((event['purpose'], event['phase'], event['exit_code'], event['stdout_tail']),
                             ('continue here', 'error', 4, 'finished'))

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
        # The management channel invokes the receiving node's own packaged
        # worker, in contrast to the standalone terminal-rpc fixture.
        from wevia_platform import ARCH
        worker_dir=target.app/'terminal-bin'/ARCH
        worker_dir.mkdir(parents=True,exist_ok=True)
        shutil.copy2(target.home/'.local/share/claude-workbench/bin/workbench',worker_dir/'workbench')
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
        brief = self.mcp('browse_files', {'location':{**bound, 'path':str(directory)}, 'detail':'brief'})
        self.assertEqual(brief['connection'], connection)
        self.assertEqual(brief['entries'], [
            {k:v for k,v in item.items() if k not in ('size','type','modified','modified_ms','mime_type')}
            for item in listing['entries']
        ])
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
        # Check the canonical identity of the server's account-relative directory link.
        (target.home / 'shortcut').symlink_to(directory, target_is_directory=True)
        path = 'shortcut/source.bin'
        args = {'source': {**bound, 'path': path},
                'destination': {'source': 'local', 'path': str(destination)}, 'directory': False}
        self.assertIn('error', self.mcp('copy_files', {**args, 'source': {
            'source': bound['source'], 'path': path}}, error=True))
        self.assertIn('error', self.mcp('copy_files', {**args, 'source': {
            **args['source'], 'connection': 'stale'}}, error=True))
        receipt = self.mcp('copy_files', args)
        job = receipt['job']
        self.assertEqual(receipt['owner_device'], 'a' * 64)
        record = json.loads((self.state / 'storage-transfers' / job / 'job.json').read_bytes())
        expected = str(remote_file.resolve())
        if sys.platform == 'darwin':
            import unicodedata
            expected = unicodedata.normalize('NFD', expected).casefold()
        self.assertEqual(record['source_identity'], ['sftp:' + bound['source'], expected])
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

        self.serve_agent_component()
        (directory / 'notice.bin').write_bytes(payload)
        args.update(source={**bound, 'path': str(directory / 'notice.bin')}, notify_note='next step')
        self.assertIn('error', self.mcp('copy_files', {**args, 'notify_session': 'unknown-session'}, error=True))
        self.assertFalse((destination / 'notice.bin').exists())
        receipt = self.mcp('copy_files', {**args, 'notify_session': 'synthetic-session'})
        self.assertEqual(receipt.get('notify'), 'registered', receipt)
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline and any((self.state / 'task-notices').iterdir()):
            time.sleep(.05)
        claim = self.github_store.claim('fixture-session', 'synthetic-session')
        event, = self.github_store.members(claim['seq'])
        self.assertEqual({key: event[key] for key in ('purpose', 'phase', 'copy')},
                         {'purpose': 'next step', 'phase': 'complete', 'copy': f'notice.bin → {destination}'})
        self.assertEqual(event['task']['id'], receipt['job'])
        self.assertEqual((destination / 'notice.bin').read_bytes(), payload)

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
