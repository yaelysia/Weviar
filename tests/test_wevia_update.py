"""Use local release fixtures and temporary listeners to exercise node upgrades."""
import hashlib
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import socket
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch
import zipfile

import wevia_update as update
from wevia_platform import ARCH
import workbench_node
from tests.ports import free_port, http_server, serving


# The Python and PowerShell compatibility updaters belong to stable-only
# legacy installations. The current checkout may be a native Alpha release.
LEGACY_VERSION = '0.9.6'
NEXT = '9.0.0'
ENDPOINT = 'a' * 64
NODE = '''
from http.server import BaseHTTPRequestHandler
from socketserver import TCPServer
import faulthandler, json, os, pathlib, signal, sys
faulthandler.register(signal.SIGUSR1)
class FixtureListener(TCPServer):
    allow_reuse_address = True
state = pathlib.Path(sys.argv[-1])
version = json.loads(pathlib.Path(__file__).with_name('wevia-release.json').read_text())['version']
if (pathlib.Path(__file__).parent / 'fail').is_file():
    raise SystemExit(1)
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps({'version':version,'endpoint':'a'*64}).encode())
    def log_message(self, *_):
        pass
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
with FixtureListener(('127.0.0.1',int(os.environ['WEVIA_TEST_PORT'])), Handler) as service:
    (state / 'node.pid').write_text(str(os.getpid()))
    try:
        service.serve_forever()
    finally:
        (state / 'node.pid').unlink(missing_ok=True)
'''
WINDOWS_NODE = r'''
param([string]$Action,[string]$StateDirectory,[switch]$Workbench)
$ErrorActionPreference='Stop'
if (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'fail')) { exit 1 }
$release=Get-Content -LiteralPath (Join-Path $PSScriptRoot 'wevia-release.json') -Raw | ConvertFrom-Json
$listener=[Net.HttpListener]::new()
$listener.Prefixes.Add("$env:WEVIA_TEST_ORIGIN/")
$listener.Start()
[IO.File]::WriteAllText((Join-Path $StateDirectory 'nodes.pid'),[string]$PID)
try {
    while ($true) {
        $request=$listener.GetContext()
        $body=[Text.Encoding]::UTF8.GetBytes((@{version=$release.version;endpoint=('a'*64)} | ConvertTo-Json -Compress))
        $request.Response.ContentType='application/json; charset=utf-8'
        $request.Response.OutputStream.Write($body,0,$body.Length)
        $request.Response.Close()
    }
} finally { $listener.Close() }
'''
WINDOWS_RELEASE = r'''
$ErrorActionPreference='Stop'
$root=$env:WEVIA_TEST_ROOT
$oldRoot=Join-Path $root 'old'
. (Join-Path $oldRoot 'wevia-update.ps1')
$script:originalHealth=${function:Get-WeviaUpdateHealth}
function Get-WeviaUpdateHealth { & $script:originalHealth $env:WEVIA_TEST_ORIGIN }
function Get-WeviaUpdateGitHubCli { 'fixture' }
function Invoke-WeviaUpdateGitHub($program,$arguments,$timeout) {
    if ($arguments.StartsWith('api ')) { return Get-Content -LiteralPath (Join-Path $root 'release.json') -Raw }
    if ($arguments -match '--output "([^"]+)"$') { Copy-Item -LiteralPath (Join-Path $root 'fixture.zip') -Destination $Matches[1] }
}
'''
WINDOWS_DRIVER = WINDOWS_RELEASE + r'''
$state=Join-Path $root 'state'
$old = Start-WeviaUpdatedNode $oldRoot $state $false
try {
    for ($i=0; $i -lt 40 -and !(Get-WeviaUpdateHealth); $i++) { Start-Sleep -Milliseconds 100 }
    if (!(Get-WeviaUpdateHealth)) { throw 'Initial fixture process did not start' }
    Invoke-WeviaUpdate check $state $old.Id '' $false
    if ((Get-WeviaUpdateStatus $state).phase -ne 'available') { throw 'Missing update offer' }
    Invoke-WeviaUpdate install $state $old.Id '9.0.0' $false
    $status=Get-WeviaUpdateStatus $state
    if ($status.phase -cne $env:WEVIA_TEST_PHASE) { throw "Unexpected status: $($status.phase) $($status.message)" }
    $version=if ($status.phase -eq 'complete') { '9.0.0' } else {
        if (!$old.HasExited) { throw 'Failed candidate was never started' }
        (Read-WeviaUpdateFile (Join-Path $oldRoot 'wevia-release.json')).version
    }
    for ($i=0; $i -lt 40 -and (Get-WeviaUpdateHealth).version -ne $version; $i++) { Start-Sleep -Milliseconds 100 }
    if ((Get-WeviaUpdateHealth).version -ne $version) { throw 'Unexpected running version' }
    $pointer=Read-WeviaUpdateFile (Join-Path $state 'updates\current.json')
    $selected=Get-WeviaUpdateRoot $state
    if ($status.phase -eq 'complete') {
        if ($selected -ceq $oldRoot) { throw 'Valid installation was not selected' }
        Write-WeviaUpdateFile (Join-Path $state 'updates\current.json') @{version='9.1.0';slot=$pointer.slot}
        if ((Get-WeviaUpdateRoot $state) -cne $oldRoot) { throw 'Mismatched version pointer was accepted' }
    } elseif ($status.message -notmatch '已恢复旧版' -or (Get-ChildItem (Join-Path $state 'updates\versions')).Count) {
        throw 'Failed slot was retained or rollback was not verified'
    }
    if (($status.phase -eq 'complete' -and $pointer.version -ne $version) -or
        ($status.phase -eq 'error' -and $pointer)) { throw 'Incorrect active installation' }
} finally {
    if (!$old.HasExited) { $old.Kill(); $old.WaitForExit() }
    $old.Dispose()
    $pidFile=Join-Path $state 'nodes.pid'
    if (Test-Path -LiteralPath $pidFile) {
        $fixturePid=[int](Get-Content -LiteralPath $pidFile -Raw)
        $process=Get-CimInstance Win32_Process -Filter "ProcessId=$fixturePid"
        if ($process -and $process.CommandLine.Contains('"' + $state + '"')) {
            Stop-Process -Id $fixturePid
            Wait-Process -Id $fixturePid -Timeout 5 -ErrorAction SilentlyContinue
        }
    }
}
'''


def legacy_windows_slot(root):
    old = root / 'old'
    old.mkdir(parents=True)
    (old / 'workbench-node.ps1').write_text(WINDOWS_NODE, encoding='utf-8-sig')
    shutil.copyfile(update.ROOT / 'wevia-update.ps1', old / 'wevia-update.ps1')
    manifest = {**update.RELEASE, 'version': LEGACY_VERSION, 'node_runtime': 'legacy'}
    (old / 'wevia-release.json').write_text(json.dumps(manifest))
    return old


def check_powershell(test, source, environment=None, timeout=30):
    with tempfile.TemporaryDirectory(prefix='wevia-compat-') as folder:
        script = Path(folder) / 'verify.ps1'
        script.write_text(source, encoding='utf-8-sig')
        result = subprocess.run(['powershell.exe', '-NoProfile', '-NonInteractive', '-File', str(script)],
                                env={**os.environ, 'WEVIA_TEST_ROOT': str(update.ROOT), **(environment or {})},
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
        test.assertEqual(result.returncode, 0, result.stdout.decode(errors='replace'))


def release_fixture(root, arch, fail=False):
    archive = root / 'fixture.zip'
    windows = arch.startswith('windows')
    extension = '.exe' if windows else ''
    updater = 'wevia-update.ps1' if windows else 'wevia_update.py'
    node = 'workbench-node.ps1' if windows else 'workbench_node.py'
    with zipfile.ZipFile(archive, 'w') as output:
        output.writestr(node, WINDOWS_NODE if windows else NODE)
        output.writestr(updater, (update.ROOT / updater).read_bytes())
        output.writestr('nodes.html', '<title>Fixture</title>')
        output.writestr('wevia-release.json', json.dumps({**update.RELEASE, 'version': NEXT, 'node_runtime': 'legacy'}))
        for binary in ('workbench', 'workbench-terminal'):
            output.writestr(f'terminal-bin/{arch}/{binary}{extension}', b'fixture')
        if fail:
            output.writestr('fail', '')
    release = {'tag_name': f'v{NEXT}', 'assets': [{'name': update.RELEASE['archives'][arch].format(version=NEXT),
        'size': archive.stat().st_size, 'digest': 'sha256:' + hashlib.sha256(archive.read_bytes()).hexdigest()}]}
    return archive, release


class WeviaUpdateTest(unittest.TestCase):
    @unittest.skipUnless(os.name == 'posix', '验证在线解包时的 Unix 执行权限')
    def test_extract_preserves_owner_execute_bit(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            archive, _ = release_fixture(root, 'linux-x86_64')
            name = 'tool-bin/linux-x86_64/rclone'
            entry = zipfile.ZipInfo(name)
            entry.create_system = 3
            entry.external_attr = (stat.S_IFREG | 0o755) << 16
            with zipfile.ZipFile(archive, 'a') as package:
                package.writestr(entry, b'fixture')
            update.extract(archive, root / 'installed', NEXT, 'linux-x86_64')
            self.assertTrue(os.access(root / 'installed' / name, os.X_OK))
            self.assertFalse(os.access(root / 'installed/nodes.html', os.X_OK))

    def test_update_and_storage_copy_do_not_interrupt_each_other(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            node = workbench_node.Node(root, restore=False)
            worker = Mock()
            worker.poll.return_value = None
            node.storage.jobs['copy'] = {'process': worker, 'pending': True}
            request = {'action': 'update-install', 'version': NEXT}
            try:
                with patch.object(update, 'start', return_value=worker) as start:
                    with self.assertRaisesRegex(ValueError, '正在复制'):
                        node.operate(request)
                    start.assert_not_called()
                    worker.poll.return_value = 0
                    with self.assertRaisesRegex(ValueError, '正在复制'):
                        node.operate(request)
                    node.storage.jobs.clear()
                    worker.poll.return_value = None
                    self.assertTrue(node.operate(request)['accepted'])
                    src = {'source': 'local', 'path': str(root / 'file.txt')}
                    dst = {'source': 'local', 'path': str(root / 'destination')}
                    with patch.object(node.storage, 'command', return_value=[]), \
                            patch.object(node.storage, 'start_copy') as start_copy:
                        with self.assertRaisesRegex(ValueError, '正在更新'):
                            node.storage.copy(src, dst, False)
                        start_copy.assert_not_called()
            finally:
                node.executor.shutdown()

    def test_invalid_status_does_not_replace_the_last_receipt_or_leave_a_partial_file(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'status.json'
            update.write_json(path, {'phase': 'ready'})
            with self.assertRaises(TypeError):
                update.write_json(path, {'phase': 'switching', 'error': object()})
            self.assertEqual(update.read_json(path), {'phase': 'ready'})
            self.assertEqual(list(path.parent.iterdir()), [path])

    def test_published_status_does_not_remove_a_new_file_at_the_old_temporary_name(self):
        def publish(source, target):
            os.replace(source, target)
            Path(source).write_bytes(b'next writer')

        with tempfile.TemporaryDirectory() as temp, patch('wevia_platform.replace_file', publish):
            target = Path(temp) / 'status.json'
            update.write_json(target, {'phase': 'ready'})
            self.assertEqual([p.read_bytes() for p in target.parent.iterdir() if p != target], [b'next writer'])

    def test_denied_temporary_write_does_not_retry_or_remove_an_existing_file(self):
        with tempfile.TemporaryDirectory() as temp:
            target = Path(temp) / 'SKILL.md'
            target.write_bytes(b'previous skill')
            with patch.object(Path, 'open', side_effect=PermissionError('denied')) as open_file:
                with self.assertRaises(PermissionError):
                    workbench_node.atomic(target, b'refreshed skill')
                open_file.assert_called_once_with('xb')
            self.assertEqual(target.read_bytes(), b'previous skill')

    def test_loopback_node_does_not_wait_for_dns_or_agent_discovery(self):
        with patch.object(socket, 'getfqdn', side_effect=AssertionError('Unexpected reverse DNS lookup')), \
                workbench_node.NodeServer(('127.0.0.1', 0), workbench_node.Handler) as server:
            self.assertEqual((server.server_name, server.server_port), server.server_address)
        with tempfile.TemporaryDirectory() as temp:
            node = workbench_node.Node(Path(temp), restore=False)
            release = threading.Event()

            def probe():
                if not release.wait(3):
                    raise AssertionError('Node startup blocked on an optional Agent probe')
                return False, True, False

            try:
                with patch.object(workbench_node, 'start_terminal_service'), patch.object(workbench_node, 'install_node_cli'), \
                        patch.object(workbench_node, 'refresh_agent_skills'), patch.object(node, 'detect_agents', side_effect=probe):
                    workbench_node.install_node_components(node)
                    self.assertIsNotNone(node.agent_probe_job)
                    release.set()
                    self.assertEqual(node.agent_probe_job.result(timeout=3), (False, True, False))
            finally:
                release.set()
                node.executor.shutdown()

    def test_node_health_skips_agent_discovery(self):
        with tempfile.TemporaryDirectory() as temp, ThreadingHTTPServer(
                ('127.0.0.1', 0), workbench_node.Handler) as service:
            node = service.node = workbench_node.Node(Path(temp), restore=False)
            (node.state / 'roost.out').write_text(f'roost is running! id: {ENDPOINT}\n')
            with patch.object(node, 'roost') as receiver, \
                    patch.object(node, 'probe_agents', side_effect=AssertionError('Agent discovery must not run')), \
                    patch.object(workbench_node, 'PORT', service.server_port):
                receiver.poll.return_value = None
                try:
                    with serving(service):
                        self.assertEqual(update.health(f'http://127.0.0.1:{service.server_port}'),
                                         {'protocol': 1, 'version': update.VERSION, 'endpoint': ENDPOINT,
                                          'state_id': workbench_node.state_id(node.state)})
                finally:
                    node.executor.shutdown()

    def test_slow_legacy_node_info_is_accepted(self):
        info = {'protocol': 1, 'version': '0.8.0', 'endpoint': ENDPOINT}

        class LegacyHandler(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path != '/api/node-info':
                    self.send_error(404)
                    return
                time.sleep(1)
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(info).encode())

            def log_message(self, *_):
                pass

        with http_server(LegacyHandler) as base:
            self.assertEqual(update.health(base), info)

    def test_update_uses_same_platform_id_as_node(self):
        self.assertEqual(update.target(), ARCH)

    @patch.object(update, 'VERSION', LEGACY_VERSION)
    def test_invalid_saved_pointer_falls_back_to_running_installation(self):
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            slot = 'v9.0.0-' + 'a' * 32
            app = state / 'updates/versions' / slot / 'app'
            app.mkdir(parents=True)
            (app / 'workbench_node.py').touch()
            pointer = state / 'updates/current.json'
            for invalid in ([], {'slot': slot, 'version': NEXT}):
                pointer.write_text(json.dumps(invalid))
                self.assertEqual(update.active_root(state), update.ROOT)
            manifest = app / 'wevia-release.json'
            manifest.write_text(json.dumps({'version': '9.1.0'}))
            self.assertEqual(update.active_root(state), update.ROOT)
            pointer.write_text(json.dumps({'slot': slot, 'version': '9.1.0'}))
            self.assertEqual(update.active_root(state), update.ROOT)
            pointer.write_text(json.dumps({'slot': slot, 'version': NEXT}))
            manifest.write_text(json.dumps({'version': NEXT}))
            self.assertEqual(update.active_root(state), app.parent)
            manifest.write_text(json.dumps({'version': NEXT, 'node_runtime': 'rust'}))
            self.assertEqual(update.active_root(state), update.ROOT)
            (app.parent / ('Wevia.exe' if os.name == 'nt' else 'wevia')).touch()
            self.assertEqual(update.active_root(state), app.parent)

    def test_source_start_restart_and_selected_native_alpha_use_their_own_layout(self):
        with tempfile.TemporaryDirectory() as folder:
            state = Path(folder)
            with patch.object(update, 'health', side_effect=[{}, {'protocol': 1, 'state_id': workbench_node.state_id(state)}]), \
                    patch.object(update.subprocess, 'Popen') as spawn:
                workbench_node.start(state)
                command = spawn.call_args.args[0]
                self.assertEqual(command[:6], [sys.executable, '-B', '-X', 'utf8', str(update.ROOT/'workbench_node.py'), 'serve'])
            (state / 'node.pid').write_text('123')
            with patch.object(update, 'health', return_value={'version': update.VERSION}), patch.object(update.time, 'sleep'), \
                    patch.object(update, 'wait_until', return_value=True), patch.object(update, 'verify_started'), \
                    patch.object(update.subprocess, 'Popen') as spawn:
                update.restart(state, 123)
                self.assertEqual(spawn.call_args.args[0], command)

            for selected, baseline, accepted in [('1.2.3-alpha.2', '1.2.2', True), ('1.2.3', '1.2.3-alpha.9', True),
                                                 ('1.2.3-alpha.1', '1.2.3', False), ('1.2.3-alpha.0', '1.2.2', False)]:
                slot = f'v{selected}-' + 'a'*32
                root = state / 'updates/versions' / slot
                (root/'app').mkdir(parents=True)
                launcher = root / ('Wevia.exe' if update.WINDOWS else 'wevia')
                launcher.touch()
                update.write_json(root/'app/wevia-release.json', {'version': selected, 'node_runtime': 'rust'})
                update.write_json(state/'updates/current.json', {'version': selected, 'slot': slot})
                with self.subTest(selected=selected), patch.object(update, 'VERSION', baseline):
                    self.assertEqual(update.active_root(state), root if accepted else update.ROOT)
                    if accepted:
                        self.assertEqual(update.installed_slot(state, root / 'app'), slot)
                        self.assertEqual(update.node_command(root, state)[0], str(launcher))
                        # A packaged rollback or restart calls from app/ itself.
                        self.assertEqual(update.node_command(root / 'app', state)[0], str(launcher))

            slot = 'v1.2.3-alpha.2-' + 'a'*32
            app = state / 'updates/versions' / slot / 'app'
            update.write_json(app/'wevia-release.json', {'version':'1.2.3', 'node_runtime':'rust'})
            update.write_json(state/'updates/current.json', {'version':'1.2.3', 'slot':slot})
            with patch.object(update, 'VERSION', '1.2.2'):
                self.assertEqual(update.active_root(state), update.ROOT)

    def test_trial_node_installs_shared_components_only_after_its_slot_is_committed(self):
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            slot = 'v9.0.0-' + 'f' * 32
            (state / 'updates/versions' / slot / 'app').mkdir(parents=True)
            server = Mock()
            server.node.state = state
            server.node.exit_requested = False
            server.trial_slot = update.installed_slot(state, state / 'updates/versions' / slot / 'app')
            with patch.object(workbench_node, 'install_node_components') as install:
                workbench_node.NodeServer.service_actions(server)
                install.assert_not_called()
                server.node.directory_tick.assert_not_called()
                update.write_json(state / 'updates/current.json', {'slot': slot, 'version': NEXT})
                workbench_node.NodeServer.service_actions(server)
                workbench_node.NodeServer.service_actions(server)
                install.assert_called_once_with(server.node)

    def test_trial_node_answers_legacy_health_without_activating_components(self):
        with tempfile.TemporaryDirectory() as directory, workbench_node.NodeServer(('127.0.0.1', 0), workbench_node.Handler) as server:
            server.trial_slot = 'v9.0.0-' + 'f' * 32
            server.node = Mock(state=Path(directory), csrf='test-token', exit_requested=False)
            server.node.receiver_status.return_value = (True, ENDPOINT)
            with patch.object(workbench_node, 'PORT', server.server_port):
                with serving(server, poll_interval=.02):
                    for method, path, status in [('GET', '/api/node-info', 200), ('GET', '/api/node-health', 200),
                                                 ('GET', '/api/nodes', 503), ('POST', '/api/nodes', 503)]:
                        with self.subTest(method=method, path=path):
                            connection = HTTPConnection('127.0.0.1', server.server_port, timeout=2)
                            try:
                                connection.request(method, path)
                                response = connection.getresponse()
                                self.assertEqual(response.status, status)
                                if status == 200:
                                    health = json.load(response)
                                    self.assertEqual((health['version'], health['endpoint']), (update.VERSION, ENDPOINT))
                            finally:
                                connection.close()
                    server.node.local.assert_not_called()
                    server.node.directory_tick.assert_not_called()

    def test_prune_keeps_current_previous_and_unrelated_folders(self):
        with tempfile.TemporaryDirectory() as directory:
            versions = Path(directory)
            current, previous, stale = ['v9.0.0-' + ch * 32 for ch in 'abc']
            for name in (current, previous, stale, 'personal'):
                (versions / name).mkdir()
            update.prune_slots(versions, {current, previous})
            self.assertEqual({item.name for item in versions.iterdir()}, {current, previous, 'personal'})

    def test_status_rechecks_after_worker_releases_lock(self):
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            folder = state / 'updates'
            folder.mkdir()
            update.write_json(folder / 'status.json', {'phase': 'checking'})
            with patch.object(update.fcntl, 'flock', side_effect=lambda *_:
                              update.write_json(folder / 'status.json', {'phase': 'available', 'latest': NEXT})):
                self.assertEqual(update.status(state), {'phase': 'available', 'latest': NEXT})

    @patch.object(update, 'VERSION', LEGACY_VERSION)
    def test_malformed_release_reports_terminal_error(self):
        for release in ([], {'tag_name': 'v' + NEXT, 'assets': None}):
            with self.subTest(release=release), tempfile.TemporaryDirectory() as directory:
                state = Path(directory)
                with patch.object(update, 'latest', return_value=(release, True)):
                    update.run(state, 'check', 123)
                self.assertEqual(update.status(state)['phase'], 'error')

    def test_rejects_downgrade_and_missing_platform(self):
        self.assertEqual(update.select({'tag_name':'v0.6.0'}, LEGACY_VERSION, 'linux-x86_64'), ('0.6.0', None))
        with self.assertRaisesRegex(ValueError, '平台'):
            update.select({'tag_name': f'v{NEXT}', 'assets': []}, LEGACY_VERSION, 'darwin-arm64')

    def test_rejects_changed_download_and_zip_traversal(self):
        with tempfile.TemporaryDirectory(prefix='wevia-update-check-') as directory:
            root = Path(directory)
            archive, release = release_fixture(root, 'linux-x86_64')
            asset = release['assets'][0]
            with patch.object(update, 'gh', return_value=subprocess.CompletedProcess([], 0)):
                update.download(NEXT, asset, archive, True)
                asset['digest'] = 'sha256:' + '0' * 64
                with self.assertRaisesRegex(ValueError, 'SHA-256'):
                    update.download(NEXT, asset, archive, True)
            with zipfile.ZipFile(archive, 'a') as output:
                output.writestr('../outside.py', '')
            with self.assertRaisesRegex(ValueError, '无效路径'):
                update.extract(archive, root / 'staged', NEXT, 'linux-x86_64')
            self.assertFalse((root / 'outside.py').exists())

    def test_candidate_second_stop_timeout_preserves_slot_and_avoids_competing_launch(self):
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            candidate = state / 'candidate'
            candidate.mkdir()
            (state / 'node.pid').write_text('101')
            child = Mock(pid=202)
            child.poll.return_value = None
            child.wait.side_effect = subprocess.TimeoutExpired('candidate', 10)
            with patch.object(update, 'health', return_value={'version': update.VERSION, 'endpoint': ENDPOINT}), \
                    patch.object(update.os, 'kill'), patch.object(update, 'wait_until', return_value=True), \
                    patch.object(update, 'launch_node', return_value=child) as launch, \
                    patch.object(update, 'verify_started', side_effect=RuntimeError('trial failed')):
                with self.assertRaisesRegex(RuntimeError, 'PID 202.*已保留'):
                    update.switch(state, 101, candidate, NEXT, 'slot')
            child.kill.assert_called_once()
            self.assertEqual(child.wait.call_count, 2)
            launch.assert_called_once()
            self.assertTrue(candidate.is_dir())

    def test_old_node_already_online_is_not_started_again(self):
        for old_exits in (False, True):
            with self.subTest(old_exits=old_exits), tempfile.TemporaryDirectory() as directory:
                state = Path(directory)
                candidate = state / 'candidate'
                candidate.mkdir()
                (state / 'node.pid').write_text('101')
                current = {'version': update.VERSION, 'endpoint': ENDPOINT}
                child = Mock(pid=202)
                child.poll.return_value = 2
                with patch.object(update, 'health', return_value=current), patch.object(update.os, 'kill'), \
                        patch.object(update, 'wait_until', return_value=old_exits), \
                        patch.object(update, 'launch_node', return_value=child) as launch, \
                        patch.object(update, 'verify_started', side_effect=RuntimeError('trial failed')):
                    with self.assertRaisesRegex(RuntimeError, '旧版节点[仍已]在线'):
                        update.switch(state, 101, candidate, NEXT, 'slot')
                self.assertEqual(launch.call_count, int(old_exits))
                self.assertFalse(candidate.exists())

    def test_stop_error_rechecks_child_and_restores_only_on_free_port(self):
        with tempfile.TemporaryDirectory() as directory, socket.socket() as listener:
            state = Path(directory)
            candidate = state / 'candidate'
            candidate.mkdir()
            pid_file = state / 'node.pid'
            pid_file.write_text('101')
            child = Mock(pid=202)
            child.poll.return_value = None
            child.terminate.side_effect = OSError('already exiting')
            def late_exit(timeout):
                child.poll.return_value = 1
                raise subprocess.TimeoutExpired('candidate', timeout)
            child.wait.side_effect = late_exit
            restored = Mock(pid=303)
            before = {'version': update.VERSION, 'endpoint': ENDPOINT}
            def verify(process, *args):
                if process is child:
                    pid_file.write_text('202')
                    raise RuntimeError('trial failed')
            with patch.object(update, 'health', side_effect=[before, {}]), patch.object(update.os, 'kill'), \
                    patch.object(update, 'PORT', free_port()), patch.object(update, 'wait_until', return_value=True), \
                    patch.object(update, 'launch_node', side_effect=[child, restored]) as launch, \
                    patch.object(update, 'verify_started', side_effect=verify) as verified:
                with self.assertRaisesRegex(RuntimeError, '已恢复旧版'):
                    update.switch(state, 101, candidate, NEXT, 'slot')
                self.assertEqual(launch.call_count, 2)
                self.assertIs(verified.call_args.args[0], restored)
            listener.bind(('127.0.0.1', 0))
            listener.listen()
            with patch.object(update, 'PORT', listener.getsockname()[1]), patch.object(update, 'health', return_value={}):
                with self.assertRaisesRegex(RuntimeError, '节点端口.*不可用'):
                    update.recovery_needed(pid_file, before, 101, 202)

    @unittest.skipUnless(os.name == 'posix', '原生 POSIX 进程切换')
    @patch.object(update, 'VERSION', LEGACY_VERSION)
    def test_posix_switch_and_rollback(self):
        for fail in (False, True):
            with self.subTest(fail=fail), tempfile.TemporaryDirectory(prefix='wevia-update-check-') as directory:
                root = Path(directory)
                state = root / 'state'
                state.mkdir()
                old = root / 'old'
                old.mkdir()
                (old / 'workbench_node.py').write_text(NODE)
                (old / 'wevia-release.json').write_text(json.dumps({**update.RELEASE, 'version': LEGACY_VERSION, 'node_runtime': 'legacy'}))
                port = free_port()
                health = update.health
                arch = update.target()
                archive, release = release_fixture(root, arch, fail)
                processes = []
                launch = update.launch_node
                def capture(*arguments):
                    child = launch(*arguments)
                    processes.append(child)
                    return child
                with patch.dict(os.environ, {'WEVIA_TEST_PORT': str(port)}), patch.object(update, 'ROOT', old), patch.object(update, 'PORT', port), \
                     patch.object(update, 'health', side_effect=lambda: health(f'http://127.0.0.1:{port}')), \
                     patch.object(update, 'launch_node', side_effect=capture), patch.object(update, 'latest', return_value=(release, True)), \
                     patch.object(update, 'gh', side_effect=lambda args, timeout: (
                         shutil.copyfile(archive, args[-1]) and subprocess.CompletedProcess(args, 0))):
                    try:
                        log = state / 'fixture.log'
                        with log.open('ab') as stream:
                            previous = update.launch_node(old, state, stream)
                        if not update.wait_until(update.health, 8):
                            if previous.poll() is None:
                                previous.send_signal(signal.SIGUSR1)
                                time.sleep(.2)
                            self.fail(f'Initial fixture health failed, exit={previous.poll()}, '
                                      f'pid_written={(state / "node.pid").is_file()}: {log.read_text(errors="replace")}')
                        update.run(state, 'check', previous.pid)
                        self.assertEqual(update.status(state)['phase'], 'available')
                        update.run(state, 'install', previous.pid, NEXT)
                        self.assertEqual(update.status(state)['phase'], 'error' if fail else 'complete')
                        expected = update.VERSION if fail else NEXT
                        self.assertTrue(update.wait_until(lambda: update.health().get('version') == expected, 5))
                        self.assertEqual(update.active_root(state) == old, fail)
                        self.assertEqual(len(list((state / 'updates/versions').iterdir())), 0 if fail else 1)
                        if fail:
                            self.assertIn('已恢复旧版', update.status(state)['message'])
                    finally:
                        for process in reversed(processes):
                            if process.poll() is None:
                                process.terminate()
                            try:
                                process.wait(timeout=5)
                            except subprocess.TimeoutExpired:
                                process.kill()
                                process.wait(timeout=5)

    @unittest.skipUnless(os.name == 'nt', '原生 Windows 进程切换')
    def test_windows_github_process_decodes_utf8(self):
        with tempfile.TemporaryDirectory(prefix='wevia-update-check-') as directory:
            root = Path(directory)
            output = root / 'emit.py'
            output.write_text('import sys\nsys.stdout.buffer.write(bytes.fromhex("e7bb87e59f9f"))\n')
            check_powershell(self, r'''
$ErrorActionPreference='Stop'
. $env:WEVIA_UPDATE_SCRIPT
$result=Invoke-WeviaUpdateGitHub $env:WEVIA_TEST_PYTHON ('"' + $env:WEVIA_TEST_EMIT + '"') 10
if ($result -cne '织域') { throw 'Unexpected UTF-8 decoding' }
''', {'WEVIA_UPDATE_SCRIPT': str(update.ROOT / 'wevia-update.ps1'),
      'WEVIA_TEST_PYTHON': sys.executable, 'WEVIA_TEST_EMIT': str(output)}, timeout=20)

    @unittest.skipUnless(os.name == 'nt', '验证 Windows HttpListener 连接中断')
    def test_windows_disconnected_response_does_not_abort_node(self):
        code = r'''
$ErrorActionPreference='Stop'
$tokens=$null; $parse=$null
$ast=[Management.Automation.Language.Parser]::ParseFile($env:WEVIA_TEST_NODE,[ref]$tokens,[ref]$parse)
$send=$ast.Find({param($item) $item -is [Management.Automation.Language.FunctionDefinitionAst] -and $item.Name -eq 'Send'},$false)
Invoke-Expression $send.Extent.Text
$utf8=[Text.Encoding]::UTF8
$token='fixture'
$stream=[pscustomobject]@{}
$stream | Add-Member ScriptMethod Write { throw [Net.HttpListenerException]::new(64) }
$response=[pscustomobject]@{StatusCode=0;ContentType='';Headers=@{};ContentLength64=0;OutputStream=$stream;closed=$false}
$response | Add-Member ScriptMethod Close { $this.closed=$true }
Send $response 200 'application/json' '{}'
if (!$response.closed) { throw 'Disconnected response was not closed' }
'''
        check_powershell(self, code, {'WEVIA_TEST_NODE': str(update.ROOT / 'workbench-node.ps1')}, timeout=20)

    @unittest.skipUnless(os.name == 'nt', '原生 Windows 进程切换')
    def test_windows_switch_and_rollback(self):
        for fail in (False, True):
            with self.subTest(fail=fail), tempfile.TemporaryDirectory(prefix='wevia-update-check-') as directory:
                root = Path(directory).resolve()
                legacy_windows_slot(root)
                (root / 'state').mkdir()
                _, release = release_fixture(root, 'windows-x86_64', fail)
                (root / 'release.json').write_text(json.dumps(release))
                check_powershell(self, WINDOWS_DRIVER, {
                    'WEVIA_TEST_ROOT': str(root), 'WEVIA_TEST_ORIGIN': f'http://127.0.0.1:{free_port()}',
                    'WEVIA_TEST_PHASE': 'error' if fail else 'complete'}, timeout=60)


class NativeSlotTest(unittest.TestCase):
    def test_native_slots_install_preserve_live_worker_and_restore_prior_pointer(self):
        self.verify_slot_updates([(NEXT, ''), ('9.0.1', 'identity'), ('9.0.2', 'pid'),
                                  ('9.0.3', 'legacy'), ('9.0.4', 'ingress')])

    def test_alpha_requires_opt_in_and_can_promote_to_its_stable_version(self):
        self.verify_slot_updates([(NEXT + '-alpha.1', ''), (NEXT, '')])

    def verify_slot_updates(self, updates):
        suffix = '.exe' if os.name == 'nt' else ''
        native = update.ROOT / 'terminal-prototype/target/release' / ('wevia' + suffix)
        if not native.is_file():
            self.skipTest('Build the native launcher first')
        name = 'Wevia.exe' if os.name == 'nt' else 'wevia'
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            state = root / 'state'
            versions = state / 'updates/versions'
            versions.mkdir(parents=True)
            app = root / 'app'
            app.mkdir()
            manifest = {**update.RELEASE, 'node_runtime': 'rust'}
            (app/'wevia-release.json').write_text(json.dumps(manifest))
            initial = root / name
            shutil.copy2(native, initial)
            # A native fixture supplies release metadata and ZIPs on every OS.
            # Its idle mode represents a worker still using a previous installation.
            source = Path(__file__).with_name('fixtures')/'native-update-release.rs'
            gh = root / ('gh' + suffix)
            subprocess.run(['rustc', str(source), '-o', str(gh)], check=True, capture_output=True)
            port = free_port()
            env = {**os.environ, 'HOME': str(root), 'USERPROFILE': str(root), 'LOCALAPPDATA': str(root),
                   'WEVIA_TEST_FIXTURES': str(root), 'WEVIA_LOOPBACK_PORT': str(port),
                   'WORKBENCH_TERMINAL_HOME': str(root/'terminal')}
            if os.name == 'nt':
                system = Path(os.environ['SYSTEMROOT'])/'System32'
                search = [root, system, system/'WindowsPowerShell/v1.0']
            else:
                search = [root, Path('/usr/bin'), Path('/bin')]
            env['PATH'] = os.pathsep.join(map(str, search))
            origin = f'http://127.0.0.1:{port}'
            pointer = state/'updates/current.json'
            kept = versions/('v8.0.0-' + 'a'*32)
            kept_app = kept/'app'
            kept_app.mkdir(parents=True)
            (kept_app/'wevia-release.json').write_text(json.dumps({**manifest, 'version': '8.0.0'}))
            shutil.copy2(gh, kept/name)
            pointer.write_text(json.dumps({'version': '8.0.0', 'slot': kept.name}))
            result = subprocess.run([str(initial), 'agent-install', '--workbench', '--state', str(state),
                                     '--agent', 'codex'], env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 23, result.stderr)
            self.assertEqual(result.stdout.splitlines(), ['agent-install', '--state', str(state),
                                                         '--agent', 'codex', '--workbench'])
            pointer.unlink()
            holder = subprocess.Popen([str(gh), 'hold', kept.name + '/app/relative-worker'], env=env,
                                      cwd=versions, stdin=subprocess.PIPE)
            # Each slot must bind the retained endpoint to its own loopback gateway,
            # even when remote SSH is paused. Windows can inherit a live old roost.
            pigeons = state / ('pigeons' + suffix)
            shutil.copy2(gh, pigeons)
            (state / 'ssh_ed25519').write_text('fixture')
            (state / 'receiver.json').write_text(json.dumps({'port': 22, 'enabled': False,
                                                              'member_gateway': True}))
            inherited = None
            try:
                if os.name == 'nt':
                    with (state / 'roost.out').open('wb') as log:
                        inherited = subprocess.Popen([str(pigeons), 'roost', '--ssh-port', '22'],
                                                     env=env, stdout=log)
                    (state / 'roost.pid').write_text(str(inherited.pid))
                    self.assertTrue(update.wait_until(lambda: (state / 'roost.out').stat().st_size, 5))
                subprocess.run([str(initial), 'start', '--state', str(state)], check=True,
                               env=env, timeout=35, capture_output=True)
                active = initial
                self.assertTrue(update.wait_until(lambda: update.health(origin).get('mesh_ingress'), 12))
                before = update.health(origin)
                self.assertEqual(before['endpoint'], 'a' * 64)
                if inherited is not None:
                    inherited.wait(timeout=5)
                # A candidate can report the same state and endpoint while still
                # forwarding to a dead listener inherited from the previous slot.
                (root / 'health-ingress.json').write_text(json.dumps({**before, 'version': '9.0.4',
                                                                      'mesh_ingress': False}))
                alpha = NEXT + '-alpha.1'
                for version, fault in updates:
                    broken = bool(fault)
                    env['WEVIA_TEST_TRIAL_FAILURE'] = fault
                    archive = root/'fixture.zip'
                    with zipfile.ZipFile(archive, 'w', zipfile.ZIP_DEFLATED) as out:
                        out.write(gh if broken else native, name)
                        runtime = 'legacy' if fault == 'legacy' else 'rust'
                        out.writestr('app/wevia-release.json', json.dumps({**manifest, 'version': version,
                                                                          'node_runtime': runtime}))
                        out.writestr('app/web/nodes.html', '<title>Node</title>')
                        for component in ('workbench', 'workbench-terminal'):
                            file = component + suffix
                            # The separate package test owns persistent terminal lifetimes.
                            out.write(gh, f'app/terminal-bin/{ARCH}/{file}')
                    asset = {'name': manifest['archives'][ARCH].format(version=version), 'size': archive.stat().st_size,
                             'digest': 'sha256:' + hashlib.sha256(archive.read_bytes()).hexdigest()}
                    (root/'release.json').write_text(json.dumps({'tag_name': 'v' + version, 'assets': [asset],
                                                                 'prerelease': version == alpha, 'draft': False}))
                    pid = (state/'node.pid').read_text().strip()
                    def perform(action):
                        return subprocess.run([str(active), '__update', action, str(state), pid, version],
                                              env=env, timeout=75, capture_output=True)
                    self.assertEqual(perform('check').returncode == 0, version != alpha)
                    if version != alpha:
                        self.assertEqual(update.status(state)['latest'], version)
                    result = perform('install')
                    self.assertEqual(result.returncode == 0, not broken, update.status(state))
                    self.assertEqual(update.status(state)['phase'], 'error' if broken else 'complete')
                    health = update.health(origin)
                    installed = alpha if version == alpha else NEXT
                    self.assertEqual(health['version'], installed)
                    self.assertEqual(health['state_id'], before['state_id'])
                    self.assertEqual(health['endpoint'], before['endpoint'])
                    self.assertTrue(health['mesh_ingress'])
                    self.assertFalse(json.loads((state / 'receiver.json').read_text())['enabled'])
                    self.assertIsNone(holder.poll())
                    self.assertTrue(kept.is_dir())
                    record = json.loads(pointer.read_text())
                    self.assertEqual(record['version'], installed)
                    if fault == 'legacy':
                        self.assertIn('安装包缺少 Rust 节点组件', update.status(state)['message'])
                        self.assertEqual((state/'node.pid').read_text().strip(), pid)
                        self.assertFalse(any(versions.glob('v' + version + '-*')))
                    elif broken:
                        self.assertIn('已恢复旧版', update.status(state)['message'])
                        self.assertTrue((root/('checked-' + fault)).is_file())
                        self.assertEqual(active.parent.name, record['slot'])
                        self.assertFalse(any(versions.glob('v' + version + '-*')))
                    active = versions/record['slot']/name
            finally:
                if inherited is not None and inherited.poll() is None:
                    inherited.kill()
                    inherited.wait(timeout=5)
                holder.stdin.close()
                holder.wait(timeout=5)
                subprocess.run([str(initial), 'stop', '--state', str(state)], env=env, timeout=60,
                               check=True, capture_output=True)
