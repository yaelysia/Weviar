"""Three released Rust nodes, independent homes and real OpenSSH endpoints.

The small Pigeons adapter only substitutes endpoint routing with loopback TCP.
It never generates, validates or installs member / SSH credentials.
"""
import json
import os
from pathlib import Path
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest

from tests.test_native_http import NodeFixture


PIGEONS = """
import os, select, signal, socket, sys
from pathlib import Path
routes = Path(os.environ['WEVIA_FIXTURE_ROUTES'])
if sys.argv[1] == 'version':
    print('pigeons v0.2.4')
elif sys.argv[1] == 'roost':
    target = os.environ['WEVIA_FIXTURE_ENDPOINT']
    (routes / target).write_text(sys.argv[3])
    print('roost is running! id: ' + target, flush=True)
    signal.pause()
elif sys.argv[1:3] == ['fly','--stdio']:
    with socket.create_connection(('127.0.0.1',int((routes / sys.argv[3]).read_text())), timeout=3) as s:
        s.settimeout(None)
        sources = [s, 0]
        while sources:
            ready, _, _ = select.select(sources, [], [])
            if s in ready:
                data = s.recv(32768)
                if not data:
                    break
                sys.stdout.buffer.write(data)
                sys.stdout.buffer.flush()
            if 0 in ready:
                data = os.read(0,32768)
                if data:
                    s.sendall(data)
                else:
                    s.shutdown(socket.SHUT_WR)
                    sources.remove(0)
else:
    sys.exit(2)
"""


class MeshNode(NodeFixture):
    def __init__(self, test, routes, char):
        self.prepare(test.addCleanup)
        self.test = test
        self.endpoint = char * 64
        self.env = {'HOME': str(self.home), 'PATH': str(self.home),
                    'WEVIA_FIXTURE_ROUTES': str(routes), 'WEVIA_FIXTURE_ENDPOINT': self.endpoint}
        for name in ['ssh', 'ssh-keygen', 'ssh-keyscan', 'sftp']:
            (self.home / name).symlink_to(shutil.which(name))
        key = self.home / 'sshd_ed25519'
        subprocess.run(['ssh-keygen','-q','-t','ed25519','-N','','-f',str(key)], check=True)
        with socket.socket() as bound:
            bound.bind(('127.0.0.1',0))
            ssh_port = bound.getsockname()[1]
        config = self.home / 'sshd.conf'
        config.write_text(f"""Port {ssh_port}
ListenAddress 127.0.0.1
HostKey {key}
PidFile {self.home}/sshd.pid
AuthorizedKeysFile {self.home}/.ssh/authorized_keys
StrictModes no
PasswordAuthentication no
KbdInteractiveAuthentication no
AuthenticationMethods publickey
UsePAM no
PermitRootLogin yes
Subsystem sftp internal-sftp
""")
        daemon = subprocess.Popen(['/usr/sbin/sshd','-D','-e','-f',str(config)],
                                  stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,stderr=subprocess.PIPE)
        def stop_sshd():
            daemon.terminate()
            daemon.communicate(timeout=5)
        test.addCleanup(stop_sshd)
        for _ in range(60):
            if daemon.poll() is not None:
                test.fail(daemon.stderr.read().decode())
            try:
                with socket.create_connection(('127.0.0.1',ssh_port), timeout=.2):
                    break
            except OSError:
                time.sleep(.05)
        (self.state / 'updates/current.json').write_text(json.dumps({'slot': self.slot, 'version': '1.2.3'}))
        (self.state / 'receiver.json').write_text(json.dumps({'port':ssh_port,'enabled':False}))
        adapter = self.state / 'pigeons'
        adapter.write_text('#!' + sys.executable + '\n' + PIGEONS)
        adapter.chmod(0o700)
        self.restart()

    def restart(self):
        self.start(**self.env)
        self.csrf=json.loads(self.await_get('/api/nodes',200))['csrf']

    def op(self, action, **params):
        status, body = self.request('POST','/api/nodes',json.dumps({'action':action,**params}),
            {'Content-Type':'application/json','Origin':self.origin,'X-Workbench-Node':self.csrf},timeout=45)
        self.test.assertEqual(status,200,body)
        return json.loads(body)

    def profile(self):
        return json.loads((self.state / 'mesh/profile.json').read_text())

    def ssh_config(self, other):
        # Invoke the actual terminal CLI to generate its pinned config. Its input
        # is a short interactive shell command, never a preinstalled credential.
        import pwd
        owner = pwd.getpwuid(os.getuid()).pw_name
        proc = subprocess.run([self.exe,'terminal','--state',self.state,'--peer',other.endpoint,
                               '--ssh-user',owner], input=b'exit\n',capture_output=True,
                              timeout=40,env={**os.environ, **self.env})
        self.test.assertEqual(proc.returncode,0,proc.stderr.decode(errors='replace'))
        return self.state / f'peer-{other.endpoint}-{owner}.conf'


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux OpenSSH integration fixture")
class MeshTransportTest(unittest.TestCase):
    def test_offline_member_catches_up_without_introducer_and_revokes_live_ssh(self):
        with tempfile.TemporaryDirectory() as routes:
            a,b,c = (MeshNode(self, routes, letter) for letter in 'abc')
            a.op('mesh-create')
            a.op('mesh-accept',code=b.op('mesh-join-request')['code'])
            b.reap()
            a.op('mesh-accept',code=c.op('mesh-join-request')['code'])
            a.reap()
            b.restart()
            config=c.ssh_config(b)
            self.assertIn('__mesh-proxy',config.read_text())
            self.assertIn('StrictHostKeyChecking yes',config.read_text())
            source=c.home/'source'
            dest=b.home/'received'
            source.write_bytes(bytes(range(256))*1025)
            env={**os.environ, **c.env}
            sftp=subprocess.run(['sftp','-F',config,'-b','-','peer'],
                input=f'put "{source}" "{dest}"\n'.encode(),capture_output=True,env=env,timeout=40)
            self.assertEqual(sftp.returncode,0,sftp.stderr.decode(errors='replace'))
            self.assertEqual(source.read_bytes(),dest.read_bytes())
            b.ssh_config(c)
            old_config=c.home/'previous.conf'
            shutil.copy2(config,old_config)
            stream=subprocess.Popen(['ssh','-F',old_config,'-T','peer','printf "ready\\n"; cat'],
                                    stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,env=env)
            def close_stream():
                stream.kill()
                stream.communicate(timeout=6)
            self.addCleanup(close_stream)
            self.assertTrue(select.select([stream.stdout],[],[],20)[0],'SSH stream did not become ready')
            self.assertEqual(stream.stdout.readline(),b'ready\n')
            old=c.profile()
            result=b.op('mesh-retire',endpoint=c.endpoint,incarnation=old['incarnation'])
            self.assertFalse(result.get('authorization_error'),result)
            stream.wait(timeout=8)
            self.assertNotIn(old['public_key'],(b.home/'.ssh/authorized_keys').read_text())
            probe=subprocess.run(['ssh','-F',old_config,'-T','peer','true'],
                                 capture_output=True,timeout=15,env=env)
            self.assertNotEqual(probe.returncode,0)
