"""Real Linux UID boundaries, using only disposable loopback peers in CI."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest

import local_rpc


LISTENER = r'''
import socket
with socket.socket() as listener:
    listener.bind(('127.0.0.1',0));listener.listen();listener.settimeout(8)
    print(listener.getsockname()[1],flush=True)
    peer,_=listener.accept()
    with peer:
        peer.settimeout(6);data=b''
        while chunk:=peer.recv(65536):data+=chunk
    print(len(data),flush=True)
'''


@unittest.skipUnless(sys.platform.startswith('linux') and shutil.which('sudo'), 'Linux disposable foreign-UID fixture requires sudo')
class AccountBoundariesTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.sudo=shutil.which('sudo')
        result=subprocess.run([cls.sudo,'-n','-u','nobody','--',sys.executable,'-c','import os;print(os.geteuid())'],
                              capture_output=True,timeout=5,check=True)
        if int(result.stdout)==os.geteuid():raise AssertionError('fixture must use another UID')
        cls.binary=Path(__file__).resolve().parents[1]/'terminal-prototype/target/release/wevia'
        cls.terminal=cls.binary.with_name('workbench-terminal')

    def foreign(self,script,*args,**options):
        return subprocess.Popen([self.sudo,'-n','-u','nobody','--',sys.executable,'-u','-c',script,*args],
                                stdout=subprocess.PIPE,stderr=subprocess.PIPE,**options)

    @contextmanager
    def listener(self):
        child=self.foreign(LISTENER)
        try:
            port=int(child.stdout.readline())
            yield child,port
        finally:
            if child.poll() is None:child.kill()
            child.wait(timeout=5);child.stdout.close();child.stderr.close()

    def test_terminal_and_management_relay_send_zero_bytes_to_foreign_server(self):
        with tempfile.TemporaryDirectory() as temporary:
            home=Path(temporary);home.chmod(0o700)
            for mode in ('terminal','management'):
                with self.subTest(mode=mode),self.listener() as (child,port):
                    (home/'server.info').write_text(f'{port} synthetic-private-token')
                    command=([str(self.terminal),'ping'] if mode=='terminal'
                             else [str(self.binary),'__owner-relay',str(port)])
                    result=subprocess.run(command,input=b'private management body',capture_output=True,timeout=5,
                                          env={**os.environ,'WORKBENCH_TERMINAL_HOME':str(home)})
                    self.assertNotEqual(result.returncode,0)
                    self.assertEqual(child.stdout.readline().strip(),b'0')
                    self.assertEqual(child.wait(timeout=3),0)

    def test_component_post_rejects_foreign_server_before_sending_headers_or_body(self):
        from wevia_capabilities import owner_post
        with self.listener() as (child, port):
            with self.assertRaises(PermissionError):
                owner_post(f'http://127.0.0.1:{port}', '/mcp', {'X-Test': 'synthetic'}, {'test': 1}, 3)
            self.assertEqual(child.stdout.readline().strip(), b'0')
            self.assertEqual(child.wait(timeout=3), 0)

    def test_console_rejects_a_real_foreign_uid_before_contacting_backend(self):
        from tests import test_console_proxy as fixtures
        fixture=fixtures.ConsoleProxyTest('test_wrong_origin_host_and_owner_routes_never_contact_backend')
        fixture.setUp();self.addCleanup(fixture.doCleanups)
        proxy=fixture.proxy()
        script="""from http.client import HTTPConnection
import sys
connection=HTTPConnection('127.0.0.1',int(sys.argv[1]),timeout=5)
connection.request('GET','/')
reply=connection.getresponse();print(reply.status);reply.read();connection.close()
"""
        child=self.foreign(script,proxy.url.rsplit(':',1)[1])
        output,error=child.communicate(timeout=8)
        self.assertEqual(child.returncode,0,error)
        self.assertEqual(output.strip(),b'403')
        self.assertEqual(fixture.server.requests,[])
        self.assertEqual(fixture.server.handshakes,0)

    def test_unix_peer_credentials_reject_an_actual_foreign_process(self):
        with tempfile.TemporaryDirectory() as temporary:
            home=Path(temporary);home.chmod(0o755)
            path=home/'broker.sock'
            with socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) as listener:
                listener.bind(str(path));path.chmod(0o666);listener.listen();listener.settimeout(5)
                child=self.foreign("import socket,sys;s=socket.socket(socket.AF_UNIX);s.connect(sys.argv[1]);print(len(s.recv(1024)));s.close()",str(path))
                try:
                    peer,_=listener.accept()
                    with peer:
                        with self.assertRaises(PermissionError):local_rpc.check_peer(peer)
                    output,error=child.communicate(timeout=5)
                    self.assertEqual(child.returncode,0,error)
                    self.assertEqual(output.strip(),b'0')
                finally:
                    if child.poll() is None:child.kill();child.wait(timeout=5)


if __name__=='__main__':unittest.main()
