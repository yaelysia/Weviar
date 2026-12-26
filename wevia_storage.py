"""Browse and copy files with rclone over the node's existing connections."""
import csv
from bisect import bisect_left, bisect_right
from collections import OrderedDict
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, suppress
from datetime import datetime, timezone
from functools import cache
from io import StringIO
import hashlib
import heapq
import json
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
import shutil
import socket
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import threading
from typing import NamedTuple
import uuid

from wevia_platform import ARCH, BACKGROUND, DETACHED, SUFFIX, WINDOWS, mount_points

from wevia_update import fcntl, read_json, write_json
import wevia_cloud
import wevia_browse_pool
import wevia_native_storage
import wevia_storage_lifetime
import wevia_directory_disk

ROOT = Path(__file__).resolve().parent
RC_NAME = 'rclone' + SUFFIX
REMOTE = re.compile(r'[A-Za-z0-9_][A-Za-z0-9 ._@+-]*')
# Use a private SFTP config name alongside the user's actual Rclone remotes.
PEER_CONFIG = 'wevia_' + uuid.uuid4().hex + '_'
ENDPOINT = re.compile(r'[0-9a-f]{64}')
WIN_DRIVE = re.compile(r'^/?([a-zA-Z]):(?:/|$)')
BROWSE_PAGE = 200
BROWSE_CONCURRENCY = 4
BROWSE_CACHE_SECONDS = 10
BROWSE_CACHE_FOLDERS = 48
BROWSE_CACHE_BYTES = 64 * 1024 * 1024  # Shared retained directory/index budget.
BROWSE_CACHE_VIEWS = 2
AMBIGUOUS_PATH = '此位置有多个同名项目，请先在存储服务中重命名，再打开或复制。'


class BrowseEntry(NamedTuple):
    name: str
    folded: str
    directory: bool
    extension: str
    size: int
    modified: str | None
    object_id: str
    ambiguous: bool


def listing_entries(listing):
    # At --max-depth=1 Rclone walks DirSorted, ordered by the original
    # remote name. A single entry of lookahead marks the whole duplicate run
    # even when search, another sort or pagination later separates its rows.
    previous = None
    for line in listing:
        line = line.strip()
        if line in ('[', ']', '[]', ''):
            continue
        item = json.loads(line.rstrip(','))
        name = item['Name']
        if not name or name in ('.', '..') or '/' in name or any(ord(ch) < 32 for ch in name):
            continue
        directory = item['IsDir']
        extension = '' if directory else posixpath.splitext(name)[1][1:].casefold()
        modified = item.get('ModTime') or None
        if modified and modified.startswith('0001-01-01'):
            modified = None
        duplicate = previous is not None and previous.name == name
        if previous is not None:
            yield previous._replace(ambiguous=True) if duplicate and not previous.ambiguous else previous
        previous = BrowseEntry(name, name.casefold(), directory, extension, item['Size'], modified,
                               item.get('ID') or '', duplicate)
    if previous is not None:
        yield previous


class DirectorySnapshot:
    def __init__(self):
        self.lock = threading.Lock()
        self.entries = None
        self.expires = 0
        self.stream_bytes = None
        self.indexes = OrderedDict()
        self.weight = 0

    def sorted_view(self, view, entry_key):
        ordered = self.indexes.pop(view, None)
        if ordered is None:
            if len(self.indexes) >= BROWSE_CACHE_VIEWS:
                self.indexes.popitem(last=False)
            query, sort, order = view
            if isinstance(self.entries, (wevia_native_storage.DirectoryIndex, wevia_directory_disk.DiskIndex)):
                ordered = self.entries.view(query, sort, order == 'desc')
                self.indexes[view] = ordered
                return ordered
            # Descending pages traverse the ascending index backwards. Reverse
            # the input too so duplicate names with equal keys stay stable.
            rows = reversed(self.entries) if order == 'desc' else self.entries
            if query:
                rows = (entry for entry in rows if query in entry.folded)
            ordered = sorted(rows, key=entry_key)
        self.indexes[view] = ordered
        return ordered


def streaming_listing(listing, view):
    lib = wevia_native_storage.native.library()
    return (wevia_native_storage.DirectoryStream(lib, listing, view) if lib is not None
            else listing_entries(listing))


def file_stamp(path):
    info = os.stat(path)
    return info.st_dev, info.st_ino, info.st_ctime_ns, info.st_mtime_ns, info.st_size, info.st_mode


def breadcrumbs(source, path, *, windows_peer=False):
    if source == 'local':
        location = Path(path)
        return [{'name': part.name or part.anchor, 'path': str(part)}
                for part in (*reversed(location.parents), location)]
    drive = WIN_DRIVE.match(path) if windows_peer else None
    if drive:
        root = path[:drive.end()]
        name = drive[1].upper() + ':'
    else:
        root = PurePosixPath(path).anchor
        name = root or (source.partition('/')[2] if source.startswith('remote/') else '~')
    result = [{'name': name, 'path': root}]
    for segment in path[len(root):].split('/'):
        if segment and segment != '.':
            root = posixpath.join(root, segment)
            result.append({'name': segment, 'path': root})
    return result


def modification_key(timestamp):
    if not timestamp:
        return ''
    # Rclone emits RFC3339 with up to nine fractional digits. Python 3.10
    # can parse the whole seconds and offset; retain nanoseconds separately.
    offset = '+00:00' if timestamp.endswith('Z') else timestamp[-6:]
    fraction = timestamp[19:-1] if timestamp.endswith('Z') else timestamp[19:-6]
    instant = datetime.fromisoformat(timestamp[:19] + offset).astimezone(timezone.utc)
    return instant.isoformat()[:19] + fraction.lstrip('.').ljust(9, '0')


def program():
    for directory in (ROOT / 'tool-bin', ROOT / 'output/rclone'):
        candidate = directory / ARCH / RC_NAME
        if not WINDOWS and candidate.is_file() and not os.access(candidate, os.X_OK):
            with suppress(OSError):
                candidate.chmod(stat.S_IMODE(candidate.stat().st_mode) | stat.S_IXUSR)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    return shutil.which(RC_NAME)


def local_path(path):
    location = Path(path)
    if WINDOWS and re.fullmatch(r'[a-zA-Z]:', location.drive):
        location = Path(location.drive.upper() + str(location)[2:])
    return location


def local_identity(root, child):
    # Resolve junctions and missing destination children using the original
    # spelling. Only normalize the comparison key, never the path sent to Rclone.
    resolved = (Path(root) / child).resolve()
    if WINDOWS:
        path = resolved.as_posix()
        if path[:8].lower() == '//?/unc/':
            resolved = Path('//' + path[8:])
        elif path.startswith('//?/') and WIN_DRIVE.match(path[4:]):
            resolved = Path(path[4:])
    return 'local', str(resolved)


def local_overlap(left, right, directory):
    if left == right or (directory and right.is_relative_to(left)):
        return True
    # Different spellings may refer to the same inode on case-insensitive
    # volumes, through a bind mount or through an existing hard link.
    try:
        original = left.stat()
    except OSError:
        return False
    candidates = (right, *right.parents) if directory else (right,)
    for path in candidates:
        try:
            if os.path.samestat(original, path.stat()):
                return True
        except (FileNotFoundError, NotADirectoryError):
            continue
    return False


def user_shortcuts(home):
    # Use redirected Windows shell folders and XDG user directories when configured.
    folders = {'desktop': home / 'Desktop', 'documents': home / 'Documents', 'downloads': home / 'Downloads'}
    if WINDOWS:
        import winreg
        keys = {'desktop': 'Desktop', 'documents': 'Personal', 'downloads': '{374DE290-123F-4565-9164-39C4925E467B}'}
        with suppress(OSError), winreg.OpenKey(winreg.HKEY_CURRENT_USER,
                r'Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders') as settings:
            for key, name in keys.items():
                with suppress(OSError):
                    value, kind = winreg.QueryValueEx(settings, name)
                    if kind in (winreg.REG_SZ, winreg.REG_EXPAND_SZ):
                        folders[key] = Path(winreg.ExpandEnvironmentStrings(value))
    elif sys.platform.startswith('linux'):
        config = Path(os.environ.get('XDG_CONFIG_HOME') or home / '.config') / 'user-dirs.dirs'
        keys = {'DESKTOP': 'desktop', 'DOCUMENTS': 'documents', 'DOWNLOAD': 'downloads'}
        with suppress(OSError, UnicodeError):
            for line in config.read_text(encoding='utf-8').splitlines():
                match = re.fullmatch(r'XDG_(DESKTOP|DOCUMENTS|DOWNLOAD)_DIR="(.*)"', line.strip())
                if match:
                    value = match[2]
                    if value == '$HOME' or value.startswith('$HOME/'):
                        value = str(home) + value[5:]
                    folders[keys[match[1]]] = Path(re.sub(r'\\(["\\`$])', r'\1', value))
    shortcuts = [{'id': 'home', 'name': '主目录', 'path': str(home)}]
    names = {'desktop': '桌面', 'documents': '文档', 'downloads': '下载'}
    for key, path in folders.items():
        if path.is_absolute() and path != home and path.is_dir():
            shortcuts.append({'id': key, 'name': names[key], 'path': str(local_path(path))})
    return shortcuts


def peer_storage_status(peer):
    # The panel considers a probe current for two minutes; SFTP only needs SSH.
    checked = peer.get('last_checked')
    if not checked or time.time() - datetime.fromisoformat(checked).timestamp() >= 120:
        return 'unknown'
    return 'online' if (peer.get('result') or {}).get('ssh_connected') else 'offline'


def ssh_value(arguments):
    # Rclone parses the external SSH argument list as space-delimited CSV.
    result = StringIO()
    csv.writer(result, delimiter=' ', quoting=csv.QUOTE_ALL, lineterminator='').writerow(arguments)
    return result.getvalue()


CONFLICT = '目标已有同名文件，原文件已保留。可改用其他目标目录。'
HOST_KEY = '无法确认 SSH 主机密钥。请在设备页核对目标设备和配对后再重试。'
UNSUPPORTED = '此 Rclone 版本缺少复制所需的临时写入支持。请使用节点随包的 Rclone 或升级 PATH 中的版本。'
INTERRUPTED = '复制进程已中断。已写入的文件保留，可查看文件明细。'


def transfer_failure(output):
    messages = []
    for line in output.decode('utf-8', errors='replace').splitlines():
        try:
            row = json.loads(line)
        except ValueError:
            messages.append(line)
            continue
        if not isinstance(row, dict):
            continue
        stats = row.get('stats')
        if isinstance(stats, dict) and isinstance(stats.get('lastError'), str) and stats['lastError']:
            messages.append(stats['lastError'])
        message = str(row.get('msg', ''))
        if row.get('level') in ('error', 'critical', 'fatal') or message.startswith('Failed to copy:'):
            messages.append(message)
    reason = '\n'.join(messages).lower()
    if 'max transfer limit reached' in reason:
        return {'code': 'cloud_quota', 'message': '已达到本次复制的流量额度，已完成的文件保留。'}
    if 'unknown flag: --inplace' in reason:
        return {'code': 'unsupported_version', 'message': UNSUPPORTED}
    if 'immutable file modified' in reason:
        return {'code': 'conflict', 'message': CONFLICT}
    if 'host key verification failed' in reason or 'remote host identification has changed' in reason:
        return {'code': 'host_key', 'message': HOST_KEY}
    return {'code': 'transfer_failed', 'message': (messages[-1] if messages else 'Rclone 执行失败。')[:800]}


def error_text(output):
    return transfer_failure(output)['message']


def fail_transfer(row, failure):
    row.update(phase='error', error=failure['message'], failure=failure)


def copy_flags(directory):
    flags = (
        '--immutable', '--ignore-times', '--ignore-existing=false', '--no-check-dest=false',
        '--inplace=false', '--dry-run=false', '--retries=1',
        '--log-level=INFO', '--stats=1s', '--stats-one-line', '--stats-log-level=NOTICE', '--use-json-log',
    )
    if directory:
        flags += ('--create-empty-src-dirs',)
    return flags


class Storage:
    def __init__(self, node):
        self.node = node
        self.lock = threading.Lock()
        self.jobs = {}
        self.finished_transfers = set()
        self.closed = False
        self.browse_slots = threading.BoundedSemaphore(BROWSE_CONCURRENCY)
        self.browse_pool = wevia_browse_pool.Pool()
        self.browse_cache_lock = threading.Lock()
        self.browse_cache = OrderedDict()
        self.browse_build_bytes = 0
        self.browse_remote_names = None
        self._cloud_ledger = None
        self.cloud_capacity_cache = OrderedDict()
        self.cloud_capacity_slots = threading.BoundedSemaphore(2)
        # Only accessed under node.lock. Tokens identify a pairing lifetime, not
        # an account name or a credential; restarting the node invalidates them.
        self.peer_connections = {}

    def peer_connection(self, endpoint, peer):
        current = self.peer_connections.get(endpoint)
        account = peer.get('ssh_user')
        if current is None or current[0] is not peer or current[1] != account:
            current = (peer, account, uuid.uuid4().hex)
            self.peer_connections[endpoint] = current
        return current[2]

    def checked_peer(self, value):
        endpoint = value['source'].partition('/')[2]
        if not ENDPOINT.fullmatch(endpoint):
            raise ValueError('找不到这个存储位置。')
        peer = self.node.peers.get(endpoint)
        if not peer:
            raise ValueError('请先配对这台设备。')
        connection = self.peer_connection(endpoint, peer)
        if 'connection' in value and value['connection'] != connection:
            raise ValueError('存储连接已变更，请重新浏览并选择文件。')
        return peer, connection

    def bound_location(self, value):
        # Legacy API callers may omit connection. Bind them to the current
        # pairing for the duration of this operation too.
        if isinstance(value, dict) and isinstance(value.get('source'), str) and value['source'].startswith('peer/'):
            with self.node.lock:
                _, connection = self.checked_peer(value)
            return {**value, 'connection': connection}
        return value

    def command(self, operation, paths=(), flags=()):
        executable = program()
        if not executable:
            raise ValueError('此设备缺少 Rclone，请使用包含 Rclone 的织域安装包，或将 rclone 安装到 PATH。')
        return [executable, operation, '--ask-password=false', '--contimeout=15s', '--timeout=60s',
                *flags, '--', *paths]

    def query(self, operation, paths=(), flags=(), environment=None, output=subprocess.PIPE):
        try:
            result = subprocess.run(self.command(operation, paths, flags), env=environment,
                                    stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.PIPE, timeout=50, **BACKGROUND)
        except subprocess.TimeoutExpired:
            raise ValueError('读取存储超时，请检查设备连接后重试。') from None
        if result.returncode:
            raise ValueError(error_text(result.stderr))
        return result.stdout

    def remotes(self, env=None):
        lines = self.query('listremotes', environment=env).decode('utf-8').splitlines()
        return [line[:-1] for line in lines if line.endswith(':') and REMOTE.fullmatch(line[:-1])]

    @staticmethod
    def browse_config_key(env):
        # Watch all of Rclone's default config locations, including a new
        # higher-priority portable config appearing next to the executable.
        executable = program()
        if not executable:
            return None
        try:
            if 'RCLONE_CONFIG' in env:
                paths = [Path(env['RCLONE_CONFIG'])] if env['RCLONE_CONFIG'] else []
            else:
                paths = [Path(executable).resolve().with_name('rclone.conf')]
                for var in (('APPDATA', 'XDG_CONFIG_HOME') if WINDOWS else ('XDG_CONFIG_HOME',)):
                    if env.get(var):
                        paths.append(Path(env[var]) / 'rclone' / 'rclone.conf')
                home = Path.home()
                paths.extend((home / '.config/rclone/rclone.conf', home / '.rclone.conf', Path('.rclone.conf')))
            stamps = []
            for path in paths:
                try:
                    stamps.append(file_stamp(path))
                except FileNotFoundError:
                    stamps.append(None)
            # Environment remotes and credential settings can change independently
            # of the file. Keep only their fingerprint in the in-memory key.
            settings = hashlib.blake2s(json.dumps(sorted(env.items())).encode(), digest_size=16).digest()
            return executable, tuple(paths), tuple(stamps), settings
        except (OSError, RuntimeError):
            return None

    def browse_remotes(self, config_key, refresh, env):
        if config_key is None:
            return self.remotes(env)
        with self.browse_cache_lock:
            cached = self.browse_remote_names
            if not refresh and cached and cached[0] == config_key and time.monotonic() < cached[1]:
                return cached[2]
        names = self.remotes(env)
        if self.browse_config_key(env) != config_key:
            return names
        with self.browse_cache_lock:
            self.browse_remote_names = (config_key, time.monotonic() + BROWSE_CACHE_SECONDS, names)
        return names

    def source_name(self, source):
        # Caller holds the node lock while taking the current location label.
        if source == 'local':
            return getattr(self.node, 'device', {}).get('name') or socket.gethostname()
        kind, _, key = source.partition('/')
        if kind == 'peer':
            peer = self.node.peers.get(key) or {}
            node = (peer.get('result') or {}).get('node') or {}
            shared = self.node.directory.get(key) or {}
            return shared.get('name') or node.get('name') or peer.get('name') or key[:12]
        return key

    def device_sources(self):
        """Lightweight device projection; caller holds node.lock."""
        sources = [{'id': 'local', 'name': self.source_name('local'), 'path': str(local_path(Path.home())),
                    'kind': 'local', 'platform': ARCH.partition('-')[0], 'status': 'online'}]
        for endpoint in list(self.peer_connections):
            if endpoint not in self.node.peers:
                del self.peer_connections[endpoint]
        for endpoint, peer in self.node.peers.items():
            source = 'peer/' + endpoint
            info = (peer.get('result') or {}).get('node') or self.node.directory.get(endpoint, {})
            sources.append({'id': source, 'name': self.source_name(source), 'path': '/',
                            'kind': 'peer', 'platform': info.get('platform'), 'status': peer_storage_status(peer),
                            'connection': self.peer_connection(endpoint, peer), 'roots': ['/'], 'shortcuts': []})
        return sources

    def sources(self):
        with self.node.lock:
            sources = self.device_sources()
        sources[0].update(roots=mount_points(), shortcuts=user_shortcuts(local_path(Path.home())))
        if not program():
            return {'available': False, 'sources': sources, 'warning': '此设备缺少 Rclone，请安装后刷新。'}
        warning = ''
        try:
            sources.extend({'id': f'remote/{name}', 'name': name, 'path': '', 'kind': 'remote',
                            'status': 'configured', 'roots': [''], 'shortcuts': []} for name in self.remotes())
        except ValueError as error:
            warning = str(error)
        return {'available': True, 'sources': sources, 'warning': warning}

    @property
    def cloud(self):
        if self._cloud_ledger is None:
            self._cloud_ledger = wevia_cloud.Ledger(self.node.state)
        return self._cloud_ledger

    def cloud_summary(self):
        env = os.environ.copy()
        names = self.browse_remotes(self.browse_config_key(env), False, env)
        with self.lock:
            return self.cloud.summary(names, self.records(), self.node.state / 'storage-transfers',
                                      time.time())

    def cloud_remote(self, name, env):
        if (not isinstance(name, str) or not REMOTE.fullmatch(name)
                or name not in self.browse_remotes(self.browse_config_key(env), False, env)):
            raise ValueError('找不到这个 Rclone 云盘。')
        return name

    def cloud_policy(self, name, policy):
        env = os.environ.copy()
        self.cloud_remote(name, env)
        with self.lock:
            self.cloud.save(name, policy)
        return {'accepted': True}

    def cloud_capacity(self, name, refresh=False):
        if type(refresh) is not bool:
            raise ValueError('容量刷新参数无效。')
        env = os.environ.copy()
        self.cloud_remote(name, env)
        config = self.browse_config_key(env)
        with self.lock:
            cached = self.cloud_capacity_cache.get(name)
            if not refresh and config is not None and cached and cached[0] == config and time.monotonic() < cached[1]:
                return cached[2]
        if not self.cloud_capacity_slots.acquire(blocking=False):
            raise ValueError('云盘容量查询繁忙，请稍后刷新。')
        try:
            try:
                data = self.pooled_query({'source': 'remote/' + name}, name + ':', env, 'about')
                if data is None:
                    data = json.loads(self.query('about', (name + ':',), ('--json', '--retries=1', '--low-level-retries=1'), env))
                value = wevia_cloud.quota_fields(data)
                result = {'quota': value, 'sampled_at': time.time()}
                if not value:
                    result['warning'] = '云盘未提供容量数据。'
            except (ValueError, OSError) as error:
                result = {'quota': {}, 'warning': str(error)[:500]}
            if config is not None and self.browse_config_key(env) == config:
                with self.lock:
                    self.cloud_capacity_cache[name] = (config, time.monotonic() + (120 if 'warning' not in result else 30), result)
                    self.cloud_capacity_cache.move_to_end(name)
                    while len(self.cloud_capacity_cache) > 64:
                        self.cloud_capacity_cache.popitem(last=False)
            return result
        finally:
            self.cloud_capacity_slots.release()

    def location(self, value, env, get_remotes=None):
        if not isinstance(value, dict):
            raise ValueError('请选择存储位置。')
        if value.get('path_error'):
            raise ValueError(AMBIGUOUS_PATH)
        source, path = value.get('source'), value.get('path')
        if not isinstance(source, str) or not isinstance(path, str) or any(ord(ch) < 32 for ch in path):
            raise ValueError('存储路径无效。')
        if source == 'local':
            local = local_path(path)
            if not local.is_absolute():
                raise ValueError('请输入本机的绝对路径。')
            return str(local), str(local), str(local.parent), local.name
        kind, _, key = source.partition('/')
        windows_peer = False
        if kind == 'peer' and ENDPOINT.fullmatch(key):
            with self.node.lock:
                peer, _ = self.checked_peer(value)
                account = peer['ssh_user']
                node = (peer.get('result') or {}).get('node') or self.node.directory.get(key, {})
            windows_peer = node.get('platform') == 'windows'
            if windows_peer:
                path = path.replace('\\', '/')
                drive = WIN_DRIVE.match(path)
                if drive:
                    path = '/' + drive[1].upper() + ':/' + path[drive.end():]
            path = posixpath.normpath(path) if path else ''
            if path == '.':
                path = ''
            if windows_peer and WIN_DRIVE.fullmatch(path):
                path = path.rstrip('/') + '/'
            alias = PEER_CONFIG + key
            prefix = f'RCLONE_CONFIG_{alias.upper()}_'
            if prefix + 'TYPE' not in env:
                ssh = self.node.ssh_command(key, account)
                options = ['-T', '-o', 'StrictHostKeyChecking=yes']
                env.update({
                    prefix + 'TYPE': 'sftp',
                    prefix + 'SSH': ssh_value([*ssh[:-2], *options, ssh[-1]]),
                    prefix + 'SHELL_TYPE': 'powershell' if node.get('platform') == 'windows' else 'unix',
                    prefix + 'DISABLE_HASHCHECK': 'true',
                })
            argument = f'{alias}:{path}'
        elif kind == 'remote' and REMOTE.fullmatch(key):
            if key not in (get_remotes or self.remotes)():
                raise ValueError('找不到这个 Rclone 远端。')
            path = posixpath.normpath(path) if path else ''
            if path == '.':
                path = ''
            argument = f'{key}:{path}'
        else:
            raise ValueError('找不到这个存储位置。')
        parent = posixpath.dirname(path.rstrip('/'))
        if kind == 'peer':
            parent = parent or ('/' if not path or path.startswith('/') else '')
            if windows_peer and WIN_DRIVE.fullmatch(path):
                parent = path
        name = posixpath.basename(path.rstrip('/'))
        drive_root = windows_peer and WIN_DRIVE.fullmatch(path)
        return argument, path, parent, '' if name == '.' or drive_root else name

    def child(self, location, name):
        folder = location['path']
        path = str(Path(folder) / name) if location['source'] == 'local' else posixpath.join(folder, name)
        return {**location, 'path': path}

    def invalidate_transfer(self, row):
        destination = row.get('destination') or {}
        source, folder, target = destination.get('source'), destination.get('path'), row.get('target')
        if source and isinstance(folder, str) and isinstance(target, str):
            if source == 'local':
                normalize, separator = os.path.normcase, os.sep
            elif source.startswith('peer/') and WIN_DRIVE.match(folder):
                normalize, separator = str.casefold, '/'
            else:
                normalize, separator = str, '/'
            folder = normalize(folder).rstrip(separator)
            target = normalize(target).rstrip(separator)
            with self.browse_cache_lock:
                for key in list(self.browse_cache):
                    if key[0] != source:
                        continue
                    path = normalize(key[1]).rstrip(separator)
                    if path == folder or (row.get('directory') and (path == target or path.startswith(target + separator))):
                        del self.browse_cache[key]
        for name, _ in wevia_cloud.scope(row.get('source'), destination):
            self.cloud_capacity_cache.pop(name, None)

    def directory_cache_key(self, location, path, env, config_key):
        source = location['source']
        if source == 'local':
            try:
                identity = file_stamp(path)
            except OSError:
                return None
        elif source.startswith('peer/'):
            alias = PEER_CONFIG + source.partition('/')[2]
            prefix = f'RCLONE_CONFIG_{alias.upper()}_'
            try:
                trust = file_stamp(self.node.state / 'known_hosts')
                key = file_stamp(self.node.identity)
            except (OSError, AttributeError):
                return None
            identity = (location['connection'], env[prefix + 'SSH'], env[prefix + 'SHELL_TYPE'], trust, key)
        else:
            identity = config_key
            if identity is None:
                return None
        return source, path, identity

    def reserve_browse_bytes(self, key, snapshot, extra):
        with self.browse_cache_lock:
            if self.browse_cache.get(key) is not snapshot:
                return False
            retained = sum(item.weight for item in self.browse_cache.values())
            available = BROWSE_CACHE_BYTES - self.browse_build_bytes - retained
            for old, item in list(self.browse_cache.items()):
                if available >= extra:
                    break
                if item is not snapshot and not item.lock.locked():
                    del self.browse_cache[old]
                    available += item.weight
            if extra > available:
                return False
            self.browse_build_bytes += extra
            return True

    def load_snapshot(self, key, snapshot, listing):
        rows = []
        reserved = 0
        # Count entries, fields and list references for both sorted views.
        # Reserve in small batches so concurrent cold reads share the budget.
        charge = 1024
        try:
            lib = wevia_native_storage.native.library()
            if lib is not None:
                def reserve(extra):
                    nonlocal reserved
                    if not self.reserve_browse_bytes(key, snapshot, extra):
                        return False
                    reserved += extra
                    return True
                index = wevia_native_storage.DirectoryIndex.read(lib, listing, BROWSE_CACHE_BYTES, reserve)
                if index is None:
                    return False
                snapshot.entries, charge = index, reserved
                snapshot.expires = time.monotonic() + BROWSE_CACHE_SECONDS
                return True
            for row in listing_entries(listing):
                charge += sys.getsizeof(row) + sum(map(sys.getsizeof, row)) + 16 * (1 + BROWSE_CACHE_VIEWS)
                if charge > BROWSE_CACHE_BYTES:
                    return False
                if charge - reserved >= 256 * 1024:
                    if not self.reserve_browse_bytes(key, snapshot, charge - reserved):
                        return False
                    reserved = charge
                rows.append(row)
            if not self.reserve_browse_bytes(key, snapshot, charge - reserved):
                return False
            reserved = charge
            snapshot.entries = rows
            snapshot.expires = time.monotonic() + BROWSE_CACHE_SECONDS
            return True
        finally:
            with self.browse_cache_lock:
                self.browse_build_bytes -= reserved
                if snapshot.entries is not None:
                    snapshot.weight = charge

    def reclaim_disk_snapshot(self, key, snapshot):
        with self.browse_cache_lock:
            if self.browse_cache.get(key) is not snapshot:
                return False
            for old, item in list(self.browse_cache.items()):
                if item is snapshot or item.lock.locked():
                    continue
                index=item.entries
                if isinstance(index,wevia_directory_disk.DiskIndex) or getattr(index,'disk_backend',False):
                    del self.browse_cache[old]
                    return True
            return False

    def load_disk_snapshot(self, key, snapshot, listing):
        reserved = self.reserve_browse_bytes(key, snapshot, wevia_directory_disk.MEMORY)
        if not reserved:
            return False
        try:
            lib = wevia_native_storage.native.library()
            while True:
                listing.seek(0)
                if lib is not None and hasattr(wevia_native_storage.bind(lib), 'wevia_storage_disk_open'):
                    index = wevia_native_storage.DirectoryIndex.read_disk(lib, listing)
                else:
                    index = wevia_directory_disk.DiskIndex.read(listing_entries(listing), modification_key)
                if index is not None:
                    break
                if not self.reclaim_disk_snapshot(key,snapshot):
                    return False
            snapshot.entries = index
            snapshot.weight = wevia_directory_disk.MEMORY
            snapshot.expires = time.monotonic() + BROWSE_CACHE_SECONDS
            return True
        except (OSError, ValueError, sqlite3.Error):
            return False
        finally:
            with self.browse_cache_lock:
                self.browse_build_bytes -= wevia_directory_disk.MEMORY

    def pooled_location(self, key, env):
        if key is None or key[0] == 'local':
            return None
        source, _, identity = key
        windows = False
        if source.startswith('peer/'):
            endpoint = source.partition('/')[2]
            with self.node.lock:
                peer = self.node.peers.get(endpoint)
                info = ((peer or {}).get('result') or {}).get('node') or (peer or {}).get('last_node') or {}
                if not peer or info.get('platform') not in ('linux', 'darwin', 'windows'):
                    return None
                if self.peer_connection(endpoint, peer) != identity[0]:
                    raise ValueError('存储连接已变更，请重新浏览并选择文件。')
                windows = info['platform'] == 'windows'
            # Another peer's temporary SFTP environment does not change this reader.
            prefix = f'RCLONE_CONFIG_{(PEER_CONFIG + endpoint).upper()}_'
            env = {name: value for name, value in env.items()
                   if not name.startswith('RCLONE_CONFIG_' + PEER_CONFIG.upper()) or name.startswith(prefix)}
        else:
            env = {name: value for name, value in env.items()
                   if not name.startswith('RCLONE_CONFIG_' + PEER_CONFIG.upper())}
        # Account-wide flags may affect listing behavior or RC listener settings.
        # Keep the original CLI route for those custom configurations.
        if any(name.startswith('RCLONE_') and name != 'RCLONE_CONFIG'
               and not name.startswith('RCLONE_CONFIG_') for name in env):
            return None
        config = self.browse_config_key(env)
        executable = program()
        if config is None or not executable:
            return None
        return source, (identity if source.startswith('peer/') else None, config), executable, env, windows

    def read_peer_listing(self, key, argument, env, output):
        pool = self.pooled_location(key, env)
        return bool(pool and self.browse_pool.read(*pool[:4], argument, pool[4], output))

    def pooled_query(self, location, argument, env, operation):
        key = self.directory_cache_key(location, location.get('path', ''), env, self.browse_config_key(env))
        pool = self.pooled_location(key, env)
        if not pool:
            return None
        if operation == 'stat':
            path = wevia_browse_pool.listing_path(argument, pool[4])
            if path is None:
                return None
            params = {'fs': path[0], 'remote': path[1], 'opt': {'noMimeType': True}}
        else:
            params = {'fs': argument}
        return self.browse_pool.query(*pool[:4], operation, params)

    @contextmanager
    def directory_listing(self, key, argument, env, refresh, view, entry_key, config_key):
        with self.browse_cache_lock:
            snapshot = self.browse_cache.pop(key, None)
            if snapshot is None or refresh:
                snapshot = DirectorySnapshot()
            if key is not None:
                self.browse_cache[key] = snapshot
                if len(self.browse_cache) > BROWSE_CACHE_FOLDERS:
                    self.browse_cache.popitem(last=False)
        # Each directory has its own lock. Concurrent readers of a cold,
        # cacheable directory share a scan while unrelated locations proceed.
        with snapshot.lock:
            if snapshot.entries is None or time.monotonic() >= snapshot.expires:
                snapshot.entries = None
                snapshot.indexes.clear()
                snapshot.weight = 0
                with tempfile.TemporaryFile('w+', encoding='utf-8', newline='') as listing:
                    if not self.read_peer_listing(key, argument, env, listing):
                        self.query('lsjson', (argument,), ('--no-mimetype', '--max-depth=1'), env, listing)
                    size = listing.tell()
                    listing.seek(0)
                    # The subprocess can load a replacement config after the
                    # cache key was taken. Never store its rows under that key.
                    if config_key is not None and self.browse_config_key(env) != config_key:
                        yield streaming_listing(listing, view), None
                        return
                    retry_later = size == snapshot.stream_bytes and time.monotonic() < snapshot.expires
                    if key is not None and not retry_later:
                        if size <= BROWSE_CACHE_BYTES:
                            self.load_snapshot(key, snapshot, listing)
                        if snapshot.entries is None:
                            self.load_disk_snapshot(key, snapshot, listing)
                        if snapshot.entries is None:
                            snapshot.stream_bytes = size
                            snapshot.expires = time.monotonic() + BROWSE_CACHE_SECONDS
                    if snapshot.entries is None:
                        listing.seek(0)
                        yield streaming_listing(listing, view), None
                        return
            total = len(snapshot.entries)
            ordered = snapshot.sorted_view(view, entry_key)
            yield ordered, total

    def browse(self, location, after=None, query='', sort='name', order='asc', refresh=False):
        # Do not let slow directory scans exhaust the node's HTTP request slots.
        if not self.browse_slots.acquire(blocking=False):
            raise ValueError('目录查询繁忙，请稍后重试。')
        try:
            return self._browse(self.bound_location(location), after, query, sort, order, refresh)
        finally:
            self.browse_slots.release()

    def _browse(self, location, after=None, query='', sort='name', order='asc', refresh=False):
        if type(refresh) is not bool:
            raise ValueError('刷新参数无效。')
        if not isinstance(query, str) or sort not in ('name', 'type', 'size', 'modified') or order not in ('asc', 'desc'):
            raise ValueError('目录搜索或排序参数无效。')
        env = os.environ.copy()
        config_key = None
        source = location.get('source') if isinstance(location, dict) else None
        if isinstance(source, str) and source.startswith('remote/') and REMOTE.fullmatch(source[7:]):
            config_key = self.browse_config_key(env)
            argument, path, _, _ = self.location(location, env, lambda: self.browse_remotes(config_key, refresh, env))
        else:
            argument, path, _, _ = self.location(location, env)
        source = location['source']
        descending = order == 'desc'
        query = query.casefold()
        legacy_order = sort == 'name' and not descending and not query
        # Bind the cursor without repeating a long address or search in the
        # next POST, which shares the node panel's 8 KiB request budget.
        view = hashlib.blake2s(json.dumps([source, path, query, sort, order, location.get('connection')]).encode(),
                               digest_size=12).hexdigest()

        def key(directory, name, folded, value):
            # Directories come first in both directions. The full name breaks
            # size/type/time and case-folding ties at page boundaries.
            return (directory if descending else not directory, value, folded, name)

        after_key = None
        consumed = 0
        if after is not None:
            if (legacy_order and isinstance(after, list) and len(after) == 2 and
                    type(after[0]) is bool and isinstance(after[1], str)):
                after_key = key(after[0], after[1], after[1].casefold(), after[1].casefold())
            elif (isinstance(after, dict) and after.get('view') == view and
                  type(after.get('directory')) is bool and isinstance(after.get('name'), str) and
                  type(after.get('value')) is (int if sort == 'size' else str) and isinstance(after.get('id', ''), str) and
                  type(after.get('consumed', 0)) is int and after.get('consumed', 0) >= 0):
                after_key = key(after['directory'], after['name'], after['name'].casefold(), after['value'])
                if 'id' in after:
                    after_key += (after['id'],)
                consumed = after.get('consumed', 0)
            else:
                raise ValueError('无效的分页位置。')

        def entry_key(entry):
            if sort == 'modified':
                value = modification_key(entry.modified)
            elif sort == 'size':
                value = entry.size
            elif sort == 'type':
                value = entry.extension
            else:
                value = entry.folded
            return (*key(entry.directory, entry.name, entry.folded, value), entry.object_id)

        def cursor_key(entry):
            # Existing cursors stop after the whole name. A cursor within a
            # set of duplicates may also identify the provider's object.
            return entry_key(entry)[:len(after_key)]

        total = matched = 0

        def streaming_rows(listing):
            nonlocal total, matched
            equal_seen = 0
            for entry in listing:
                total += 1
                if query not in entry.folded:
                    continue
                matched += 1
                sort_key = entry_key(entry)
                if after_key is not None:
                    position = sort_key[:len(after_key)]
                    if position == after_key:
                        equal_seen += 1
                        if not consumed or equal_seen <= consumed:
                            continue
                    elif (position > after_key if descending else position < after_key):
                        continue
                yield sort_key, entry

        cache_key = self.directory_cache_key(location, path, env, config_key)
        with self.directory_listing(cache_key, argument, env, refresh, (query, sort, order), entry_key, config_key) as (listing, count):
            if count is not None and self.directory_cache_key(location,path,env,self.browse_config_key(env) if config_key is not None else None) != cache_key:
                with self.browse_cache_lock:
                    self.browse_cache.pop(cache_key,None)
                raise ValueError('存储目录或连接已变化，请刷新后重试。')
            limit = BROWSE_PAGE + 1
            if isinstance(listing, (wevia_native_storage.DirectoryView, wevia_native_storage.DirectoryStream, wevia_directory_disk.DiskView)):
                boundary = None
                if after_key is not None:
                    flag, value, folded, name, *object_id = after_key
                    boundary = dict(directory=flag if descending else not flag, value=value, folded=folded,
                                    name=name, id=object_id[0] if object_id else None)
                native = listing.page(boundary, consumed, limit)
                if count is None:
                    total, matched, rows = native['total'], native['matched'], native['entries']
                else:
                    total, matched, rows = count, len(listing), native
                page = [BrowseEntry(**entry) for entry in rows]
            elif count is None:
                select = heapq.nlargest if descending else heapq.nsmallest
                page = [entry for _, entry in select(limit, streaming_rows(listing), key=lambda pair: pair[0])]
            else:
                total, matched = count, len(listing)
                if descending:
                    end = matched if after_key is None else bisect_left(listing, after_key, key=cursor_key)
                    if consumed:
                        end = max(end, bisect_right(listing, after_key, key=cursor_key) - consumed)
                    page = listing[max(0, end - limit):end][::-1]
                else:
                    start = 0 if after_key is None else bisect_right(listing, after_key, key=cursor_key)
                    if consumed:
                        start = min(start, bisect_left(listing, after_key, key=cursor_key) + consumed)
                    page = listing[start:start + limit]
        entries = []
        for entry in page[:BROWSE_PAGE]:
            item = {'name': entry.name, 'directory': entry.directory, 'type': entry.extension,
                    'size': entry.size, 'modified': entry.modified,
                    'path': self.child({'source': source, 'path': path}, entry.name)['path']}
            if entry.ambiguous:
                item['path_error'] = AMBIGUOUS_PATH
            elif entry.object_id and not entry.directory:
                item['object_id'] = entry.object_id
            entries.append(item)
        cursor = None
        if len(page) > BROWSE_PAGE:
            last = entries[-1]
            boundary = entry_key(page[BROWSE_PAGE - 1])
            following = entry_key(page[BROWSE_PAGE])
            duplicates = boundary[:-1] == following[:-1]
            if legacy_order and not duplicates:
                cursor = [last['directory'], last['name']]
            else:
                cursor = {'view': view, 'directory': last['directory'], 'name': last['name'],
                          'value': boundary[1]}
                if duplicates:
                    cursor['id'] = boundary[-1]
                if boundary == following:
                    # Without a distinguishing provider ID, keep the original
                    # listing order and resume within the run of equal keys.
                    count = consumed if boundary == after_key else 0
                    for row in reversed(page[:BROWSE_PAGE]):
                        if entry_key(row) != boundary:
                            break
                        count += 1
                    cursor['consumed'] = count
        windows_peer = False
        if source.startswith('peer/'):
            # Reject a listing from a pairing that changed during the scan.
            endpoint = source.partition('/')[2]
            with self.node.lock:
                peer, _ = self.checked_peer(location)
                node = (peer.get('result') or {}).get('node') or self.node.directory.get(endpoint, {})
                windows_peer = node.get('platform') == 'windows'
        crumbs = breadcrumbs(source, path, windows_peer=windows_peer)
        parent = crumbs[-2]['path'] if len(crumbs) > 1 else path
        result = {'path': path, 'parent': parent, 'breadcrumbs': crumbs, 'entries': entries,
                  'total': total, 'matched': matched, 'next': cursor}
        if source.startswith('peer/'):
            result['connection'] = location['connection']
        return result

    def identity(self, source, argument, env, child='', *, location=None):
        # Ask Rclone to resolve alias chains without reading credentials from its config.
        if source == 'local':
            return local_identity(argument, child)
        data = self.pooled_query(location, argument, env, 'fsinfo') if location is not None else None
        if data is None or not {'Name', 'Root', 'Features'} <= data.keys():
            data = json.loads(self.query('backend', ('features', argument), environment=env))
        backend, path = data['Name'], data['Root']
        local_peer = 'peer/' + (self.node.device.get('endpoint') or '')
        if data.get('Features', {}).get('IsLocal') or source == local_peer:
            if WINDOWS and WIN_DRIVE.match(path):
                path = path.lstrip('/')
            return local_identity(path, child)
        if child:
            path = posixpath.join(path, child)
        if data.get('Features', {}).get('CaseInsensitive') or env.get(f'RCLONE_CONFIG_{backend.upper()}_SHELL_TYPE') == 'powershell':
            path = path.casefold()
        return backend, path

    def copying(self):
        with self.lock:
            if any(job.get('pending') or job['process'].poll() is None for job in self.jobs.values()):
                return True
            return any(row['phase'] == 'running' for row in self.records())

    def may_overlap(self, source, destination):
        # Configured remotes can alias local paths, other accounts or devices.
        # Managed SFTP backends are scoped to the paired endpoint in location().
        if source == destination or source.startswith('remote/') or destination.startswith('remote/'):
            return True
        if 'local' not in (source, destination):
            return False
        endpoint = self.node.device.get('endpoint')
        return not endpoint or 'peer/' + endpoint in (source, destination)

    def copy(self, source, destination, directory):
        if type(directory) is not bool:
            raise ValueError('请选择要复制的文件或目录。')
        with self.node.lock:
            if self.node.update_in_progress('update-install'):
                raise ValueError('织域正在更新，请在更新完成后复制文件。')
        source = self.bound_location(source)
        destination = self.bound_location(destination)
        env = os.environ.copy()
        get_remotes = cache(lambda: self.remotes(env))
        src, src_path, parent, name = self.location(source, env, get_remotes)
        dst_folder, folder, _, _ = self.location(destination, env, get_remotes)
        if not name:
            raise ValueError('请选择目录中的文件或子目录。')
        windows_dest = (destination['source'] == 'local' and WINDOWS) or (
            destination['source'].startswith('peer/') and
            env.get(f"RCLONE_CONFIG_{dst_folder.partition(':')[0].upper()}_SHELL_TYPE") == 'powershell')
        if windows_dest and ('\\' in name or ':' in name):
            raise ValueError('此文件名不能直接复制到 Windows。')
        dst, dst_path, _, _ = self.location(self.child({**destination, 'path': folder}, name), env, get_remotes)
        uses_cloud = any(location['source'].startswith('remote/') for location in (source, destination))
        cloud_config = self.browse_config_key(env) if uses_cloud else None
        overlap = self.may_overlap(source['source'], destination['source'])
        left_arg = src if directory or not overlap else self.location({**source, 'path': parent}, env, get_remotes)[0]

        def fresh_source():
            value = self.pooled_query(source, src, env, 'stat') if source['source'] != 'local' else None
            if value is not None and 'item' in value:
                return value['item']
            return json.loads(self.query('lsjson', (src,), ('--stat', '--no-mimetype'), env))

        def validate_source(actual):
            if not actual or actual.get('IsDir') is not directory:
                raise ValueError('来源类型已变化，请刷新后重新选择。')
            if 'object_id' in source and source['object_id'] != actual.get('ID'):
                raise ValueError('来源项目已变化，请刷新后重新选择。')
            return actual

        if overlap and (source['source'] != 'local' or destination['source'] != 'local'):
            with ThreadPoolExecutor(max_workers=3) as preflight:
                source_stat = preflight.submit(fresh_source)
                left_stat = preflight.submit(self.identity, source['source'], left_arg, env,
                                             '' if directory else name, location=source)
                right_stat = preflight.submit(self.identity, destination['source'], dst_folder, env,
                                              name, location=destination)
                actual = validate_source(source_stat.result())
                left_identity, right_identity = left_stat.result(), right_stat.result()
        else:
            actual = validate_source(fresh_source())
            if overlap:
                left_identity = self.identity(source['source'], left_arg, env, '' if directory else name)
                right_identity = self.identity(destination['source'], dst_folder, env, name)
        if overlap:
            left_backend, left = left_identity
            right_backend, right = right_identity
            if left_backend == right_backend:
                if left_backend == 'local':
                    overlap = local_overlap(Path(left), Path(right), directory)
                else:
                    left = left.rstrip('/')
                    right = right.rstrip('/')
                    overlap = left == right or (directory and right.startswith(left + '/'))
                if overlap:
                    raise ValueError('源和目标重叠，请选择其他目录。')
        operation = 'copy' if directory else 'copyto'
        command = self.command(operation, (src, dst), copy_flags(directory))
        mkdir = self.command('mkdir', (dst,), ('--dry-run=false', '--use-json-log')) if directory else None
        with self.node.lock:
            if self.node.update_in_progress('update-install'):
                raise ValueError('织域正在更新，请在更新完成后复制文件。')
            # Preflight ran outside node.lock; verify both bindings again
            # immediately before starting the worker.
            for location in (source, destination):
                if location['source'].startswith('peer/'):
                    self.checked_peer(location)
            if cloud_config is not None and self.browse_config_key(env) != cloud_config:
                raise ValueError('云盘配置已变化，请重新浏览并选择文件。')
            if self.copying():
                raise ValueError('已有文件复制正在进行。')
            source_location = {'source': source['source'], 'path': src_path, 'name': self.source_name(source['source'])}
            destination_folder = {'source': destination['source'], 'path': folder,
                                  'name': self.source_name(destination['source'])}
            return self.start_copy(command, env, name, dst_path, mkdir, source=source_location,
                                   destination=destination_folder, directory=directory,
                                   expected_bytes=None if directory else actual.get('Size'))

    def records(self):
        folder = self.node.state / 'storage-transfers'
        jobs = []
        for job_folder in folder.glob('*/'):
            if not re.fullmatch('[0-9a-f]{32}', job_folder.name):
                continue
            journal = job_folder / 'job.json'
            row = wevia_storage_lifetime.receipt(job_folder)
            if row:
                if row.get('phase') == 'error' and 'failure' not in row:
                    message = row.get('error') or 'Rclone 执行失败。'
                    codes = {CONFLICT: 'conflict', HOST_KEY: 'host_key', UNSUPPORTED: 'unsupported_version',
                             INTERRUPTED: 'interrupted'}
                    row['failure'] = {'code': codes.get(message, 'transfer_failed'), 'message': message}
                row['id'] = journal.parent.name
                jobs.append(row)
        return sorted(jobs, key=lambda row: row.get('created', 0), reverse=True)

    def start_copy(self, command, env, name, target, mkdir, *, source=None, destination=None, directory=None,
                   expected_bytes=None):
        with self.lock:
            if self.closed:
                raise ValueError('节点正在退出。')
            folder = self.node.state / 'storage-transfers'
            folder.mkdir(mode=0o700, exist_ok=True)
            records = self.records()
            # Match the native history policy. Rust owns dispatch receipts, read
            # leases and restartable private staging, even in a shared state dir.
            running = sum(row['phase'] == 'running' and row.get('purpose') != 'read'
                          for row in records)
            terminal = [row for row in records if row['phase'] != 'running'
                        and row.get('purpose') != 'read' and not row.get('dispatch_request_id')
                        and (row.get('mode') in (None, 'segmented')
                             or row.get('mode') == 'native' and
                             (row['phase'] == 'complete' or row.get('checkpoint_discarded') is True))]
            expired = terminal[max(0, 11 - running):]
            self.cloud.retain(expired, folder)
            now = time.time()
            remotes = wevia_cloud.scope(source, destination)
            period = wevia_cloud.month(now)
            command = self.cloud.prepare(remotes, records, folder, now, command, env, expected_bytes)
            for old in expired:
                if old.get('mode') == 'native' or isinstance(old.get('original_request'), dict):
                    receipts = self.node.state / 'storage-transfer-receipts'
                    receipts.mkdir(mode=0o700, exist_ok=True)
                    wevia_storage_lifetime.write_json(receipts / (old['id'] + '.json'),
                                                      dict(old, history_pruned=True))
                shutil.rmtree(folder / old['id'])
                self.finished_transfers.discard(old['id'])
            self.jobs = {key: job for key, job in self.jobs.items() if job['process'].poll() is None}
            identifier = uuid.uuid4().hex
            job = folder / identifier
            job.mkdir(mode=0o700)
            row = {'id': identifier, 'name': name, 'target': target, 'phase': 'running', 'created': now, 'lifetime_version': 1, 'lifecycle': 'active',
                   'source': source, 'destination': destination, 'directory': directory}
            if remotes:
                row['cloud_month'] = period
            write_json(job / 'job.json', row)
            try:
                # Progress, errors and cloud receipts all use this worker's JSON log.
                # Keep account-wide log redirection outside the detached transfer.
                worker_env = {**env, 'RCLONE_LOG_FILE': '', 'RCLONE_SYSLOG': 'false', 'RCLONE_LOG_SYSTEMD': 'false'}
                launcher = ROOT.parent / ('Wevia.exe' if WINDOWS else 'wevia')
                worker_args = ([str(launcher), '__storage-transfer', str(job)]
                               if ROOT.name == 'app' and launcher.is_file()
                               else [sys.executable, '-B', '-X', 'utf8', str(Path(__file__).resolve()), str(job)])
                worker = subprocess.Popen(worker_args,
                                          env=worker_env, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                                          stderr=subprocess.DEVNULL, **DETACHED)
                self.jobs[identifier] = {'process': worker}
                self.invalidate_transfer(row)
                threading.Thread(target=self.wait_for_copy, args=(identifier, worker, row), daemon=True).start()
                with worker.stdin:
                    request = {'commands': [cmd for cmd in (command, mkdir) if cmd]}
                    worker.stdin.write(json.dumps(request).encode())
            except OSError as error:
                fail_transfer(row, {'code': 'transfer_failed', 'message': str(error)})
                write_json(job / 'job.json', row)
                raise
        return {'job': identifier}

    def wait_for_copy(self, identifier, worker, row):
        worker.wait()
        with self.lock:
            self.invalidate_transfer(row)
            # status() invalidates again when the last actual writer stops;
            # worker exit alone cannot consume that terminal transition.

    def job_folder(self, identifier):
        if not isinstance(identifier, str) or not re.fullmatch('[0-9a-f]{32}', identifier):
            raise ValueError('复制任务编号无效。')
        folder = self.node.state / 'storage-transfers' / identifier
        if not (folder / 'job.json').is_file():
            raise ValueError('找不到复制任务。')
        return folder

    def cancel(self, identifier):
        with self.lock:
            folder = self.job_folder(identifier)
            if read_json(folder / 'job.json', {}).get('phase') == 'running':
                (folder / 'cancel').touch()
            return {'accepted': True}

    def results(self, identifier, offset=0):
        folder = self.job_folder(identifier)
        if type(offset) is not int or offset < 0:
            raise ValueError('文件明细位置无效。')
        rows = []
        try:
            with (folder / 'transfer.log').open('rb') as log:
                log.seek(offset)
                for line in log:
                    try:
                        item = json.loads(line)
                    except ValueError:
                        continue
                    if item.get('object') and item.get('level') in ('info', 'error', 'critical'):
                        rows.append({'name': item['object'], 'message': item.get('msg', '')[:500]})
                    if len(rows) == 100:
                        return {'entries': rows, 'next': log.tell()}
        except FileNotFoundError:
            pass
        return {'entries': rows, 'next': None}

    def status(self):
        with self.lock:
            rows = self.records()
            # A detached worker can publish its receipt before wait() returns,
            # or finish after the panel that launched it has restarted.
            finished = {row['id'] for row in rows if row['phase'] != 'running'}
            newly_finished = finished - self.finished_transfers
            for row in rows:
                if row['id'] in newly_finished:
                    self.invalidate_transfer(row)
            self.finished_transfers = finished
            for row in rows:
                if row['phase'] == 'running':
                    folder = self.node.state / 'storage-transfers' / row['id']
                    data = log_tail(folder, row.get('progress_offset', 0))
                    for line in reversed(data.splitlines()):
                        try:
                            event = json.loads(line)
                            stats = event.get('nativeStats') if row.get('mode') == 'native' else None
                            if not isinstance(stats, dict):
                                stats = event.get('stats')
                        except (ValueError, AttributeError):
                            continue
                        if isinstance(stats, dict):
                            row.update(bytes=stats.get('bytes', 0), total=stats.get('totalBytes', 0),
                                       speed=stats.get('speed'))
                            if event.get('weviaStage') in ('upload', 'materialize'):
                                row['stage'] = event['weviaStage']
                            break
                    if (folder / 'archive.sent').is_file():
                        row['stage'] = 'materialize'
            return {'jobs': rows}

    def forget(self, source):
        self.browse_pool.forget(source)
        with self.browse_cache_lock:
            for key in list(self.browse_cache):
                if key[0] == source:
                    del self.browse_cache[key]

    def reap(self):
        self.browse_pool.reap()
        self.status()

    def close(self):
        with self.lock:
            self.closed = True
        with self.browse_cache_lock:
            self.browse_cache.clear()
        self.browse_pool.close()


def log_tail(folder, offset=0):
    try:
        with (folder / 'transfer.log').open('rb') as stream:
            size = stream.seek(0, os.SEEK_END)
            stream.seek(max(0, size - 32768, min(offset, size) if type(offset) is int else 0))
            return stream.read()
    except FileNotFoundError:
        return b''


def run_transfer(commands, folder, log):
    if (folder / 'cancel').exists():
        return 'cancelled'
    for command in commands:
        if (folder / 'cancel').exists():
            return 'cancelled'
        with wevia_storage_lifetime.Writer(command, folder, log) as writer:
            while (status := writer.poll()) is None:
                if (folder / 'cancel').exists():
                    writer.cancel()
                    return 'cancelled'
                time.sleep(.1)
        if status:
            return 'error'
    return 'complete'


def transfer_worker(folder):
    journal = folder / 'job.json'
    with (folder / 'worker.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        row = read_json(journal)
        if row.get('phase') != 'running':
            return
        try:
            request = json.load(sys.stdin)
            commands = request['commands']
            row.update(started=True, lifetime_version=1, lifecycle='active')
            wevia_storage_lifetime.write_json(journal, row)
            with (folder / 'transfer.log').open('ab', buffering=0) as log:
                row['phase'] = run_transfer(commands, folder, log)
            if row['phase'] == 'error':
                fail_transfer(row, transfer_failure(log_tail(folder)))
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            fail_transfer(row, {'code': 'transfer_failed', 'message': str(error)})
        if wevia_storage_lifetime.recover(folder, row):
            wevia_storage_lifetime.write_json(journal, row)
            return
        # A rejected start gate or an exited writer may be observed before
        # cancellation. Settle it only after recovery proves all writers gone.
        if (folder / 'cancel').exists():
            row['phase'] = 'cancelled'
            row.pop('error', None)
            row.pop('failure', None)
        if row.get('cloud_month'):
            row['cloud_bytes'] = wevia_cloud.measure_file(folder / 'transfer.log')
        wevia_storage_lifetime.write_json(journal, row)


if __name__ == '__main__':
    transfer_worker(Path(sys.argv[1]))
