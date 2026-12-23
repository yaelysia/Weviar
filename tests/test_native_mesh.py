"""Three released Rust nodes, independent homes and real OpenSSH endpoints.

The small Pigeons adapter only substitutes endpoint routing with loopback TCP.
It never generates, validates or installs member / SSH credentials.
"""
import hashlib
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

from tests.ports import free_port
from tests.test_native_http import NodeFixture


PIGEONS = """
import os, secrets, select, socket, sys, threading, time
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
    # Substitute only the resident transport's byte tunnel. The release
    # binary must still authenticate each member and SSH session independently.
    # Real QUIC connection/stream reuse is tested by network-pigeons.rs.
    if '--broker' in sys.argv:
        broker_path = Path(sys.argv[sys.argv.index('--broker') + 1])
        secret = secrets.token_bytes(32)
        broker = socket.socket()
        broker.bind(('127.0.0.1', 0))
        broker.listen()
        broker_path.write_text('WVN1 %d %s\\n' % (broker.getsockname()[1], secret.hex()))
        def exact(client, n):
            data = bytearray()
            while len(data) < n:
                part = client.recv(n - len(data))
                if not part: raise EOFError
                data.extend(part)
            return bytes(data)
        def connect_broker(client):
            try:
                with client:
                    client.settimeout(3)
                    request = exact(client, 104)
                    if request[:4] != b'WVN1' or request[4:36] != secret:
                        return
                    remote = request[36:100].decode('ascii')
                    if (routes / ('block-' + target[0] + '-' + remote[0])).exists():
                        client.sendall(b'E??')
                        return
                    try:
                        upstream = socket.create_connection(
                            ('127.0.0.1', int((routes / remote).read_text())), timeout=3)
                    except (OSError, ValueError):
                        client.sendall(b'E??')
                        return
                    with upstream:
                        client.sendall(b'OD0')
                        client.settimeout(None)
                        upstream.settimeout(None)
                        sources = [client, upstream]
                        while sources:
                            ready, _, _ = select.select(sources, [], [])
                            for source in ready:
                                other = upstream if source is client else client
                                data = source.recv(32768)
                                if data:
                                    other.sendall(data)
                                else:
                                    other.shutdown(socket.SHUT_WR)
                                    sources.remove(source)
            except (OSError, EOFError, ValueError):
                pass
        def accept_broker():
            while True:
                client, _ = broker.accept()
                threading.Thread(target=connect_broker, args=(client,), daemon=True).start()
        threading.Thread(target=accept_broker, daemon=True).start()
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
    route = os.environ['WEVIA_FIXTURE_ENDPOINT'][0] + '-' + sys.argv[3][0]
    edge = routes / ('block-' + route)
    if edge.exists():
        sys.exit('Connection reset by peer')
    delay = routes / ('delay-' + route)
    if delay.exists():
        time.sleep(float(delay.read_text()))
    with socket.create_connection(('127.0.0.1',int((routes / sys.argv[3]).read_text())), timeout=3) as s:
        s.settimeout(None)
        # Drop an otherwise unmodified application exchange at a selected
        # frame boundary to exercise interruption before/after durable adoption.
        fault = routes / ('drop-once-' + sys.argv[3])
        if fault.exists():
            stage = fault.read_text()
            fault.unlink()
            incoming = s.makefile('rb')
            outgoing = sys.stdin.buffer
            def frame(stream):
                length = stream.read(4)
                if len(length) != 4: raise EOFError
                return length + stream.read(int.from_bytes(length, 'big'))
            s.sendall(outgoing.read(4) + frame(outgoing))
            sys.stdout.buffer.write(frame(incoming))
            sys.stdout.buffer.flush()
            request = frame(outgoing)
            if stage == 'receipt':
                s.sendall(request)
                frame(incoming)
            sys.exit(0)
        sources = [s, 0]
        while sources and not edge.exists():
            ready, _, _ = select.select(sources, [], [], .1)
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
    storage_umask = None  # Membership-only subclasses have no SFTP daemon.

    def __init__(self, test, routes, char, *, autostart=True, storage_umask=None, resident=False):
        self.prepare(test.addCleanup)
        self.storage_umask = storage_umask
        self.test = test
        self.endpoint = char * 64
        self.env = {'HOME': str(self.home), 'PATH': str(self.home),
                    'WEVIA_FIXTURE_ROUTES': str(routes), 'WEVIA_FIXTURE_ENDPOINT': self.endpoint}
        for name in ['ssh', 'ssh-keygen', 'ssh-keyscan', 'sftp']:
            (self.home / name).symlink_to(shutil.which(name))
        key = self.home / 'sshd_ed25519'
        subprocess.run(['ssh-keygen','-q','-t','ed25519','-N','','-f',str(key)], check=True)
        ssh_port = free_port()
        import pwd
        owner = pwd.getpwuid(os.getuid()).pw_name
        # A rootless sshd accepts command/SFTP channels but cannot write login
        # records for an interactive PTY. The CI runner starts this disposable
        # loopback-only daemon with a privileged monitor; sessions run as owner.
        monitor = [] if os.geteuid() == 0 else ['sudo','-n']
        config = self.home / 'sshd.conf'
        # A sudo/PAM login and the runner's node process can inherit different
        # umasks. A fixture that expects native-path dispatch must explicitly
        # configure equivalent file creation policies on both paths.
        subsystem = 'internal-sftp' if storage_umask is None else f'internal-sftp -u {storage_umask:04o}'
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
Subsystem sftp {subsystem}
SetEnv HOME={self.home}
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
        if resident:
            binary = self.app / 'tool-bin/linux-x86_64/weviar-pigeons'
            binary.parent.mkdir(parents=True)
            shutil.copy2(adapter, binary)
            self.env['WEVIAR_NETWORK_TRACE'] = '1'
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
discovery='curl --fail --silent --show-error --noproxy 127.0.0.1 --max-time 5 http://127.0.0.1:'
address_tail=args[-1].removeprefix(discovery)
readonly_info=(args[-1].startswith(discovery) and address_tail.endswith('/api/node-info')
               and address_tail.removesuffix('/api/node-info').isdigit())
if ('-W' not in args and '__owner-relay' not in args[-1] and not readonly_info) or '-F' not in args:
    os.execv(exe,[exe,*args])
config=Path(args[args.index('-F')+1]).read_text()
endpoint=next(line.split()[1] for line in config.splitlines() if line.lstrip().startswith('HostName '))
if endpoint not in ports:
    os.execv(exe,[exe,*args])
if readonly_info:
    # The first strict relay handshake can precede accept-new host-key
    # discovery. This existing GET fallback uses the peer's panel port too.
    args[-1]=discovery+str(ports[endpoint])+'/api/node-info'
    os.execv(exe,[exe,*args])
address=f'127.0.0.1:{ports[endpoint]}'
if '-W' in args:
    args[args.index('-W')+1]=address
else:
    port=ports[endpoint]
    args[-1]=f'exec "$HOME/.local/share/claude-workbench/management/Wevia-management-{port}" __owner-relay {port}'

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
        self.start(process_umask=self.storage_umask, **self.env)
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
        shutil.copytree(root/'skills/weviar',self.app/'skills/weviar')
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
        status,body=self.request('POST','/api/nodes',json.dumps({'action':'terminal-list','endpoint':target.endpoint,
            'connection':'previous-registration'}),{'Content-Type':'application/json','Origin':self.origin,'X-Workbench-Node':self.csrf})
        self.test.assertNotEqual(status,200)
        self.test.assertIn('设备连接已变化',json.loads(body)['error'])
        return visible

    def ssh_config(self, other, *, expect_resident=False):
        # Acceptance is durable on the introducer before gossip has reached
        # every other member. Wait for both exact enrollments to be applied on
        # both endpoints before exercising the successful SSH path. Do not
        # retry a failed SSH operation or bypass its authorization checks.
        local, remote = self.profile(), other.profile()
        expected = {(p['endpoint'], p['member'], p['incarnation']) for p in (local, remote)}

        def applied(view):
            return (not view.get('unavailable') and not view.get('conflicted')
                    and expected <= {(p['endpoint'], p['member'], p['incarnation'])
                                     for p in view.get('members', []) if p.get('applied')})

        self.wait_for_mesh(applied)
        other.wait_for_mesh(applied)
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
        if expect_resident:
            self.test.assertIn(b'Weviar network stage resident_open ', proc.stderr)
        import hashlib
        binding=hashlib.sha256(''.join(p[key] for p in (local,remote)
            for key in ('endpoint','member','incarnation')).encode('ascii')).hexdigest()
        return self.state/'mesh'/f"peer-{other.endpoint}-{remote['incarnation']}-{binding}.conf"


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux OpenSSH integration fixture")
class LegacyPortFixtureTest(unittest.TestCase):
    @unittest.skipIf(os.name == 'nt', 'the Unix SSH fixture uses executable scripts')
    def test_initial_readonly_discovery_uses_the_selected_fixture_port(self):
        from types import SimpleNamespace
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as name:
            root=Path(name)
            real=root/'record-ssh'
            real.write_text('#!'+sys.executable+'\nimport json,sys\nprint(json.dumps(sys.argv[1:]))\n')
            real.chmod(0o700)
            node=MeshNode.__new__(MeshNode)
            node.state=root/'state';node.state.mkdir()
            node.home=root/'home';node.home.mkdir()
            (node.state/'receiver.json').write_text('{}')
            (node.home/'ssh').touch()
            remote=SimpleNamespace(endpoint='e'*64,port=43219)
            with patch.object(shutil,'which',return_value=str(real)):
                node.enable_legacy([remote])
            config=root/'peer.conf'
            config.write_text('Host peer\n HostName '+remote.endpoint+'\n')
            discovery='curl --fail --silent --show-error --noproxy 127.0.0.1 --max-time 5 http://127.0.0.1:18769/api/node-info'
            for command,expected in [(discovery,discovery.replace(':18769/',':43219/')),
                                     ('curl --data-binary @- http://127.0.0.1:18769/api/node-manage',None)]:
                reply=subprocess.run([str(node.home/'ssh'),'-F',str(config),'-n','-T','peer',command],
                                     capture_output=True,text=True,check=True)
                self.assertEqual(json.loads(reply.stdout)[-1],expected or command)


class MeshTransportTest(unittest.TestCase):
    def test_managed_ssh_waits_for_slow_direct_route(self):
        with tempfile.TemporaryDirectory() as routes:
            source, destination = (MeshNode(self, routes, member) for member in 'ab')
            source.op('mesh-create')
            source.op('mesh-accept', code=destination.op('mesh-join-request')['code'])
            config = source.ssh_config(destination)
            (Path(routes) / 'delay-a-b').write_text('8')

            result = subprocess.run(
                ['ssh', '-F', config, '-T', 'peer', 'printf connected'],
                capture_output=True, timeout=30, env={**os.environ, **source.env},
            )
            self.assertEqual(result.returncode, 0, result.stderr.decode(errors='replace'))
            self.assertEqual(result.stdout, b'connected')

    def test_cli_generates_request_for_the_selected_node(self):
        with tempfile.TemporaryDirectory() as routes:
            member, applicant = (MeshNode(self, routes, letter) for letter in 'fa')
            member.op('mesh-create')
            env = {**os.environ, **applicant.env, 'WEVIA_LOOPBACK_PORT': str(applicant.port)}
            command = [applicant.exe, 'join-request', '--state']

            wrong_node = subprocess.run([*command, member.state], env=env, capture_output=True, timeout=20)
            self.assertNotEqual(wrong_node.returncode, 0)
            self.assertEqual(wrong_node.stdout, b'')
            self.assertIn('节点状态目录', wrong_node.stderr.decode())
            self.assertFalse((applicant.state / 'mesh/join-request.json').exists())

            request = subprocess.run([*command, applicant.state], env=env, capture_output=True, timeout=35)
            self.assertEqual(request.returncode, 0, request.stderr.decode())
            self.assertRegex(request.stdout.decode('ascii'), r'\Awevia-join-v1\.[A-Za-z0-9_-]+\n\Z')
            self.assertEqual(json.loads(applicant.await_get('/api/nodes', 200))['mesh']['members'], [])
            member.op('mesh-accept', code=request.stdout.decode('ascii').strip())
            applicant.wait_for_mesh(lambda view: len(view['members']) == 2)

    def test_admission_interruption_and_local_stream_lifecycle(self):
        with tempfile.TemporaryDirectory() as routes:
            a,b=(MeshNode(self,routes,letter) for letter in 'f0')
            a.op('mesh-create')
            ticket=b.op('mesh-join-request')['code']
            def interrupted(stage):
                fault=Path(routes)/('drop-once-'+b.endpoint)
                fault.write_text(stage)
                status, _ = a.request('POST','/api/nodes',
                    json.dumps({'action':'mesh-accept','code':ticket}),
                    {'Content-Type':'application/json','Origin':a.origin,'X-Workbench-Node':a.csrf},timeout=45)
                self.assertNotEqual(status,200)
                self.assertFalse(fault.exists())

            interrupted('admission')
            view=json.loads(a.request('GET','/api/nodes')[1])['mesh']
            self.assertEqual([m['endpoint'] for m in view['members']],[a.endpoint])
            authorized=a.home/'.ssh/authorized_keys'
            self.assertNotIn(b.profile()['public_key'], authorized.read_text() if authorized.exists() else '')
            interrupted('receipt')
            a.wait_for_mesh(lambda v:len(v['members'])==2 and b.profile()['public_key'] in authorized.read_text())
            self.assertFalse((b.state/'mesh/join-request.json').exists())

            def live_ssh(source, target):
                cfg=source.ssh_config(target)
                p=subprocess.Popen(['ssh','-F',cfg,'-T','peer','echo ready; cat'],
                    env={**os.environ,**source.env},stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE)
                def cleanup():
                    p.kill()
                    p.communicate(timeout=8)
                self.addCleanup(cleanup)
                self.assertTrue(select.select([p.stdout],[],[],20)[0])
                self.assertEqual(p.stdout.readline(),b'ready\n')
                return p

            incoming=live_ssh(b,a)
            a.op('disable')
            incoming.wait(timeout=10)
            settings=a.state/'receiver.json'
            self.assertFalse(json.loads(settings.read_text())['enabled'])
            self.assertTrue(json.loads(a.request('GET','/api/node-health')[1])['mesh_ingress'])
            a.op('enable',ssh_port=json.loads(settings.read_text())['port'])
            a.await_get('/api/nodes',200,lambda _:json.loads(settings.read_text())['enabled'])
            outgoing=live_ssh(b,a)
            # Existing data streams keep their sockets. New connections cannot
            # carry B's departure to A until the route is restored.
            for n in (a,b):
                (Path(routes)/n.endpoint).unlink()
            b.op('mesh-leave')
            outgoing.wait(timeout=10)
            self.assertIn(b.profile()['public_key'],authorized.read_text())

    def test_persisted_exit_is_delivered_after_creating_another_domain(self):
        with tempfile.TemporaryDirectory() as routes:
            a,b=(MeshNode(self,routes,ch) for ch in 'ab')
            a.op('mesh-create')
            a.op('mesh-accept', code=b.op('mesh-join-request')['code'])
            former=b.profile()
            old_domain=json.loads(a.request('GET','/api/nodes')[1])['mesh']['domain']
            a.reap()
            b.op('mesh-leave')
            b.op('mesh-create')
            b.reap()
            b.restart()
            a.restart()
            a.wait_for_mesh(lambda v: len(v['members'])==1 and
                former['public_key'] not in (a.home/'.ssh/authorized_keys').read_text())
            fresh=b.wait_for_mesh(lambda v: len(v['members'])==1 and not v['pending_sync'])
            self.assertNotEqual(fresh['domain'], old_domain)

    def test_exit_notice_completes_after_its_recipient_also_reenrolls(self):
        with tempfile.TemporaryDirectory() as routes:
            a,b=(MeshNode(self,routes,ch) for ch in 'ab')
            a.op('mesh-create')
            a.op('mesh-accept',code=b.op('mesh-join-request')['code'])
            previous={node.endpoint:node.profile()['member'] for node in (a,b)}
            for node in (a,b):
                (Path(routes)/node.endpoint).unlink()
            for node in (a,b):
                node.op('mesh-leave')
                node.op('mesh-create')
                self.assertNotEqual(node.profile()['member'],previous[node.endpoint])
            for node in (a,b):
                node.reap()
                node.restart()
            for node in (a,b):
                view=node.wait_for_mesh(lambda v:len(v['members'])==1 and not v['pending_sync'])
                self.assertEqual(view['members'][0]['endpoint'],node.endpoint)

    def test_unchanged_roster_rechecks_an_externally_edited_authorization(self):
        with tempfile.TemporaryDirectory() as routes:
            a,b=(MeshNode(self,routes,ch) for ch in 'ab')
            a.op('mesh-create')
            a.op('mesh-accept', code=b.op('mesh-join-request')['code'])
            authorized=a.home/'.ssh/authorized_keys'
            key=b.profile()['public_key']
            a.wait_for_mesh(lambda v:len(v['members'])==2 and key in authorized.read_text())
            config=b.ssh_config(a)
            env={**os.environ,**b.env}
            def login():
                result=subprocess.run(['ssh','-F',config,'-T','peer','printf repaired'],
                                      capture_output=True,env=env,timeout=40)
                self.assertEqual(result.returncode,0,result.stderr.decode(errors='replace'))
                self.assertEqual(result.stdout,b'repaired')
            login()  # Populate an unchanged projection before editing the file.
            authorized.write_text('# external edit\n'+''.join(
                line for line in authorized.read_text().splitlines(keepends=True) if key not in line))
            self.assertNotIn(key,authorized.read_text())
            login()
            self.assertIn(key,authorized.read_text())
            self.assertIn('# external edit',authorized.read_text())

    def test_missing_committed_roster_suspends_and_restores_managed_ssh(self):
        with tempfile.TemporaryDirectory() as routes:
            a,b=(MeshNode(self,routes,ch) for ch in 'ab')
            a.op('mesh-create')
            a.op('mesh-accept', code=b.op('mesh-join-request')['code'])
            key=b.profile()['public_key']
            a.reap()
            ledger=a.state/'mesh/ledger.json'
            saved=ledger.read_bytes()
            ledger.unlink()
            a.start(**a.env)
            a.await_get('/api/nodes',200)
            a.wait_for_mesh(lambda v: v.get('unavailable') and v.get('error'))
            authorized=a.home/'.ssh/authorized_keys'
            self.assertNotIn(key,authorized.read_text())
            a.reap()
            ledger.write_bytes(saved)
            a.restart()
            a.wait_for_mesh(lambda v: len(v['members'])==2 and key in authorized.read_text())
            b.ssh_config(a)

    @unittest.skipUnless(os.environ.get('WEVIA_TEST_PAIRED_RCLONE'), 'requires the packaged Rclone')
    def test_borrowed_ranges_survive_relay_departure_without_losing_the_original(self):
        """The helper leaves after one committed tail. The same job must publish the exact file."""
        rclone = Path(os.environ['WEVIA_TEST_PAIRED_RCLONE']).resolve(strict=True)
        with tempfile.TemporaryDirectory() as folder:
            routes = Path(folder)
            a, b, c = (MeshNode(self, routes, ch, autostart=False) for ch in 'abc')
            for node in (a, b, c):
                tool = node.home / 'rclone'
                if node is b:
                    # Keep the original reads alive long enough for a real SSH
                    # tail to finish. No path is preselected by the fixture.
                    # The pace is even from the first byte: a burst would be
                    # measured as capacity that the helper then "displaced".
                    tool.write_text(f'''#!{sys.executable}
import os, subprocess, sys, time
command = [{str(rclone)!r}, *sys.argv[1:]]
if (sys.argv[1] != 'cat' or os.getenv('WEVIAR_RANGE_DOWNLOAD') != '1' or os.getenv('WEVIAR_SPARE_RELAY')):
    os.execv(command[0], command)
child = subprocess.Popen(command, stdout=subprocess.PIPE)
due = time.monotonic()
while data := child.stdout.read(1 << 16):
    if not os.path.exists({str(routes / 'block-b-c')!r}):
        due = max(due + 1 / 24, time.monotonic() - .5)
        time.sleep(max(0, due - time.monotonic()))
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()
sys.exit(child.wait())
''')
                    tool.chmod(0o700)
                else:
                    tool.symlink_to(rclone)
                (node.home / 'rclone.conf').touch()
                node.restart()
            a.op('mesh-create')
            for node in (b, c):
                a.op('mesh-accept', code=node.op('mesh-join-request')['code'])
            for receiver, peer in ((c, a), (b, c), (b, a)):
                receiver.ssh_config(peer)
            key = 'peer/' + a.endpoint
            view = json.loads(b.await_get('/api/nodes', 200, lambda raw: any(
                p['id'] == key and p['status'] == 'online' for p in json.loads(raw)['storage_devices'])))
            peer = next(p for p in view['storage_devices'] if p['id'] == key)
            original = a.home / 'exclusive-source.bin'
            destination = b.home / 'received'
            destination.mkdir()
            target = destination / original.name
            with original.open('wb') as f:
                for n in range(192):
                    f.write(bytes([n]) * (1 << 20))
            job = b.op('storage-copy', source=dict(source=key, connection=peer['connection'], path=str(original)),
                       destination=dict(source='local', path=str(destination)), directory=False)['job']
            observed = 0
            deadline = time.monotonic() + 75
            while time.monotonic() < deadline:
                row = next(r for r in b.op('storage-status')['jobs'] if r['id'] == job)
                if row['phase'] != 'running':
                    break
                if not observed and row.get('assisted_bytes'):
                    self.assertFalse(target.exists())
                    observed = row['assisted_bytes']
                    (routes / 'block-b-c').touch()
                time.sleep(.1)
            self.assertGreater(observed, 0)
            self.assertEqual(row['phase'], 'complete')
            self.assertGreaterEqual(row['assisted_bytes'], observed)
            with target.open('rb') as f:
                for n in range(192):
                    self.assertTrue(f.read(1 << 20) == bytes([n]) * (1 << 20))
                self.assertFalse(f.read(1))

    @unittest.skipUnless(os.environ.get('WEVIA_TEST_PAIRED_RCLONE'), 'requires the packaged Rclone')
    def test_segmented_transfer_recovers_through_member_relay(self):
        rclone = Path(os.environ['WEVIA_TEST_PAIRED_RCLONE']).resolve(strict=True)
        with tempfile.TemporaryDirectory() as folder:
            routes = Path(folder)
            a, b, c = (MeshNode(self, routes, ch, autostart=False) for ch in 'abc')
            attempts = b.home / 'parts.log'
            proceed = routes / 'continue-range'
            for node in (a, b, c):
                tool = node.home / 'rclone'
                if node is b:
                    tool.write_text(f'''#!{sys.executable}
import os, sys, time
args = sys.argv[1:]
# Only the actual byte-range requests are fault-injected. Path proofs
# also read short files with cat, but have no range offset.
if args[0] == 'cat' and any(arg.startswith('--offset=') for arg in args):
    offset = next(arg.split('=', 1)[1] for arg in args if arg.startswith('--offset='))
    with open({str(attempts)!r}, 'a') as log:
        log.write(offset + '\\n')
    if offset == '0':
        # Short first stream after a complete 32 MiB checkpoint and some
        # extra bytes. The retry must not re-read the verified prefix.
        args = ['--count=33554439' if arg.startswith('--count=') else arg for arg in args]
    else:
        while not os.path.exists({str(proceed)!r}):
            time.sleep(.03)
os.execv({str(rclone)!r}, [{str(rclone)!r}, *args])
''')
                    tool.chmod(0o700)
                else:
                    tool.symlink_to(rclone)
                (node.home / 'rclone.conf').touch()
                node.restart()
            a.op('mesh-create')
            a.op('mesh-accept', code=b.op('mesh-join-request')['code'])
            a.op('mesh-accept', code=c.op('mesh-join-request')['code'])
            for node in (b, c):
                node.ssh_config(a)
            b.ssh_config(c)

            def ready(raw):
                return any(p['id'] == 'peer/' + a.endpoint and p['status'] == 'online'
                           for p in json.loads(raw)['storage_devices'])

            snapshot = json.loads(b.await_get('/api/nodes', 200, ready))
            peer = next(p for p in snapshot['storage_devices'] if p['id'] == 'peer/' + a.endpoint)
            original = a.home / 'segments.bin'
            with original.open('wb') as file:
                # Six checksum parts, three initial SFTP sessions.
                for part in range(12):
                    file.write(bytes([part]) * (16 * 1024 * 1024))
            destination = b.home / 'received'
            destination.mkdir()
            (routes / 'block-b-a').touch()
            try:
                b.ssh_config(a)
            except AssertionError as error:
                self.fail(f'{error}\n{a.diagnostics()}\n{b.diagnostics()}\n{c.diagnostics()}')
            try:
                job = b.op('storage-copy', source={'source': peer['id'], 'connection': peer['connection'], 'path': str(original)},
                           destination={'source': 'local', 'path': str(destination)}, directory=False)['job']
            except TimeoutError:
                self.fail(b.diagnostics() + '\n' + c.diagnostics())
            log = b.state / 'storage-transfers' / job / 'transfer.log'

            def wait_for(check, timeout=50):
                deadline = time.monotonic() + timeout
                while time.monotonic() < deadline:
                    if check():
                        return
                    time.sleep(.05)
                progress = b.op('storage-status')
                self.fail(f'transfer did not reach expected state: {progress} {log.read_text() if log.exists() else ""}')

            wait_for(lambda: log.is_file() and '"part":0' in log.read_text())
            self.assertFalse((destination / original.name).exists())
            (routes / 'block-b-c').touch()
            try:
                proceed.touch()
                def retried_range():
                    offsets = attempts.read_text().splitlines()
                    return any(offset != '0' and offsets.count(offset) > 1 for offset in offsets)

                wait_for(retried_range)
            finally:
                (routes / 'block-b-c').unlink()
            status = lambda: next(row for row in b.op('storage-status')['jobs'] if row['id'] == job)
            wait_for(lambda: status()['phase'] != 'running')
            self.assertEqual(status()['phase'], 'complete', status())
            self.assertEqual(status()['mode'], 'segmented')
            offsets = attempts.read_text().splitlines()
            self.assertEqual(offsets.count('0'), 1)
            # The interrupted sessions may have finished their first part already.
            opened, resumed = {0, 64 << 20, 128 << 20}, {32 << 20, 96 << 20, 160 << 20}
            offsets = set(map(int, offsets))
            self.assertLessEqual(opened | {32 << 20}, offsets)
            self.assertLessEqual(offsets, opened | resumed, 'resume at the first missing checksum part')
            # Only a managed range going through the real proxy records
            # download timing. A directory probe cannot supply this sample.
            hints = json.loads((b.state / 'mesh' / f'routes-{a.endpoint}.json').read_text())
            self.assertTrue(any(s.get('window') for s in hints['paths'].values()))
            def sha256(path):
                digest = hashlib.sha256()
                with path.open('rb') as file:
                    for data in iter(lambda: file.read(1024 * 1024), b''):
                        digest.update(data)
                return digest.digest()

            self.assertEqual(sha256(original), sha256(destination / original.name))

    @unittest.skipUnless(os.environ.get('WEVIA_TEST_PAIRED_RCLONE'), 'requires the packaged Rclone')
    def test_third_party_copy_is_owned_by_destination_and_retry_keeps_job(self):
        rclone = Path(os.environ['WEVIA_TEST_PAIRED_RCLONE']).resolve(strict=True)
        with tempfile.TemporaryDirectory() as routes:
            # This positive test proves dispatch with equivalent native and
            # SFTP creation modes; mismatched modes must still be rejected.
            a, b, c = (MeshNode(self, routes, ch, autostart=False, storage_umask=0o022) for ch in 'abc')
            for node in (a, b, c):
                (node.home / 'rclone').symlink_to(rclone)
                (node.home / 'rclone.conf').touch()
                node.restart()
            a.op('mesh-create')
            a.op('mesh-accept', code=b.op('mesh-join-request')['code'])
            a.op('mesh-accept', code=c.op('mesh-join-request')['code'])

            def ready(node, others):
                def matches(raw):
                    view = json.loads(raw)
                    peers = {p['endpoint']: (p.get('result') or {}).get('node') or {}
                             for p in view['peers']}
                    return all('storage.dispatch.v1' in peers.get(other.endpoint, {}).get('capabilities', [])
                               and 'storage.resource-lease.v1' in peers[other.endpoint].get('capabilities', [])
                               for other in others)
                return json.loads(node.await_get('/api/nodes', 200, matches))

            for left, right in ((a, b), (a, c), (c, b), (c, a)):
                left.ssh_config(right)
            view = ready(a, (b, c))
            ready(c, (a, b))
            locations = {p['id']: p for p in view['storage_devices']}
            source = b.home / 'dispatch-source.bin'
            content = bytes(range(256)) * 32
            source.write_bytes(content)
            destination = c.home / 'dispatch-target'
            destination.mkdir()
            def bound(node, path):
                p = locations['peer/' + node.endpoint]
                return {'source': p['id'], 'connection': p['connection'], 'path': str(path)}
            params = dict(source=bound(b, source), destination=bound(c, destination),
                          directory=False, request_id='9' * 32, issued_at=int(time.time()))
            # A different child of the destination is already reserved.
            # Destination path mapping must not lock the whole parent and
            # force an otherwise independent copy back through the caller.
            def ref(node):
                p=node.profile()
                return {'device':p['endpoint'],'member':p['member'],
                        'incarnation':p['incarnation'],'account':p['ssh_user']}
            reserve={'executor':ref(a),'owner':ref(c)}
            selected=bound(c,destination)
            sibling=a.op('node-manage',endpoint=c.endpoint,connection=selected['connection'],
                         operation='resource-reserve',params={**reserve,'request_id':'a'*32,
                             'scopes':[{'path':str(destination/'independent.bin'),'write':True}]})['grant']
            try:
                reply = a.op('storage-copy', **params)
                self.assertEqual(reply['owner_device'], c.endpoint, reply)
            finally:
                a.op('node-manage',endpoint=c.endpoint,connection=selected['connection'],
                     operation='resource-release',params={**reserve,'grant':sibling['id'],'cancel':True})
            self.assertEqual(reply['owner_device'], c.endpoint, reply)
            self.assertEqual(reply['job'], params['request_id'])
            self.assertEqual(a.op('storage-copy', **params)['job'], reply['job'])
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                rows = a.op('storage-status')['jobs']
                row = next((j for j in rows if j['id'] == reply['job']), {})
                if row.get('phase') in ('complete', 'error', 'cancelled'):
                    break
                time.sleep(.25)
            self.assertEqual(row.get('phase'), 'complete', row)
            self.assertEqual((destination / source.name).read_bytes(), content)
            self.assertTrue((c.state / 'storage-transfers' / reply['job'] / 'job.json').is_file())
            self.assertFalse((a.state / 'storage-transfers' / reply['job']).exists())
            self.assertFalse((b.state / 'storage-transfers' / reply['job']).exists())
            self.assertEqual(a.op('storage-copy', **params)['owner_device'], c.endpoint)

            task = reply['task']
            self.assertEqual(task['owner_member'], c.profile()['member'])
            self.assertEqual(task['owner_incarnation'], c.profile()['incarnation'])
            self.assertEqual(a.mcp('get_task', {'task': task})['phase'], 'complete')
            self.assertIn('error', a.mcp('get_task', {'task': {
                **task, 'owner_incarnation': '0' * 32}}, error=True))
            binding = {k: task[k] for k in ('owner_device','owner_account','owner_member','owner_incarnation')}
            self.assertEqual(a.mcp('get_transfer_results', {**binding, 'job': reply['job']})['task'], task)
            self.assertIn('error', a.mcp('get_transfer_results', {
                **binding, 'job': reply['job'], 'owner_incarnation': '0' * 32}, error=True))
            # Model a durable outbound intent whose first RPC never reached
            # the executor. Explicit retry must use that same executor.
            receipt_path = a.state / 'storage-dispatch-out' / (reply['job'] + '.json')
            intent = json.loads(receipt_path.read_text())
            retry_target = c.home / 'retry-target'
            retry_target.mkdir()
            retry = {**params, 'destination': bound(c, retry_target),
                     'request_id': '3' * 32, 'issued_at': int(time.time())}
            intent['request']['request_id'] = retry['request_id']
            intent['request']['issued_at'] = retry['issued_at']
            intent['request']['destination'].update(native=str(retry_target.resolve()),
                wire=str(retry_target.resolve()), name=retry_target.name)
            intent['request']['selection']['destination']['path'] = str(retry_target)
            intent['phase'] = 'unknown'
            intent['result'] = {}
            retry_path = receipt_path.with_name(retry['request_id'] + '.json')
            temp = retry_path.with_suffix('.tmp')
            temp.write_text(json.dumps(intent))
            temp.replace(retry_path)
            recovered = a.op('storage-copy', **retry)
            self.assertEqual(recovered['owner_device'], c.endpoint, recovered)
            self.assertEqual(recovered['job'], retry['request_id'])
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                result = a.mcp('get_task', {'task': recovered['task']})
                if result['phase'] in ('complete', 'error', 'cancelled'):
                    break
                time.sleep(.25)
            self.assertEqual(result['phase'], 'complete', result)
            self.assertEqual((retry_target / source.name).read_bytes(), content)
            self.assertEqual(a.op('storage-copy', **retry)['job'], recovered['job'])

            # The user may explicitly choose a third member to execute a
            # copy. Neither endpoint is local to that member.
            local_source = a.home / 'third-party-source.bin'
            local_source.write_bytes(content)
            third_target = b.home / 'third-party-target'
            third_target.mkdir()
            local_target = {'source': 'local', 'path': str(third_target)}
            self.assertEqual(b.mcp('browse_files', {'location': local_target})['entries'], [])
            explicit = a.mcp('copy_files', {
                'source': {'source': 'local', 'path': str(local_source)},
                'destination': bound(b, third_target), 'directory': False,
                'executor_device': c.endpoint,
                'executor_connection': locations['peer/' + c.endpoint]['connection'],
                'request_id': '8' * 32, 'issued_at': int(time.time())})
            self.assertEqual(explicit['owner_device'], c.endpoint, explicit)
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                result = a.mcp('get_task', {'task': explicit['task']})
                if result['phase'] in ('complete', 'error', 'cancelled'):
                    break
                time.sleep(.25)
            self.assertEqual(result['phase'], 'complete', result)
            self.assertEqual((third_target / local_source.name).read_bytes(), content)
            deadline = time.monotonic() + 20
            changes = []
            while time.monotonic() < deadline:
                changes = b.op('storage-status').get('directory_changes', [])
                if any(e['destination']['path'] == str(third_target) for e in changes):
                    break
                time.sleep(.25)
            self.assertTrue(any(e['destination']['path'] == str(third_target) for e in changes), changes)
            self.assertIn(local_source.name, [e['name'] for e in
                          b.mcp('browse_files', {'location': local_target})['entries']])

            # A real resource-side read reservation must also exclude local
            # mkdir inside that directory, not just another copy.
            def member_ref(node):
                profile = node.profile()
                return {'device':profile['endpoint'],'member':profile['member'],
                        'incarnation':profile['incarnation'],'account':profile['ssh_user']}
            grant_params = {'owner':member_ref(b), 'executor':member_ref(a)}
            reservation = a.op('node-manage', endpoint=b.endpoint,
                connection=locations['peer/' + b.endpoint]['connection'],
                operation='resource-reserve', params={**grant_params,
                    'request_id':'4'*32, 'scopes':[{'path':str(third_target),'write':False}]})['grant']
            try:
                self.assertIn('error', b.mcp('create_directory', {
                    'location':local_target,'name':'blocked'},error=True))
                self.assertFalse((third_target/'blocked').exists())
                b.mcp('create_directory', {'location':{'source':'local','path':str(b.home)},
                                           'name':'nonoverlapping'})
                self.assertTrue((b.home/'nonoverlapping').is_dir())
            finally:
                a.op('node-manage',endpoint=b.endpoint,
                    connection=locations['peer/' + b.endpoint]['connection'],
                    operation='resource-release',params={**grant_params,'grant':reservation['id'],'cancel':True})
            b.mcp('create_directory', {'location':local_target,'name':'after-release'})
            self.assertTrue((third_target/'after-release').is_dir())

            # Model bounded history eviction without doing twelve unnecessary
            # transfers. The original accepted receipt is already durable.
            shutil.rmtree(c.state / 'storage-transfers' / reply['job'])
            retained = a.mcp('get_task', {'task': task})
            self.assertEqual(retained['phase'], 'complete', retained)
            self.assertTrue(retained['record']['history_pruned'])
            self.assertEqual(a.op('storage-copy', **params)['job'], reply['job'])

    @unittest.skipUnless(os.environ.get('WEVIA_TEST_PAIRED_RCLONE'), 'requires the packaged Rclone')
    def test_remote_cloud_discovery_reads_dispatch_and_owner_ledger(self):
        rclone = Path(os.environ['WEVIA_TEST_PAIRED_RCLONE']).resolve(strict=True)
        with tempfile.TemporaryDirectory() as routes:
            a, b, c = (MeshNode(self, routes, ch, autostart=False, storage_umask=0o022) for ch in 'abc')
            cloud_b, cloud_c = b.home / 'cloud-root', c.home / 'cloud-root'
            payload = '跨节点云盘 payload\n' * 256
            for node, root in ((b, cloud_b), (c, cloud_c)):
                root.mkdir()
                (root / 'sample.txt').write_text(payload if node is b else 'another account', encoding='utf-8')
                (node.home / 'rclone.conf').write_text(f'[drive]\ntype = alias\nremote = {root}\n', encoding='utf-8')
            (a.home / 'rclone.conf').touch()
            for node in (a, b, c):
                (node.home / 'rclone').symlink_to(rclone)
                node.restart()
            a.op('mesh-create')
            a.op('mesh-accept', code=b.op('mesh-join-request')['code'])
            a.op('mesh-accept', code=c.op('mesh-join-request')['code'])
            for left, right in ((a, b), (a, c), (b, a)):
                left.ssh_config(right)

            def ready(node, others):
                def matches(raw):
                    peers = {p['endpoint']: (p.get('result') or {}).get('node') or {}
                             for p in json.loads(raw)['peers']}
                    return all('storage.remote-cloud.v1' in peers.get(other.endpoint, {}).get('capabilities', [])
                               and 'storage.resource-lease.v1' in peers[other.endpoint].get('capabilities', [])
                               for other in others)
                node.await_get('/api/nodes', 200, matches)
            ready(a, (b, c))
            ready(b, (a,))
            def discover():
                rows = a.mcp('list_storage_sources', {'refresh': True})['sources']
                return {r['owner_device']: r for r in rows if r['id'].startswith('cloud/')}
            sources = discover()
            self.assertEqual(set(sources), {b.endpoint, c.endpoint}, sources)
            first, second = sources[b.endpoint], sources[c.endpoint]
            self.assertEqual(first['remote_name'], 'drive')
            self.assertEqual(second['remote_name'], 'drive')
            self.assertNotEqual(first['id'], second['id'])
            self.assertNotIn(str(cloud_b), json.dumps(first))
            def location(row, path=''):
                return {'source': row['id'], 'connection': row['connection'], 'path': path}
            loc = location(first, 'sample.txt')
            root = a.mcp('browse_files', {'location': location(first)})
            self.assertEqual(root['connection'], first['connection'])
            self.assertIn('sample.txt', [e['name'] for e in root['entries']])
            other = a.mcp('read_file', {'location': location(second, 'sample.txt')})
            self.assertEqual(other['text'], 'another account')

            def summary(node):
                data = node.mcp('call_capability', {'id': 'storage.cloud.summary', 'arguments': {'device': 'local'}})
                return data['remotes']
            def owner_row():
                return next(row for row in summary(b) if row['name'] == 'drive')
            def usage(direction):
                return owner_row()['usage'][direction]['bytes']
            before = usage('download')
            text = a.mcp('read_file', {'location': loc, 'limit': 17})
            self.assertEqual(text['text'], payload[:17])
            self.assertEqual(text['location'], loc)
            self.assertEqual(text['next_offset'], 17)
            captured = usage('download')
            self.assertEqual(captured - before, len(payload.encode('utf-8')))
            tail = a.mcp('read_file', {'location': loc, 'revision': text['revision'],
                                       'offset': text['next_offset'], 'limit': 12000})
            self.assertEqual(text['text'] + tail['text'], payload)
            self.assertEqual(usage('download'), captured)
            self.assertEqual(summary(a), [])
            merged = a.op('storage-cloud-summary', refresh=True)
            self.assertEqual({row['name'] for row in merged['remotes']}, {first['id'], second['id']})
            capacity = a.mcp('call_capability', {'id': 'storage.cloud.capacity', 'arguments': {
                'device': b.endpoint, 'remote': first['id'], 'connection': first['connection'], 'refresh': True}})
            self.assertEqual(capacity['device'], b.endpoint)
            self.assertIn('quota', capacity)
            policy = owner_row()['policy']
            policy.update(upload_day_limit=64 * 1024 * 1024, download_day_limit=64 * 1024 * 1024)
            def set_policy(p):
                return a.mcp('call_capability', {'id': 'storage.cloud.set_policy', 'arguments': {
                    'device': b.endpoint, 'remote': first['id'], 'connection': first['connection'], 'policy': p}})
            self.assertTrue(set_policy(policy)['accepted'])
            self.assertEqual(owner_row()['policy'], policy)
            self.assertIsNone(summary(c)[0]['policy']['upload_day_limit'])
            destination = a.home / 'cloud-received'
            destination.mkdir()

            def copy(src, dst, request_id):
                params = {'source': src, 'destination': dst, 'directory': False,
                          'request_id': request_id, 'issued_at': int(time.time())}
                result = a.mcp('copy_files', params)
                self.assertEqual(result['owner_device'], b.endpoint, result)
                self.assertEqual(result['job'], request_id)
                self.assertEqual(a.mcp('copy_files', params)['job'], request_id)
                deadline = time.monotonic() + 90
                row = {}
                while time.monotonic() < deadline:
                    row = next((j for j in a.op('storage-status')['jobs'] if j['id'] == request_id), {})
                    if row.get('phase') in ('complete', 'error', 'cancelled'):
                        break
                    time.sleep(.25)
                self.assertEqual(row.get('phase'), 'complete', row)
                self.assertTrue((b.state / 'storage-transfers' / request_id / 'job.json').is_file())
                self.assertFalse((a.state / 'storage-transfers' / request_id).exists())
                return row

            copy(loc, {'source': 'local', 'path': str(destination)}, '7' * 32)
            self.assertEqual((destination / 'sample.txt').read_text(encoding='utf-8'), payload)
            self.assertEqual(usage('download') - captured, len(payload.encode('utf-8')))
            local_upload = a.home / 'upload.txt'
            local_upload.write_bytes(b'owner-account-upload' * 1024)
            uploaded_before = usage('upload')
            copy({'source': 'local', 'path': str(local_upload)}, location(first), '8' * 32)
            self.assertEqual((cloud_b / local_upload.name).read_bytes(), local_upload.read_bytes())
            self.assertFalse((cloud_c / local_upload.name).exists())
            self.assertEqual(usage('upload') - uploaded_before, local_upload.stat().st_size)
            self.assertEqual(summary(a), [])
            self.assertEqual(summary(c)[0]['usage']['upload']['bytes'], 0)

            # A cross-owner copy cannot borrow the other owner's credentials.
            self.assertIn('不同节点', a.mcp('copy_files', {
                'source': loc, 'destination': location(second), 'directory': False}, error=True)['error'])
            # Use an already discovered source after replacing the same-named
            # owner's config: both read and policy paths must reject it.
            replacement = b.home / 'replacement-cloud'
            replacement.mkdir()
            (replacement / 'sample.txt').write_text('replacement', encoding='utf-8')
            config = b.home / 'rclone.conf'
            staged = b.home / 'new-rclone.conf'
            staged.write_text(f'[drive]\ntype = alias\nremote = {replacement}\n', encoding='utf-8')
            staged.replace(config)
            self.assertIn('配置已变化', a.mcp('browse_files', {'location': location(first)}, error=True)['error'])
            self.assertIn('配置已变化', a.mcp('call_capability', {
                'id': 'storage.cloud.set_policy', 'arguments': {
                    'device': b.endpoint, 'remote': first['id'],
                    'connection': first['connection'], 'policy': policy}}, error=True)['error'])
            new = discover()[b.endpoint]
            self.assertNotEqual(new['id'], first['id'])
            self.assertEqual(a.mcp('read_file', {'location': location(new, 'sample.txt')})['text'], 'replacement')

    @unittest.skipUnless(os.environ.get('WEVIA_TEST_PAIRED_RCLONE'), 'requires the packaged Rclone')
    def test_member_update_uses_one_download_and_offline_install_with_rollback(self):
        import zipfile
        rclone = Path(os.environ['WEVIA_TEST_PAIRED_RCLONE']).resolve(strict=True)
        repository = Path(__file__).resolve().parents[1]
        manifest = json.loads((repository / 'wevia-release.json').read_text())
        with tempfile.TemporaryDirectory() as routes:
            a, b, c = (MeshNode(self, routes, ch, autostart=False) for ch in 'abc')
            fixture = a.home / 'release-fixture'
            fixture.mkdir()
            downloads = fixture / 'downloads.log'
            permit = fixture / 'permit'
            # Only the provider has a working release client. The receiver
            # scripts record accidental attempts to contact GitHub.
            (a.home / 'gh').write_text(f'#!{sys.executable}\n' + r'''
import json, sys, shutil, time
from pathlib import Path
root=Path(__file__).parent/'release-fixture'
args=sys.argv[1:]
if args[0]=='api' and args[1].startswith('repos/yaelysia/Weviar/releases/'):
    print((root/'release.json').read_text())
elif args[:2]==['release','download']:
    with (root/'downloads.log').open('a') as log:
        log.write(args[2]+'\n')
    deadline=time.monotonic()+60
    while not (root/'permit').exists():
        if time.monotonic()>deadline: sys.exit(3)
        time.sleep(.05)
    shutil.copyfile(root/'asset.zip', args[-1])
else:
    sys.exit(2)
''')
            (a.home / 'gh').chmod(0o700)
            for node in (b, c):
                (node.home / 'gh').write_text(f'#!{sys.executable}\n' + r'''
import sys
from pathlib import Path
args=sys.argv[1:]
if (args and args[0]=='api' and 'repos/yaelysia/Weviar/releases/' in ' '.join(args)) or args[:2]==['release','download']:
    with (Path(__file__).parent/'unexpected-release.log').open('a') as log:
        log.write(' '.join(args)+'\n')
sys.exit(2)
''')
                (node.home / 'gh').chmod(0o700)
                # Fail closed if an updater attempts unauthenticated HTTPS
                # after its GH command fails. Loopback health stays direct.
                node.env.update(HTTPS_PROXY='http://127.0.0.1:1',
                                HTTP_PROXY='http://127.0.0.1:1',
                                https_proxy='http://127.0.0.1:1',
                                http_proxy='http://127.0.0.1:1',
                                NO_PROXY='localhost,127.0.0.1',
                                no_proxy='localhost,127.0.0.1')
            startup_failure = fixture / 'sftp-startup-failure'
            for node in (a,b,c):
                (node.app/'wevia-release.json').write_text(json.dumps({**manifest,'version':'1.2.3'}))
                program = node.home / 'rclone'
                if node is a:
                    program.write_text(f'#!{sys.executable}\n' + '\n'.join([
                        'import os, sys',
                        'args = sys.argv[1:]',
                        'if args and args[0] == "copyto" and any(arg.startswith("wevia_stage:") for arg in args):',
                        '    try:',
                        f'        with open({str(startup_failure)!r}, "x") as marker: marker.write("once")',
                        '    except FileExistsError: pass',
                        '    else:',
                        '        print("CRITICAL: Failed to create file system for destination: error receiving version packet from server: unexpected EOF", file=sys.stderr)',
                        '        sys.exit(1)',
                        f'os.execv({str(rclone)!r}, [{str(rclone)!r}, *args])',
                    ]) + '\n')
                    program.chmod(0o700)
                else:
                    program.symlink_to(rclone)
                (node.home/'rclone.conf').touch()
                node.restart()

            def stop_current(node):
                # A successful trial or rollback starts a new PID, which is
                # not the original fixture child. Stop the selected state.
                pidfile=node.state/'node.pid'
                if pidfile.is_file():
                    pid=pidfile.read_text().strip()
                    (node.state/f'node-stop-{pid}').touch()
                    deadline=time.monotonic()+15
                    while pidfile.is_file() and time.monotonic()<deadline:
                        time.sleep(.05)
            self.addCleanup(stop_current,b)
            self.addCleanup(stop_current,c)
            a.op('mesh-create')
            a.op('mesh-accept',code=b.op('mesh-join-request')['code'])
            a.op('mesh-accept',code=c.op('mesh-join-request')['code'])
            for left,right in ((a,b),(a,c),(b,a)):
                left.ssh_config(right)
            def bound(node,other,cap):
                def ready(raw):
                    panel=json.loads(raw)
                    row=next((p for p in panel['peers'] if p['endpoint']==other.endpoint),{})
                    return cap in ((row.get('result') or {}).get('node') or {}).get('capabilities',[])
                panel=json.loads(node.await_get('/api/nodes',200,ready))
                return next(p['connection'] for p in panel['storage_devices'] if p['id']=='peer/'+other.endpoint)
            conn_b=bound(a,b,'node.update-staged.v1')
            conn_c=bound(a,c,'node.update-staged.v1')
            conn_a=bound(b,a,'node.update-provider.v1')
            alpha='1.2.4-alpha.1'

            def release(version,broken=False):
                archive=fixture/'asset.zip'
                with zipfile.ZipFile(archive,'w',zipfile.ZIP_DEFLATED) as out:
                    if broken:
                        info=zipfile.ZipInfo('wevia')
                        info.create_system=3
                        info.external_attr=0o100755<<16
                        out.writestr(info,b'#!/bin/sh\nexit 1\n')
                    else:
                        out.write(a.exe,'wevia')
                    out.writestr('app/wevia-release.json',json.dumps({**manifest,'version':version}))
                    out.writestr('app/web/nodes.html','<title>fixture</title>')
                    for component in ('workbench','workbench-terminal'):
                        out.writestr('app/terminal-bin/linux-x86_64/'+component,b'fixture component')
                asset={'name':manifest['archives']['linux-x86_64'].format(version=version),
                       'size':archive.stat().st_size,
                       'digest':'sha256:'+hashlib.sha256(archive.read_bytes()).hexdigest()}
                (fixture/'release.json').write_text(json.dumps({'tag_name':'v'+version,'draft':False,
                                                                  'prerelease':'-alpha.' in version,'assets':[asset]}))
                return {'repository':manifest['repository'],'version':version,'target':'linux-x86_64',**asset}
            package=release(alpha)
            catalog=b.op('node-manage',endpoint=a.endpoint,connection=conn_a,
                         operation='update-provider-catalog',params={'version':alpha})
            self.assertEqual(catalog,{'latest':alpha,'targets':['linux-x86_64']})
            before={}
            for node in (b,c):
                code,raw=node.request('GET','/api/node-health')
                self.assertEqual(code,200)
                before[node.endpoint]=json.loads(raw)

            # The receiving node, not the provider, owns the installation
            # input. Exercise a full-length corrupt scratch file first.
            def member(node):
                p=node.profile()
                return {'device':p['endpoint'],'member':p['member'],'incarnation':p['incarnation'],'account':p['ssh_user']}
            bad={'id':'4'*32,'provider':member(a),'recipient':member(b),'package':package}
            prepared=a.op('node-manage',endpoint=b.endpoint,connection=conn_b,
                          operation='update-stage-prepare',params={'request':bad})
            self.assertEqual(prepared['phase'],'prepared')
            scratch=b.state/'updates/incoming'/bad['id']/'upload.zip'
            with scratch.open('wb') as out:
                out.truncate(package['size'])
            code,error=a.action({'action':'node-manage','endpoint':b.endpoint,'connection':conn_b,
                                 'operation':'update-stage-install','params':{'request':bad}},a.csrf,timeout=45)
            self.assertNotEqual(code,200,error)
            self.assertIn('SHA-256',error['error'])
            self.assertFalse((scratch.parent/'sealed.zip').exists())
            self.assertEqual(json.loads((b.state/'updates/current.json').read_text())['version'],'1.2.3')

            try:
                # First target is also the access node. It delegates the
                # download to another member and has no usable GitHub client.
                first=b.mcp('call_capability',{'id':'device.update.install','arguments':{
                    'device':'local','version':alpha,'provider_device':a.endpoint,
                    'provider_connection':conn_a,'request_id':'5'*32}})
                second=a.op('update-distribute',endpoint=c.endpoint,connection=conn_c,
                            provider='local',version=alpha,request_id='6'*32)
                self.assertEqual(first['provider']['device'],a.endpoint)
                self.assertEqual(second['provider']['device'],a.endpoint)
                self.assertEqual(first['request_id'],'5'*32)
                self.assertEqual(second['request_id'],'6'*32)
                again=a.op('update-distribute',endpoint=c.endpoint,connection=conn_c,
                           provider='local',version=alpha,request_id='6'*32)
                self.assertEqual(again['request_id'],second['request_id'])
                # Both jobs were accepted, but no browser needs to remain
                # connected. The provider must not restart during delivery.
                code,error=a.action({'action':'node-restart'},a.csrf)
                self.assertNotEqual(code,200,error)
            finally:
                permit.touch()
            def wait_job(id,timeout=200):
                deadline=time.monotonic()+timeout
                row={}
                while time.monotonic()<deadline:
                    row=a.op('update-distribution-status',request_id=id)
                    if row.get('phase') in ('complete','error','unknown'):
                        return row
                    time.sleep(.25)
                self.fail(f'update distribution timed out: {row}\n{a.diagnostics()}')
            for node,id in ((b,'5'*32),(c,'6'*32)):
                result=wait_job(id)
                self.assertEqual(result['phase'],'complete',result)
                code,raw=node.request('GET','/api/node-health')
                self.assertEqual(code,200)
                health=json.loads(raw)
                self.assertEqual(health['version'],alpha)
                for key in ('state_id','endpoint'):
                    self.assertEqual(health[key],before[node.endpoint][key])
                self.assertTrue(health['mesh_ingress'])
                self.assertFalse((node.home/'unexpected-release.log').exists())
                self.assertEqual(json.loads((node.state/'updates/current.json').read_text())['version'],alpha)
                receipt=json.loads((node.state/'updates/incoming'/id/'receipt.json').read_text())
                self.assertEqual(receipt['phase'],'complete')
            self.assertTrue(startup_failure.is_file(), 'the first upload must exercise an SFTP startup disconnect')
            self.assertEqual(downloads.read_text().splitlines(),['v'+alpha])
            # Model the provider's persisted crash window after the receiver
            # finished but before its terminal confirmation was saved.
            provider_record = a.state / 'updates/distributions' / ('5' * 32 + '.json')
            interrupted = json.loads(provider_record.read_text())
            interrupted['phase'] = 'unknown'
            pending = provider_record.with_suffix('.tmp')
            pending.write_text(json.dumps(interrupted))
            pending.replace(provider_record)
            recovered = a.op('update-distribution-status', request_id='5' * 32)
            self.assertEqual(recovered['phase'], 'complete', recovered)
            self.assertEqual(downloads.read_text().splitlines(), ['v'+alpha])
            # A verified but nonstarting newer release must go through the
            # very same rollback path. Neither receiver may download it.
            release('1.2.5',broken=True)
            conn_b=bound(a,b,'node.update-staged.v1')
            a.op('update-distribute',endpoint=b.endpoint,connection=conn_b,
                 provider='local',version='1.2.5',request_id='7'*32)
            result=wait_job('7'*32)
            self.assertEqual(result['phase'],'error',result)
            self.assertIn('已恢复旧版',result['message'])
            code,raw=b.request('GET','/api/node-health')
            self.assertEqual(code,200)
            health=json.loads(raw)
            self.assertEqual(health['version'],alpha)
            self.assertEqual(health['state_id'],before[b.endpoint]['state_id'])
            self.assertEqual(health['endpoint'],before[b.endpoint]['endpoint'])
            self.assertFalse((b.home/'unexpected-release.log').exists())
            self.assertEqual(downloads.read_text().splitlines(),['v'+alpha,'v1.2.5'])

    @unittest.skipUnless(os.environ.get('WEVIA_TEST_PAIRED_RCLONE'), 'requires the packaged Rclone')
    def test_managed_archive_and_forwarded_sftp_keep_owner_leases(self):
        import base64
        rclone = Path(os.environ['WEVIA_TEST_PAIRED_RCLONE']).resolve(strict=True)
        with tempfile.TemporaryDirectory() as routes:
            a,b=(MeshNode(self,routes,ch,autostart=False,storage_umask=0o022) for ch in 'ab')
            materializing=b.home/'archive-materializing'
            permit=b.home/'archive-permit'
            (a.home/'rclone').symlink_to(rclone)
            wrapper=b.home/'rclone'
            wrapper.write_text(f'#!{sys.executable}\n' + '\n'.join([
                'import os,sys,time',
                'from pathlib import Path',
                'args=sys.argv[1:]',
                'if args and args[0] in ("copy","copyto") and any(s.startswith(":archive:") for s in args):',
                f'    Path({str(materializing)!r}).touch()',
                '    deadline=time.monotonic()+60',
                f'    while not Path({str(permit)!r}).exists():',
                '        if time.monotonic()>deadline: sys.exit(4)',
                '        time.sleep(.05)',
                f'os.execv({str(rclone)!r},[{str(rclone)!r},*args])',
                ''
            ]))
            wrapper.chmod(0o700)
            for node in (a,b):
                (node.home/'rclone.conf').touch()
                node.restart()
            a.op('mesh-create')
            a.op('mesh-accept',code=b.op('mesh-join-request')['code'])
            a.ssh_config(b)
            def ready(raw):
                peer=next((p for p in json.loads(raw)['peers'] if p['endpoint']==b.endpoint),{})
                return 'storage.resource-stream.v2' in ((peer.get('result') or {}).get('node') or {}).get('capabilities',[])
            view=json.loads(a.await_get('/api/nodes',200,ready))
            device=next(p for p in view['storage_devices'] if p['id']=='peer/'+b.endpoint)
            connection=device['connection']
            def bound(path):
                return {'source':device['id'],'connection':connection,'path':str(path)}
            def member(node):
                p=node.profile()
                return {'device':p['endpoint'],'member':p['member'],'incarnation':p['incarnation'],'account':p['ssh_user']}
            binding={'owner':member(b),'executor':member(a)}
            def manage(operation,params):
                return a.op('node-manage',endpoint=b.endpoint,connection=connection,operation=operation,params=params)
            def release(id):
                deadline=time.monotonic()+15
                while time.monotonic()<deadline:
                    if manage('resource-release',{**binding,'grant':id,'cancel':True})['released']:
                        return
                    time.sleep(.1)
                self.fail('managed resource session did not release')

            with self.subTest(route='forwarded-sftp'):
                # Use the production external SSH adapter through a real
                # direct-tcpip channel, with the target's native SFTP process.
                # This is the same data route selected for Windows owners.
                source=b.home/'stream-source.bin'
                payload=bytes(range(256))*8193
                source.write_bytes(payload)
                grant=manage('resource-reserve',{**binding,'request_id':'4'*32,
                    'scopes':[{'path':str(source),'write':False}]})['grant']
                try:
                    confirmed=manage('resource-confirm',{**binding,'grant':grant['id']})
                    self.assertTrue(confirmed['stream_port'])
                    # A valid grant number alone cannot activate a session.
                    sessions=b.state/'storage-reservations'/grant['id']/'sessions'
                    before=set(sessions.glob('*'))
                    with socket.create_connection(('127.0.0.1',confirmed['stream_port']),timeout=5) as forged:
                        forged.settimeout(5)
                        forged.sendall((grant['id']+'S'+'a'*32).encode('ascii'))
                        with forged.makefile('rb') as stream:
                            self.assertEqual(len(stream.read(120)),120)
                            forged.sendall(b'A'*88)
                            self.assertEqual(stream.read(1),b'')
                    self.assertEqual(set(sessions.glob('*')),before)
                    config=max((a.state/'mesh').glob(f"peer-{b.endpoint}-{b.profile()['incarnation']}-*.conf"),
                               key=lambda p:p.stat().st_mtime_ns)
                    ssh=[str(a.home/'ssh'),'-F',str(config),'-T','-o','StrictHostKeyChecking=yes','peer']
                    data=base64.urlsafe_b64encode(json.dumps({'ssh':ssh,'ticket':confirmed['ticket'],
                        'stream_port':confirmed['stream_port'],'executor_state':str(a.state),
                        'owner_member':b.profile()['member']}).encode()).decode().rstrip('=')
                    external=' '.join('"'+str(arg).replace('"','""')+'"' for arg in (a.exe,'__storage-ssh',data))
                    env={**{k:v for k,v in os.environ.items() if not k.startswith('RCLONE_')},**a.env,
                         'RCLONE_CONFIG_STREAM_TYPE':'sftp','RCLONE_CONFIG_STREAM_SSH':external,
                         'RCLONE_CONFIG_STREAM_SHELL_TYPE':'none','RCLONE_CONFIG_STREAM_DISABLE_HASHCHECK':'true'}
                    def run(*args):
                        # Capture to regular files so an accidentally inherited
                        # grandchild pipe cannot hide the actual exit/error. Keep
                        # the timeout and fail with both endpoint diagnostics.
                        with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
                            process=subprocess.Popen([str(rclone),*args,'--config',os.devnull,
                                '--retries=1','--low-level-retries=1','--contimeout=8s','--timeout=15s'],
                                env=env,stdout=out,stderr=err,start_new_session=True)
                            try:
                                code=process.wait(timeout=40)
                            except subprocess.TimeoutExpired:
                                import signal
                                os.killpg(process.pid,signal.SIGKILL)
                                process.wait(timeout=5)
                                err.seek(0)
                                self.fail('forwarded SFTP timeout: '+err.read().decode(errors='replace')+
                                    '\n'+b.diagnostics()+'\n'+b.ssh_log.read_text()[-3000:])
                            out.seek(0);err.seek(0)
                            return subprocess.CompletedProcess(args,code,out.read(),err.read())
                    target=a.home/'stream-received.bin'
                    result=run('copyto','stream:'+str(source),str(target))
                    self.assertEqual(result.returncode,0,result.stderr.decode(errors='replace'))
                    self.assertEqual(target.read_bytes(),payload)
                    # A read grant cannot be turned into a write session.
                    denied=b.home/'unexpected-stream-write.bin'
                    self.assertNotEqual(run('copyto',str(target),'stream:'+str(denied)).returncode,0)
                    self.assertFalse(denied.exists())
                finally:
                    release(grant['id'])
                self.assertNotEqual(run('cat','stream:'+str(source)).returncode,0)

            # Explicit source-side execution keeps the archive-eligible
            # directory route rather than choosing the destination pull.
            many=a.home/'many-small-files'
            many.mkdir()
            for i in range(140):
                (many/f'{i:03}.txt').write_bytes(f'payload-{i}'.encode())
            dest=b.home/'archive-target'
            dest.mkdir()
            reply=a.op('storage-copy',source={'source':'local','path':str(many)},
                       destination=bound(dest),directory=True,executor_device='local')
            job=reply['job']
            folder=a.state/'storage-transfers'/job
            deadline=time.monotonic()+60
            try:
                while not (materializing.exists() and (folder/'archive.sent').is_file()) and time.monotonic()<deadline:
                    row=next(j for j in a.op('storage-status')['jobs'] if j['id']==job)
                    if row['phase']!='running':
                        writers = [json.loads(p.read_text())['kind'] for p in sorted(folder.glob('writer-*.json'))]
                        self.fail(f'archive optimizer was not used: {row}\nWriters: {writers}\n'
                                  + a.diagnostics() + '\n' + b.diagnostics())
                    time.sleep(.1)
                self.assertTrue(materializing.exists(), 'actual archive materializer never started')
                self.assertTrue((folder/'archive.sent').is_file())
                links=list((b.state/'storage-reservations').glob('*/sessions/*/helper-receipt.json'))
                self.assertTrue(links,'archive receiver was not registered in the owner grant')
                actual=dest/many.name
                self.assertTrue(actual.is_dir())
                self.assertIn('error',b.mcp('create_directory',{
                    'location':{'source':'local','path':str(actual)},'name':'conflict'},error=True))
                self.assertFalse((actual/'conflict').exists())
            finally:
                permit.touch()
            deadline=time.monotonic()+90
            while time.monotonic()<deadline:
                row=next(j for j in a.op('storage-status')['jobs'] if j['id']==job)
                if row['phase']!='running':break
                time.sleep(.1)
            self.assertEqual(row['phase'],'complete',row)
            self.assertEqual({p.name:p.read_bytes() for p in actual.iterdir()},
                             {p.name:p.read_bytes() for p in many.iterdir()})
            self.assertFalse(list(dest.glob('.wevia-path-*')))
            deadline=time.monotonic()+15
            while time.monotonic()<deadline:
                if not list((b.state/'storage-reservations').glob('*/grant.json')):break
                time.sleep(.1)
            self.assertFalse(list((b.state/'storage-reservations').glob('*/grant.json')))

    @unittest.skipUnless(os.environ.get('WEVIA_TEST_PAIRED_RCLONE'), 'requires the packaged Rclone')
    def test_member_storage_pool_copy_and_retirement(self):
        rclone = Path(os.environ['WEVIA_TEST_PAIRED_RCLONE']).resolve(strict=True)
        with tempfile.TemporaryDirectory() as routes:
            a, b = (MeshNode(self, routes, ch, autostart=False) for ch in 'ab')
            stat_log = a.home / 'rclone-cli-stat.log'
            body_log = a.home / 'rclone-bounded-body.log'
            mkdir_log = a.home / 'rclone-cli-mkdir.log'
            for node in (a, b):
                program = node.home / 'rclone'
                if node is a:
                    program.write_text(
                        f'#!{sys.executable}\nimport os, sys\nfrom pathlib import Path\n'
                        'args = sys.argv[1:]\n'
                        'if args and args[0] == "lsjson" and "--stat" in args and any(a.startswith("wevia_") for a in args):\n'
                        f'    with Path({str(stat_log)!r}).open("a") as log: log.write("stat\\n")\n'
                        'if args and args[0] == "cat" and "--count=1048577" in args and any(a.startswith("wevia_") for a in args):\n'
                        f'    with Path({str(body_log)!r}).open("a") as log: log.write("body\\n")\n'
                        'if args and args[0] == "mkdir":\n'
                        f'    with Path({str(mkdir_log)!r}).open("a") as log: log.write("mkdir\\n")\n'
                        f'os.execv({str(rclone)!r}, [{str(rclone)!r}, *args])\n')
                    program.chmod(0o700)
                else:
                    program.symlink_to(rclone)
                (node.home / 'rclone.conf').touch()
                node.restart()
            a.op('mesh-create')
            a.op('mesh-accept', code=b.op('mesh-join-request')['code'])

            def probed(data):
                return any(p['endpoint'] == b.endpoint and
                           ((p.get('result') or {}).get('node') or {}).get('platform') == 'linux'
                           for p in json.loads(data)['peers'])

            panel = json.loads(a.await_get('/api/nodes', 200, probed))
            peer = next(p for p in panel['storage_devices'] if p['id'] == 'peer/' + b.endpoint)
            project_target = next(d for d in a.op('project-list')['devices'] if d['device_id'] == b.endpoint)
            self.assertTrue(project_target['available'], project_target)
            bound = {'source': peer['id'], 'connection': peer['connection']}
            folder = b.home / 'member-storage'
            folder.mkdir()
            payload = bytes(range(256)) * 13
            (folder / 'member.bin').write_bytes(payload)
            dest = a.home / 'received'
            dest.mkdir()
            job = a.op('storage-copy', source={**bound,'path':str(folder / 'member.bin')},
                       destination={'source':'local','path':str(dest)}, directory=False)['job']
            deadline = time.monotonic() + 60
            while True:
                row = next(j for j in a.op('storage-status')['jobs'] if j['id'] == job)
                if row['phase'] != 'running' or time.monotonic() >= deadline:
                    break
                time.sleep(.1)
            self.assertEqual(row['phase'], 'complete', row)
            self.assertEqual((dest / 'member.bin').read_bytes(), payload)

            location = {**bound,'path':str(folder)}
            page = a.op('storage-browse', location=location, refresh=True)
            self.assertEqual([item['name'] for item in page['entries']], ['member.bin'])
            (folder / 'added-after-listing').touch()
            self.assertEqual(a.op('storage-browse', location=location)['entries'], page['entries'])
            before = stat_log.read_bytes() if stat_log.exists() else b''
            for _ in range(2):
                picked = a.op('storage-browse', location=location, project_directory=True)
                self.assertEqual(Path(picked['native_path']), folder)
                self.assertEqual(picked['entries'], page['entries'])
            self.assertEqual(stat_log.read_bytes() if stat_log.exists() else b'', before)
            check_project_storage_paths(self, a, bound, folder / 'picker-fixture')
            self.check_project_mcp(a, b, folder, bound)
            self.assertEqual(body_log.read_text().splitlines(), ['body'],
                             'managed member body must use the bounded cat route')
            self.assertFalse(list(a.state.glob('storage-read-*')))

            # A nonempty local destination root is created by the copy
            # itself; an entirely empty root still requires explicit mkdir.
            for empty in (False, True):
                source = b.home / ('empty-root' if empty else 'nonempty-root')
                source.mkdir()
                if not empty:
                    (source / 'file.txt').write_text('payload')
                before = mkdir_log.read_text().splitlines() if mkdir_log.exists() else []
                reply = a.op('storage-copy', source={**bound, 'path':str(source)},
                    destination={'source':'local', 'path':str(dest)}, directory=True)
                deadline = time.monotonic() + 60
                while True:
                    row = next(j for j in a.op('storage-status')['jobs'] if j['id'] == reply['job'])
                    if row['phase'] != 'running' or time.monotonic() >= deadline:
                        break
                    time.sleep(.1)
                self.assertEqual(row['phase'], 'complete', row)
                self.assertTrue((dest / source.name).is_dir())
                after = mkdir_log.read_text().splitlines() if mkdir_log.exists() else []
                self.assertEqual(len(after) - len(before), int(empty))
                if not empty:
                    self.assertEqual((dest / source.name / 'file.txt').read_text(), 'payload')
            a.op('mesh-retire', endpoint=b.endpoint, incarnation=b.profile()['incarnation'], member=b.profile()['member'])
            code, body = a.action({'action':'storage-browse','location':location}, a.csrf)
            self.assertNotEqual(code, 200, body)
            self.assertIn('授权', body['error'])
            self.assertNotIn('entries', body)

    def check_project_mcp(self, a, b, folder, remote_location):
        # Use the authenticated nodes and the real SFTP filesystem from this fixture.
        made = a.op('storage-mkdir', location={**remote_location, 'path': str(folder)}, name='project folder')
        child = folder / 'project folder'
        self.assertTrue(child.is_dir())
        self.assertEqual(made['location']['path'], str(child))
        (child / 'remote-file.txt').write_text('fixture')
        local = a.op('project-create', name='联调项目', device_id=a.endpoint, path=str(a.home))
        project = local['project_id']
        remote = a.op('project-directory-add', project_id=project, device_id=b.endpoint, path=made['path'])

        def context(node, primary):
            return node.mcp('call_capability', {'id': 'project.workspace.get', 'arguments': {
                'project_id': project, 'execution_device': node.endpoint, 'directory_id': primary}})

        ctx = context(a, local['directory_id'])
        self.assertEqual(ctx['working_directory'], str(a.home))
        entries = {d['device_id']: d for d in ctx['directories']}
        self.assertEqual(entries[a.endpoint]['access'], 'local')
        self.assertEqual(entries[b.endpoint]['access'], 'weviar_mcp')
        self.assertTrue(all(d['device_name'] for d in entries.values()))
        files = a.mcp('browse_files', {'location': entries[b.endpoint]['storage_location']})
        self.assertEqual([f['name'] for f in files['entries']], ['remote-file.txt'])
        selected = files['entries'][0]
        location = {**remote_location, 'path': selected['path']}
        location.update({key: selected[key] for key in ('object_id', 'path_error') if key in selected})
        body = a.mcp('read_file', {'location': location, 'limit': 3})
        self.assertEqual((body['text'], body['consistency']), ('fix', 'snapshot'))
        rest = a.mcp('read_file', {'location': location, 'revision': body['revision'],
                                  'offset': body['next_offset']})
        self.assertEqual(rest['text'], 'ture')
        self.assertEqual(rest['sampled_at'], body['sampled_at'])

        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            if any(p['id'] == project and len(p['directories']) == 2 for p in b.op('project-list')['projects']):
                break
            time.sleep(.2)
        other = context(b, remote['directory_id'])
        self.assertEqual(other['working_directory'], made['path'])
        self.assertEqual({d['device_id']: d['access'] for d in other['directories']},
                         {a.endpoint: 'weviar_mcp', b.endpoint: 'local'})
        b.op('project-directory-remove', project_id=project, directory_id=local['directory_id'])
        self.assertEqual([d['device_id'] for d in context(b, remote['directory_id'])['directories']], [b.endpoint])
        b.op('project-remove', project_id=project)
        self.assertTrue((child / 'remote-file.txt').is_file())

    def test_one_way_legacy_owner_connection_migrates_without_panel_action(self):
        self.check_one_way_migration(already_joined=False)

    def test_late_one_way_migration_preserves_manually_managed_key(self):
        self.check_one_way_migration(already_joined=True)

    def test_legacy_migration_waits_for_writable_authorization_without_replacing_pair(self):
        self.check_one_way_migration(already_joined=False, unavailable_authorization=True)

    def check_one_way_migration(self, already_joined, unavailable_authorization=False):
        import pwd
        with tempfile.TemporaryDirectory() as routes:
            a,b=(MeshNode(self,routes,letter,autostart=False) for letter in 'de')
            a.enable_legacy([b])
            b.enable_legacy([a])
            login=a.state/'ssh_ed25519'
            subprocess.run(['ssh-keygen','-q','-t','ed25519','-N','','-f',str(login)],check=True)
            legacy=' '.join(Path(str(login)+'.pub').read_text().split()[:2])+f' wevia-{a.endpoint}'
            if already_joined:
                legacy=' '.join(legacy.split()[:2])+' my original login'
            manual='restrict '+(b.home/'sshd_ed25519.pub').read_text().strip()
            authorized=b.home/'.ssh/authorized_keys'
            authorized.parent.mkdir(mode=0o700)
            authorized.write_text(legacy+'\n'+manual+'\n')
            backing = authorized.with_name('user-managed-keys')
            if unavailable_authorization:
                authorized.rename(backing)
                authorized.symlink_to(backing.name)
            user=pwd.getpwuid(os.getuid()).pw_name
            (a.state/'nodes.json').write_text(json.dumps([{'endpoint':b.endpoint,'ssh_user':user,'name':'old target'}]))
            b.restart()
            b.await_get('/api/node-info',200,lambda raw:json.loads(raw).get('endpoint')==b.endpoint)
            if already_joined:
                b.op('mesh-create')
            a.restart()
            if unavailable_authorization:
                blocked = b.wait_for_mesh(lambda mesh: 'SSH 授权路径不是普通文件' in (mesh.get('error') or ''))
                self.assertIsNone(blocked['domain'])
                self.assertEqual(blocked['members'], [])
                self.assertTrue(authorized.is_symlink())
                self.assertIn(legacy, authorized.read_text())
                code, raw = a.request('GET', '/api/nodes')
                self.assertEqual(code, 200)
                panel = json.loads(raw)
                self.assertIn(b.endpoint, panel['mesh']['migration_pending'])
                peer = next(d for d in panel['peers'] if d['endpoint'] == b.endpoint)
                self.assertEqual(a.op('node-manage', endpoint=b.endpoint,
                                      connection=peer['connection'], operation='status', params={})['version'],
                                 '1.2.3')
                authorized.unlink()
                backing.rename(authorized)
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
            if already_joined:
                self.assertIn(legacy,authorized.read_text())
                self.assertTrue((a.state/'mesh'/f'legacy-route-{b.endpoint}').is_file())
            else:
                self.assertNotIn(legacy,authorized.read_text())
            self.assertIn(manual,authorized.read_text())
            a.ssh_config(b)
            b.ssh_config(a)

    def test_offline_member_catches_up_without_introducer_and_revokes_live_ssh(self):
        with tempfile.TemporaryDirectory() as routes:
            a,b = (MeshNode(self, routes, letter) for letter in 'ab')
            # Mixed-version deployment: c uses the new resident transport;
            # a/b remain on the legacy adapter. Exercise the real Flight path.
            c = MeshNode(self, routes, 'c', resident=True, autostart=False)
            # The packaged receiver already has its own copy of the adapter.
            # Observe even a version check of the separate legacy executable.
            legacy_started = c.state / 'legacy-started'
            (c.state / 'pigeons').write_text(
                f'#!{sys.executable}\nfrom pathlib import Path\nPath({str(legacy_started)!r}).touch()\n' + PIGEONS)
            c.restart()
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
            config=c.ssh_config(b, expect_resident=True)
            self.assertIn('__mesh-proxy',config.read_text())
            self.assertIn('StrictHostKeyChecking yes',config.read_text())
            source=c.home/'source'
            dest=b.home/'received'
            source.write_bytes(bytes(range(256))*1025)
            env={**os.environ, **c.env}
            sftp=subprocess.run(['sftp','-F',config,'-b','-','peer'],
                input=f'put "{source}" "{dest}"\n'.encode(),capture_output=True,env=env,timeout=40)
            self.assertEqual(sftp.returncode,0,sftp.stderr.decode(errors='replace'))
            self.assertIn(b'Weviar network stage resident_open ', sftp.stderr)
            self.assertEqual(source.read_bytes(),dest.read_bytes())
            b.ssh_config(c)
            self.assertEqual(c.install_cli_index(b),{a.endpoint,b.endpoint})
            self.assertTrue((c.state / 'ssh_ed25519.pub').is_file())
            self.assertFalse(legacy_started.exists())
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
            self.assertNotEqual(new['member'],old['member'])
            result=b.op('mesh-accept',code=ticket['code'])
            self.assertFalse(result.get('authorization_error'),result)
            self.assertIn(new['public_key'],authorized.read_text())
            self.assertNotIn(old['public_key'],authorized.read_text())
            current_config=c.ssh_config(b, expect_resident=True)
            b.ssh_config(c)
            self.assertNotEqual(old_login().returncode,0)
            # Even through the fresh membership proxy the saved, old SSH
            # credential is rejected by the remote OpenSSH server.
            lines=current_config.read_text().splitlines()
            old_config.write_text('\n'.join(f'    IdentityFile "{saved_key}"' if line.lstrip().startswith('IdentityFile ') else line for line in lines)+'\n')
            probe=old_login()
            self.assertNotEqual(probe.returncode,0)
            self.assertIn(b'Permission denied',probe.stderr)

            # Without the broker, the same pinned member SSH entry must
            # still work via the on-demand legacy fly adapter.
            (c.state / 'network-broker-v1').unlink()
            c.ssh_config(b)
            self.assertTrue(legacy_started.exists())


def check_project_storage_paths(test, node, source, base):
    """Round-trip a real native name through the chooser, mkdir and explorer."""
    base.mkdir()
    # This literal symbol is legal on NTFS and POSIX, but Rclone Standard
    # uses it to display the ASCII control character 0x01.
    native = base / '␁项目'
    native.mkdir()
    marker = native / 'marker.txt'
    marker.write_text('fixture', encoding='utf-8')
    csrf = json.loads(node.await_get('/api/nodes', 200))['csrf']

    def request(action, **payload):
        status, raw = node.request('POST', '/api/nodes', json.dumps({'action':action, **payload}),
                                   {'Content-Type':'application/json', 'Origin':node.origin,
                                    'X-Workbench-Node':csrf}, timeout=45)
        return status, json.loads(raw)

    def lookup(path, *, native_input=False, directory=True):
        location = {**source, 'path':str(path)}
        if native_input:
            location['native_path'] = True
        code, page = request('storage-browse', location=location, project_directory=directory)
        test.assertEqual(code, 200, page)
        return page

    listed = lookup(base, native_input=True)
    test.assertEqual(Path(listed['native_path']), base)
    entry, = listed['entries']
    test.assertTrue(entry['directory'])
    if source['source'] == 'local' and os.name == 'posix':
        test.assertNotEqual(entry['name'], native.name, 'fixture must exercise Rclone name translation')
    picked = lookup(entry['path'])
    test.assertEqual(Path(picked['native_path']), native)
    test.assertEqual([r['name'] for r in picked['entries']], [marker.name])
    confirmed = node.mcp('browse_files', {'location':{**source, 'path':entry['path']},
                                         'project_directory':True})
    test.assertEqual(Path(confirmed['native_path']), native)

    explorer = lookup(native, native_input=True, directory=False)
    test.assertEqual(explorer['path'], picked['path'])
    test.assertEqual(explorer['entries'], picked['entries'])
    code, file_view = request('storage-browse', project_directory=True,
                              location={**source, 'path':str(marker), 'native_path':True})
    test.assertTrue(code != 200 or file_view.get('native_path') is None, file_view)

    code, made = request('storage-mkdir', location={**source, 'path':picked['path']}, name='新建目录')
    test.assertEqual(code, 200, made)
    child = native / '新建目录'
    test.assertTrue(child.is_dir(), 'mkdir must use the selected native parent')
    test.assertEqual(Path(lookup(made['location']['path'])['native_path']), child)
    test.assertTrue(marker.is_file())
    mcp_request = {'location':{**source, 'path':picked['path']}, 'name':'MCP 新建目录'}
    created = node.mcp('create_directory', mcp_request)
    mcp_child = native / mcp_request['name']
    test.assertTrue(mcp_child.is_dir())
    test.assertEqual(Path(lookup(created['location']['path'])['native_path']), mcp_child)
    test.assertIn('error', node.mcp('create_directory', mcp_request, error=True))
    test.assertIn('error', node.mcp('create_directory', {**mcp_request, 'name':'../escape'}, error=True))
    if source['source'].startswith('peer/'):
        stale = {'location':{**source, 'path':picked['path'], 'connection':'obsolete'}, 'name':'stale'}
        test.assertIn('error', node.mcp('create_directory', stale, error=True))
        test.assertFalse((native / 'stale').exists())
    if os.name == 'posix':
        tabbed = base / 'tab\tname'
        tabbed.mkdir()
        mapped = lookup(tabbed, native_input=True)
        test.assertNotIn('\t', mapped['path'])
        test.assertEqual(Path(lookup(mapped['path'])['native_path']), tabbed)


class ProjectStoragePathsTest(NodeFixture, unittest.TestCase):
    def test_picker_uses_the_native_directory_including_windows_drive_paths(self):
        program = os.environ.get('WEVIA_TEST_PAIRED_RCLONE') or shutil.which('rclone')
        if not program:
            self.skipTest('requires the packaged Rclone')
        self.prepare(self.addCleanup)
        (self.state / 'updates/current.json').write_text(json.dumps({'slot':self.slot, 'version':'1.2.3'}))
        (self.home / 'rclone.conf').touch()
        self.start(PATH=os.pathsep.join([str(self.home), str(Path(program).resolve(strict=True).parent)]))
        check_project_storage_paths(self, self, {'source':'local'}, self.home / 'picker-fixture')


class CatalogNode(MeshNode):
    """Membership-only node. All member traffic uses the normal Rust gateway."""
    def __init__(self, test, routes, letter):
        self.prepare(test.addCleanup)
        self.test = test
        self.endpoint = letter * 64
        self.env = {'HOME':str(self.home), 'PATH':str(self.home),
                    'WEVIA_FIXTURE_ROUTES':str(routes), 'WEVIA_FIXTURE_ENDPOINT':self.endpoint}
        (self.home/'ssh-keygen').symlink_to(shutil.which('ssh-keygen'))
        key = self.home/'host_key'
        subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(key)], check=True)
        scan = self.home/'ssh-keyscan'
        scan.write_text('#!' + sys.executable + '\nfrom pathlib import Path\n'
                        'print("localhost", *Path(__file__).with_name("host_key.pub").read_text().split()[:2])\n')
        scan.chmod(0o700)
        adapter = self.state/'pigeons'
        adapter.write_text('#!' + sys.executable + '\n' + PIGEONS)
        adapter.chmod(0o700)
        (self.state/'updates/current.json').write_text(json.dumps({'slot':self.slot, 'version':'1.2.3'}))
        self.restart()

    def await_projects(self, matches):
        deadline = time.monotonic() + 45
        while True:
            rows = self.op('project-list')['projects']
            if matches(rows):
                return rows
            if time.monotonic() >= deadline:
                self.test.fail(f'项目定义未收敛：{rows}')
            time.sleep(.2)


@unittest.skipUnless(sys.platform.startswith('linux'), 'Linux member transport fixture')
class ProjectRegistryTest(unittest.TestCase):
    def test_projects_converge_after_offline_edits_without_ssh_and_survive_restart(self):
        def project(node, operation, *, error=False, **params):
            catalog = node.mcp('list_projects')
            local = next(d for d in catalog['devices'] if d['device_id'] == catalog['local_device_id'])
            if 'device_id' in params:
                owner = next(d for d in catalog['devices'] if d['device_id'] == params['device_id'])
                params = {'member':owner['member'], 'incarnation':owner['incarnation'], **params}
            params = {'local_incarnation':local['incarnation'], **params}
            direct = {'project.workspace.create':'create_project', 'project.directory.add':'add_project_directory'}
            if operation in direct:
                return node.mcp(direct[operation], params, error=error)
            return node.mcp('call_capability', {'id':operation, 'arguments':params}, error=error)

        with tempfile.TemporaryDirectory() as routes:
            a, b = (CatalogNode(self, routes, letter) for letter in 'ab')
            a.op('mesh-create')
            a.op('mesh-accept', code=b.op('mesh-join-request')['code'])
            # Project sync uses the authenticated member channel even with SSH paused.
            a.op('disable')
            a.await_get('/api/nodes', 200, lambda raw: json.loads(raw)['local']['ssh_enabled'] is False)
            mesh = a.mcp('call_capability', {'id':'device.mesh.status'})
            self.assertEqual(mesh['membership'], 'active')
            self.assertEqual(len(mesh['members']), 2)
            status = a.mcp('get_device_status', {'device':'local'})
            self.assertEqual(status['membership'], 'active')
            self.assertFalse(status['ssh_enabled'])
            for operation in ['device.lifecycle.status', 'device.connection.get']:
                state = a.mcp('call_capability', {'id':operation, 'arguments':{'device':'local'}})
                self.assertTrue(state['running'])
                self.assertFalse(state['ssh_enabled'])
            create = {'name':'样例', 'device_id':a.endpoint, 'path':str(a.home), 'request_id':'1'*32}
            revision = lambda: a.mcp('call_capability', {'id':'device.mesh.status'})['projects_revision']
            before_create = revision()
            created = project(a, 'project.workspace.create', **create)
            created_revision = revision()
            self.assertGreater(created_revision, before_create)
            self.assertEqual(project(a, 'project.workspace.create', **create), created)
            self.assertEqual(revision(), created_revision, 'an idempotent retry must not reschedule member sync')
            self.assertIn('error', a.mcp('create_project', create, error=True))
            self.assertIn('error', project(a, 'project.workspace.create', **create, local_incarnation='0'*32, error=True))
            pid = created['project_id']
            self.assertEqual(a.mcp('get_project_workspace', {'project_id':pid})['project']['id'], pid)
            original = b.await_projects(lambda rows: any(p['id'] == pid for p in rows))[0]
            self.assertEqual(original['directories'][0]['id'], created['directory_id'])
            b.reap()
            # A known active member may be offline; registration does not require a filesystem probe.
            added = project(a, 'project.directory.add', project_id=pid, device_id=b.endpoint,
                            path='/a/addition', request_id='2'*32)
            project(a, 'project.directory.remove', project_id=pid, directory_id=created['directory_id'])
            self.assertIn('error', project(a, 'project.directory.remove', project_id=pid,
                                          directory_id=added['directory_id'], error=True))
            a.reap()
            b.restart()
            project(b, 'project.directory.update', project_id=pid, directory_id=created['directory_id'],
                    device_id=b.endpoint, path='/stale')
            project(b, 'project.directory.add', project_id=pid, device_id=b.endpoint,
                    path='/b/addition', request_id='3'*32)
            project(b, 'project.workspace.rename', project_id=pid, name='新名称')
            a.restart()
            def merged(rows):
                return len(rows) == 1 and rows[0]['name'] == '新名称' and {
                    d['path'] for d in rows[0]['directories']} == {'/a/addition', '/b/addition'}
            a.await_projects(merged)
            b.await_projects(merged)
            project(b, 'project.workspace.remove', project_id=pid)
            a.await_projects(lambda rows: rows == [])
            self.assertTrue(a.home.is_dir())
            self.assertIn('error', project(a, 'project.workspace.create', **create, error=True))
            a.reap()
            a.restart()
            self.assertEqual(a.mcp('list_projects')['projects'], [])

            b.op('mesh-leave')
            view = b.mcp('call_capability', {'id':'project.workspace.get', 'arguments': {
                'project_id':pid, 'execution_device':b.endpoint, 'allow_missing':True}})
            self.assertEqual(view['definition_status'], 'unavailable')
            self.assertEqual(view['directories'], [])
            self.assertIn('没有有效的织域成员身份', view['reason'])
