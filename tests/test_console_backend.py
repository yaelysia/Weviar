"""Console authorization, HTTP framing and real TLS without opening OS sockets."""
import base64
import errno
import socket
from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import ssl
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import dashboard
import local_rpc
import wevia_console as console
import wevia_loopback
from tests.ports import console_identity, free_port


CREDENTIAL = 'a' * 64
PORT = 29999


class Wire:
    """Only substitutes the socket boundary of the real HTTP handler."""
    def __init__(self, data):
        self.input = io.BytesIO(data)
        self.output = bytearray()
        self.timeout = None

    def makefile(self, *_args, **_kwargs):return self.input
    def sendall(self, data):self.output.extend(data)
    def settimeout(self, timeout):self.timeout = timeout


def request(path, *, method='GET', headers=None, body=b'', close=True):
    values = {'Host': f'127.0.0.1:{PORT}'}
    if close:values['Connection'] = 'close'
    if body:values['Content-Length'] = str(len(body))
    values.update(headers or {})
    return (method+' '+path+' HTTP/1.1\r\n'+''.join(k+': '+v+'\r\n' for k,v in values.items())+'\r\n').encode()+body


def dispatch(wire, handler=dashboard.Handler, credential=CREDENTIAL):
    connection = Wire(wire)
    handler(connection, ('127.0.0.1', 30000), SimpleNamespace(
        server_address=('127.0.0.1', PORT), console_credential=credential))
    remaining = bytes(connection.output)
    responses = []
    while remaining:
        head, remaining = remaining.split(b'\r\n\r\n', 1)
        lines = head.decode().split('\r\n')
        status = int(lines[0].split()[1])
        headers = dict(line.split(': ', 1) for line in lines[1:])
        length = int(headers.get('Content-Length', len(remaining))) if status != 304 else 0
        body, remaining = remaining[:length], remaining[length:]
        responses.append((status, headers, body))
    return responses


class ConsoleAuthorizationTest(unittest.TestCase):
    def test_owner_uses_free_preference_then_keeps_a_distinct_loopback_socket(self):
        port = free_port()
        with dashboard.bind_owner(port) as first, dashboard.bind_owner(port) as second:
            self.assertEqual(first.server_port, port)
            self.assertNotEqual(second.server_port, port)
            self.assertEqual(second.server_address[0], '127.0.0.1')
            self.assertIs(second.RequestHandlerClass, dashboard.OwnerHandler)
            with socket.create_connection(second.server_address, timeout=2):
                pass

    def test_reserved_owner_port_retries_only_bind_errors(self):
        with patch.object(dashboard,'OwnerServer',side_effect=[PermissionError(errno.EACCES,'reserved'), 'server']) as bind:
            self.assertEqual(dashboard.bind_owner(PORT),'server')
            self.assertEqual([c.args[0] for c in bind.call_args_list],[('127.0.0.1', PORT),('127.0.0.1',0)])
        with patch.object(dashboard,'OwnerServer',side_effect=OSError(errno.EMFILE,'limit')) as bind:
            with self.assertRaises(OSError):dashboard.bind_owner(PORT)
            self.assertEqual(bind.call_count,1)

    def test_node_console_does_not_serve_standalone_sync_features(self):
        auth={'X-Wevia-Console':CREDENTIAL}
        with patch.object(dashboard.wb,'NODE_STATE','fixture'), patch.object(dashboard.native_features,'session_capabilities',return_value={}):
            status,_,body=dispatch(request('/',headers=auth))[0]
            self.assertEqual(status,200)
            for item in (b'id="sync-dialog"',b'id="cfg-advanced"',b'data-evidence="files"',b'/assets/project-sync.js',b'/assets/sync-editor.js'):
                self.assertNotIn(item,body)
            self.assertIn(b'id="reset-cards-open"',body)
            for path in ('/api/sync-plan','/api/project-sync','/assets/sync-editor.js','/api/test-output','/api/artifact?kind=patch'):
                self.assertEqual(dispatch(request(path,headers=auth))[0][0],404,path)
            for path in ('/api/context','/api/sync-git','/api/sync-resolve','/api/apply','/api/project-sync'):
                self.assertEqual(dispatch(request(path,method='POST',headers=auth,body=b'{}'))[0][0],404,path)

    def test_every_ordinary_get_requires_console_credential_even_for_same_account(self):
        paths = ('/', '/health', '/api/projects', '/api/project?id=fixture', '/api/events?id=fixture',
                 '/assets/session-ui.js', '/api/tool-image?id=fixture', '/api/attachment-content?id=fixture',
                 '/mcp/fixture')
        with patch.object(wevia_loopback, 'owned_by_node_account', return_value=True) as owner, \
                patch.object(dashboard.wb, 'projects') as projects:
            for path in paths:
                for token in ('', 'wrong'):
                    status, headers, body = dispatch(request(path, headers={'X-Wevia-Console': token}))[0]
                    self.assertEqual(status, 403, path)
                    self.assertNotIn(dashboard.CSRF, json.dumps(headers)+body.decode())
                    self.assertNotIn(CREDENTIAL, json.dumps(headers)+body.decode())
            projects.assert_not_called()
            owner.assert_not_called()

    def test_private_root_nonce_and_conditional_responses_keep_their_boundaries(self):
        auth = {'X-Wevia-Console': CREDENTIAL}
        with patch.object(dashboard.wb, 'NODE_STATE', None):
            status, headers, body = dispatch(request('/', headers=auth))[0]
        self.assertEqual(status, 200)
        self.assertIn(('nonce="'+dashboard.CSP_NONCE+'"').encode(), body)
        self.assertNotIn(dashboard.CSRF, headers['Content-Security-Policy'])
        self.assertIn(dashboard.CSRF.encode(), body)
        self.assertEqual(int(headers['Content-Length']), len(body))
        with patch.object(dashboard.session_service, 'view', return_value={'fixture': True}):
            _, headers, _ = dispatch(request('/api/project?id=fixture', headers=auth))[0]
            reply = dispatch(request('/api/project?id=fixture', headers={**auth, 'If-None-Match': headers['ETag']}))[0]
        self.assertEqual(reply[0], 304)
        self.assertEqual(reply[2], b'')
        self.assertNotIn('Transfer-Encoding', reply[1])

    def test_http11_reuses_completed_requests_and_closes_unread_rejections(self):
        auth = {'X-Wevia-Console': CREDENTIAL}
        with patch.object(dashboard.wb, 'NODE_STATE', None):
            replies = dispatch(request('/health', headers=auth, close=False)+request('/health', headers=auth))
        self.assertEqual([reply[0] for reply in replies], [200, 200])
        rejected = request('/api/message', method='POST', body=b'{"secret":"body"}', close=False)
        replies = dispatch(rejected+request('/health', headers=auth))
        self.assertEqual(len(replies), 1)
        self.assertEqual(replies[0][0], 403)
        self.assertEqual(replies[0][1]['Connection'], 'close')
        replies = dispatch(request('/health', body=b'leftover', headers=auth, close=False)
                           +request('/health', headers=auth))
        self.assertEqual(len(replies), 1)
        self.assertEqual(replies[0][0], 400)
        self.assertEqual(replies[0][1]['Connection'], 'close')

    def test_node_replies_before_discarding_a_bounded_part_of_a_rejected_post(self):
        import workbench_node as wb
        server = SimpleNamespace(node=Mock(csrf='test'))
        headers = {'Origin': wb.ORIGIN, 'Content-Type': 'application/json'}
        wire = Wire(request('/api/nodes', method='POST', headers=headers, body=b'x' * 100000))
        pending = wire.input.read1

        def read_after_response(limit):
            self.assertIn(b' 403 ', wire.output)
            self.assertEqual(wire.timeout, 1)
            return pending(limit)

        wire.input.read1 = Mock(side_effect=read_after_response)
        with patch.object(wb, 'PORT', PORT), patch.object(wb.Handler, 'log_message'):
            wb.Handler(wire, ('127.0.0.1', 30000), server)
        wire.input.read1.assert_called_once_with(65536)
        server.node.operate.assert_not_called()

    def test_origin_and_framing_are_checked_before_mutation(self):
        auth = {'X-Wevia-Console': CREDENTIAL, 'X-Workspace-Token': dashboard.CSRF}
        with patch.object(dashboard.wb, 'register', return_value={'accepted': True}) as register:
            for origin in ('http://127.0.0.1:'+str(PORT), 'https://example.test'):
                reply = dispatch(request('/api/projects', method='POST', body=b'{}', headers={**auth, 'Origin': origin}))[0]
                self.assertEqual(reply[0], 403)
            register.assert_not_called()
            allowed = {**auth, 'Origin': f'https://127.0.0.1:{PORT}'}
            self.assertEqual(dispatch(request('/api/projects', method='POST', body=b'{}', headers=allowed))[0][0], 200)
            register.assert_called_once()
            for field in ('Content-Length: 3\r\n', 'Transfer-Encoding: chunked\r\n'):
                malformed = request('/api/projects', method='POST', body=b'{}', headers=allowed, close=False)
                malformed = malformed.replace(b'\r\n\r\n', b'\r\n'+field.encode()+b'\r\n', 1)
                replies = dispatch(malformed+request('/health', headers=auth))
                self.assertEqual(len(replies), 1)
                self.assertEqual(replies[0][0], 400)
                self.assertEqual(replies[0][1]['Connection'], 'close')
            register.assert_called_once()

    def test_sse_is_explicitly_eof_delimited(self):
        with patch.object(dashboard.sessions, 'resolve', return_value=None), \
                patch.object(dashboard.session_service, 'view', return_value={'messages': []}), \
                patch.object(dashboard.live, 'revision', return_value=1), \
                patch.object(dashboard.live, 'wait', side_effect=OSError('fixture end')):
            status, headers, body = dispatch(request('/api/events?id=fixture',
                                                    headers={'X-Wevia-Console': CREDENTIAL}, close=False))[0]
        self.assertEqual(status, 200)
        self.assertEqual(headers['Connection'], 'close')
        self.assertNotIn('Content-Length', headers)
        self.assertIn(b'event: snapshot\n', body)

    def test_old_http_port_has_only_independent_mcp_and_owner_routes(self):
        for path in ('/', '/health', '/api/projects', '/api/events', '/assets/session-ui.js'):
            status, headers, body = dispatch(request(path), dashboard.OwnerHandler)[0]
            self.assertEqual(status, 403)
            self.assertNotIn(dashboard.CSRF, json.dumps(headers)+body.decode())
        auth = {'Authorization': 'Bearer session-ticket'}
        with patch.object(dashboard.wb, 'token', return_value='session-ticket'), \
                patch.object(dashboard, 'rpc_response', return_value={'result': 'accepted'}) as rpc, \
                patch.object(wevia_loopback, 'owned_by_node_account', return_value=False):
            reply = dispatch(request('/mcp/fixture', method='POST', headers=auth, body=b'{}'), dashboard.OwnerHandler)[0]
            self.assertEqual(reply[0], 200)
            rpc.assert_called_once()
            for token in (dashboard.CSRF, dashboard.GITHUB_OWNER_TOKEN):
                reply = dispatch(request('/api/github-owner', method='POST', body=b'{}',
                                         headers={'X-Wevia-Github-Owner': token}), dashboard.OwnerHandler)[0]
                self.assertEqual(reply[0], 403)
        with patch.object(wevia_loopback, 'owned_by_node_account', return_value=True), \
                patch.object(dashboard, 'github_owner_operation', return_value={'owner': True}):
            reply = dispatch(request('/api/github-owner', method='POST', body=b'{"operation":"list"}',
                                     headers={'X-Wevia-Github-Owner': dashboard.GITHUB_OWNER_TOKEN}), dashboard.OwnerHandler)[0]
            self.assertEqual(reply[0], 200)


def fixture_descriptor(state):
    return {'protocol': 1, 'instance': 'b'*64, 'credential': CREDENTIAL, 'port': PORT,
            'ca_der': base64.b64encode(b'fixture CA').decode(), 'leaf_der': base64.b64encode(b'fixture leaf').decode(),
            'owner': wevia_loopback.account_name(), 'state': str(state)}


class ConsoleClientTest(unittest.TestCase):
    def test_private_descriptor_rejects_invalid_owner_port(self):
        with tempfile.TemporaryDirectory() as root:
            value = fixture_descriptor(Path(root).resolve())
            for port in (0, -1, True, '1234', 65536):
                with self.assertRaises(ValueError):
                    console.validate_descriptor({**value,'owner_port':port})

    def test_native_linux_node_in_wsl_keeps_native_runtime_and_proxy(self):
        with tempfile.TemporaryDirectory() as temporary:
            folder = Path(temporary).resolve()
            with patch.object(console, 'is_wsl', return_value=True), patch.object(console, 'library', return_value=Mock()) as library, \
                    patch.object(console, '_native_json', return_value={'path': str(folder)}), \
                    patch.object(local_rpc, 'address', side_effect=AssertionError('native node used the legacy broker')):
                self.assertEqual(console.runtime(), folder)
            library.assert_called_once()
            native = Mock()
            native.wevia_console_proxy_start.return_value = 42
            with patch.object(console, 'is_wsl', return_value=True), patch.object(console, 'library', return_value=native), \
                    patch.object(console, '_native_json', return_value={'url': 'http://127.0.0.1:12345'}), \
                    patch.object(console.subprocess, 'Popen', side_effect=AssertionError('native node launched a Windows proxy')):
                proxy = console.Proxy(fixture_descriptor(folder))
                proxy.close()
            native.wevia_console_proxy_drop.assert_called_once_with(42)
            with patch.object(dashboard, 'STATE', folder), patch.object(dashboard.wb, 'NODE_STATE', None), \
                    patch.object(console, 'is_wsl', return_value=True), \
                    patch.object(console, 'health', return_value={'app': 'wevia-workbench', 'root': str(dashboard.ROOT)}) as health:
                dashboard.dashboard_health(1)
                health.assert_called_once_with(folder, timeout=1, legacy_wsl=True)

    def test_windows_descriptor_alias_uses_native_file_and_acl_validation(self):
        with tempfile.TemporaryDirectory() as temporary:
            descriptor = fixture_descriptor(Path(temporary).resolve())
            with patch.object(console, 'WINDOWS', True), patch.object(console, 'library', return_value=Mock()), \
                    patch.object(console, 'descriptor_path', side_effect=AssertionError('filename alias was used as authority')), \
                    patch.object(console.wevia_native_system, 'read_json', return_value=descriptor) as native:
                self.assertEqual(console.read_descriptor(temporary), descriptor)
                self.assertEqual(native.call_args.args[1], 'wevia_console_read_descriptor')
            for value, expected in (({'error': 'missing', 'kind': 'not_found'}, FileNotFoundError),
                                    ({'error': 'ACL mismatch'}, RuntimeError)):
                with patch.object(console.wevia_native_system, 'read_json', return_value=value):
                    with self.assertRaises(expected):console._native_json(Mock(), 'wevia_console_read_descriptor', b'fixture')

    def test_windows_publication_uses_native_creation_and_never_falls_back(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary).resolve()
            identity = console.Identity.__new__(console.Identity)
            identity.path = state / ('a'*64+'.json')
            identity.value = fixture_descriptor(state)
            with patch.object(console, 'WINDOWS', True), patch.object(console, 'library', return_value=Mock()), \
                    patch.object(console, '_native_json', return_value={'published': True}) as publish, \
                    patch.object(console.os, 'open', side_effect=AssertionError('unprotected Python file creation')):
                self.assertEqual(identity.publish(PORT), identity.value)
                self.assertEqual(publish.call_args.args[1], 'wevia_console_publish_descriptor')
                self.assertEqual(Path(publish.call_args.args[2].decode()), identity.path)
                self.assertEqual(json.loads(publish.call_args.args[3]), identity.value)
                publish.side_effect = RuntimeError('native owner validation failed')
                with self.assertRaisesRegex(RuntimeError, 'owner validation failed'):
                    identity.publish(PORT)
            self.assertFalse(identity.path.exists())

    def test_native_proxy_bootstrap_keeps_secrets_in_stdin_and_closes_failed_child(self):
        child = Mock()
        child.stdout.readline.return_value = b''
        child.stdin.close.side_effect = BrokenPipeError('already exited')
        with patch.object(console, 'library', return_value=None), patch.object(console, 'is_wsl', return_value=False), \
                patch.object(console, 'native_program', return_value=Path('/fixture/native')), \
                patch.object(console.subprocess, 'Popen', return_value=child) as spawn:
            with self.assertRaisesRegex(RuntimeError, '有效地址'):
                console.Proxy({'credential': CREDENTIAL})
        self.assertNotIn(CREDENTIAL, repr(spawn.call_args))
        self.assertIn(CREDENTIAL.encode(), child.stdin.write.call_args.args[0])
        child.wait.assert_called_once()
        child.kill.assert_not_called()
        child.stdout.close.assert_called_once()

    def test_legacy_start_retires_only_the_recognized_pre_tls_service(self):
        with tempfile.TemporaryDirectory() as temporary:
            for owned in (True, False):
                with patch.object(dashboard, 'STATE', Path(temporary)), patch.object(dashboard.wb, 'NODE_STATE', None), \
                        patch.object(dashboard.wb, 'initialize'), patch.object(dashboard.sys, 'argv', ['dashboard.py', 'start']), \
                        patch.object(dashboard, 'dashboard_health', side_effect=[FileNotFoundError(), None]), \
                        patch.object(dashboard, 'legacy_dashboard_running', return_value=owned), \
                        patch.object(dashboard, 'launch_server') as launch, patch.object(dashboard.subprocess, 'run') as run, \
                        redirect_stdout(io.StringIO()):
                    dashboard.main()
                    launch.assert_called_once()
                    if owned:self.assertEqual(run.call_args.args[0][-1], 'stop')
                    else:run.assert_not_called()

    def test_component_and_codex_send_nothing_to_another_account(self):
        import codex_owned
        import wevia_capabilities as caps
        base = 'http://127.0.0.1:18769'
        for send, args in [(caps.owner_get, (base, '/health')), (caps.owner_post, (base, '/mcp', {}, {}, 2)),
                           (codex_owned.mcp, ('list_devices', {}))]:
            with self.subTest(send=send), patch.object(wevia_loopback, 'HTTPConnection') as connection, \
                    patch.object(wevia_loopback, 'connect_owned', side_effect=PermissionError('wrong uid')):
                with self.assertRaises(PermissionError):
                    send(*args)
                connection.return_value.request.assert_not_called()
                connection.return_value.close.assert_called_once()

    def test_socket_owner_and_leaf_pin_precede_every_http_byte(self):
        with tempfile.TemporaryDirectory() as temporary:
            descriptor = fixture_descriptor(Path(temporary).resolve())
            for failed in ('owner', 'pin'):
                connection = Mock()
                tls = Mock()
                tls.wrap_socket.return_value.getpeercert.return_value = b'wrong leaf'
                with patch.object(wevia_loopback, 'HTTPConnection', return_value=connection), \
                        patch.object(console.ssl, 'SSLContext', return_value=tls), \
                        patch.object(wevia_loopback, 'connect_owned', side_effect=PermissionError('wrong uid') if failed == 'owner' else None):
                    with self.assertRaises(PermissionError):
                        console.request_json(descriptor, '/api/projects', payload={'secret': 'body'})
                connection.request.assert_not_called()
                connection.close.assert_called_once()
                if failed == 'owner':tls.wrap_socket.assert_not_called()

    @unittest.skipUnless(hasattr(os, 'geteuid'), 'Unix private path checks')
    def test_descriptor_publication_is_private_and_removal_is_instance_scoped(self):
        with tempfile.TemporaryDirectory() as temporary:
            folder = Path(temporary).resolve()
            state = folder/'state';state.mkdir()
            runtime = folder/'runtime';runtime.mkdir(mode=0o700)
            with patch.object(console, 'runtime', return_value=runtime):
                identity = console.Identity.__new__(console.Identity)
                identity.path = console.descriptor_path(state)
                identity.value = fixture_descriptor(state)
                identity.publish(PORT)
                self.assertEqual(identity.path.stat().st_mode & 0o777, 0o600)
                self.assertEqual(console.read_descriptor(state)['instance'], identity.value['instance'])
                identity.path.chmod(0o644)
                with self.assertRaises(PermissionError):console.read_descriptor(state)
                identity.path.chmod(0o600)
                newer = {**identity.value, 'instance': 'c'*64}
                identity.path.write_text(json.dumps(newer), encoding='utf-8')
                identity.close()
                self.assertTrue(identity.path.exists())
                identity.value = newer
                identity.close()
                self.assertFalse(identity.path.exists())

    def test_private_rpc_rejects_before_descriptor_write(self):
        raw = Wire(b'{"operation":"console-descriptor"}\n')
        with patch.object(local_rpc, 'check_peer', side_effect=PermissionError('wrong uid')), \
                patch.object(local_rpc, 'CONSOLE_DESCRIPTOR', {'credential': CREDENTIAL}):
            with self.assertRaises(PermissionError):local_rpc.Handler(raw, None, None)
        self.assertEqual(raw.output, b'')

    def test_wsl_helper_authenticates_backend_before_forwarding_stdin(self):
        with tempfile.TemporaryDirectory() as temporary:
            descriptor = fixture_descriptor(Path(temporary).resolve())
            with patch.object(console, 'is_wsl', return_value=True), \
                    patch.object(local_rpc, 'console_descriptor', return_value=descriptor), \
                    patch.object(wevia_loopback, 'HTTPConnection') as connection, \
                    patch.object(console.sys, 'stdin') as stdin, \
                    patch.object(wevia_loopback, 'connect_owned', side_effect=PermissionError('wrong uid')):
                with self.assertRaises(PermissionError):console.stdio(Path(temporary), legacy_wsl=True)
                stdin.buffer.read1.assert_not_called()
                connection.return_value.sock.sendall.assert_not_called()
                connection.return_value.close.assert_called_once()


class NativeCertificateTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.lib = console.library()
        if cls.lib is None:raise unittest.SkipTest('build the native console library first')

    def handshake(self, identity, trusted_ca):
        client_context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        client_context.load_verify_locations(cadata=ssl.DER_cert_to_PEM_cert(base64.b64decode(trusted_ca)))
        client_in, client_out, server_in, server_out = [ssl.MemoryBIO() for _ in range(4)]
        client = client_context.wrap_bio(client_in, client_out, server_hostname='localhost')
        server = identity.context.wrap_bio(server_in, server_out, server_side=True)
        done = [False, False]
        for _ in range(20):
            for index, peer in enumerate((client, server)):
                if not done[index]:
                    try:peer.do_handshake();done[index] = True
                    except ssl.SSLWantReadError:pass
                data = (client_out if index == 0 else server_out).read()
                if data:(server_in if index == 0 else client_in).write(data)
            if all(done):return client
        self.fail('TLS handshake did not complete')

    def test_real_native_certificate_and_instance_rotation(self):
        with tempfile.TemporaryDirectory() as temporary, patch.object(console, 'runtime', return_value=Path(temporary)):
            state = Path(temporary).resolve()
            first, second = console.Identity(state), console.Identity(state)
            peer = self.handshake(first, first.value['ca_der'])
            self.assertEqual(peer.getpeercert(binary_form=True), base64.b64decode(first.value['leaf_der']))
            self.assertNotEqual(first.value['credential'], second.value['credential'])
            self.assertNotEqual(first.value['instance'], second.value['instance'])
            with self.assertRaises(ssl.SSLCertVerificationError):self.handshake(second, first.value['ca_der'])
            self.assertFalse(list(state.glob('tls-*')), 'temporary PEM files survived load_cert_chain')
            self.assertNotIn('private_key_pem', first.value)

    def test_real_native_publication_round_trips_through_private_reader(self):
        import ctypes
        function = self.lib.wevia_console_publish_descriptor
        function.argtypes = (ctypes.c_char_p, ctypes.c_char_p)
        function.restype = ctypes.c_void_p
        with console_identity() as (state, identity):
            identity.value['port'] = PORT
            self.assertEqual(console._native_json(self.lib, 'wevia_console_publish_descriptor',
                str(identity.path).encode(), json.dumps(identity.value).encode()), {'published': True})
            found = console._native_json(self.lib, 'wevia_console_read_descriptor', str(state).encode())
            self.assertEqual(found['instance'], identity.value['instance'])
            self.assertNotIn('private_key_pem', found)

    @unittest.skipUnless(os.name == 'nt', 'Windows private file DACL')
    def test_windows_reader_rejects_public_acl_until_republished(self):
        import ctypes as ct
        from ctypes import wintypes as wt
        security = ct.WinDLL('advapi32', use_last_error=True)
        kernel = ct.WinDLL('kernel32', use_last_error=True)
        security.ConvertStringSecurityDescriptorToSecurityDescriptorW.argtypes = (wt.LPCWSTR, wt.DWORD, ct.POINTER(ct.c_void_p), ct.c_void_p)
        security.SetFileSecurityW.argtypes = (wt.LPCWSTR, wt.DWORD, ct.c_void_p)
        kernel.LocalFree.argtypes = (ct.c_void_p,)
        with console_identity() as (state, identity):
            descriptor = ct.c_void_p()
            try:
                identity.publish(PORT)
                if not security.ConvertStringSecurityDescriptorToSecurityDescriptorW('D:P(A;;FA;;;WD)', 1, ct.byref(descriptor), None):
                    raise ct.WinError(ct.get_last_error())
                if not security.SetFileSecurityW(str(identity.path), 4 | 0x80000000, descriptor):
                    raise ct.WinError(ct.get_last_error())
                with self.assertRaisesRegex(RuntimeError, '其他账户'):
                    console.read_descriptor(state)
                identity.publish(PORT)
                self.assertEqual(console.read_descriptor(state)['instance'], identity.value['instance'])
            finally:
                if descriptor:kernel.LocalFree(descriptor)

    @unittest.skipUnless(os.name == 'nt', 'Windows private file owner and DACL')
    def test_windows_publisher_replaces_admin_owner_with_exact_account(self):
        import ctypes as ct
        from ctypes import wintypes as wt
        import msvcrt

        class Attributes(ct.Structure):
            _fields_ = [('length', wt.DWORD), ('descriptor', ct.c_void_p), ('inherit', wt.BOOL)]

        kernel = ct.WinDLL('kernel32', use_last_error=True)
        security = ct.WinDLL('advapi32', use_last_error=True)
        kernel.CreateFileW.argtypes = (wt.LPCWSTR, wt.DWORD, wt.DWORD, ct.POINTER(Attributes), wt.DWORD, wt.DWORD, wt.HANDLE)
        kernel.CreateFileW.restype = wt.HANDLE
        kernel.CloseHandle.argtypes = (wt.HANDLE,)
        kernel.LocalFree.argtypes = (ct.c_void_p,)
        security.GetNamedSecurityInfoW.argtypes = (wt.LPWSTR, wt.DWORD, wt.DWORD,
            ct.POINTER(ct.c_void_p), ct.c_void_p, ct.c_void_p, ct.c_void_p, ct.POINTER(ct.c_void_p))
        security.GetNamedSecurityInfoW.restype = wt.DWORD
        security.ConvertSidToStringSidW.argtypes = (ct.c_void_p, ct.POINTER(wt.LPWSTR))
        security.ConvertStringSecurityDescriptorToSecurityDescriptorW.argtypes = (wt.LPCWSTR, wt.DWORD, ct.POINTER(ct.c_void_p), ct.c_void_p)
        with console_identity() as (state, identity):
            owner, original, text, descriptor = ct.c_void_p(), ct.c_void_p(), wt.LPWSTR(), ct.c_void_p()
            try:
                result = security.GetNamedSecurityInfoW(str(identity.path.parent), 1, 1, ct.byref(owner),
                                                        None, None, None, ct.byref(original))
                if result:raise ct.WinError(result)
                if not security.ConvertSidToStringSidW(owner, ct.byref(text)):
                    raise ct.WinError(ct.get_last_error())
                # Reproduce an elevated token's default owner without changing
                # the token or granting any other account access to the file.
                sddl = f'O:BAD:P(A;;FA;;;{text.value})'
                if not security.ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, 1, ct.byref(descriptor), None):
                    raise ct.WinError(ct.get_last_error())
                attributes = Attributes(ct.sizeof(Attributes), descriptor, False)
                handle = kernel.CreateFileW(str(identity.path), 0xC0000000, 7, ct.byref(attributes), 1, 0x80, None)
                if handle == wt.HANDLE(-1).value:
                    error = ct.get_last_error()
                    if error in (5, 1307, 1314):
                        self.skipTest('requires permission to assign the Administrators file owner')
                    raise ct.WinError(error)
                try:
                    fd = msvcrt.open_osfhandle(handle, os.O_WRONLY | os.O_BINARY)
                except BaseException:
                    kernel.CloseHandle(handle)
                    raise
                with os.fdopen(fd, 'wb') as output:
                    output.write(json.dumps({**identity.value, 'port': PORT}).encode('utf-8'))
                with self.assertRaisesRegex(RuntimeError, '账户|权限'):
                    console.read_descriptor(state)
                identity.publish(PORT)
                self.assertEqual(console.read_descriptor(state)['instance'], identity.value['instance'])
                self.assertFalse(list(identity.path.parent.glob('*.tmp')))
            finally:
                for value in (descriptor, text, original):
                    if value:kernel.LocalFree(value)

    def test_tls_handshake_worker_releases_its_slot_on_failure(self):
        server = dashboard.TLSConsoleServer.__new__(dashboard.TLSConsoleServer)
        server.context = Mock()
        server.context.wrap_socket.side_effect = ssl.SSLError('synthetic bad handshake')
        server.slots = threading.BoundedSemaphore(1)
        server.slots.acquire()
        server.shutdown_request = Mock()
        request = Mock()
        server.process_request_thread(request, ('127.0.0.1', 1))
        request.settimeout.assert_called_once_with(10)
        server.shutdown_request.assert_called_once_with(request)
        self.assertTrue(server.slots.acquire(blocking=False))


if __name__ == '__main__':unittest.main()
