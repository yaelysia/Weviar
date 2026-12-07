"""Exercise the installed Rust server in a synthetic slot with an empty PATH."""
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time
import unittest


class NativeHttpTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        self.state = root / 'state'
        self.slot = 'v1.2.3-' + 'a' * 32
        install = self.state / 'updates/versions' / self.slot
        app = install / 'app'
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
            **os.environ, 'HOME': str(self.home), 'USERPROFILE': str(self.home),
            'LOCALAPPDATA': str(self.home), 'APPDATA': str(self.home), 'PATH': str(self.home),
            'WEVIA_CLAUDE_CLI': str(self.home / 'missing'), 'WEVIA_LOOPBACK_PORT': str(self.port),
        }
        self.child = subprocess.Popen(
            [self.exe, 'serve', '--state', str(self.state)], cwd=self.home, env=env,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        self.addCleanup(self.reap)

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
        self.fail(f'{path} did not return the expected {status} response, exit={self.child.poll()}')

    def action(self, op, token):
        status, body = self.request(
            'POST', '/api/nodes', json.dumps(op),
            {'Content-Type': 'application/json', 'Origin': self.origin, 'X-Workbench-Node': token},
        )
        return status, json.loads(body)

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
        ssh = socket.socket()
        self.addCleanup(ssh.close)
        ssh.bind(('127.0.0.1', 0))
        ssh.listen(2)
        endpoint = 'b' * 64
        settings = {'port': ssh.getsockname()[1], 'enabled': True}
        (self.state / 'receiver.json').write_text(json.dumps(settings), encoding='utf-8')
        # An opaque stand-in keeps the node from invoking ssh-keygen. The
        # fixture never speaks SSH or contacts an external Pigeons service.
        (self.state / 'ssh_ed25519').write_text('fixture', encoding='utf-8')
        pigeons = self.state / 'pigeons'
        pigeons.write_text(
            '#!/bin/sh\n'
            'case "$1" in\n'
            '  version) echo "pigeons v0.2.4" ;;\n'
            f'  roost) echo "roost is running! id: {endpoint}"; echo "fixture pid $$"; exec /bin/sleep 45 ;;\n'
            '  *) exit 1 ;;\n'
            'esac\n', encoding='utf-8',
        )
        pigeons.chmod(0o700)
        self.start()
        self.await_get('/api/node-health', 200, lambda data: json.loads(data)['endpoint'] == endpoint)
        self.assertEqual(self.request('GET', '/api/nodes')[0], 503)
        lines = (self.state / 'roost.out').read_text(encoding='utf-8').splitlines()
        pid = int(next(s.removeprefix('fixture pid ') for s in lines if s.startswith('fixture pid ')))
        (self.state / f'node-stop-{self.child.pid}').touch()
        self.assertEqual(self.child.wait(timeout=12), 0)
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)
