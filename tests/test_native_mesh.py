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
import os, select, socket, sys, threading
from pathlib import Path
routes = Path(os.environ['WEVIA_FIXTURE_ROUTES'])
if sys.argv[1] == 'version':
    print('pigeons v0.2.4')
elif sys.argv[1] == 'roost':
    target = os.environ['WEVIA_FIXTURE_ENDPOINT']
    backend = int(sys.argv[3])
    def relay(client):
        try:
            with client, socket.create_connection(('127.0.0.1',backend),timeout=3) as upstream:
                upstream.settimeout(None)
                while True:
                    ready, _, _ = select.select([client,upstream],[],[])
                    for source in ready:
                        chunk = source.recv(32768)
                        if not chunk:
                            return
                        (upstream if source is client else client).sendall(chunk)
        except OSError:
            pass
    # Roost owns its live streams. Stopping/rebinding it also interrupts the
    # legacy connection which first asked a peer to switch ingress modes.
    with socket.socket() as listener:
        listener.bind(('127.0.0.1',0))
        listener.listen()
        (routes / target).write_text(str(listener.getsockname()[1]))
        print('roost is running! id: ' + target, flush=True)
        while True:
            connection, _ = listener.accept()
            threading.Thread(target=relay,args=(connection,),daemon=True).start()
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
    def __init__(self, test, routes, char, *, autostart=True):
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
        import pwd
        owner = pwd.getpwuid(os.getuid()).pw_name
        # A rootless sshd accepts command/SFTP channels but cannot write login
        # records for an interactive PTY. The CI runner starts this disposable
        # loopback-only daemon with a privileged monitor; sessions run as owner.
        monitor = [] if os.geteuid() == 0 else ['sudo','-n']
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
UsePAM yes
AllowUsers {owner}
PermitRootLogin prohibit-password
Subsystem sftp internal-sftp
""")
        self.ssh_log = self.home / 'sshd.log'
        with self.ssh_log.open('wb') as log:
            daemon = subprocess.Popen([*monitor,'/usr/sbin/sshd','-D','-e','-f',str(config)],
                                      stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=log)
        def stop_sshd():
            pidfile = self.home / 'sshd.pid'
            if daemon.poll() is None:
                if monitor and pidfile.exists():
                    subprocess.run([*monitor, 'kill','-TERM', pidfile.read_text().strip()],
                                   check=False,capture_output=True)
                else:
                    daemon.terminate()
                daemon.wait(timeout=8)
        test.addCleanup(stop_sshd)
        for _ in range(60):
            if daemon.poll() is not None:
                test.fail(self.ssh_log.read_text())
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
        if autostart:
            self.restart()

    def enable_legacy(self, remotes):
        settings=self.state / 'receiver.json'
        receiver=json.loads(settings.read_text())
        receiver['enabled']=True
        settings.write_text(json.dumps(receiver))
        # Real separate machines use the same loopback panel port. These test
        # processes share a network namespace, so only translate OpenSSH's -W
        # destination port to the corresponding fixture. Then run real ssh.
        wrapper=self.home/'ssh'
        wrapper.unlink()
        ssh=shutil.which('ssh')
        control_ports={n.endpoint:n.port for n in remotes}
        script = r"""
import os, subprocess, sys, threading
from pathlib import Path
args=sys.argv[1:]
exe=REAL_SSH
ports=CONTROL_PORTS
if '-W' not in args or '-F' not in args:
    os.execv(exe,[exe,*args])
config=Path(args[args.index('-F')+1]).read_text()
endpoint=next(line.split()[1] for line in config.splitlines() if line.lstrip().startswith('HostName '))
if endpoint not in ports:
    os.execv(exe,[exe,*args])
address=f'127.0.0.1:{ports[endpoint]}'
args[args.index('-W')+1]=address
# A production peer uses the same address in the SSH forward AND HTTP Host.
# Translate only those two addresses; the target receives the original request
# and independently checks the real SSH socket owner's OS account.
ssh=subprocess.Popen([exe,*args],stdin=subprocess.PIPE)
def input_to_ssh():
    src=sys.stdin.buffer
    try:
        while line:=src.readline():
            headers=[line]
            size=0
            while line:=src.readline():
                if line.lower().startswith(b'host:'):
                    line=b'Host: '+address.encode()+b'\r\n'
                elif line.lower().startswith(b'content-length:'):
                    size=int(line.partition(b':')[2].strip())
                headers.append(line)
                if line in (b'\r\n',b'\n'):
                    break
            ssh.stdin.write(b''.join(headers)+src.read(size))
            ssh.stdin.flush()
    except (OSError,ValueError):
        pass
    finally:
        try: ssh.stdin.close()
        except OSError: pass
threading.Thread(target=input_to_ssh,daemon=True).start()
sys.exit(ssh.wait())
"""
        script=script.replace('REAL_SSH',repr(ssh)).replace('CONTROL_PORTS',repr(control_ports))
        wrapper.write_text('#!' + sys.executable + '\n' + script)
        wrapper.chmod(0o700)

    def restart(self):
        self.start(**self.env)
        self.csrf=json.loads(self.await_get('/api/nodes',200))['csrf']
        if (self.state / 'mesh/ledger.json').is_file():
            self.await_get('/api/node-health',200,lambda raw: json.loads(raw).get('mesh_ingress') is True)

    def op(self, action, **params):
        status, body = self.request('POST','/api/nodes',json.dumps({'action':action,**params}),
            {'Content-Type':'application/json','Origin':self.origin,'X-Workbench-Node':self.csrf},timeout=45)
        self.test.assertEqual(status,200,body)
        return json.loads(body)

    def profile(self):
        return json.loads((self.state / 'mesh/profile.json').read_text())

    def wait_for_mesh(self, matches):
        deadline=time.monotonic()+90
        view={}
        while self.child.poll() is None and time.monotonic()<deadline:
            code,raw=self.request('GET','/api/nodes')
            self.test.assertEqual(code,200,raw)
            view=json.loads(raw)['mesh']
            if matches(view):
                return view
            time.sleep(.25)
        self.test.fail(f'member state did not converge: {view}')

    def install_cli_index(self, target):
        root=Path(__file__).resolve().parents[1]
        binary=self.app/'terminal-bin/linux-x86_64/workbench'
        binary.parent.mkdir(parents=True)
        shutil.copy2(root/'terminal-prototype/target/release/workbench',binary)
        shutil.copytree(root/'skills/workbench-remote',self.app/'skills/workbench-remote')
        env={**os.environ,**self.env,'CODEX_HOME':str(self.home/'.codex'),'WEVIA_LOOPBACK_PORT':str(self.port)}
        result=subprocess.run([self.exe,'agent-install','--state',self.state,'--agent','codex'],
                              capture_output=True,env=env,timeout=20)
        self.test.assertEqual(result.returncode,0,result.stderr.decode(errors='replace'))
        installed=self.state/'agent-bin/workbench'
        result=subprocess.run([installed,'devices'],capture_output=True,env=env,timeout=10)
        self.test.assertEqual(result.returncode,0,result.stderr.decode(errors='replace'))
        visible={row.split('\t')[-1] for row in result.stdout.decode().splitlines()[1:]}
        result=subprocess.run([installed,'ssh',target.endpoint,'--','printf workbench-member'],
                              capture_output=True,env=env,timeout=35)
        self.test.assertEqual(result.returncode,0,result.stderr.decode(errors='replace'))
        self.test.assertEqual(result.stdout,b'workbench-member')
        return visible

    def ssh_config(self, other):
        # Invoke the actual terminal CLI to generate its pinned config. Its input
        # is a short interactive shell command, never a preinstalled credential.
        import pwd
        owner = pwd.getpwuid(os.getuid()).pw_name
        proc = subprocess.run([self.exe,'terminal','--state',self.state,'--peer',other.endpoint,
                               '--ssh-user',owner], input=b'printf "mesh-%s\\n" "$((6*7))"; exit 0\n',capture_output=True,
                              timeout=40,env={**os.environ, **self.env})
        self.test.assertEqual(proc.returncode,0,
            (proc.stderr.decode(errors="replace"),proc.stdout.decode(errors="replace"),other.ssh_log.read_text()[-1600:]))
        self.test.assertIn(b'mesh-42',proc.stdout)
        return self.state / f'peer-{other.endpoint}-{owner}.conf'


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux OpenSSH integration fixture")
class MeshTransportTest(unittest.TestCase):
    def test_one_way_legacy_owner_connection_migrates_without_panel_action(self):
        import pwd
        with tempfile.TemporaryDirectory() as routes:
            a,b=(MeshNode(self,routes,letter,autostart=False) for letter in 'de')
            a.enable_legacy([b])
            b.enable_legacy([a])
            login=a.state/'ssh_ed25519'
            subprocess.run(['ssh-keygen','-q','-t','ed25519','-N','','-f',str(login)],check=True)
            legacy=' '.join(Path(str(login)+'.pub').read_text().split()[:2])+f' wevia-{a.endpoint}'
            manual='restrict '+(b.home/'sshd_ed25519.pub').read_text().strip()
            authorized=b.home/'.ssh/authorized_keys'
            authorized.parent.mkdir(mode=0o700)
            authorized.write_text(legacy+'\n'+manual+'\n')
            user=pwd.getpwuid(os.getuid()).pw_name
            (a.state/'nodes.json').write_text(json.dumps([{'endpoint':b.endpoint,'ssh_user':user,'name':'old target'}]))
            b.restart()
            b.await_get('/api/node-info',200,lambda raw:json.loads(raw).get('endpoint')==b.endpoint)
            a.restart()
            deadline=time.monotonic()+130
            observations={}
            while time.monotonic()<deadline:
                for node in [a,b]:
                    code,raw=node.request('GET','/api/nodes')
                    self.assertEqual(code,200,raw)
                    panel=json.loads(raw)
                    observations[node.endpoint]=panel['mesh']
                views=list(observations.values())
                if all(len(v['members'])==2 and v['domain'] for v in views):
                    break
                time.sleep(.3)
            else:
                self.fail(f'legacy migration did not converge: {observations}; sshd: {b.ssh_log.read_text()[-1400:]}')
            self.assertEqual(views[0]['domain'],views[1]['domain'])
            self.assertNotIn(legacy,authorized.read_text())
            self.assertIn(manual,authorized.read_text())
            a.ssh_config(b)
            b.ssh_config(a)

    def test_offline_member_catches_up_without_introducer_and_revokes_live_ssh(self):
        with tempfile.TemporaryDirectory() as routes:
            a,b,c = (MeshNode(self, routes, letter) for letter in 'abc')
            a.op('mesh-create')
            a.op('mesh-accept',code=b.op('mesh-join-request')['code'])
            b.reap()
            a.op('mesh-accept',code=c.op('mesh-join-request')['code'])
            a.reap()
            b.restart()
            old=c.profile()
            authorized=b.home/'.ssh/authorized_keys'
            b.wait_for_mesh(lambda v:
                any(m['endpoint']==c.endpoint and m['incarnation']==old['incarnation'] for m in v['members'])
                and authorized.exists() and old['public_key'] in authorized.read_text())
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
            self.assertEqual(c.install_cli_index(b),{a.endpoint,b.endpoint})
            old_config=c.home/'previous.conf'
            shutil.copy2(config,old_config)
            saved_key=c.home/'previous-login'
            shutil.copy2(c.state/'mesh'/f"login-{old['incarnation']}",saved_key)
            stream=subprocess.Popen(['ssh','-F',old_config,'-T','peer','printf "ready\\n"; cat'],
                                    stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,env=env)
            def close_stream():
                stream.kill()
                stream.communicate(timeout=6)
            self.addCleanup(close_stream)
            self.assertTrue(select.select([stream.stdout],[],[],20)[0],'SSH stream did not become ready')
            self.assertEqual(stream.stdout.readline(),b'ready\n')
            result=b.op('mesh-retire',endpoint=c.endpoint,incarnation=old['incarnation'])
            self.assertFalse(result.get('authorization_error'),result)
            stream.wait(timeout=8)
            self.assertNotIn(old['public_key'],authorized.read_text())
            def old_login():
                return subprocess.run(['ssh','-i',saved_key,'-F',old_config,'-T','peer','true'],
                                      capture_output=True,timeout=15,env=env)
            self.assertNotEqual(old_login().returncode,0)

            c.wait_for_mesh(lambda v:v.get('left') is True)
            ticket=c.op('mesh-join-request')
            new=c.profile()
            self.assertNotEqual(new['incarnation'],old['incarnation'])
            self.assertNotEqual(new['public_key'],old['public_key'])
            self.assertEqual(new['member'],old['member'])
            result=b.op('mesh-accept',code=ticket['code'])
            self.assertFalse(result.get('authorization_error'),result)
            self.assertIn(new['public_key'],authorized.read_text())
            self.assertNotIn(old['public_key'],authorized.read_text())
            c.ssh_config(b)
            b.ssh_config(c)
            probe=old_login()
            self.assertNotEqual(probe.returncode,0)
            self.assertIn(b'Permission denied',probe.stderr)
