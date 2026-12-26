"""Cross-platform Wevia peer node using OpenSSH and Pigeons."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
import getpass
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import re
import secrets
import shlex
import shutil
import signal
import socket
import sqlite3
import stat
from socketserver import TCPServer
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import webbrowser
import zipfile
from urllib.error import HTTPError
from urllib.request import urlopen
import wevia_capabilities as capabilities
import wevia_claude
import wevia_codex_probe
import wevia_directory as directory
import wevia_peer_control
import wevia_native_directory
import wevia_panel_events
import wevia_storage
import wevia_resources
import wevia_update
import wevia_manage
import wevia_loopback
from wevia_platform import ARCH, BACKGROUND, DETACHED, HOME, SUFFIX, WINDOWS, replace_file, shell_command, ssh_program, stop_marker

ROOT = Path(__file__).resolve().parent
WEB = ROOT / 'web' if (ROOT / 'web').is_dir() else ROOT
PORT = wevia_update.PORT
ORIGIN = f'http://127.0.0.1:{PORT}'
DEFAULT_STATE = HOME / 'pigeons'
VERSION = wevia_update.VERSION
PIGEONS_VERSION = 'v0.2.4'
RELEASE = 'https://github.com/n0-computer/pigeons/releases/download'
DIGESTS = {
    'windows-x86_64': '7ded7b7362e74d3c327596e9f8ad145d94bebfa9592fd0ce4de15014852e6b8b',
    'linux-x86_64': '15c2fce476e5ecb79c8f2034033eac5cb136fee0ab5ca5a51881cf55658514be',
    'linux-aarch64': '001ca075c06b94c80a358f942467438edbbb478ad708bb9506bff3e3d2f81d2a',
    'darwin-x86_64': '82bffa68083e244890956f5270bb7c0c699190f0628159bc53e39249cbb9d8e4',
    'darwin-aarch64': 'c5a30c55a177e09ba563a615dee8aa8690852cc1cb968bc6ff6971fed99dec38',
}
TERMINAL = 'terminal.ssh'
TERMINAL_SESSIONS = 'terminal.sessions'
TERMINAL_HOME = HOME / 'terminal'
TERMINAL_PROGRAM = TERMINAL_HOME / ('workbench-terminal' + SUFFIX)
SESSION_ID = re.compile(r'[0-9a-f]{16}')
AGENTS = {'agent.claude-code': 'claude', 'agent.codex': 'codex'}
CLI_NAME = 'workbench' + SUFFIX
NODE_CLI = Path('agent-bin') / CLI_NAME
CODEX_PROVIDER = wevia_codex_probe.PROVIDER
AGENT_SKILLS = {'claude-code': '.claude/skills', 'codex': '.agents/skills'}
SKILL_NAME = 'weviar'
LEGACY_SKILL_NAME = 'workbench-remote'
SKILL_MARKER = '<!-- Managed by Claude Workbench -->'
SKILL_TEMPLATE = ROOT / 'skills' / SKILL_NAME / 'SKILL.md'
ENDPOINT = re.compile(r'[a-f0-9]{64}')
USERNAME = re.compile(r'[A-Za-z0-9_][A-Za-z0-9_.-]{0,63}')
ANSI = re.compile(r'\x1b\[[0-?]*[ -/]*[@-~]')
ASSETS = {
    '/': ('nodes.html', 'text/html'),
    '/wevia-ui.css': ('wevia-ui.css', 'text/css'),
    '/nodes.css': ('nodes.css', 'text/css'),
    '/projects.js': ('projects.js', 'application/javascript'),
    '/console-ui.js': ('console-ui.js', 'application/javascript'),
    '/projects.css': ('projects.css', 'text/css'),
    '/nodes.js': ('nodes.js', 'application/javascript'),
    '/android-control.js': ('android-control.js', 'application/javascript'),
    '/storage.css': ('storage.css', 'text/css'),
    '/resources.css': ('resources.css', 'text/css'),
    '/storage.js': ('storage.js', 'application/javascript'),
    '/messages.js': ('messages.js', 'application/javascript'),
    '/agents.js': ('agents.js', 'application/javascript'),
    '/streaming-markdown.js': ('streaming-markdown.js', 'application/javascript'),
    '/ai-runtime.js': ('ai-runtime.js', 'application/javascript'),
    '/ai-runtime.css': ('ai-runtime.css', 'text/css'),
    '/agent-tools.js': ('agent-tools.js', 'application/javascript'),
    '/vendor/markdown-it.min.js': ('vendor/markdown-it.min.js', 'application/javascript'),
    '/agents.css': ('agents.css', 'text/css'),
    '/messages.css': ('messages.css', 'text/css'),
    '/management.js': ('management.js', 'application/javascript'),
}


def state_id(state):
    return hashlib.sha256(os.fsencode(os.path.normcase(state.resolve()))).hexdigest()


def stamp():
    return datetime.now(timezone.utc).isoformat()


def load(path, default):
    try:
        value = json.loads(path.read_text(encoding='utf-8-sig'))
        if type(value) is not type(default):
            raise ValueError('状态格式无效')
        return value
    except FileNotFoundError:
        return default
    except (UnicodeError, ValueError) as error:
        # Preserve corrupt user state before allowing a fresh registry to be written.
        damaged = path.with_name(f'{path.name}.invalid-{secrets.token_hex(4)}')
        try:
            path.rename(damaged)
        except OSError as move_error:
            print(f'{path}: {move_error}', file=sys.stderr)
        print(f'{path}: {error}', file=sys.stderr)
        return default


def atomic(path, value, executable=False):
    temporary = path.with_name(f'.{path.name}.{secrets.token_hex(8)}.tmp')
    # On Windows, tempfile may repeatedly retry a denied write when the directory still appears writable.
    stream = temporary.open('xb')
    try:
        with stream:
            stream.write(value)
        if executable:
            temporary.chmod(0o700)
        replace_file(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def save(path, value):
    atomic(path, (json.dumps(value, ensure_ascii=False) + '\n').encode())


def save_receiver(path, enabled, port):
    settings = load(path, {})
    settings.update(enabled=enabled, port=port)
    save(path, settings)


def peer_control_port(peer, default):
    port = peer.get('control_port')
    if port is None:
        return default
    if type(port) is not int or not 0 < port <= 65535:
        raise ValueError('设备控制端口无效。')
    return port


def peer_input(endpoint, user):
    if not isinstance(endpoint, str) or not ENDPOINT.fullmatch(endpoint):
        raise ValueError('请输入完整的 Pigeons 设备 ID。')
    if not isinstance(user, str) or not USERNAME.fullmatch(user):
        raise ValueError('请输入有效的 SSH 用户名。')


def available_cli(name):
    return shutil.which(name) or os.access(Path.home() / '.local/bin' / name, os.X_OK)


def agent_skill_file(agent):
    return Path.home() / AGENT_SKILLS[agent] / SKILL_NAME / 'SKILL.md'


def agent_invocation(state):
    command = str(state / NODE_CLI)
    return "& '" + command.replace("'", "''") + "'" if WINDOWS else shlex.quote(command)


def read_agent_skill(path):
    try:
        return path.read_text(encoding='utf-8-sig')
    except FileNotFoundError:
        return None


def managed_agent_skills(invocation, *, include_legacy=False):
    for agent in AGENT_SKILLS:
        path = agent_skill_file(agent)
        try:
            current = read_agent_skill(path)
            content = current
            if current is None and include_legacy:
                content = read_agent_skill(path.parent.with_name(LEGACY_SKILL_NAME) / 'SKILL.md')
        except (OSError, UnicodeError):
            continue
        # Earlier packages already wrote the state-specific CLI path into each command example.
        if content and SKILL_MARKER in content and any(line.startswith(invocation + ' ') for line in content.splitlines()):
            yield agent, path, current


def write_agent_skill(path, invocation, previous):
    source = SKILL_TEMPLATE.parent
    refs = sorted((source/'references').glob('*.md'))
    entry = SKILL_TEMPLATE.read_text(encoding='utf-8')
    names = {path.name for path in refs if path.is_file()}
    if not names or any(name not in names for name in re.findall(r'\]\(references/([^)]*)\)', entry)):
        raise ValueError('节点包缺少 Skill 参考文件')
    for relative in [Path(), Path('references'), *(p.relative_to(source) for p in refs), Path('SKILL.md')]:
        target = path.parent / relative
        try:
            metadata = target.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(metadata.st_mode) or getattr(metadata, 'st_file_attributes', 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT:
            raise ValueError(f'已存在用户链接，请保留或重命名后再接入：{target}')
    pending = []
    for template in [*refs, SKILL_TEMPLATE]:
        relative = template.relative_to(source)
        target = path.parent/relative
        old = previous if target == path else read_agent_skill(target)
        if old is not None and SKILL_MARKER not in old:
            raise ValueError(f'已存在用户文件，请保留或重命名后再接入：{target}')
        content = template.read_text(encoding='utf-8')
        if SKILL_MARKER not in content:
            raise ValueError('Skill 模板缺少托管标识')
        content = content.replace('__WORKBENCH_COMMAND__', invocation)
        if content != old:
            pending.append((target,content))
    for target,content in pending:
        target.parent.mkdir(parents=True, exist_ok=True)
        atomic(target,content.encode('utf-8'))


def refresh_agent_skills(state):
    invocation = agent_invocation(state)
    for agent, path, previous in managed_agent_skills(invocation, include_legacy=True):
        try:
            write_agent_skill(path, invocation, previous)
            if agent == 'claude-code':
                wevia_claude.install_user_mcp()
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            print(f'Agent Skill ({agent}): {error}', file=sys.stderr)


def save_agent_devices(state, peers):
    rows = []
    for peer in peers:
        if not peer.get('ssh_user'):
            continue
        node = (peer.get('result') or {}).get('node') or peer.get('last_node') or {}
        name = peer.get('name') or node.get('name') or peer['endpoint'][:12]
        fields = (peer['endpoint'], peer['ssh_user'], name, node.get('platform', ''),
                  ','.join(dict.fromkeys([TERMINAL, *(node.get('capabilities') or [])])))
        rows.append('\t'.join(re.sub(r'[\x00-\x1f\x7f-\x9f]', ' ', value) for value in fields))
    atomic(state / 'agent-devices.tsv', '\n'.join(rows).encode())


def install_node_cli(state):
    source = next((file for folder in ('terminal-bin', 'output/terminal')
                   if (file := ROOT / folder / ARCH / CLI_NAME).is_file()), None)
    if source is None:
        raise ValueError('节点包缺少此平台的 Workbench CLI。')
    data = source.read_bytes()
    command = state / NODE_CLI
    for destination in (command, CODEX_PROVIDER):
        destination.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        if not os.access(destination, os.X_OK) or destination.read_bytes() != data:
            atomic(destination, data, executable=True)
    binding = HOME / f'node-cli-{PORT}.json'
    value = {'command': str(command.resolve())}
    if load(binding, {}) != value:
        save(binding, value)


def start_terminal_service():
    for folder in ('terminal-bin', 'output/terminal'):
        source = ROOT / folder / ARCH / TERMINAL_PROGRAM.name
        if source.is_file():
            data = source.read_bytes()
            if not os.access(TERMINAL_PROGRAM, os.X_OK) or TERMINAL_PROGRAM.read_bytes() != data:
                TERMINAL_HOME.mkdir(parents=True, exist_ok=True, mode=0o700)
                try:
                    atomic(TERMINAL_PROGRAM, data, executable=True)
                except PermissionError:
                    # Windows can lock a running server image until its sessions finish.
                    if not WINDOWS or not os.access(TERMINAL_PROGRAM, os.X_OK):
                        raise
                    print('运行中的终端程序暂未替换，节点下次启动时重试。', file=sys.stderr)
            break
    if os.access(TERMINAL_PROGRAM, os.X_OK):
        subprocess.run([str(TERMINAL_PROGRAM), 'ensure'], timeout=6, check=True, **BACKGROUND)


def managed_program(state):
    program = state / 'managed' / f'workbench-terminal-{VERSION}{SUFFIX}'
    if os.access(program, os.X_OK):
        return program
    source = next((file for folder in ('terminal-bin', 'output/terminal')
                   if (file := ROOT / folder / ARCH / TERMINAL_PROGRAM.name).is_file()), None)
    if source is not None:
        program.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        atomic(program, source.read_bytes(), executable=True)
    return program


def terminal_command(peer, operation, session_id=''):
    target = ((peer.get('result') or {}).get('node') or {}).get('platform')
    tail = f' {session_id}' if session_id else ''
    if target == 'windows':
        call = "& (Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'ClaudeWorkbench\\terminal\\workbench-terminal.exe')"
        return f'powershell.exe -NoLogo -NoProfile -NonInteractive -Command "{call} {operation}{tail}"'
    if target in ('linux', 'darwin'):
        return f'exec "$HOME/.local/share/claude-workbench/terminal/workbench-terminal" {operation}{tail}'
    raise ValueError('未识别对端终端平台，请重新探测设备。')


class Node:
    def __init__(self, state, restore=True, workbench=False):
        self.state = state
        self.workbench = workbench
        state.mkdir(parents=True, exist_ok=True, mode=0o700)
        self.registry = state / 'nodes.json'
        self.peers = {}
        for entry in load(self.registry, []):
            try:
                peer_input(entry['endpoint'], entry['ssh_user'])
                entry['name'] = directory.name(entry.get('name', ''))
                for field in ('result', 'last_node'):
                    if not isinstance(entry.get(field), dict):
                        entry[field] = None
                node_info = (entry['result'] or {}).get('node') or entry['last_node']
                if node_info:
                    try:
                        directory.record({**node_info, 'id': entry['endpoint'], 'revision': 0})
                        entry['last_node'] = node_info
                    except (TypeError, ValueError):
                        entry['result'] = entry['last_node'] = None
                if 'last_resources' in entry:
                    entry['last_resources'] = wevia_resources.valid_snapshot(entry['last_resources'])
                if entry['result'] and 'resources' in entry['result']:
                    entry['result']['resources'] = wevia_resources.valid_snapshot(entry['result']['resources'])
                checked = entry.get('last_checked')
                if checked is not None:
                    try:
                        when = datetime.fromisoformat(checked)
                        if when.tzinfo is None:
                            entry['last_checked'] = None
                    except (TypeError, ValueError):
                        entry['last_checked'] = None
                self.peers[entry['endpoint']] = entry
            except (KeyError, TypeError, ValueError) as error:
                print(f'{self.registry}: {error}', file=sys.stderr)
        self.directory_file = state / 'directory.json'
        self.directory = {}
        directory.merge(self.directory, load(self.directory_file, [])[:directory.LIMIT])
        self.device_file = state / 'device.json'
        self.device = load(self.device_file, {})
        if not isinstance(self.device.get('endpoint'), str) or not ENDPOINT.fullmatch(self.device['endpoint']):
            self.device.pop('endpoint', None)
        try:
            self.device['name'] = directory.name(self.device.get('name', ''))
        except ValueError:
            self.device.pop('name', None)
        if restore and not self.device.get('endpoint'):
            previous = directory.recover_endpoint(state / 'roost.out', Path.home() / '.ssh/pigeons_ed25519.pub')
            if previous:
                self.device['endpoint'] = previous
                save(self.device_file, self.device)
        self._directory_dirty = directory.merge(self.directory, [
            {**entry['last_node'], 'id': endpoint, 'revision': 0}
            for endpoint, entry in self.peers.items() if entry.get('last_node')
        ][:directory.LIMIT], self.device.get('endpoint'))
        self._native_directory = wevia_native_directory.open_directory(self.directory)
        self._directory_snapshot = None
        self.exchange_at = 0
        self.update_job = None
        self.management_power = None
        self.management_port = None
        self.exit_requested = False
        self.claude_at = 0
        self.claude_job = None
        self.claude_discovery = wevia_claude.report('正在检测 Claude Code')
        self.receiver = state / 'receiver.json'
        self.binary = state / ('pigeons' + SUFFIX)
        self.versioned_binary = state / f'pigeons-{PIGEONS_VERSION}{SUFFIX}'
        if WINDOWS and self.versioned_binary.is_file():
            self.binary = self.versioned_binary
        self.transport_version = None
        self.identity = state / 'ssh_ed25519'
        self.roost = None
        receiver = load(self.receiver, {})
        port = receiver.get('port', 22)
        self.listen_port = port if type(port) is int and 1 <= port <= 65535 else 22
        self.receiver_enabled = restore and receiver.get('enabled') is True
        self.receiver_retry = 0
        self.receiver_backoff = 2
        self.roost_identity = None
        self.jobs = {}
        self.pending_checks = {}
        self.control = None
        self.message = ''
        self.csrf = secrets.token_urlsafe(32)
        self.lock = threading.RLock()
        self.install_lock = threading.Lock()
        self.codex_probe_until = 0
        self.agent_probe_job = None
        self.codex_available = False
        self.terminal_available = False
        self.claude_available = False
        self.component_lock = threading.Lock()
        self.component_tunnels = {}
        self.peer_control = wevia_peer_control.Pool()
        self.windows_control = wevia_peer_control.SourcePool(windows=True)
        self.panel_events = wevia_panel_events.PanelEvents(self)
        self.executor = ThreadPoolExecutor(max_workers=5, thread_name_prefix='node')
        self.storage = wevia_storage.Storage(self)
        self.management_snapshot = wevia_manage.system.ManagementSnapshots(self)
        if restore and WINDOWS:
            from wevia_windows_process import ExistingReceiver
            try:
                self.roost = ExistingReceiver(int((state / 'roost.pid').read_text()), self.binary)
            except (OSError, ValueError):
                pass
        if self.receiver_enabled and self.roost is None:
            self.control = self.executor.submit(self.start_receiver, self.listen_port)

    def save_peers(self):
        peers = list(self.peers.values())
        save(self.registry, peers)
        save_agent_devices(self.state, peers)

    def directory_snapshot(self, local=None, incoming=None, direct=None):
        with self.lock:
            local = local or self.local()
            owner = local['endpoint'] or self.device.get('endpoint', '')
            if local['endpoint'] and owner != self.device.get('endpoint'):
                device = {**self.device, 'endpoint': owner}
                save(self.device_file, device)
                self.device = device
            if self._native_directory is not None:
                protected = ([ep for ep, peer in self.peers.items() if peer.get('last_node')]
                             if incoming is not None or direct is not None else [])
                snap = self._native_directory.apply(local, owner, protected, incoming, direct)
                if snap is not None:
                    rows = tuple(snap['rows'])
                    self.directory = {row['id']: row for row in rows}
                    self._directory_snapshot = rows, snap['digest']
                    self._directory_dirty |= snap['changed']
                return self._persist_directory_snapshot()
            # Validate the batch before changing the local record or its cached snapshot.
            if incoming is not None:
                directory.check_batch(incoming)
            changed = directory.publish(self.directory, {**local, 'endpoint': owner})
            protected = {ep for ep, peer in self.peers.items() if peer.get('last_node')}
            if incoming is not None:
                # Peers verified over this device's SSH connection take precedence over gossip.
                changed |= directory.merge(self.directory, incoming, owner, protected)
            if direct is not None:
                identifier, node = direct
                snapshots = {}
                directory.merge(snapshots, incoming or [])
                current = self.directory.get(identifier, {})
                authenticated = directory.record({**node, 'id': identifier,
                    'revision': snapshots.get(identifier, current).get('revision', 0)})
                if current != authenticated:
                    if not current and len(self.directory) >= directory.LIMIT:
                        candidates = (ep for ep in self.directory if ep != owner and ep not in protected)
                        oldest = min(candidates, key=lambda ep: (self.directory[ep]['revision'], ep), default=None)
                        if oldest is not None:
                            del self.directory[oldest]
                    if current or len(self.directory) < directory.LIMIT:
                        self.directory[identifier] = authenticated
                        changed = True
                # A trusted peer can remember our old revision after state restoration.
                own = self.directory.get(owner)
                echo = snapshots.get(owner)
                if own and echo and own['revision'] <= echo['revision'] < 9_007_199_254_740_990 and (
                        own['revision'] < echo['revision'] or own != echo):
                    self.directory[owner] = {**own, 'revision': echo['revision'] + 1}
                    changed = True
            if changed or self._directory_snapshot is None:
                rows = tuple(self.directory[key] for key in sorted(self.directory))
                # Records are replaced, never edited in place. The digest and
                # the rows it describes stay paired across concurrent probes.
                self._directory_snapshot = rows, directory.digest(rows)
                self._directory_dirty |= changed
            return self._persist_directory_snapshot()

    def _persist_directory_snapshot(self):
        if self._directory_dirty:
            save(self.directory_file, self._directory_snapshot[0])
            self._directory_dirty = False
        return self._directory_snapshot

    def directory_rows(self, local=None, incoming=None, direct=None):
        rows, _ = self.directory_snapshot(local, incoming, direct)
        return list(rows)

    def directory_tick(self):
        self.storage.reap()
        with self.lock:
            self.receive()
            self.peer_control.reap()
            self.windows_control.reap()
            now = time.monotonic()
            if self.receiver_enabled and self.control is None and now >= self.receiver_retry:
                if self.roost is None or self.roost.poll() is not None:
                    self.receiver_retry = now + self.receiver_backoff
                    self.receiver_backoff = min(60, self.receiver_backoff * 2)
                    self.control = self.executor.submit(self.start_receiver, self.listen_port)
            if self.claude_job is not None and self.claude_job.done():
                try:
                    self.claude_discovery = self.claude_job.result()
                except Exception as error:
                    print(f'Claude Code discovery: {error}', file=sys.stderr)
                    self.claude_discovery = wevia_claude.report('Claude Code 检测失败')
                self.claude_job = None
                self.exchange_at = 0
            if self.claude_job is None and now >= self.claude_at:
                self.claude_at = now + 60
                self.claude_job = self.executor.submit(self.discover_claude)
            if now < self.exchange_at:
                return
            self.exchange_at = now + 20
            # A headless receiver must have a fresh sample before its next peer probe.
            if self.receiver_enabled:
                wevia_resources.sampler.snapshot()
            before = datetime.now(timezone.utc) - timedelta(seconds=20)
            ordered = sorted(self.peers.values(), key=lambda peer: peer.get('last_checked') or '')
            for entry in ordered:
                checked = entry.get('last_checked')
                if not checked or datetime.fromisoformat(checked) < before:
                    self.start_check(entry, queue=True)

    def discover_claude(self):
        return wevia_claude.discover(self.state.parent / 'claude-console', managed_program(self.state), node_state=self.state, cached=True)

    def install_agent(self, agent):
        if not isinstance(agent, str) or agent not in AGENT_SKILLS:
            raise ValueError('请选择 Claude Code 或 Codex。')
        path = agent_skill_file(agent)
        previous = read_agent_skill(path)
        if previous is not None and SKILL_MARKER not in previous:
            raise ValueError(f'已存在同名 Skill，请保留或重命名后再接入：{path}')
        install_node_cli(self.state)
        save_agent_devices(self.state, self.peers.values())
        if agent == 'claude-code':
            wevia_claude.install_user_mcp()
        write_agent_skill(path, agent_invocation(self.state), previous)
        return {'accepted': True, 'skill': str(path)}

    def setup_transport(self):
        with self.install_lock:
            if self.transport_version is None and self.binary.is_file():
                try:
                    result = subprocess.run([str(self.binary), 'version'], capture_output=True, text=True,
                                            stdin=subprocess.DEVNULL, timeout=5, **BACKGROUND)
                    self.transport_version = result.stdout.strip() if result.returncode == 0 else ''
                except (OSError, subprocess.SubprocessError):
                    self.transport_version = ''
            if self.transport_version != f'pigeons {PIGEONS_VERSION}' or not self.binary.is_file():
                machine = platform.machine().lower()
                machine = {'arm64': 'aarch64', 'amd64': 'x86_64'}.get(machine, machine)
                # Upstream 0.2.4 ships one Windows executable, supported by Windows on Arm's x64 emulator.
                if WINDOWS and machine == 'aarch64':
                    machine = 'x86_64'
                target = f'{platform.system().lower()}-{machine}'
                if target not in DIGESTS:
                    raise ValueError(f'此平台缺少对应的 Pigeons 安装包（{target}）。')
                suffix = 'zip' if WINDOWS else 'tar.gz'
                artifact = f'pigeons-{PIGEONS_VERSION}-{target}.{suffix}'
                with urlopen(f'{RELEASE}/{PIGEONS_VERSION}/{artifact}', timeout=25) as response:
                    content = response.read(32 * 1024 * 1024 + 1)
                if hashlib.sha256(content).hexdigest() != DIGESTS[target]:
                    raise ValueError('官方 Pigeons 安装包的 SHA-256 不一致。')
                with tempfile.TemporaryFile() as stream:
                    stream.write(content)
                    stream.seek(0)
                    if WINDOWS:
                        with zipfile.ZipFile(stream) as archive:
                            entries = [item for item in archive.namelist() if Path(item).name == 'pigeons.exe']
                            if len(entries) != 1:
                                raise ValueError('安装包中找不到唯一的 Pigeons 程序。')
                            destination = self.versioned_binary if self.binary.exists() else self.binary
                            atomic(destination, archive.read(entries[0]), executable=True)
                            self.binary = destination
                    else:
                        with tarfile.open(fileobj=stream, mode='r:gz') as archive:
                            entries = [item for item in archive.getmembers() if item.isfile() and Path(item.name).name == 'pigeons']
                            if len(entries) != 1:
                                raise ValueError('安装包中找不到唯一的 Pigeons 程序。')
                            with archive.extractfile(entries[0]) as executable:
                                atomic(self.binary, executable.read(), executable=True)
                self.transport_version = f'pigeons {PIGEONS_VERSION}'
            if not self.identity.is_file():
                subprocess.run(
                    [ssh_program('ssh-keygen'), '-q', '-t', 'ed25519', '-N', '', '-C', 'Claude-Workbench', '-f', str(self.identity)],
                    stdin=subprocess.DEVNULL, capture_output=True, check=True, timeout=10, **BACKGROUND,
                )

    def set_disabled_port(self, port):
        save_receiver(self.receiver, False, port)
        self.listen_port = port

    def start_receiver(self, port):
        if self.roost and self.roost.poll() is None:
            if self.listen_port == port:
                return
            raise ValueError('请先停止接入再更改 SSH 端口。')
        if self.roost is not None:
            self.close_receiver()
        try:
            with socket.create_connection(('127.0.0.1', port), timeout=3):
                pass
        except OSError:
            raise ValueError(f'本机 127.0.0.1:{port} 没有可连接的 SSH 服务。') from None
        self.setup_transport()
        with (self.state / 'roost.out').open('wb') as log:
            self.roost = subprocess.Popen(
                [str(self.binary), 'roost', '--ssh-port', str(port)],
                stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, **BACKGROUND,
            )
        if WINDOWS:
            atomic(self.state / 'roost.pid', str(self.roost.pid).encode())
        self.listen_port = port
        for _ in range(60):
            if self.receiver_status()[1]:
                self.receiver_enabled = True
                self.receiver_backoff = 2
                save_receiver(self.receiver, True, port)
                return
            if self.roost.poll() is not None:
                break
            time.sleep(.1)
        self.close_receiver()
        raise RuntimeError('Pigeons 尚未报告节点 ID，请查看 roost.out。')

    def close_receiver(self):
        if self.roost is None:
            return
        if self.roost.poll() is None:
            self.roost.terminate()
            try:
                self.roost.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.roost.kill()
                self.roost.wait()
        if hasattr(self.roost, 'close'):
            self.roost.close()
        self.roost = None

    def stop_receiver(self):
        self.receiver_enabled = False
        self.close_receiver()
        if WINDOWS:
            (self.state / 'roost.pid').unlink(missing_ok=True)
        self.set_disabled_port(self.listen_port)

    def detect_agents(self):
        def responds(command):
            try:
                return subprocess.run(command, stdin=subprocess.DEVNULL, capture_output=True,
                                      timeout=3, **BACKGROUND).returncode == 0
            except (OSError, subprocess.SubprocessError):
                return False

        try:
            codex = wevia_codex_probe.ready(CODEX_PROVIDER)
        except (OSError, subprocess.SubprocessError) as error:
            print(f'Codex 能力探测失败：{error}', file=sys.stderr)
            codex = False
        import wevia_console
        state = Path(os.environ.get('WEVIA_CLAUDE_STATE') or self.state.parent/'claude-console').resolve()
        try:
            health = wevia_console.health(state, timeout=.5)
            claude = isinstance(health, dict) and all(health.get(k) == v for k,v in {
                'app':capabilities.CAPABILITIES[capabilities.CLAUDE]['application'],
                'owner':getpass.getuser(), 'version':VERSION, 'root':str(ROOT), 'state':str(state)
            }.items())
        except (OSError, RuntimeError, ValueError):
            claude = False
        return (codex,
                os.access(TERMINAL_PROGRAM, os.X_OK) and responds([str(TERMINAL_PROGRAM), 'ping']),
                claude)

    def probe_agents(self):
        with self.lock:
            if self.agent_probe_job and self.agent_probe_job.done():
                try:
                    self.codex_available, self.terminal_available, self.claude_available = self.agent_probe_job.result()
                except Exception as error:
                    print(f'节点能力探测失败：{error}', file=sys.stderr)
                self.agent_probe_job = None
                self.codex_probe_until = time.monotonic() + 5
            if not self.agent_probe_job and time.monotonic() >= self.codex_probe_until:
                self.agent_probe_job = self.executor.submit(self.detect_agents)

    def receiver_status(self):
        running = self.roost is not None and self.roost.poll() is None
        if not running:
            return False, ''
        if not self.roost_identity or self.roost_identity[0] is not self.roost:
            process = self.roost
            endpoint = directory.roost_endpoint(self.state / 'roost.out')
            if endpoint:
                self.roost_identity = process, endpoint
            return True, endpoint
        return True, self.roost_identity[1]

    def local(self):
        running, endpoint = self.receiver_status()
        key = self.identity.with_suffix('.pub')
        offers = load(self.state / 'providers.json', [])
        capabilities = [wevia_manage.CAPABILITY, TERMINAL] if endpoint else [wevia_manage.CAPABILITY]
        self.probe_agents()
        if self.terminal_available:
            capabilities.append(TERMINAL_SESSIONS)
        capabilities.extend([item for item in AGENTS if item != 'agent.claude-code' and
                             item in offers and available_cli(AGENTS[item])])
        if self.codex_available:
            if 'agent.codex' not in capabilities:
                capabilities.append('agent.codex')
            capabilities.append('agent.codex.delegate')
        if self.claude_available and self.claude_discovery['ready']:
            if 'agent.claude-code' not in capabilities:
                capabilities.append('agent.claude-code')
            capabilities.append('agent.claude-code.console')
            if self.claude_discovery.get('native_history'):
                capabilities.append('agent.claude-code.history')
        return {
            'protocol': 1, 'endpoint': endpoint, 'name': self.device.get('name') or socket.gethostname(),
            'platform': platform.system().lower(), 'version': VERSION, 'capabilities': capabilities,
            'mode': 'workbench' if self.workbench else 'node',
            'running': running, 'ssh_port': self.listen_port,
            'ssh_public_key': key.read_text().strip() if key.is_file() else '',
        }

    def ssh_command(self, endpoint, user):
        peer_input(endpoint, user)
        self.setup_transport()
        config = self.state / f'peer-{endpoint}-{user}.conf'
        proxy = f'"{self.binary.as_posix()}" fly --stdio {endpoint}' if WINDOWS else shlex.join([str(self.binary), 'fly', '--stdio', endpoint])
        text = f'''Host peer
    HostName {endpoint}
    HostKeyAlias pigeons-{endpoint}
    User {user}
    ProxyCommand {proxy}
    IdentityFile "{self.identity.as_posix()}"
    UserKnownHostsFile "{(self.state / 'known_hosts').as_posix()}"
    IdentitiesOnly yes
    BatchMode yes
    StrictHostKeyChecking accept-new
    ConnectTimeout 22
    ServerAliveInterval 15
    ServerAliveCountMax 2
'''
        payload = text.encode()
        try:
            current = config.read_bytes()
        except FileNotFoundError:
            current = None
        if current != payload:
            atomic(config, payload)
        return [ssh_program('ssh'), '-F', str(config), '-tt', 'peer']

    def control_request(self, endpoint, user, path, data=None, *, timeout=30, pairing=None, native=None):
        with self.lock:
            peer = self.peers.get(endpoint)
            if not peer or peer['ssh_user'] != user:
                raise ValueError('设备配对已变化。')
            identity = self.storage.peer_connection(endpoint, peer)
            if pairing is not None and pairing != identity:
                raise ValueError('设备配对已变化。')
            port = peer_control_port(peer, PORT)
            report = (peer.get('result') or {}).get('node') or peer.get('last_node') or {}
            pool = self.peer_control
            if report.get('platform') == 'windows':
                if path != '/api/node-manage' or wevia_peer_control.WINDOWS_PIPE not in report.get('capabilities', []):
                    raise ValueError('对端未提供兼容的 Windows 账户验证管理中继，请升级后重新探测。')
                pool = self.windows_control
            generation = identity if port == PORT else f'{identity}:{port}'
            channel = pool.channel((endpoint, user, generation))
        command = native if native is not None else lambda: self.ssh_command(endpoint, user)
        return channel.request(command, port, path, data, timeout=timeout)

    def probe(self, endpoint, user):
        native = self.ssh_command(endpoint, user)
        start = time.monotonic()
        with self.lock:
            peer = self.peers.get(endpoint, {})
            report = (peer.get('result') or {}).get('node') or peer.get('last_node') or {}
            fallback_port = peer_control_port(peer, 18769)
        shared_control = report.get('platform') != 'windows'
        if shared_control:
            try:
                status, value, route = self.control_request(endpoint, user, '/api/node-info', native=native)
            except (OSError, wevia_peer_control.ConnectionLost):
                shared_control = False
        if not shared_control:
            status, value, route = self.probe_legacy(native, fallback_port)
        return self.probe_result(native, endpoint, user, start, status, value, route, shared_control)

    def probe_legacy(self, native, port):
        command = [
            *native[:-2], '-n', '-T', 'peer',
            f'curl --fail --silent --show-error --noproxy 127.0.0.1 --max-time 5 http://127.0.0.1:{port}/api/node-info',
        ]
        result = subprocess.run(command, capture_output=True, timeout=30, env={**os.environ, 'RUST_LOG': 'iroh=debug'}, **BACKGROUND)
        if result.returncode == 255:
            raise RuntimeError('SSH 握手或登录失败，请检查对端接入和公钥授权。')
        paths = re.findall(r'iroh::_events::path::selected:[^\r\n]*?network_path=(Ip|Relay)\(', ANSI.sub('', result.stderr.decode(errors='replace')))
        try:
            value = json.loads(result.stdout) if result.returncode == 0 else {}
        except ValueError:
            value = {}
        route = {'Ip': 'direct', 'Relay': 'relay'}.get(paths[-1], '') if paths else ''
        return (200 if result.returncode == 0 else 502), value, route

    def probe_result(self, native, endpoint, user, start, status, value, route, shared_control):
        node = None
        message = 'SSH 已连接，未收到节点服务信息。'
        if status == 200:
            try:
                if value['protocol'] == 1 and value['endpoint'] == endpoint:
                    record = directory.record({**value, 'id': endpoint, 'revision': 0})
                    node = {key: record[key] for key in ('name', 'platform', 'capabilities')}
                    node['version'] = value.get('version') if isinstance(value.get('version'), str) else ''
                    message = ''
                    if value.get('control_version') == 1:
                        windows = node['platform'] == 'windows'
                        supported = (wevia_peer_control.WINDOWS_PIPE in node['capabilities'] if windows else
                                     shared_control or wevia_peer_control.UNIX_RELAY in node['capabilities'])
                        if supported:
                            node['control_version'] = 1
                        else:
                            message = 'SSH 已连接，仅能探测。对端未提供兼容的账户验证管理中继。'
                else:
                    message = '节点协议或设备 ID 不匹配。'
            except (TypeError, KeyError, ValueError):
                pass
        shared = None
        if shared_control and node is not None and value.get('directory_version') == 1:
            try:
                with self.lock:
                    rows, digest = self.directory_snapshot()
                    if value.get('directory_digest') == digest:
                        # Only these two revisions participate in direct verification.
                        shared = [self.directory[key] for key in (endpoint, self.device.get('endpoint'))
                                  if key in self.directory]
                if shared is None:
                    code, data, _ = self.control_request(endpoint, user, '/api/directory',
                        {'recipient': endpoint, 'devices': rows}, native=native)
                    if code != 200:
                        raise ValueError('对端未返回有效目录。')
                    shared = self.directory_response(data, endpoint)
            except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError, wevia_peer_control.ConnectionLost) as error:
                message = f'SSH 已连接，共享目录未同步：{error}'
        return {
            'ssh_connected': True, 'route': route,
            'node': node, 'message': message, 'elapsed_ms': round(1000 * (time.monotonic() - start)),
            'ssh_command': shell_command(native), 'directory': shared,
            **({'resources': sample} if node is not None and
               (sample := wevia_resources.valid_snapshot(value.get('resources'))) is not None else {}),
        }

    @staticmethod
    def directory_response(data, endpoint):
        if (data['endpoint'] == endpoint and isinstance(data['devices'], list)
                and len(data['devices']) <= directory.LIMIT):
            return data['devices']
        raise ValueError('对端未返回有效目录。')

    def launch_terminal(self, command):
        if WINDOWS:
            from wevia_windows_process import desktop_session
            launched = desktop_session()
            if launched:
                subprocess.Popen(command, creationflags=subprocess.CREATE_NEW_CONSOLE)
            return {'accepted': True, 'launched': launched, 'ssh_command': shell_command(command)}
        launcher = None
        if sys.platform == 'darwin':
            script = 'on run argv\n tell application "Terminal"\n do script item 1 of argv\n activate\n end tell\nend run'
            launcher = ['osascript', '-e', script, shlex.join(command)]
        elif os.environ.get('DISPLAY') or os.environ.get('WAYLAND_DISPLAY'):
            for name, flag in (
                ('x-terminal-emulator', '-e'), ('gnome-terminal', '--'),
                ('konsole', '-e'), ('xterm', '-e'),
            ):
                if executable := shutil.which(name):
                    launcher = [executable, flag, *command]
                    break
        if launcher is not None:
            subprocess.Popen(launcher, start_new_session=True, stdin=subprocess.DEVNULL,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return {'accepted': True, 'launched': launcher is not None, 'ssh_command': shlex.join(command)}

    def terminal_operation(self, peer, action, session_id, *, legacy=False):
        operation = action.removeprefix('terminal-')
        if operation in ('attach', 'close') and (not isinstance(session_id, str) or not SESSION_ID.fullmatch(session_id)):
            raise ValueError('终端会话 ID 无效。')
        if peer is None:
            command = [str(TERMINAL_PROGRAM), operation] + ([session_id] if session_id else [])
        else:
            node = (peer.get('result') or {}).get('node') or {}
            if TERMINAL_SESSIONS not in node.get('capabilities', []):
                raise ValueError('对端尚未公布终端会话服务。请更新对端并重新探测。')
            if not legacy and operation != 'attach' and node.get('control_version') == 1:
                params = {'session_id': session_id} if operation == 'close' else {}
                with self.lock:
                    current = self.peers.get(peer['endpoint'])
                    if current is None or current['ssh_user'] != peer['ssh_user']:
                        raise ValueError('设备配对已变化。')
                    pairing = self.storage.peer_connection(peer['endpoint'], current)
                return wevia_manage.invoke(self, peer['endpoint'], action, params, pairing)
            ssh = self.ssh_command(peer['endpoint'], peer['ssh_user'])
            remote = terminal_command(peer, operation, session_id)
            command = [*ssh, remote] if operation == 'attach' else [*ssh[:-2], '-n', '-T', 'peer', remote]
        if operation == 'attach':
            return self.launch_terminal(command)
        result = subprocess.run(command, capture_output=True, timeout=30, encoding='utf-8', errors='replace', **BACKGROUND)
        if result.returncode:
            raise ValueError(result.stderr.strip() or '终端会话服务无响应。')
        return {'sessions': json.loads(result.stdout)} if operation == 'list' else (
            {'session': json.loads(result.stdout)} if operation == 'new' else {'accepted': True})

    def start_check(self, entry, queue=False):
        endpoint = entry['endpoint']
        if endpoint in self.jobs:
            return
        if len(self.jobs) < 4:
            self.pending_checks.pop(endpoint, None)
            self.jobs[endpoint] = self.executor.submit(self.probe, endpoint, entry['ssh_user'])
        elif queue:
            self.pending_checks[endpoint] = None

    def receive(self):
        changed = False
        for endpoint, future in list(self.jobs.items()):
            if not future.done():
                continue
            del self.jobs[endpoint]
            entry = self.peers[endpoint]
            entry['last_checked'] = stamp()
            try:
                entry['result'] = result = future.result()
                if result.get('node'):
                    entry['last_node'] = result['node']
                if result.get('resources'):
                    entry['last_resources'] = result['resources']
                shared = result.pop('directory', None)
                if result.get('node'):
                    self.directory_rows(incoming=shared or [], direct=(endpoint, result['node']))
                entry['last_seen'] = entry['last_checked']
                entry['error'] = ''
            except Exception as error:
                entry['result'] = None
                entry['error'] = str(error)
            changed = True
        for endpoint in list(self.pending_checks):
            if len(self.jobs) >= 4:
                break
            self.start_check(self.peers[endpoint])
        if changed:
            self.save_peers()
        if self.control is not None and self.control.done():
            try:
                self.control.result()
            except Exception as error:
                self.message = str(error)
            self.control = None

    def panel(self):
        with self.lock:
            self.receive()
            peers = [{**entry, 'checking': key in self.jobs} for key, entry in self.peers.items()]
            skills = [agent for agent, _, _ in managed_agent_skills(agent_invocation(self.state))]
            local = self.local()
            binding = self.state / 'workbench-endpoint'
            endpoint = binding.read_text(encoding='utf-8-sig').strip().lower() if self.workbench and binding.is_file() else None
            return {'local': local, 'peers': peers, 'directory': self.directory_rows(local),
                    'directory_self': local['endpoint'] or self.device.get('endpoint'), 'csrf': self.csrf, 'busy': self.control is not None,
                    'storage_devices': self.storage.device_sources(),
                    'message': self.message, 'agent_skills': skills,
                    'custom_name': self.device.get('name', ''), 'claude_discovery': self.claude_discovery,
                    'update': wevia_update.status(self.state), 'can_exit': True,
                    'workbench_endpoint': endpoint if endpoint in self.peers else None}

    def device_capabilities(self):
        panel = self.panel()
        local = panel['local']
        rows = panel['directory']
        return rows if panel['directory_self'] else [
            {'id': 'local', 'name': local['name'], 'platform': local['platform'], 'capabilities': local['capabilities']}, *rows]

    def component_url(self, endpoint, capability, *, binding=False):
        import wevia_console
        definition=capabilities.CAPABILITIES[capability]
        if not isinstance(endpoint,str) or not endpoint:raise ValueError('请选择 Wevia 节点')
        local=self.local()
        is_local=endpoint in ('local',local['endpoint'],self.device.get('endpoint'))
        state=Path(os.environ.get('WEVIA_CLAUDE_STATE') or self.state.parent/'claude-console').resolve()
        with self.lock:
            peer=None if is_local else self.peers.get(endpoint)
            report=((peer or {}).get('result') or {}).get('node') or (peer or {}).get('last_node') or {}
            if not is_local and (not peer or capability not in report.get('capabilities',[])):
                raise ValueError('此设备尚未授权访问或未公布该能力，请重新探测')
            account=wevia_loopback.account_name() if is_local else peer['ssh_user']
            generation='local' if is_local else self.storage.peer_connection(endpoint,peer)
        key=('local' if is_local else endpoint,generation,capability)
        with self.component_lock:
            slot=self.component_tunnels.setdefault(key,{'starter':threading.Lock(),'closed':threading.Event(),'proxy':None})
        def checked():
            if slot['closed'].is_set():raise ValueError('设备连接已变化，请重新探测')
            if not is_local:
                with self.lock:
                    if self.peers.get(endpoint) is not peer or self.storage.peer_connection(endpoint,peer)!=generation:
                        raise ValueError('设备连接已变化，请重新探测')
        def result(proxy,instance):
            value={'url':proxy.url,'pairing':str(generation)+':'+instance,
                   'owner_url':f'http://127.0.0.1:{descriptor.get("owner_port", definition["port"])}' if is_local else None}
            return value if binding else proxy.url
        with slot['starter']:
            checked()
            with self.component_lock:cached=slot.get('proxy')
            descriptor=wevia_console.read_descriptor(state) if is_local else None
            if (cached and (not is_local or descriptor['instance']==slot.get('instance'))
                    and capabilities.component_ready(cached.url,capability,account)):
                checked();return result(cached,slot['instance'])
            if cached:
                with self.component_lock:
                    if slot.get('proxy') is cached:
                        slot['proxy'] = None
                        cached.close()
            if is_local:transport={'kind':'local'}
            else:
                command=self.ssh_command(endpoint,account)
                port=peer_control_port(peer, PORT)
                platform=report.get('platform')
                if platform=='windows':
                    helper=f'cmd.exe /d /v:on /c start "Wevia console locator" /b /wait "!USERPROFILE!\\AppData\\Local\\ClaudeWorkbench\\Wevia management-{port}.exe" __console-descriptor {port}'
                elif platform in ('linux','darwin'):
                    helper=f'exec "$HOME/.local/share/claude-workbench/management/Wevia-management-{port}" __console-descriptor {port}'
                else:raise ValueError('对端尚未支持账户验证控制台，请升级后重新探测')
                argv=[*command[:-2],'-T','-o','StrictHostKeyChecking=yes','peer',helper]
                with tempfile.TemporaryFile() as output:
                    if WINDOWS:
                        from wevia_windows_job import JobProcess
                        child=JobProcess(argv,stdin=subprocess.DEVNULL,stdout=output,stderr=subprocess.DEVNULL,**BACKGROUND)
                    else:
                        child=subprocess.Popen(argv,stdin=subprocess.DEVNULL,stdout=output,stderr=subprocess.DEVNULL,start_new_session=True)
                    try:
                        deadline=time.monotonic()+20
                        while child.poll() is None:
                            checked()
                            if time.monotonic()>=deadline:raise TimeoutError('读取对端控制台实例超时')
                            if output.tell()>65536:raise ValueError('对端控制台定位记录过大')
                            slot['closed'].wait(.025)
                        checked()
                        if child.returncode:raise ValueError('对端未提供账户验证控制台，请升级后重新探测')
                        output.seek(0);value=json.loads(output.read(65537))
                    finally:
                        if WINDOWS:child.close_job()
                        elif child.poll() is None:
                            try:os.killpg(child.pid,signal.SIGKILL)
                            except ProcessLookupError:pass
                        child.wait()
                if value.get('endpoint')!=endpoint:raise ValueError('控制台目标节点不匹配')
                descriptor=value['descriptor']
                supplied=descriptor.get('owner')
                if not isinstance(supplied,str) or (supplied.casefold()!=account.casefold() if platform=='windows' else supplied!=account):
                    raise ValueError('控制台目标账户不匹配')
                target_port=descriptor.get('port')
                if type(target_port) is not int or not 0<target_port<=65535:raise ValueError('控制台端口无效')
                transport={'kind':'command','argv':[*command[:-2],'-o','StrictHostKeyChecking=yes','-T','-W',f'127.0.0.1:{target_port}','peer']}
            proxy = wevia_console.Proxy(descriptor, transport=transport)
            # Until registration the constructor's caller is the sole owner.
            # Closing the pairing cannot see or dispose of this proxy yet.
            try:
                checked()
                if not capabilities.component_ready(proxy.url, capability, account):
                    raise ValueError('无法验证控制台健康状态，请检查组件和连接')
                checked()
                value = result(proxy, descriptor['instance'])
                with self.component_lock:
                    if slot['closed'].is_set():
                        raise ValueError('设备连接已变化，请重新探测')
                    slot.update(proxy=proxy, instance=descriptor['instance'])
                return value
            except BaseException:
                proxy.close()
                raise

    @staticmethod
    def stop_component_tunnel(child):
        child.close()

    def close_peer_components(self, endpoint=None):
        with self.component_lock:
            for key in list(self.component_tunnels):
                if endpoint is None or key[0]==endpoint:
                    slot=self.component_tunnels.pop(key)
                    slot['closed'].set()
                    if slot.get('proxy') is not None:slot['proxy'].close()

    def update_in_progress(self, action=None):
        if action in (None, 'update-install') and (
                (self.management_power is not None and self.management_power.poll() is None) or
                (self.management_power is None and wevia_manage.system.job_status(
                    self.state, 'power').get('phase') in wevia_manage.system.ACTIVE) or
                (self.management_port is not None and not self.management_port.done())):
            return True
        if self.update_job is not None:
            operation, worker = self.update_job
            if worker.poll() is None:
                return action is None or action == operation
        # A restarted node no longer owns the detached updater's Popen. Its
        # on-disk operation lock still covers startup verification and rollback.
        phase = wevia_update.status(self.state).get('phase')
        if action is None:
            return phase in wevia_update.ACTIVE
        return action == 'update-install' and phase in ('downloading', 'switching')

    def operate(self, value):
        action = value.get('action')
        endpoint = value.get('endpoint')
        if action == 'node-manage':
            return wevia_manage.invoke(self, endpoint, value.get('operation'), value.get('params'),
                                       value.get('connection'))
        if action == 'refresh-resources':
            wevia_resources.sampler.snapshot(force=True)
            return self.operate({'action': 'recheck'})
        if action == 'storage-cloud-summary':
            return self.storage.cloud_summary()
        if action == 'storage-cloud-capacity':
            return self.storage.cloud_capacity(value.get('remote'), value.get('refresh', False))
        if action == 'storage-cloud-policy':
            return self.storage.cloud_policy(value.get('remote'), value.get('policy'))
        if action == 'storage-sources':
            return self.storage.sources()
        if action == 'storage-browse':
            return self.storage.browse(value.get('location'), value.get('after'), value.get('query', ''),
                                       value.get('sort', 'name'), value.get('order', 'asc'),
                                       refresh=value.get('refresh', False))
        if action == 'storage-copy':
            return self.storage.copy(value.get('source'), value.get('destination'), value.get('directory'))
        if action == 'storage-cancel':
            return self.storage.cancel(value.get('job'))
        if action == 'storage-results':
            return self.storage.results(value.get('job'), value.get('offset', 0))
        if action == 'storage-status':
            return self.storage.status()
        if action in ('update-check', 'update-install', 'node-restart'):
            with self.lock:
                if self.exit_requested:
                    raise ValueError('织域正在退出。')
                if self.update_in_progress():
                    raise ValueError('已有更新操作在进行。')
                if action in ('update-install', 'node-restart') and self.control is not None:
                    raise ValueError('本机接入正在更新。')
                if action in ('update-install', 'node-restart') and self.storage.copying():
                    raise ValueError('正在复制文件，请等复制完成后再更新织域。')
                worker = wevia_update.start(self.state, 'restart' if action == 'node-restart' else action.removeprefix('update-'),
                                            os.getpid(), value.get('version', ''), self.workbench)
                self.update_job = ('update-install' if action == 'node-restart' else action), worker
            return {'accepted': True}
        if action == 'claude-open':
            return {'url': self.component_url(endpoint, capabilities.CLAUDE) + '/'}
        if action == 'detect-claude':
            with self.lock:
                self.claude_at = 0
                wevia_claude.refresh()
                self.claude_discovery = {**self.claude_discovery, 'label': '正在检测 Claude Code'}
            return {'accepted': True}
        if action == 'rename-node':
            with self.lock:
                device = {**self.device, 'name': directory.name(value.get('name'))}
                save(self.device_file, device)
                self.device = device
                self.directory_rows()
                self.exchange_at = 0
            return {'accepted': True}
        if action in ('terminal', 'terminal-list', 'terminal-new', 'terminal-attach', 'terminal-close'):
            with self.lock:
                if endpoint != 'local' and endpoint not in self.peers:
                    raise ValueError('请选择已配对的节点。')
                peer = self.peers[endpoint].copy() if endpoint != 'local' else None
            if action == 'terminal':
                if peer is None:
                    raise ValueError('请选择已配对的节点。')
                return self.launch_terminal(self.ssh_command(peer['endpoint'], peer['ssh_user']))
            session_id = value.get('session_id', '') if action in ('terminal-attach', 'terminal-close') else ''
            return self.terminal_operation(peer, action, session_id)
        with self.lock:
            self.receive()
            if action in ('enable', 'disable'):
                if self.exit_requested or self.update_in_progress('update-install'):
                    raise ValueError('节点正在退出、更新或执行管理操作。')
                if self.control is not None:
                    raise ValueError('本机接入正在更新。')
                port = value.get('ssh_port', 22)
                if type(port) is not int or not 1 <= port <= 65535:
                    raise ValueError('SSH 端口必须在 1 到 65535 之间。')
                self.message = ''
                self.control = (self.executor.submit(self.start_receiver, port) if action == 'enable'
                                else self.executor.submit(self.stop_receiver))
            elif action == 'save':
                user, name = value.get('ssh_user'), value.get('name', '')
                peer_input(endpoint, user)
                name = directory.name(name)
                if endpoint in (self.local()['endpoint'], self.device.get('endpoint')):
                    raise ValueError('这是本机节点。')
                if endpoint in self.jobs:
                    raise ValueError('此节点正在探测。')
                previous = self.peers.get(endpoint)
                if previous and previous['ssh_user'] == user:
                    previous['name'] = name.strip()
                else:
                    self.peers[endpoint] = {'endpoint': endpoint, 'ssh_user': user, 'name': name.strip(),
                                            'result': None, 'last_checked': None, 'last_seen': None, 'error': ''}
                    if previous:
                        self.storage.forget('peer/' + endpoint)
                        self.peer_control.forget(endpoint)
                        self.windows_control.forget(endpoint)
                        self.close_peer_components(endpoint)
                        (self.state / f"peer-{endpoint}-{previous['ssh_user']}.conf").unlink(missing_ok=True)
                self.save_peers()
                self.start_check(self.peers[endpoint], queue=True)
            elif action in ('check', 'forget'):
                if endpoint not in self.peers:
                    raise ValueError('节点不存在。')
                if action == 'check':
                    if endpoint not in self.jobs and len(self.jobs) >= 4:
                        raise ValueError('正在核验其他节点，请稍后再试。')
                    self.start_check(self.peers[endpoint])
                else:
                    if endpoint in self.jobs:
                        raise ValueError('此节点正在探测。')
                    self.pending_checks.pop(endpoint, None)
                    previous = self.peers.pop(endpoint)
                    self.storage.peer_connections.pop(endpoint, None)
                    self.storage.forget('peer/' + endpoint)
                    self.peer_control.forget(endpoint)
                    self.windows_control.forget(endpoint)
                    self.close_peer_components(endpoint)
                    (self.state / f"peer-{endpoint}-{previous['ssh_user']}.conf").unlink(missing_ok=True)
                    self.save_peers()
            elif action == 'agent-install':
                return self.install_agent(value.get('agent'))
            elif action in ('refresh', 'recheck'):
                before = datetime.now(timezone.utc) - timedelta(minutes=1)
                for entry in self.peers.values():
                    checked = entry.get('last_checked')
                    if action == 'recheck' or not checked or datetime.fromisoformat(checked) < before:
                        self.start_check(entry, queue=action == 'recheck')
            else:
                raise ValueError('未知节点操作。')
        return {'accepted': True}


class Handler(BaseHTTPRequestHandler):
    @property
    def node(self):
        return self.server.node

    def has_panel_token(self):
        token = self.headers.get('X-Workbench-Node', '')
        return token.isascii() and secrets.compare_digest(token, self.node.csrf)

    def handle(self):
        try:
            super().handle()
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True

    def finish(self):
        try:
            super().finish()
        finally:
            if getattr(self, 'control_held', False):
                self.server.control_slots.release()

    def reply(self, value, code=200, kind='application/json'):
        control = (code < 400 and self.path in wevia_peer_control.ROUTES and self.request_version == 'HTTP/1.1'
                   and self.headers.get('X-Wevia-Control') == '1' and self.headers.get('Origin') is None
                   and self.headers.get('Host') == f'127.0.0.1:{PORT}' and not getattr(self.server, 'trial_slot', None))
        if control and not getattr(self, 'control_held', False):
            self.control_held = self.server.control_slots.acquire(blocking=False)
        self.close_connection = not (control and self.control_held)
        self.protocol_version = 'HTTP/1.1' if not self.close_connection else 'HTTP/1.0'
        self.connection.settimeout(50 if not self.close_connection else 10)
        data = value if isinstance(value, bytes) else json.dumps(value, ensure_ascii=False).encode()
        self.send_response(code)
        self.send_header('Content-Type', kind + '; charset=utf-8')
        self.send_header('Content-Length', str(len(data)))
        self.send_header('Cache-Control', 'no-store')
        self.send_header('X-Content-Type-Options', 'nosniff')
        self.send_header('Content-Security-Policy', "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; "
                         "script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:")
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.headers.get('Host') != f'127.0.0.1:{PORT}':
            return self.reply({'error': '仅允许从回环地址访问'}, 403)
        trial = getattr(self.server, 'trial_slot', None)
        # Updaters through 0.8.2 check /api/node-info before committing the slot.
        if self.path == '/api/node-health' or (trial and self.path == '/api/node-info'):
            _, endpoint = self.node.receiver_status()
            return self.reply({'protocol': 1, 'version': VERSION, 'endpoint': endpoint,
                               'state_id': state_id(self.node.state)})
        if trial:
            return self.reply({'error': '新版正在验证，请稍后重试。'}, 503)
        if self.path in ASSETS:
            name, kind = ASSETS[self.path]
            return self.reply((WEB / name).read_bytes(), kind=kind)
        if self.path == '/favicon.ico':
            return self.reply(b'', 204, 'image/x-icon')
        if self.path == '/mcp':
            return self.reply({'error': 'Use JSON-RPC POST'}, 405)
        if self.path == '/api/nodes-events':
            if (self.headers.get('Origin') not in (None, ORIGIN)
                    or not wevia_loopback.owned_by_node_account(self.connection)):
                return self.reply({'error': '无法确认面板连接属于节点运行账户。'}, 403)
            if not self.node.panel_events.subscribe():
                return self.reply({'error': '面板订阅繁忙。'}, 503)
            try:
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream; charset=utf-8')
                self.send_header('Cache-Control', 'no-store')
                self.send_header('X-Content-Type-Options', 'nosniff')
                self.end_headers()
                self.node.panel_events.stream(self.wfile)
            except (OSError, ConnectionError):
                pass
            finally:
                self.node.panel_events.unsubscribe()
            return
        if self.path == '/api/nodes':
            # Only the account that runs the node may bootstrap a browser session.
            if not self.has_panel_token() and not wevia_loopback.owned_by_node_account(self.connection):
                return self.reply({'error': '无法确认面板连接属于节点运行账户。'}, 403)
            panel = self.node.panel()
            panel['local_resources'] = wevia_resources.sampler.snapshot()
            return self.reply(panel)
        if self.path == '/api/node-info':
            with self.node.lock:
                local = self.node.local()
                keys = ('protocol', 'endpoint', 'name', 'platform', 'version', 'mode', 'capabilities')
                info = {**{key: local[key] for key in keys}, 'directory_version': 1, 'control_version': 1}
                if local['endpoint']:
                    try:
                        _, info['directory_digest'] = self.node.directory_snapshot(local)
                    except (OSError, ValueError):
                        pass  # Node information remains available if the directory cannot be published.
            info['resources'] = wevia_resources.sampler.snapshot()
            return self.reply(info)
        return self.reply({'error': '入口不存在。'}, 404)

    def do_POST(self):
        if getattr(self.server, 'trial_slot', None):
            return self.reply({'error': '新版正在验证，请稍后重试。'}, 503)
        if self.path == '/api/node-manage':
            if (self.headers.get('Host') != f'127.0.0.1:{PORT}' or self.headers.get('Origin') is not None
                    or self.headers.get('X-Wevia-Management') != '1'
                    or self.headers.get_content_type() != 'application/json'):
                return self.reply({'error': '请求来源无效。'}, 403)
            if not wevia_loopback.owned_by_node_account(self.connection):
                return self.reply({'error': '无法确认管理连接属于目标节点运行账户。'}, 403)
            try:
                length = int(self.headers.get('Content-Length', '0'))
                if not 1 <= length <= 8192:
                    raise ValueError('节点管理请求长度无效。')
                request = json.loads(self.rfile.read(length))
                result = wevia_manage.target_request(self.node, request)
                if request['operation'] not in ('status', 'environment', 'process-list', 'cloud-capacity',
                                               'agent-info', 'transfer-list', 'logs', 'transfer-log'):
                    self.node.panel_events.wake()
                return self.reply(result)
            except (OSError, ValueError, RuntimeError, TypeError, sqlite3.Error, subprocess.SubprocessError) as error:
                return self.reply({'error': str(error)}, 400)
        if self.path == '/api/directory':
            if (self.headers.get('Host') != f'127.0.0.1:{PORT}' or self.headers.get('Origin') is not None
                    or self.headers.get_content_type() != 'application/json'):
                return self.reply({'error': '请求来源无效。'}, 403)
            try:
                length = int(self.headers.get('Content-Length', '0'))
                if not 1 <= length <= 4 * 1024 * 1024:
                    raise ValueError('共享目录请求长度无效。')
                data = json.loads(self.rfile.read(length))
                with self.node.lock:
                    local = self.node.local()
                    if not local['endpoint'] or data['recipient'] != local['endpoint']:
                        raise ValueError('节点身份不匹配。')
                    rows = self.node.directory_rows(local, data['devices'])
                return self.reply({'endpoint': local['endpoint'], 'devices': rows})
            except (OSError, ValueError, TypeError, KeyError) as error:
                return self.reply({'error': str(error)}, 400)
        if self.path == '/mcp' or self.path.startswith('/mcp/'):
            if self.headers.get('Host') != f'127.0.0.1:{PORT}' or self.headers.get('Origin') not in (None, ORIGIN):
                return self.reply({'error': '请求来源无效。'}, 403)
            if self.path == '/mcp' and not wevia_loopback.owned_by_node_account(self.connection):
                return self.reply({'error': '无法确认 MCP 连接属于节点运行账户。'}, 403)
            try:
                length = int(self.headers.get('Content-Length', '0'))
                if not 1 <= length <= 4 * 1024 * 1024 or self.headers.get_content_type() != 'application/json':
                    return self.reply({'error': '请求格式无效。'}, 400)
                message = json.loads(self.rfile.read(length))
                if not isinstance(message, dict) or message.get('jsonrpc') != '2.0':
                    return self.reply({'error': '仅接受 JSON-RPC 对象。'}, 400)
                if self.path == '/mcp':
                    reply = capabilities.rpc(self.node, message)
                else:
                    reply = capabilities.session_rpc(self.node, self.path[5:], self.headers.get('Authorization', ''), message)
                return self.reply(reply if reply is not None else b'', 200 if reply is not None else 202)
            except HTTPError as error:
                error.close()
                return self.reply({'error': str(error)}, error.code)
            except PermissionError as error:
                return self.reply({'error': str(error)}, 401)
            except (OSError, ValueError, TypeError) as error:
                return self.reply({'error': str(error)}, 400)
        if (self.headers.get('Host') != f'127.0.0.1:{PORT}' or self.headers.get('Origin') != ORIGIN
                or not self.has_panel_token()):
            return self.reply({'error': '请求来源无效。'}, 403)
        if self.path != '/api/nodes':
            return self.reply({'error': '入口不存在。'}, 404)
        try:
            length = int(self.headers.get('Content-Length', '0'))
            if not 1 <= length <= 8192 or self.headers.get_content_type() != 'application/json':
                raise ValueError('请求格式无效。')
            data = json.loads(self.rfile.read(length))
            if not isinstance(data, dict):
                raise ValueError('请求格式无效。')
            if data.get('action') == 'exit-node':
                with self.node.lock:
                    if self.node.update_in_progress('update-install'):
                        raise ValueError('织域正在安装更新，请等更新完成后退出。')
                    self.reply({'accepted': True})
                    self.node.exit_requested = True
                return
            self.reply(self.node.operate(data))
            if data.get('action') not in ('storage-browse', 'storage-status', 'storage-results', 'storage-sources',
                                          'storage-cloud-summary', 'storage-cloud-capacity'):
                self.node.panel_events.wake()
        except (OSError, ValueError, RuntimeError, TypeError, sqlite3.Error, subprocess.SubprocessError) as error:
            self.reply({'error': str(error)}, 400)

    def log_message(self, format, *args):
        if len(args) >= 2 and str(args[1]).startswith(('4', '5')):
            super().log_message(format, *args)


class NodeServer(ThreadingHTTPServer):
    def __init__(self, *args, **kwargs):
        self.request_slots = threading.BoundedSemaphore(32)
        self.control_slots = threading.BoundedSemaphore(12)
        super().__init__(*args, **kwargs)

    def server_bind(self):
        # This server uses a numeric loopback address and has no DNS name to advertise.
        TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]

    def process_request(self, request, client_address):
        request.settimeout(10)
        if not self.request_slots.acquire(blocking=False):
            try:
                request.sendall(b'HTTP/1.0 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n')
            except OSError:
                pass
            finally:
                self.shutdown_request(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            self.request_slots.release()
            raise

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.request_slots.release()

    def service_actions(self):
        if self.node.exit_requested or stop_marker(self.node.state, os.getpid()).exists():
            raise SystemExit(0)
        if self.trial_slot:
            pointer = wevia_update.read_json(self.node.state / 'updates/current.json', {})
            if pointer.get('slot') != self.trial_slot:
                return
            install_node_components(self.node)
            self.trial_slot = None
        try:
            self.node.directory_tick()
        except (OSError, ValueError, TypeError) as error:
            message = f'节点后台状态更新失败：{error}'
            if self.node.message != message:
                print(message, file=sys.stderr)
            self.node.message = message


def install_node_components(node):
    try:
        start_terminal_service()
    except (OSError, subprocess.SubprocessError) as error:
        print(f'Terminal service: {error}', file=sys.stderr)
    save_agent_devices(node.state, node.peers.values())
    try:
        install_node_cli(node.state)
    except (OSError, ValueError) as error:
        print(f'Node CLI: {error}', file=sys.stderr)
    else:
        refresh_agent_skills(node.state)
    node.probe_agents()


def serve(state, workbench=False):
    def stop(*_):
        raise SystemExit(0)

    signal.signal(signal.SIGTERM, stop)
    with NodeServer(('127.0.0.1', PORT), Handler) as server:
        node = server.node = Node(state, workbench=workbench)
        slot = wevia_update.installed_slot(state, ROOT)
        pointer = wevia_update.read_json(state / 'updates/current.json', {})
        server.trial_slot = slot if slot and slot != pointer.get('slot') else None
        if not server.trial_slot:
            install_node_components(node)
        save(state / 'node.pid', os.getpid())
        legacy_pid = os.environ.get('WEVIA_COMPAT_PID')
        if WINDOWS and legacy_pid and legacy_pid.isdecimal():
            save(state / 'nodes.pid', int(legacy_pid))
        try:
            server.serve_forever()
        finally:
            node.panel_events.close()
            node.storage.close()
            with node.lock:
                node.peer_control.close()
                node.windows_control.close()
            node.executor.shutdown(wait=True, cancel_futures=True)
            if not WINDOWS or node.exit_requested:
                node.close_receiver()
                if WINDOWS:
                    (state / 'roost.pid').unlink(missing_ok=True)
            node.close_peer_components()
            (state / 'node.pid').unlink(missing_ok=True)
            stop_marker(state, os.getpid()).unlink(missing_ok=True)
            if WINDOWS and legacy_pid:
                (state / 'nodes.pid').unlink(missing_ok=True)


def start(state, workbench=False, open_browser=False):
    def ready():
        info = wevia_update.health()
        if info.get('protocol') != 1:
            return False
        if info.get('state_id'):
            matches = info['state_id'] == state_id(state)
        else:
            # Earlier native and PowerShell versions wrote their PID into the active state.
            matches = any((state / name).is_file() for name in ('node.pid', 'nodes.pid'))
        if not matches:
            raise RuntimeError(f'节点端口已被其他状态目录使用，无法打开 {state}。')
        return True
    if not ready():
        with (state / 'nodes.log').open('a') as log:
            child = wevia_update.launch_node(wevia_update.active_root(state), state, log, workbench)
        deadline = time.monotonic() + 25
        while not ready():
            if child.poll() is not None:
                raise RuntimeError(f'节点进程已退出（退出码 {child.returncode}），请查看 nodes.log。')
            if time.monotonic() >= deadline:
                raise RuntimeError('节点面板未能启动，请查看 nodes.log。')
            time.sleep(.2)
    print(ORIGIN + '/')
    if open_browser:
        webbrowser.open(ORIGIN + '/')


def stop(state):
    try:
        pid = int((state / 'node.pid').read_text())
    except FileNotFoundError:
        return
    stop_marker(state, pid).touch()
    if not wevia_update.wait_until(lambda: not (state / 'node.pid').exists(), 55):
        raise RuntimeError('节点服务仍在退出，请查看 nodes.log。')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('start', 'stop', 'serve', 'terminal', 'agent-install'))
    parser.add_argument('--version', action='version', version=VERSION)
    parser.add_argument('--state', type=Path)
    parser.add_argument('--workbench', action='store_true')
    parser.add_argument('--open', action='store_true')
    parser.add_argument('--ssh-port', type=int)
    parser.add_argument('--offer', choices=AGENTS, action='append')
    parser.add_argument('--peer')
    parser.add_argument('--ssh-user')
    parser.add_argument('--agent', choices=AGENT_SKILLS)
    parser.add_argument('--claude', action='store_true', help='旧版启动参数，节点现在自动检测 Claude Code')
    args = parser.parse_args()
    state = (args.state or (ROOT / '.state/pigeons' if args.workbench else DEFAULT_STATE)).expanduser().resolve()
    state.mkdir(parents=True, exist_ok=True, mode=0o700)
    if args.claude and args.action not in ('start', 'serve'):
        parser.error('--claude 仅用于启动节点')
    if args.ssh_port is not None:
        if not 1 <= args.ssh_port <= 65535:
            parser.error('--ssh-port must be between 1 and 65535')
        save_receiver(state / 'receiver.json', True, args.ssh_port)
    if args.offer is not None:
        save(state / 'providers.json', args.offer)
    if args.action == 'terminal':
        peer_input(args.peer, args.ssh_user)
        node = Node(state, restore=False)
        command = node.ssh_command(args.peer, args.ssh_user)
        if WINDOWS:
            raise SystemExit(subprocess.call(command))
        os.execvp(command[0], command)
    elif args.action == 'agent-install':
        if not args.agent:
            parser.error('agent-install requires --agent')
        active = wevia_update.active_root(state)
        if wevia_update.node_entry(active).resolve() != Path(__file__).resolve():
            command = wevia_update.node_command(active, state, args.workbench, action='agent-install')
            raise SystemExit(subprocess.call([*command, '--agent', args.agent]))
        node = Node(state, restore=False)
        print(json.dumps(node.install_agent(args.agent), ensure_ascii=False))
    elif args.action == 'serve':
        serve(state, args.workbench)
    elif args.action == 'stop':
        stop(state)
    else:
        start(state, args.workbench, args.open)


if __name__ == '__main__':
    main()
