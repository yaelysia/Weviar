"""Exercise the real node and dashboard RPCs with isolated local SSH and Claude fixtures."""
import base64
from contextlib import contextmanager, ExitStack
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch
from urllib.request import urlopen

import wevia_capabilities as capabilities
import wevia_claude
import workbench_node
import wevia_directory
from wevia_loopback import account_name
from tests.ports import console_home, free_port, serving


CLAUDE_FIXTURE = r'''
import json, os, sys, uuid
if sys.argv[1:] == ["--version"]:
    print("2.1.321 (Claude Code)")
    raise SystemExit
if sys.argv[1:] == ["auth", "status"]:
    print(json.dumps({"loggedIn": True, "authMethod": "fixture"}))
    raise SystemExit
def emit(kind, **fields):
    print(json.dumps(dict(type=kind, **fields)), flush=True)
session = sys.argv[sys.argv.index("--session-id") + 1] if "--session-id" in sys.argv else sys.argv[sys.argv.index("--resume") + 1]
for line in sys.stdin:
    value = json.loads(line)
    if value["type"] == "control_request":
        emit("control_response", response={"request_id":value["request_id"],"subtype":"success","response":{}})
    elif value["type"] == "user":
        emit("system", subtype="init", session_id=session, model="fixture")
        emit("user", uuid=value["uuid"], session_id=session)
        emit("control_request", request_id="choose", request={"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[]}})
    elif value["type"] == "control_response":
        emit("assistant", uuid=str(uuid.uuid4()), session_id=session,
             message={"content":[{"type":"text","text":os.getcwd()}]})
        emit("result", uuid=str(uuid.uuid4()), session_id=session, is_error=False, usage={})
'''
SSH_FIXTURE = r'''
import os, socket, subprocess, sys, threading
if '-W' not in sys.argv:
    raise SystemExit(subprocess.call(sys.argv[-1], shell=True))
host, port = sys.argv[sys.argv.index('-W')+1].rsplit(':',1)
with socket.create_connection((host,int(port))) as remote:
    def send():
        try:
            while data := sys.stdin.buffer.read1(65536): remote.sendall(data)
            remote.shutdown(socket.SHUT_WR)
        except OSError: pass
    threading.Thread(target=send,daemon=True).start()
    while data := remote.recv(65536):
        sys.stdout.buffer.write(data);sys.stdout.buffer.flush()
'''
@contextmanager
def component_ssh(root, account):
    sshd = shutil.which('sshd') or '/usr/sbin/sshd'
    if not sys.platform.startswith('linux') or not Path(sshd).is_file():
        relay = root / 'ssh_fixture.py'
        relay.write_text(SSH_FIXTURE, encoding='utf-8')
        yield [sys.executable, str(relay), '-tt', 'peer']
        return
    for key in ('host', 'user'):
        subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', str(root / key)], check=True, timeout=10)
    port = free_port()
    known_hosts = root / 'known_hosts'
    known_hosts.write_text(f'[127.0.0.1]:{port} ' + (root / 'host.pub').read_text())
    import pwd
    home = pwd.getpwnam(account).pw_dir
    # StrictModes checks the parent directories up to the account's home.
    # A test-only key below /tmp fails that check on normal Linux systems.
    with tempfile.NamedTemporaryFile(dir=home, prefix='.wevia-test-key-') as authorized, (root / 'sshd.log').open('w') as log:
        authorized.write((root / 'user.pub').read_bytes())
        authorized.flush()
        config = root / 'sshd_config'
        config.write_text(f'ListenAddress 127.0.0.1\nPort {port}\nHostKey "{root}/host"\n'
                          f'AuthorizedKeysFile "{authorized.name}"\nPidFile "{root}/sshd.pid"\n'
                          'PasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\n'
                          f'SetEnv HOME={root}/home\n'
                          'AllowTcpForwarding local\nPermitOpen 127.0.0.1:*\nMaxSessions 10\nLogLevel VERBOSE\n')
        server = subprocess.Popen([sshd, '-De', '-f', str(config)], stdout=log, stderr=log)
        try:
            for _ in range(100):
                if server.poll() is not None:
                    raise RuntimeError((root / 'sshd.log').read_text())
                if (root / 'sshd.pid').exists():
                    break
                time.sleep(.03)
            else:
                raise RuntimeError('Loopback SSH server did not start.')
            yield ['ssh', '-v', '-F', '/dev/null', '-p', str(port), '-l', account, '-i', str(root / 'user'),
                   '-o', 'Hostname=127.0.0.1', '-o', 'IdentitiesOnly=yes', '-o', 'BatchMode=yes',
                   '-o', 'StrictHostKeyChecking=yes', '-o', f'UserKnownHostsFile="{known_hosts}"', '-tt', 'peer']
        except Exception:
            for path in (root / 'sender/component-tunnels.log', root / 'sshd.log'):
                if path.is_file():
                    print(f'{path.name}\n{path.read_text(errors="replace")[-12000:]}', file=sys.stderr)
            raise
        finally:
            server.terminate()
            server.wait(timeout=5)


BACKEND = r'''
import dashboard
import wevia_console
import workbench as wb
wb.initialize()
identity=wevia_console.Identity(dashboard.STATE)
try:
    with dashboard.TLSConsoleServer(('127.0.0.1',0),identity) as server:
        identity.publish(server.server_port)
        print(server.server_port,flush=True)
        server.serve_forever()
finally:identity.close()
'''


class WeviaDirectoryTest(unittest.TestCase):
    def test_stopped_legacy_receiver_recovers_its_shared_id(self):
        with tempfile.TemporaryDirectory(prefix='wevia-directory-check-') as temp:
            root = Path(temp)
            home = root / 'user'
            key = home / '.ssh/pigeons_ed25519.pub'
            key.parent.mkdir(parents=True)
            value = bytes(range(32))
            endpoint = value.hex()
            alphabet = str.maketrans('ABCDEFGHIJKLMNOPQRSTUVWXYZ234567', 'ybndrfg8ejkmcpqxot1uwisza345h769')
            key.write_text(base64.b32encode(value).decode().rstrip('=').translate(alphabet) + '\n', encoding='ascii')
            for state, reported in ((root / 'matching', endpoint), (root / 'different', 'a' * 64)):
                with self.subTest(reported=reported), patch.object(Path, 'home', return_value=home):
                    state.mkdir()
                    (state / 'roost.out').write_text('roost is running! id: \x1b[32m' + reported + '\x1b[0m\n',
                                                     encoding='utf-8')
                    workbench_node.save(state / 'directory.json',[{'id': reported, 'name':'PEER-TEST',
                        'capabilities':['terminal.ssh'], 'platform':'windows', 'revision':0}])
                    node = workbench_node.Node(state)
                    try:
                        panel = node.panel()
                        matched = reported == endpoint
                        self.assertEqual(panel['directory_self'], endpoint if matched else None)
                        self.assertFalse(panel['local']['running'])
                        self.assertEqual(len(node.device_capabilities()), 1 if matched else 2)
                        self.assertEqual((state / 'device.json').is_file(), matched)
                    finally:
                        node.executor.shutdown()

    def test_directory_retries_failed_write_before_returning_digest(self):
        with tempfile.TemporaryDirectory() as temp, ExitStack() as stack:
            node = workbench_node.Node(Path(temp), restore=False)
            stack.callback(node.executor.shutdown)
            local = {'endpoint': 'a'*64, 'name': '本机', 'platform': 'linux', 'capabilities': []}
            peer = {'id': 'b'*64, 'name': '远端', 'platform': 'darwin', 'capabilities': [], 'revision': 7}
            node.directory_snapshot(local)
            with patch.object(workbench_node, 'save', side_effect=OSError('disk full')) as write:
                with self.assertRaises(OSError):
                    node.directory_snapshot(local, incoming=[peer])
                with self.assertRaises(OSError):
                    node.directory_snapshot(local)
                self.assertEqual(write.call_count, 2)
            rows, digest = node.directory_snapshot(local)
            restored = workbench_node.Node(Path(temp), restore=False)
            stack.callback(restored.executor.shutdown)
            self.assertIn(peer, rows)
            self.assertEqual(restored.directory_snapshot(local), (rows, digest))

    def test_authenticated_probe_reuses_directory_and_legacy_discovery_never_posts(self):
        with tempfile.TemporaryDirectory() as temp, ExitStack() as stack:
            stack.enter_context(patch.object(workbench_node.wevia_resources.sampler, 'snapshot', return_value=None))
            left_id, right_id = 'a'*64, 'b'*64
            left, right = [workbench_node.Node(Path(temp)/ep[0], restore=False) for ep in (left_id, right_id)]
            for node, ep in ((left, left_id), (right, right_id)):
                stack.callback(node.executor.shutdown)
                node.local = lambda node=node, ep=ep: {
                    'endpoint': ep, 'name': node.device.get('name') or ep[0],
                    'platform': 'linux', 'capabilities': [], 'version': '1', 'protocol': 1, 'mode': 'node'}
            server = stack.enter_context(workbench_node.NodeServer(('127.0.0.1', 0), workbench_node.Handler))
            server.node = right
            server.service_actions = lambda: None
            port = server.server_port
            stack.enter_context(patch.object(workbench_node, 'PORT', port))
            stack.enter_context(serving(server))
            calls = []
            legacy = False

            def exchange(path, data=None):
                directory = path == '/api/directory'
                calls.append(path)
                conn = HTTPConnection('127.0.0.1', port, timeout=2)
                try:
                    conn.request('POST' if directory else 'GET', path, json.dumps(data).encode() if data else None,
                                 {'Content-Type': 'application/json'} if directory else {})
                    response = conn.getresponse()
                    self.assertEqual(response.status, 200)
                    data = json.load(response)
                finally:
                    conn.close()
                if legacy and not directory:
                    del data['directory_digest']
                return data

            def transport(argv, **kwargs):
                self.assertNotIn('/api/directory', argv[-1])
                self.assertNotIn('--data', argv[-1])
                return subprocess.CompletedProcess(argv, 0, json.dumps(exchange('/api/node-info')).encode(), b'')

            def control(endpoint, user, path, data=None, **kwargs):
                return 200, exchange(path, data), ''

            stack.enter_context(patch.object(left, 'ssh_command', return_value=['ssh', '-tt', 'peer']))
            authenticated = stack.enter_context(patch.object(left, 'control_request', side_effect=control))
            stack.enter_context(patch.object(workbench_node.subprocess, 'run', side_effect=transport))
            def probe():
                calls.clear()
                result = left.probe(right_id, 'alice')
                self.assertEqual(result['message'], '')
                if calls == ['/api/node-info']:
                    self.assertEqual({row['id'] for row in result['directory']}, {left_id, right_id})
                left.directory_rows(incoming=result['directory'], direct=(right_id, result['node']))
                return calls[:]

            both = ['/api/node-info', '/api/directory']
            left.directory_rows(incoming=[{'id': 'c'*64, 'name': '第三台设备', 'platform': 'linux',
                                           'capabilities': [], 'revision': 1}])
            self.assertEqual(probe(), both)
            previous, digest = left.directory_snapshot()
            self.assertEqual(probe(), both[:1])
            self.assertEqual(left.directory_snapshot()[1], right.directory_snapshot()[1])
            right.operate({'action':'rename-node', 'name':'远端改名'})
            self.assertEqual(probe(), both)
            self.assertEqual(left.directory[right_id]['name'], '远端改名')
            self.assertEqual(wevia_directory.digest(previous), digest)
            self.assertNotEqual(left.directory_snapshot()[1], digest)
            left.operate({'action':'rename-node', 'name':'本机改名'})
            self.assertEqual(probe(), both)
            self.assertEqual(right.directory[left_id]['name'], '本机改名')
            self.assertEqual(probe(), both[:1])
            legacy = True
            self.assertEqual(probe(), both)
            self.assertEqual(left.directory_rows(), right.directory_rows())
            authenticated.side_effect = workbench_node.wevia_peer_control.ConnectionLost
            calls.clear()
            result = left.probe(right_id, 'alice')
            self.assertIsNone(result['directory'])
            self.assertEqual(calls, ['/api/node-info'])

    def test_transitive_membership_and_rename_keep_local_pairing_separate(self):
        with tempfile.TemporaryDirectory(prefix='wevia-directory-check-') as temp:
            ids = [letter * 64 for letter in 'abc']
            nodes = [workbench_node.Node(Path(temp) / identity[0], restore=False) for identity in ids]
            try:
                for index, node in enumerate(nodes):
                    node.local = lambda index=index: {'endpoint': ids[index], 'name': nodes[index].device.get('name') or ids[index][0],
                        'platform': 'windows' if index == 2 else 'linux', 'capabilities': ['terminal.sessions']}
                def exchange(left, right):
                    rows = right.directory_rows(incoming=left.directory_rows())
                    left.directory_rows(incoming=rows)

                a, b, c = nodes
                a.peers[ids[1]] = {'endpoint': ids[1], 'ssh_user': 'local-account', 'result': None}
                exchange(a, b)
                exchange(b, c)
                exchange(a, b)
                self.assertEqual(a.directory_rows(), c.directory_rows())
                a.operate({'action':'rename-node','name':'我的设备'})
                exchange(a, b)
                exchange(b, c)
                self.assertEqual(c.directory[ids[0]]['name'], '我的设备')
                self.assertNotIn(ids[2], a.peers)
                a.operate({'action':'forget','endpoint':ids[1]})
                self.assertEqual(len(a.directory_rows()), 3)
                self.assertFalse(wevia_directory.merge(c.directory, [{**c.directory[ids[0]], 'revision': 1}]))
            finally:
                for node in nodes:
                    node.executor.shutdown()


class WeviaDiscoveryTest(unittest.TestCase):
    def test_unauthenticated_cli_does_not_start_component(self):
        result = subprocess.CompletedProcess
        with patch.object(wevia_claude, 'cli_path', return_value='claude'), \
             patch.object(wevia_claude.subprocess, 'run', side_effect=[
                 result([], 0, '2.1.321 (Claude Code)', ''),
                 result([], 1, '{"loggedIn":false}', '')]) as commands:
            status = wevia_claude.discover(Path('unused'), Path('unused'))
        self.assertFalse(status['ready'])
        self.assertEqual(status['label'], 'Claude Code 待登录')
        self.assertEqual([call.args[0][1:] for call in commands.call_args_list],
                         [['--version'], ['auth', 'status']])


@unittest.skipUnless(os.name == 'nt', '验证 Windows 文件共享语义')
class WindowsSessionStateTest(unittest.TestCase):
    def test_session_state_can_be_replaced_after_reader_closes(self):
        import remote_session
        with tempfile.TemporaryDirectory(prefix='wevia-state-check-') as temp:
            path = Path(temp) / 'session.json'
            remote_session.save(path, {'phase': 'starting'})
            with path.open('rb') as reader:
                timer = threading.Timer(.15, reader.close)
                timer.start()
                try:
                    remote_session.save(path, {'phase': 'idle'})
                finally:
                    timer.join()
            self.assertEqual(json.loads(path.read_bytes()), {'phase': 'idle'})
            self.assertEqual(list(path.parent.iterdir()), [path])


@unittest.skipUnless(os.environ.get('WEVIA_TEST_TERMINAL'), '需要已构建的织域会话服务路径')
class WeviaDispatchTest(unittest.TestCase):
    def test_browser_and_agent_share_existing_claude_session_via_node(self):
        with tempfile.TemporaryDirectory(prefix='wevia-node-check-') as temp, ExitStack() as services:
            root = Path(temp).resolve()
            home = root/'home'
            home.mkdir(mode=0o700)
            services.enter_context(console_home(home))
            workspace = root / '目标项目'
            workspace.mkdir()
            own_account = account_name()
            ssh = services.enter_context(component_ssh(root, own_account))
            cli = root / 'claude_fixture.py'
            cli.write_text('#!' + sys.executable + '\n' + CLAUDE_FIXTURE, encoding='utf-8')
            cli.chmod(0o700)
            if os.name == 'nt':
                launcher = root / 'claude.cmd'
                launcher.write_text(f'@"{sys.executable}" "%~dp0claude_fixture.py" %*\n')
                cli = launcher
            (root / 'claude_agent_sdk.py').write_text('def list_sessions(**kwargs): return []\n')
            state = root / 'target-state'
            program = str(Path(os.environ['WEVIA_TEST_TERMINAL']).resolve())
            env = {**os.environ, 'WEVIA_CLAUDE_STATE': str(state), 'WEVIA_CLAUDE_CLI': str(cli),
                   'WEVIA_SESSION_PROGRAM': program, 'WORKBENCH_TERMINAL_HOME': str(state / 'managed-sessions'),
                   'PYTHONPATH': str(root), 'PYTHONDONTWRITEBYTECODE': '1', 'PYTHONUTF8': '1'}
            manager = subprocess.Popen([program, 'serve'], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            sender = workbench_node.Node(root / 'sender', restore=False)
            endpoint = 'b' * 64
            sender.peers[endpoint] = {'endpoint':endpoint,'ssh_user':own_account,'name':'目标节点',
                                      'result':{'node':{'platform':'windows' if os.name == 'nt' else sys.platform,
                                                        'capabilities':[capabilities.CLAUDE]}}}
            sender.ssh_command = lambda *unused: ssh
            draft = None
            backend = None
            try:
                for _ in range(40):
                    if subprocess.run([program, 'ping'], env=env, capture_output=True).returncode == 0:
                        break
                    time.sleep(.05)
                else:
                    self.fail('织域会话服务未启动')
                backend = subprocess.Popen([sys.executable, '-B', '-u', '-c', BACKEND], env=env,
                                           stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
                target_port = int(backend.stdout.readline())
                import wevia_console
                runtime = wevia_console.runtime()
                self.assertTrue(runtime.is_relative_to(home))
                helper = runtime.parent / (f'Wevia management-{workbench_node.PORT}.exe' if os.name == 'nt' else
                                           f'management/Wevia-management-{workbench_node.PORT}')
                helper.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
                shutil.copyfile(wevia_console.native_program(), helper)
                helper.chmod(0o700)
                locator = runtime/f'node-{workbench_node.PORT}.json'
                with os.fdopen(os.open(locator,os.O_WRONLY|os.O_CREAT|os.O_EXCL,0o600),'w') as output:
                    json.dump({'state':str(state),'endpoint':endpoint}, output)
                if os.name == 'nt':
                    # Elevated runners may default to the Administrators owner.
                    subprocess.run(['icacls.exe', locator, '/setowner', own_account], check=True, capture_output=True)
                base = sender.operate({'action':'claude-open','endpoint':endpoint})['url'].rstrip('/')
                with urlopen(base + '/',timeout=5) as reply:
                    page = reply.read().decode()
                    self.assertIn('id="terminal-pane"', page)
                    self.assertIn('src="/assets/xterm.js"', page)

                def call(operation, arguments=None):
                    method = {'name':'call_capability','arguments':{'device':endpoint,'capability':capabilities.CLAUDE,
                              'operation':operation,'arguments':arguments or {}}}
                    result = capabilities.rpc(sender,{'jsonrpc':'2.0','id':1,'method':'tools/call','params':method})['result']
                    self.assertFalse(result['isError'],result['content'])
                    return result['structuredContent']

                registered = call('register_project',{'workspace':str(workspace)})
                project = registered['id']
                draft = call('new_session',{'id':project})
                lane = state / 'workspaces' / ('project-' + project) / 'control' / 'sessions' / draft['route_id']
                params = {'id':project,'session':draft['session_id']}
                call('send',{**params,'text':'这是隔离节点验证'})
                for _ in range(80):
                    view = call('session_state',params)
                    if view['state'].get('native',{}).get('requests'): break
                    time.sleep(.15)
                requests = view['state'].get('native',{}).get('requests',[])
                self.assertEqual([item['id'] for item in requests],['choose'],
                                 (lane / 'worker.log').read_text(encoding='utf-8', errors='replace'))
                csrf = capabilities.component_json(base,'/api/projects')['csrf']
                capabilities.component_json(base,'/api/native-response',
                    {**params,'request_id':'choose','response':{'behavior':'allow','updatedInput':{}}},csrf)
                for _ in range(80):
                    view = call('session_state',params)
                    if any(row['kind']=='assistant' for row in view['messages']): break
                    time.sleep(.15)
                self.assertIn(str(workspace),[row['text'] for row in view['messages'] if row['kind']=='assistant'])
                self.assertEqual(view['state']['session_id'],draft['session_id'])
                self.assertEqual(json.loads((lane / 'launch.json').read_text(encoding='utf-8'))['manager'], 'wevia')
                self.assertEqual(call('resume_session',params)['session_id'],draft['session_id'])
                self.assertNotIn('csrf',call('projects'))
                with urlopen(base + '/api/events?id=' + project + '&session=' + draft['session_id'],timeout=5) as reply:
                    self.assertEqual(reply.headers.get_content_type(),'text/event-stream')
                    self.assertEqual(reply.readline(),b'event: snapshot\n')
            finally:
                if draft and project:
                    lane = state / 'workspaces' / ('project-' + project) / 'control' / 'sessions' / draft['route_id']
                    if lane.is_dir():
                        (lane / 'stop').touch()
                        import hashlib
                        key = hashlib.sha256(os.fsencode(lane.resolve())).hexdigest()[:16]
                        for _ in range(45):
                            status = subprocess.run([program,'process-status',key],env=env,capture_output=True,timeout=5)
                            if status.returncode or not json.loads(status.stdout)['running']:
                                break
                            time.sleep(.25)
                        else:
                            subprocess.run([program,'process-stop',key], env=env, capture_output=True, timeout=5)
                sender.close_peer_components()
                sender.executor.shutdown()
                if backend:
                    backend.terminate()
                    backend.wait(timeout=5)
                    backend.stdout.close()
                manager.terminate()
                manager.wait(timeout=5)



class ResourceSnapshotTest(unittest.TestCase):
    def test_disk_filesystem_survives_resource_validation(self):
        import wevia_resources as resources
        sample = {'sampled_at': 1, 'disks': [
            {'path': '/data', 'filesystem': 'ext4'},
            {'path': '/old'},
            {'path': '/unknown', 'filesystem': ''},
            {'path': '/invalid', 'filesystem': {'name': 'ext4'}},
            {'path': '/bounded', 'filesystem': 'x' * 100},
        ]}
        disks = resources.valid_snapshot(sample)['disks']
        self.assertEqual(disks[0]['filesystem'], 'ext4')
        for disk in disks[1:4]:
            self.assertNotIn('filesystem', disk)
        self.assertEqual(disks[4]['filesystem'], 'x' * 64)

    def test_native_counters_and_mounted_volume_deduplication(self):
        import wevia_resources as resources
        self.assertEqual(resources.cpu_percent(resources.cpu_ticks('cpu 100 0 20 80 0 0 0 0'),
                                               resources.cpu_ticks('cpu 120 0 30 150 0 0 0 0')), 30.0)
        self.assertEqual(resources.memory(100, 30), {'total': 100, 'used': 70, 'available': 30})
        mounts = '\n'.join((
            '1 0 8:1 / / rw - ext4 /dev/sda1 rw',
            '2 1 8:1 /data /bind rw - ext4 /dev/sda1 rw',
            r'3 1 8:2 / /mnt/My\040Disk rw - ext4 /dev/sdb1 rw',
            '4 1 0:1 / /proc rw - proc proc rw',
            '5 1 0:2 / /network rw - nfs host:/share rw',
            '6 1 8:2 /nested /s rw - ext4 /dev/sdb1 rw',
            '7 1 8:3 /hostname /etc/hostname rw - ext4 /dev/sdc1 rw',
        ))
        with patch.object(resources.os.path, 'isdir', side_effect=lambda path: path != '/etc/hostname'):
            self.assertEqual(resources.linux_mounts(mounts), ['/', '/mnt/My Disk'])

    def test_headless_receiver_refreshes_samples_between_peer_requests(self):
        with tempfile.TemporaryDirectory() as temp:
            node = workbench_node.Node(Path(temp), restore=False)
            self.addCleanup(node.executor.shutdown)
            node.claude_at = node.receiver_retry = float('inf')
            node.receiver_enabled = True
            with patch.object(workbench_node.wevia_resources.sampler, 'snapshot') as snapshot:
                node.directory_tick()
                node.directory_tick()
                snapshot.assert_called_once_with()

    def test_windows_partial_telemetry_does_not_invent_values(self):
        import wevia_resources as resources
        fixture = {'cpu': [{'Name': 'Test CPU', 'LoadPercentage': 25, 'NumberOfLogicalProcessors': 8}],
                   'os': {'Caption': 'Windows', 'TotalVisibleMemorySize': 1024, 'FreePhysicalMemory': 256},
                   'disks': [{'DeviceID': 'C:', 'VolumeName': 'Data', 'Size': 1000, 'FreeSpace': 400},
                             {'DeviceID': 'D:', 'Size': None, 'FreeSpace': None}],
                   'gpu': [{'Name': 'Integrated GPU'}]}
        with patch.object(resources, 'command', return_value=json.dumps(fixture)):
            result = resources.windows()
        self.assertEqual(result['cpu']['percent'], 25)
        self.assertEqual(result['memory']['used'], 768 * 1024)
        self.assertEqual(result['disks'][0]['available'], 400)
        self.assertEqual(len(result['disks']), 1)
        self.assertNotIn('percent', result['gpus'][0])

    def test_sampling_is_nonblocking_and_keeps_previous_value(self):
        import wevia_resources as resources
        entered, release = threading.Event(), threading.Event()
        fixture = {'sampled_at': time.time(), 'cpu': {'percent': 12}, 'disks': []}

        def probe():
            entered.set()
            release.wait(2)
            return fixture

        sampler = resources.Sampler(probe)
        self.assertIsNone(sampler.snapshot())
        try:
            self.assertTrue(entered.wait(1))
            self.assertIsNone(sampler.snapshot())
        finally:
            release.set()
        deadline = time.monotonic() + 2
        while sampler.running and time.monotonic() < deadline:
            time.sleep(.01)
        self.assertEqual(sampler.snapshot()['cpu']['percent'], 12)
        self.assertIsNone(resources.valid_snapshot({'sampled_at': float('nan')}))

    def test_peer_resources_only_follow_direct_authenticated_node_response(self):
        from types import SimpleNamespace
        import wevia_resources as resources
        endpoint = 'a' * 64
        sample = {'sampled_at': time.time(), 'cpu': {'percent': 42}, 'disks': []}
        info = {'protocol': 1, 'endpoint': endpoint, 'name': 'peer', 'platform': 'linux',
                'capabilities': [], 'resources': sample}
        with tempfile.TemporaryDirectory() as temp:
            node = workbench_node.Node(Path(temp), restore=False)
            node.control_request = Mock(side_effect=workbench_node.wevia_peer_control.ConnectionLost)
            try:
                with patch.object(node, 'ssh_command', return_value=['ssh', '-tt', 'peer']), \
                        patch.object(workbench_node.subprocess, 'run', return_value=SimpleNamespace(
                            returncode=0, stdout=json.dumps(info), stderr=b'')):
                    result = node.probe(endpoint, 'alice')
                self.assertEqual(result['resources'], resources.valid_snapshot(sample))
                self.assertNotIn('resources', result['node'])
                with patch.object(node, 'ssh_command', return_value=['ssh', '-tt', 'peer']), \
                        patch.object(workbench_node.subprocess, 'run', return_value=SimpleNamespace(
                            returncode=0, stdout=json.dumps({**info, 'endpoint': 'b' * 64}), stderr=b'')):
                    self.assertNotIn('resources', node.probe(endpoint, 'alice'))
            finally:
                node.executor.shutdown()
