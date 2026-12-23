"""Real native proxy/TLS fixtures; no SSH host, model or user project is used."""
import base64
from contextlib import ExitStack
from http.client import HTTPConnection, IncompleteRead, RemoteDisconnected
from http.server import BaseHTTPRequestHandler
import json
import os
from pathlib import Path
import socket
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

import dashboard
import wevia_console


class Handler(BaseHTTPRequestHandler):
    protocol_version='HTTP/1.1'
    def log_message(self,*args):pass
    def reply(self,status,data=b'',kind='application/json'):
        self.send_response(status);self.send_header('Content-Type',kind)
        if status!=304:self.send_header('Content-Length',str(len(data)))
        self.end_headers()
        if status!=304:self.wfile.write(data)
    def valid(self):
        self.server.requests.append((self.command,self.path,dict(self.headers)))
        return self.headers.get('X-Wevia-Console')==self.server.console_credential
    def do_GET(self):
        if not self.valid():return self.reply(403)
        if self.path=='/image':return self.reply(200,b'\x89PNG\r\n\x1a\nfixture','image/png')
        if self.path=='/conditional':return self.reply(304)
        if self.path=='/api/events':
            self.send_response(200);self.send_header('Content-Type','text/event-stream')
            self.send_header('Connection','close');self.end_headers();self.close_connection=True
            self.wfile.write(b'event: snapshot\ndata: {}\n\n');self.wfile.flush()
            self.server.release.wait(5)
            return
        return self.reply(200,b'{"ready":true}')
    def do_POST(self):
        if not self.valid():return self.reply(403)
        self.server.writes.append(self.rfile.read(int(self.headers.get('Content-Length',0))))
        if self.path=='/lost':
            self.close_connection=True
            self.connection.shutdown(socket.SHUT_RDWR)
            return
        return self.reply(200,b'{"accepted":true}')


class Server(dashboard.TLSConsoleServer):
    def finish_request(self,request,address):
        self.handshakes+=1
        return super().finish_request(request,address)


class ConsoleProxyTest(unittest.TestCase):
    def setUp(self):
        self.stack=ExitStack();self.addCleanup(self.stack.close)
        self.root=Path(self.stack.enter_context(tempfile.TemporaryDirectory())).resolve()
        self.stack.enter_context(patch.dict(os.environ,{'HOME':str(self.root),'USERPROFILE':str(self.root),'LOCALAPPDATA':str(self.root)}))
        if wevia_console.library() is None:self.fail('the native build is required for console proxy acceptance')
        self.state=self.root/'state';self.state.mkdir()
        self.identity=wevia_console.Identity(self.state)
        self.server=Server(('127.0.0.1',0),self.identity)
        self.server.RequestHandlerClass=Handler
        self.server.requests=[];self.server.writes=[];self.server.handshakes=0;self.server.release=threading.Event()
        self.descriptor=self.identity.publish(self.server.server_port)
        self.stack.callback(self.identity.close)
        self.stack.callback(self.server.server_close)
        thread=threading.Thread(target=self.server.serve_forever,daemon=True);thread.start()
        self.stack.callback(thread.join,5);self.stack.callback(self.server.shutdown)
        self.stack.callback(self.server.release.set)
        self.proxies=[]
        self.stack.callback(lambda:[proxy.close() for proxy in self.proxies])
    def proxy(self,descriptor=None,transport=None):
        value=wevia_console.Proxy(descriptor or self.descriptor,transport)
        self.proxies.append(value);return value
    def request(self,proxy,path='/',method='GET',body=None,headers=None):
        connection=HTTPConnection('127.0.0.1',int(proxy.url.rsplit(':',1)[1]),timeout=6)
        try:
            connection.request(method,path,body,headers or {})
            response=connection.getresponse()
            return response.status,response.read(),response.headers
        finally:connection.close()
    def test_pin_and_ca_fail_before_any_http_credential_or_body(self):
        other=wevia_console.Identity(self.state)
        for change in ({'leaf_der':other.value['leaf_der']},{'ca_der':other.value['ca_der']}):
            with self.subTest(fields=list(change)):
                proxy=self.proxy({**self.descriptor,**change})
                self.assertEqual(self.request(proxy,'/write','POST',b'secret payload')[0],502)
        self.assertEqual(self.server.requests,[]);self.assertEqual(self.server.writes,[])
    def test_proxy_injects_credential_reuses_tls_and_preserves_binary_and_304(self):
        proxy=self.proxy()
        self.assertEqual(self.request(proxy,headers={'X-Wevia-Console':'browser-controlled'})[:2],(200,b'{"ready":true}'))
        self.assertEqual(self.request(proxy,'/image')[:2],(200,b'\x89PNG\r\n\x1a\nfixture'))
        self.assertEqual(self.request(proxy,'/conditional')[:2],(304,b''))
        self.assertEqual(self.request(proxy,'/write','POST',b'{}',{'Origin':proxy.url})[0],200)
        self.assertEqual(self.server.handshakes,1)
        self.assertTrue(all(headers['x-wevia-console']==self.descriptor['credential'] for _,_,raw in self.server.requests for headers in [{k.lower():v for k,v in raw.items()}]))
        posted=self.server.requests[-1][2]
        self.assertEqual({k.lower():v for k,v in posted.items()}['origin'],f'https://127.0.0.1:{self.server.server_port}')
    def test_wrong_origin_host_and_owner_routes_never_contact_backend(self):
        proxy=self.proxy()
        self.assertEqual(self.request(proxy,'*',method='OPTIONS')[0],400)
        self.assertEqual(self.request(proxy,'/api/cc-stream')[0],400)
        for headers in ({'Origin':'http://foreign.invalid'},{'Host':'foreign.invalid'}):
            self.assertEqual(self.request(proxy,headers=headers)[0],403)
        for path in ('/mcp/session','/api/github-owner','/api/project-owner'):
            self.assertEqual(self.request(proxy,path)[0],404)
        self.assertEqual(self.server.requests,[]);self.assertEqual(self.server.handshakes,0)
    def test_unknown_post_is_not_replayed_and_event_stream_does_not_block_requests(self):
        proxy=self.proxy()
        self.assertEqual(self.request(proxy,'/lost','POST',b'one write')[0],502)
        self.assertEqual(self.server.writes,[b'one write'])
        conn=HTTPConnection('127.0.0.1',int(proxy.url.rsplit(':',1)[1]),timeout=5)
        self.stack.callback(conn.close)
        conn.request('GET','/api/events',headers={'Accept':'text/event-stream'})
        response=conn.getresponse();self.stack.callback(response.close)
        self.assertEqual(response.readline(),b'event: snapshot\n')
        self.assertEqual(self.request(proxy)[0],200)
        proxy.close()
        deadline=time.monotonic()+3
        while time.monotonic()<deadline:
            try:
                with socket.create_connection(('127.0.0.1',int(proxy.url.rsplit(':',1)[1])),timeout=.1):pass
            except OSError:break
            time.sleep(.01)
        else:self.fail('revocation left the proxy listener open')
        # The incomplete HTTP/1 chunked stream is interrupted on revocation.
        try:tail=response.read()
        except (OSError,IncompleteRead,RemoteDisconnected) as error:
            self.assertNotIsInstance(error,socket.timeout)
        else:self.assertNotIn(b'credential',tail)
    def test_command_stdio_transport_uses_the_same_tls_verifier(self):
        script=self.root/'stdio.py'
        script.write_text('''import os,socket,sys,threading
s=socket.create_connection(('127.0.0.1',int(sys.argv[1])))
def feed():
 try:
  while data:=os.read(0,65536):s.sendall(data)
  s.shutdown(socket.SHUT_WR)
 except OSError:pass
threading.Thread(target=feed,daemon=True).start()
while data:=s.recv(65536):
 sys.stdout.buffer.write(data);sys.stdout.buffer.flush()
''')
        transport={'kind':'command','argv':[sys.executable,str(script),str(self.server.server_port)]}
        proxy=self.proxy(transport=transport)
        self.assertEqual(self.request(proxy)[0],200)
        self.assertEqual(self.request(proxy)[0],200)
        self.assertEqual(self.server.handshakes,1)
    def test_terminal_stream_through_pinned_proxy(self):
        """Consecutive browser keys reach the same dashboard in order, with no retry on a gap."""
        import cc_terminal as cc
        self.server.RequestHandlerClass=dashboard.Handler
        proxy=self.proxy()
        target=dict(id='demo',session='session',terminal='pty')
        initial=({'revision':1},{'pid':123,'route':'fixture'})
        self.stack.enter_context(patch.object(dashboard.wb,'NODE_STATE',str(self.state)))
        start=self.stack.enter_context(patch.object(cc,'stream_start',return_value=initial))
        writes=self.stack.enter_context(patch.object(cc,'operate',return_value={'accepted':True}))
        self.stack.enter_context(patch.object(cc,'rpc',return_value={'revision':1}))
        host=proxy.url.split('//')[1]
        with socket.create_connection(('127.0.0.1',int(host.split(':')[1])),timeout=5) as sock, sock.makefile('rb') as reader:
            sock.sendall((f'GET /api/cc-stream HTTP/1.1\r\nHost: {host}\r\nOrigin: {proxy.url}\r\n'
                          'Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n'
                          'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n').encode())
            self.assertIn(b'101',reader.readline())
            while reader.readline() not in (b'',b'\r\n'):pass

            def packet(**value):
                body=json.dumps(value,separators=(',',':')).encode()
                self.assertLess(len(body),126)
                mask=os.urandom(4)
                return bytes([129,128+len(body)])+mask+bytes(b^mask[i%4] for i,b in enumerate(body))

            def receive():
                kind,length=reader.read(2)
                self.assertEqual(kind,129)
                return json.loads(reader.read(length))

            sock.sendall(packet(**target,csrf=dashboard.CSRF))
            self.assertTrue(receive()['ready'])
            start.assert_called_once_with('demo',target)
            sock.sendall(packet(seq=1,data='中')+packet(seq=2,data='\x7f'))
            self.assertEqual([receive()['ack'],receive()['ack']],[1,2])
            sock.sendall(packet(seq=4,data='\r'))
            self.assertEqual(reader.read(1),b'')
            self.assertEqual([c.args[1]['data'] for c in writes.call_args_list],['中','\x7f'])

    def test_private_descriptor_has_no_key_and_rejects_replaced_file(self):
        value=wevia_console.read_descriptor(self.state)
        self.assertEqual(value['instance'],self.descriptor['instance'])
        self.assertNotIn('private_key_pem',value)
        if os.name!='nt':
            self.identity.path.chmod(0o644)
            with self.assertRaises(PermissionError):wevia_console.read_descriptor(self.state)
            self.identity.path.chmod(0o600)


if __name__=='__main__':unittest.main()
