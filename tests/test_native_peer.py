"""Exercise the packaged Rust control pool with a disposable stdio peer."""
import json
from pathlib import Path
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

import wevia_native_peer
import wevia_native_system as native
import wevia_peer_control as control


PEER = r"""
import json, os, sys, time
from pathlib import Path
root = Path(sys.argv[1])
def record(name, value):
    with (root / name).open('a', encoding='utf-8') as f:
        f.write(json.dumps(value) + '\n')
record('starts', sys.argv[2:])
stdin, stdout = sys.stdin.buffer, sys.stdout.buffer
while line := stdin.readline():
    method, route, _ = line.decode().split()
    headers = {}
    while (line := stdin.readline()) not in (b'\r\n', b''):
        k, v = line.decode().split(':', 1)
        headers[k.lower()] = v.strip()
    body = json.loads(stdin.read(int(headers['content-length']))) if 'content-length' in headers else {}
    record('requests', [method, route, body.get('kind')])
    kind = body.get('kind')
    if kind == 'disconnect' or (root/'drop-next').exists():
        (root/'drop-next').unlink(missing_ok=True)
        break
    if kind == 'block':
        (root/'blocked').touch()
        time.sleep(30)
    data = json.dumps({'pid':os.getpid(),'body':body, 'managed':headers.get('x-wevia-management')}).encode()
    stdout.write(b'HTTP/1.1 200 OK\r\nContent-Length: ' + str(len(data)).encode() + b'\r\n\r\n' + data)
    stdout.flush()
"""


class NativePeerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = Path(__file__).resolve().parents[1]
        cls.lib = native.bind(root / 'terminal-prototype/target/release' / native.LIBRARY_NAME)

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        script = self.root / 'peer.py'
        script.write_text(PEER, encoding='utf-8')
        self.command = [sys.executable, '-B', str(script), str(self.root), '-tt', 'peer']
        with patch.object(native, 'library', return_value=self.lib):
            self.pool = control.Pool()
        self.assertIsInstance(self.pool, wevia_native_peer.Pool)
        self.addCleanup(self.pool.close)
        self.key = ('a' * 64, 'fixture', 'generation')
        self.channel = self.pool.channel(self.key)

    def request(self, path='/api/node-info', body=None, timeout=5):
        return self.channel.request(self.command, 17777, path, body, timeout=timeout)

    def rows(self, name):
        return [json.loads(s) for s in (self.root / name).read_text(encoding='utf-8').splitlines()]

    def test_reuse_reads_reconnect_but_uncertain_writes_are_not_replayed(self):
        pid = self.request()[1]['pid']
        again = self.pool.channel(self.key)
        status, data, _ = again.request(lambda: self.fail('rebuilt a live SSH command'), 17777,
                                        '/api/node-manage', {'kind': 'fixture'}, timeout=5)
        self.assertEqual((status, data), (200, {'pid': pid, 'body': {'kind': 'fixture'}, 'managed': '1'}))
        (self.root / 'drop-next').touch()
        self.assertNotEqual(self.request()[1]['pid'], pid)
        with self.assertRaises(control.ConnectionLost):
            self.request('/api/directory', {'kind': 'disconnect'})
        self.assertEqual(self.rows('requests').count(['POST', '/api/directory', 'disconnect']), 1)
        self.assertEqual(len(self.rows('starts')), 2)
        self.request('/api/node-manage', {'kind': 'fixture'})
        self.assertIn('StrictHostKeyChecking=yes', self.rows('starts')[-1])
        self.pool.forget(self.key[0])
        with self.assertRaises(control.ConnectionLost):
            self.request()
        self.assertEqual(len(self.rows('starts')), 3)

    def test_timeout_and_revocation_interrupt_a_pending_request(self):
        # Start the peer first: the short limit must not count its startup.
        self.assertEqual(self.request()[0], 200)
        with self.assertRaises(control.ConnectionLost):
            self.request('/api/directory', {'kind': 'block'}, timeout=0.3)
        (self.root / 'blocked').unlink(missing_ok=True)
        self.assertEqual(self.request()[0], 200)
        errors = []
        def pending():
            try:
                self.request('/api/directory', {'kind': 'block'})
            except control.ConnectionLost as error:
                errors.append(error)
        task = threading.Thread(target=pending)
        task.start()
        try:
            deadline = time.monotonic() + 3
            while not (self.root / 'blocked').exists() and time.monotonic() < deadline:
                time.sleep(.005)
            self.assertTrue((self.root / 'blocked').exists())
            self.pool.forget(self.key[0])
        finally:
            task.join(6)
        self.assertFalse(task.is_alive())
        self.assertEqual(len(errors), 1)
        self.assertEqual(len(self.rows('starts')), 2)


class NativeRegistryTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = Path(__file__).resolve().parents[1]
        cls.lib = native.bind(root / 'terminal-prototype/target/release' / native.LIBRARY_NAME)

    def setUp(self):
        bound = patch.object(native, 'library', return_value=self.lib)
        bound.start()
        self.addCleanup(bound.stop)

    def test_directory_preserves_digest_and_paired_precedence(self):
        import wevia_directory
        import wevia_native_directory
        import workbench_node as wb
        with tempfile.TemporaryDirectory() as root:
            node = wb.Node(Path(root), restore=False)
            self.addCleanup(node.executor.shutdown)
            self.assertIsInstance(node._native_directory, wevia_native_directory.Directory)
            local = {'endpoint':'a'*64, 'platform':'linux', 'name':'测试😀"\\', 'capabilities':['system.manage']}
            remote = {'id':'b'*64, 'revision':20, 'platform':'darwin', 'name':'paired', 'capabilities':[]}
            node.peers[remote['id']] = {'last_node':remote}
            spoof = {**remote,'name':'gossip'}
            snap = node.directory_snapshot(local, [spoof], direct=(remote['id'], remote))
            self.assertEqual(snap[1], wevia_directory.digest(snap[0]))
            self.assertEqual(node.directory[remote['id']], remote)
            self.assertIs(node.directory_snapshot(local), snap)
            self.assertIs(node.directory_snapshot(local, [{**spoof,'revision':21}]), snap)
            with self.assertRaises(ValueError):
                node.directory_snapshot(local, [spoof] * 513)
            self.assertIs(node.directory_snapshot(local), snap)

    def test_mcp_uses_component_token_and_preserves_session_http_status(self):
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
        from urllib.error import HTTPError
        from unittest.mock import Mock
        import wevia_capabilities as caps
        received = []
        calls = []
        token = 'synthetic'
        timeout_release = threading.Event()
        cold_started, cold_release = threading.Event(), threading.Event()
        class Component(BaseHTTPRequestHandler):
            def log_message(self, *unused):
                pass
            def reply(self, code, value):
                data = json.dumps(value).encode()
                self.send_response(code)
                self.send_header('Content-Type','application/json')
                self.send_header('Content-Length',str(len(data)))
                self.end_headers()
                self.wfile.write(data)
            def do_GET(self):
                calls.append('GET')
                if self.path == '/api/projects' and token == 'concurrent':
                    cold_started.set()
                    cold_release.wait(5)
                self.reply(200, {'csrf':token, 'projects':[]})
            def do_POST(self):
                value = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                if self.path.startswith('/mcp/'):
                    self.reply(401, {'error':'expired'})
                else:
                    calls.append('POST')
                    if value['workspace'] == 'timeout':
                        timeout_release.wait(25)
                        return
                    if value['workspace'] == 'forbidden':
                        return self.reply(403, {'error':'无权执行此操作'})
                    if self.headers['X-Workspace-Token'] != token:
                        return self.reply(403, {'error':'请求来源校验失败'})
                    received.append((self.path,self.headers['Origin'],self.headers['X-Workspace-Token'],value))
                    self.reply(200, {'ok':True})
        server = ThreadingHTTPServer(('127.0.0.1',0),Component)
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever,daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        node=Mock()
        base=f'http://127.0.0.1:{server.server_port}'
        binding = {'url':base, 'owner_url':base, 'pairing':'first'}
        node.component_url.return_value = binding
        def invoke(op, arguments, device='local'):
            return caps.rpc(node, {'method':'tools/call','id':42,'params':{'name':'call_capability',
                'arguments':{'device':device,'capability':caps.CLAUDE,'operation':op,'arguments':arguments}}})['result']
        self.assertEqual(invoke('projects',{})['structuredContent'], {'projects':[]})
        self.assertEqual(invoke('register_project',{'workspace':'合成目录'})['structuredContent'], {'ok':True})
        self.assertEqual(received,[('/api/projects',base,'synthetic',{'workspace':'合成目录'})])
        self.assertEqual(calls, ['GET', 'GET', 'POST'])
        def register(workspace):
            calls.clear()
            return invoke('register_project', {'workspace':workspace})
        self.assertFalse(register('cached')['isError'])
        self.assertEqual(calls, ['POST'])
        token = 'rotated'
        self.assertFalse(register('rotated')['isError'])
        self.assertEqual(calls, ['POST', 'GET', 'POST'])
        self.assertEqual(received[-1][2], token)
        self.assertTrue(register('forbidden')['isError'])
        self.assertEqual(calls, ['POST'])
        # During a token refresh, the original port can belong to a new pairing.
        # The rejected write must stay attached to the original generation.
        token = 'next'
        replacement = {**binding, 'pairing':'second'}
        node.component_url.side_effect = [binding, replacement]
        previous = received.copy()
        response = register('moved')
        self.assertIn('连接已变化', response['structuredContent']['error'])
        self.assertEqual((calls, received), (['POST', 'GET'], previous))
        node.component_url.side_effect = None
        node.component_url.return_value = replacement
        self.assertFalse(register('new pairing')['isError'])
        self.assertEqual(calls, ['GET', 'POST'])

        from concurrent.futures import ThreadPoolExecutor
        token = 'concurrent'
        barrier = threading.Barrier(2)
        first_lookup = threading.local()
        def resolve(*unused, **kwargs):
            if not getattr(first_lookup, 'done', False):
                first_lookup.done = True
                barrier.wait(timeout=4)
            return {**binding, 'pairing':'third'}
        calls.clear()
        node.component_url.side_effect = resolve
        with ThreadPoolExecutor(2) as pool:
            pending = [pool.submit(invoke, 'register_project', {'workspace':name}) for name in ('one', 'two')]
            try:
                self.assertTrue(cold_started.wait(4))
            finally:
                cold_release.set()
            self.assertTrue(all(not reply.result(timeout=5)['isError'] for reply in pending))
        self.assertEqual(calls, ['GET', 'POST', 'POST'])
        node.component_url.side_effect = None
        node.component_url.return_value = {**binding, 'pairing':'third'}
        try:
            self.assertTrue(register('timeout')['isError'])
            self.assertEqual(calls, ['POST'])
        finally:
            timeout_release.set()
        node.component_url.return_value = base
        calls.clear()
        for peer in ('a' * 64, 'b' * 64):
            self.assertFalse(invoke('register_project', {'workspace':'legacy'}, peer)['isError'])
        self.assertEqual(calls, ['GET', 'POST', 'GET', 'POST'])
        self.assertTrue(invoke('register_project',{'workspace':0})['isError'])
        with self.assertRaises(HTTPError) as denied:
            caps.session_rpc(node,'fixture','Bearer test',{'method':'server/discover','id':1})
        self.assertEqual(denied.exception.code,401)
        denied.exception.close()
        with self.assertRaises(PermissionError):
            caps.session_rpc(node,'../invalid','Bearer test',{'method':'ping','id':1})
