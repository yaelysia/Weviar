"""Project workspaces, persistent Claude sessions and local verification jobs."""
import argparse
import base64
import copy
from contextlib import contextmanager, suppress, ExitStack
from datetime import datetime, timezone
from functools import lru_cache
from contextvars import ContextVar
import json
import hashlib
import hmac
try:
    import fcntl
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
import os
from pathlib import Path
import re
import secrets
import signal
import shlex
import shutil
import sqlite3
import subprocess
import sys
import threading
import tempfile
import time
import uuid
import zlib

import bridge
import subscription
import project_context
import live_updates as live
import sessions
import activity
import attachments
import github_events

ROOT = Path(__file__).resolve().parent
NODE_STATE = os.environ.get('WEVIA_CLAUDE_STATE')
if not NODE_STATE and (ROOT/'sync_merge.py').is_file():
    import sync_merge
    import local_changes
STATE = Path(NODE_STATE).expanduser().resolve() if NODE_STATE else ROOT / '.state'
FORWARD_PORT = 18866
WEB_PORT = 18776 if NODE_STATE else 18765
MCP_PORT = 18767
LOCK = threading.RLock()
WATCHERS = {}
WATCH_EVENTS = {}
QUOTA_CHECKERS = {}
START_LOCKS = {}
NATIVE_PROJECT_SCAN_AT = float('-inf')
TUNNEL = None
TUNNEL_LOCK = threading.Lock()
TUNNEL_CHECK_AT = 0.0
MCP_RECOVERY = None
NODE_MCP_RECOVERY_AT = 0
PROJECT_ID = re.compile(r'[a-z0-9][a-z0-9_-]{0,63}')
JOB_ID = re.compile(r'j_[a-f0-9]{24}')
DEFAULT_PROMPT = ''
READ_SCOPE = ContextVar('workbench_read_scope', default=None)
DEFAULT_RESUME_PROMPT = ('额度已恢复，请续接本会话尚未完成的任务。先核对已有改动和已返回的验证结果，'
                         '避免重复已完成的操作；每次测试结果只证明对应的代码快照。')


def now():
    return datetime.now(timezone.utc).isoformat()


def _warn(message):
    # Redirected Windows stdout may reject Chinese text. A closed diagnostic
    # stream must not interrupt delivery, receipt recovery or the watcher.
    if sys.stderr is not None:
        with suppress(OSError, ValueError):
            print(message, file=sys.stderr, flush=True)


def read(path, default=None):
    try:
        return json.loads(path.read_text(encoding='utf-8-sig'))
    except (OSError, ValueError):
        return default


def legacy_ssh_host(state_dir):
    state_dir = Path(state_dir)
    execution = read(state_dir / 'ssh-exec.json', {}) or {}
    index = read(state_dir / 'projects.json', {}) or {}
    host = execution.get('host')
    if host is None:
        for row in index.get('projects', []):
            project_id = row.get('id')
            if not isinstance(project_id, str) or not re.fullmatch(r'[A-Za-z0-9_-]+', project_id):
                continue
            settings = read(state_dir / 'projects' / project_id / 'config.json', {}) or {}
            host = settings.get('host')
            if host is not None:
                break
    if host is None:
        host = 'workbench-vps'
    if not isinstance(host, str) or host == 'local' or not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9_.-]*', host):
        raise ValueError('旧协作台的 SSH 主机别名无效')
    return host


@lru_cache(maxsize=256)
def _cached_json(path, version):
    return json.loads(Path(path).read_text(encoding='utf-8-sig'))


@contextmanager
def read_scope():
    """Share metadata lookups within one coherent view refresh, never across writes."""
    token = READ_SCOPE.set({})
    try:yield
    finally:READ_SCOPE.reset(token)


def file_version(path):
    scope = READ_SCOPE.get()
    key = ('version', str(path))
    if scope is not None and key in scope:
        if scope[key] is None:raise FileNotFoundError(str(path))
        return scope[key]
    try:stat = path.stat()
    except FileNotFoundError:
        if scope is not None:scope[key] = None
        raise
    version = (stat.st_ino, stat.st_mtime_ns, stat.st_ctime_ns, stat.st_size)
    if scope is not None:scope[key] = version
    return version


def read_cached(path, default=None):
    try:
        version = file_version(path)
        return copy.deepcopy(_cached_json(str(path), version))
    except (OSError, ValueError):
        return default


def folder(project_id):
    if not isinstance(project_id, str) or not PROJECT_ID.fullmatch(project_id):
        raise ValueError('无效的项目')
    scope = READ_SCOPE.get()
    key = ('folder', str(STATE), project_id)
    if scope is not None and key in scope:return scope[key]
    info = sessions.route_info(project_id)
    path = STATE / 'projects' / info['project_id'] / 'sessions' / project_id if info else STATE / 'projects' / project_id
    if not path.is_dir() or path.is_symlink():
        raise ValueError('项目不存在')
    if scope is not None:scope[key] = path
    return path


def runtime_folder(project_id):
    folder(project_id)
    # Source/UI/config stay in the selected Windows workspace. Heavy snapshots
    # use the WSL filesystem, avoiding a 9p round trip for every small file.
    if os.environ.get('WSL_DISTRO_NAME') and str(STATE.absolute()).startswith('/mnt/'):
        base = Path.home() / '.cache' / 'claude-workbench' / hashlib.sha256(str(ROOT).encode()).hexdigest()[:12]
    else:
        base = STATE / 'runtime'
    path = base / 'projects' / project_id
    path.mkdir(parents=True, exist_ok=True)
    return path


def baseline_path(project_id):
    parent = sessions.project_id(project_id)
    if parent != project_id:
        return baseline_path(parent)
    runtime = runtime_folder(project_id)
    target = runtime / 'baseline'
    with (runtime / 'baseline-init.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if not target.exists():
            source = folder(project_id) / 'baseline'
            if source.is_dir():
                shutil.copytree(source, target)
    return target


def download_snapshot(project_id, c, remote, target, expected_manifest=None):
    runtime = runtime_folder(project_id)
    cache = runtime / 'source-cache'
    # Serialize only cache updates/downloads. Tests on separate snapshots run
    # independently; the cache is never shared with an executing command.
    with (runtime / 'download.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if not cache.exists():
            source = baseline_path(project_id)
            if source.is_dir():
                shutil.copytree(source, cache)
        bridge.transfer(c['host'] + ':' + remote + '/', str(target) + '/', c['host'],
                        copy_dest=cache if cache.is_dir() else None)
        if expected_manifest is not None and bridge.manifest(target) != expected_manifest:
            raise RuntimeError('本机下载的工作树快照与云端捕获版本不一致')
        cache.mkdir(exist_ok=True)
        subprocess.run(['rsync', '-rltp', '--delete', str(target) + '/', str(cache) + '/'],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)


@lru_cache(maxsize=128)
def _cached_settings(path, version):
    raw = Path(path).read_bytes()
    return json.loads(raw.decode('utf-8-sig')), hashlib.sha256(raw).hexdigest()


LEGACY_VALIDATION_SETTINGS = frozenset({
    'checks', 'test_timeout_seconds', 'validation_lock', 'validation_python', 'validation_env', 'validation_budget',
})

STANDALONE_SETTINGS = {'include_paths','data_paths','reference_files','source_commit',
                       'automatic_sync','auto_git','auto_refresh_cloud'}


def settings_snapshot(project_id):
    project_id = sessions.project_id(project_id)
    with LOCK:
        path = folder(project_id) / 'config.json'
        saved, revision = _cached_settings(str(path), file_version(path))
        value = copy.deepcopy(saved)
        value.pop('editable_roots', None)
        value.setdefault('auto_resume_on_limit', True)
        value.setdefault('auto_refresh_cloud', True)
        value.setdefault('quota_resume_prompt', DEFAULT_RESUME_PROMPT)
        for key in LEGACY_VALIDATION_SETTINGS:
            value.pop(key, None)
        value.setdefault('message_mode', 'steer')
        value.setdefault('automatic_sync',True)
        value.setdefault('auto_git',True)
        if NODE_STATE:
            for key in STANDALONE_SETTINGS:
                value.pop(key,None)
        return {'config': value, 'revision': revision}


def config(project_id):
    return settings_snapshot(project_id)['config']


def state(project_id):
    return read(folder(project_id) / 'state.json', {'phase': 'stopped'})


def update_state(project_id, **values):
    with LOCK:
        value = state(project_id)
        if all(key in value and value[key] == item for key, item in values.items()):
            return value
        value.update(values, updated_at=now())
        bridge.save(folder(project_id) / 'state.json', value)
        live.notify(project_id)
    return value


def append(project_id, kind, text, **values):
    item = {'id': str(uuid.uuid4()), 'at': now(), 'kind': kind, 'text': text,
            'session_id': state(project_id).get('session_id'), **values}
    if kind == 'user':
        item.setdefault('native_uuid', item['id'])
    with LOCK, (folder(project_id) / 'messages.jsonl').open('a+b') as output:
        if output.tell():
            output.seek(-1, os.SEEK_END)
            if output.read(1)!=b'\n':output.write(b'\n')
        output.write((json.dumps(item, ensure_ascii=False) + '\n').encode())
    live.notify(project_id)
    return item


def messages(project_id, limit=200):
    path = folder(project_id) / 'messages.jsonl'
    if not path.exists():
        return []
    result = []
    # Read complete records backwards. History can grow without making every
    # refresh read and parse the entire conversation, including large messages.
    with path.open('rb') as source:
        position = source.seek(0, 2)
        parts = []
        def accept(line):
            try:
                result.append(json.loads(line))
            except ValueError:
                return False
            return len(result) >= limit
        while position:
            size = min(position, 65536)
            position -= size
            source.seek(position)
            lines = source.read(size).split(b'\n')
            if len(lines) == 1:
                parts.append(lines[0])
                continue
            if accept(b''.join([lines[-1], *reversed(parts)])):
                return list(reversed(result))
            for line in reversed(lines[1:-1]):
                if accept(line):
                    return list(reversed(result))
            parts = [lines[0]]
        if parts:
            accept(b''.join(reversed(parts)))
    return list(reversed(result))


def resolve_workspace(value):
    if not isinstance(value, str) or not value.strip():
        raise ValueError('请输入项目文件夹路径')
    if NODE_STATE:
        path = Path(value)
        if not path.is_absolute() or not path.is_dir():
            raise ValueError('请选择执行设备上已有的目录')
        return path.resolve()
    if not Path(value).is_absolute() or not Path(value).is_dir():
        value = value.strip()
    prefix = '\\\\wsl.localhost\\Ubuntu-22.04\\'
    old_prefix = '\\\\wsl$\\Ubuntu-22.04\\'
    if os.name != 'nt' and value.lower().startswith(prefix.lower()):
        value = '/' + value[len(prefix):].replace('\\', '/')
    elif os.name != 'nt' and value.lower().startswith(old_prefix.lower()):
        value = '/' + value[len(old_prefix):].replace('\\', '/')
    elif os.name != 'nt' and re.match(r'^[A-Za-z]:[\\/]', value):
        value = '/mnt/' + value[0].lower() + '/' + value[3:].replace('\\', '/')
    path = Path(value).expanduser().resolve()
    if not path.is_dir():
        raise ValueError('项目文件夹不存在：' + str(path))
    if path.parent == path:
        raise ValueError('请选择具体项目文件夹，不能使用文件系统根目录')
    return path


def validate_config(value):
    keys = {'name','workspace','host','model','effort','system_prompt','auto_resume_on_limit',
            'quota_resume_prompt','message_mode'}
    if not NODE_STATE:
        keys = keys | STANDALONE_SETTINGS
    if isinstance(value,dict):
        value = {k:v for k,v in value.items() if k not in LEGACY_VALIDATION_SETTINGS}
        value.setdefault('message_mode','steer')
        if not NODE_STATE:
            for key in ('auto_refresh_cloud','automatic_sync','auto_git'):
                value.setdefault(key,True)
    if not isinstance(value, dict) or set(value) != keys:
        raise ValueError('项目配置字段缺失或包含不支持的字段')
    value = json.loads(json.dumps(value))
    for key in ('name', 'workspace', 'model', 'system_prompt', 'quota_resume_prompt'):
        if not isinstance(value[key], str) or '\0' in value[key]:
            raise ValueError(key + ' 必须是文本')
    if not value['name'].strip():
        raise ValueError('项目名称不能为空')
    if type(value['auto_resume_on_limit']) is not bool or not value['quota_resume_prompt'].strip():
        raise ValueError('自动续接开关必须是布尔值，续接提示词不能为空')
    value['workspace'] = str(resolve_workspace(value['workspace']))
    if value['host'] != ('local' if NODE_STATE else legacy_ssh_host(STATE)):
        raise ValueError('此项目的执行位置由当前协作组件配置决定')
    if value['effort'] not in ('', 'low', 'medium', 'high', 'xhigh', 'max'):
        raise ValueError('无效的思考强度')
    if value['message_mode'] not in ('steer', 'queue'):
        raise ValueError('发送方式必须是 steer（引导）或 queue（排队）')
    if NODE_STATE:
        return value
    if not isinstance(value['source_commit'],str) or '\0' in value['source_commit']:
        raise ValueError('source_commit 必须是文本')
    if any(type(value[k]) is not bool for k in ('auto_refresh_cloud','automatic_sync','auto_git')):
        raise ValueError('同步设置必须为开关值')
    for key in ('include_paths', 'data_paths'):
        if not isinstance(value[key], list) or any(not isinstance(p, str) for p in value[key]):
            raise ValueError(key + ' 必须是路径数组')
        value[key] = [p if p == '.' and key != 'data_paths' else bridge.safe_relative(p) for p in value[key]]
    if not value['include_paths']:
        raise ValueError('同步范围不能为空')
    for relative in value['include_paths'] + value['data_paths']:
        target = Path(value['workspace']) / relative
        if not target.exists() or target.is_symlink() or not target.resolve().is_relative_to(Path(value['workspace'])):
            raise ValueError('配置路径不存在或超出项目范围：' + relative)
    if not isinstance(value['reference_files'], dict):
        raise ValueError('reference_files 必须是路径映射')
    for target, source in value['reference_files'].items():
        bridge.safe_relative(target)
        if not isinstance(source, str) or not bridge.reference_path(source).is_file():
            raise ValueError('参考文件不存在：' + str(source))
    return value


def initialize():
    with LOCK:
        index = STATE / 'projects.json'
        if index.exists():
            return
        (STATE / 'projects').mkdir(parents=True, exist_ok=True)
        bridge.save(index, {'projects': [], 'selected': None})


def register(workspace, seed=None, project_id=None, *, select=True):
    workspace = resolve_workspace(workspace)
    with LOCK:
        index = read(STATE / 'projects.json', {'projects': [], 'selected': None})
        for row in index['projects']:
            if Path(row['workspace']).resolve() == workspace or (Path(row['workspace']).is_dir() and Path(row['workspace']).samefile(workspace)):
                return {'id': row['id'], 'config': config(row['id'])}
        project_id = project_id or 'p_' + uuid.uuid4().hex[:12]
        path = STATE / 'projects' / project_id
        seed = seed or {}
        value = validate_config({'name': seed.get('name') or workspace.name or str(workspace), 'workspace': str(workspace), 'host': 'local' if NODE_STATE else legacy_ssh_host(STATE),
            'model': seed.get('model', ''), 'effort': seed.get('effort', ''),
            'system_prompt': DEFAULT_PROMPT, **({} if NODE_STATE else {'include_paths': seed.get('include_paths', ['.']),
            'data_paths': seed.get('data_paths', []),
            'reference_files': seed.get('reference_files', {}), 'source_commit': seed.get('source_commit', '')}),
            'auto_resume_on_limit': True, 'quota_resume_prompt': DEFAULT_RESUME_PROMPT})
        with ExitStack() as undo:
            path.mkdir(parents=True)
            undo.callback(shutil.rmtree, path)
            bridge.save(path / 'config.json', value)
            bridge.save(path / 'private.json', {'mcp_token': secrets.token_urlsafe(32)})
            remote_base = STATE / 'workspaces' if NODE_STATE else Path('/root/claude-workspaces')
            remote_root = remote_base / ('project-' + project_id)
            if NODE_STATE:
                remote_root.mkdir(parents=True)
                undo.callback(shutil.rmtree, remote_root)
                bridge.save(remote_root / 'control/workspace.json', {'directory': str(workspace)})
            bridge.save(path / 'state.json', {'phase': 'stopped', 'session_id': None,
                'remote_root': str(remote_root), 'prepared': False,
                'stream_offset': 0, 'parsed_offset': 0})
            index['projects'].append({'id': project_id, 'workspace': str(workspace)})
            if select or not index['selected']:
                index['selected'] = project_id
            bridge.save(STATE / 'projects.json', index)
            undo.pop_all()
        return {'id': project_id, 'config': value}


def discover_native_projects():
    global NATIVE_PROJECT_SCAN_AT
    import native_features
    with LOCK:
        now = time.monotonic()
        if now < NATIVE_PROJECT_SCAN_AT + 60:
            return
        NATIVE_PROJECT_SCAN_AT = now
    try:
        workspaces = native_features.session_workspaces()
    except (ImportError, OSError) as error:
        _warn(f'Claude 项目探测失败：{error}')
        return
    known = {Path(row['workspace']).resolve() for row in read(STATE / 'projects.json', {'projects': []})['projects']}
    for workspace in workspaces:
        if workspace in known:
            continue
        name = workspace.parent.name if workspace.name == 'project' and (workspace.parent / 'control').is_dir() else workspace.name
        register(str(workspace), seed={'name': name}, select=False)


def projects():
    initialize()
    if NODE_STATE:
        discover_native_projects()
    return [{'id': row['id'], 'name': config(row['id'])['name'], 'workspace': row['workspace'],
             'phase': state(row['id']).get('phase', 'stopped')}
            for row in read(STATE / 'projects.json', {'projects': []})['projects']]


def save_config(project_id, value):
    value = validate_config(value)
    if value['workspace'] != config(project_id)['workspace']:
        raise ValueError('项目以文件夹为标识；换文件夹请添加或选择另一个项目')
    with LOCK:
        bridge.save(folder(project_id) / 'config.json', value)
    live.notify(project_id)
    return value


def rpc(project_id, op, **values):
    if NODE_STATE:
        import remote_session
        current = state(project_id)
        if op.startswith('cli_update_'):
            values['project'] = config(project_id)['workspace']
        return remote_session.dispatch({'root': current['remote_root'], 'control_id': current.get('control_id'),
                                        'op': op, **values})
    import local_rpc
    delegated=local_rpc.request(project_id,op,values)
    if delegated is not None:return delegated['result']
    if op in ('message', 'message_status'):
        channel = live.control_channel(project_id)
        if channel and (channel.status or {}).get('rpc_api_version',0) >= 7 and channel.frames.empty():
            return channel.roundtrip({'op':op,**values}, timeout=30)
    if op.startswith('project_sync_'):
        channel=live.control_channel(project_id)
        if channel is None or (channel.status or {}).get('rpc_api_version',0)<4:
            raise subprocess.SubprocessError('项目同步连接正在恢复')
        return channel.roundtrip({'op':op,**values},timeout=90)
    if op in ('control_roundtrip','runtime_settings','capture','release') or (op=='git_sync_action' and values.get('action') in ('check','describe')):
        channel=live.control_channel(project_id)
        min_version = 3 if op in ('capture', 'git_sync_action') else 2
        if op == 'capture' and values.get('worktree') is not None:
            min_version = 6
        if channel is not None and (op in ('control_roundtrip','runtime_settings') or (channel.status or {}).get('rpc_api_version',0)>=min_version):
            return channel.roundtrip({'op':op,**values},timeout=90) if op=='capture' else channel.roundtrip({'op':op,**values})
    message = {'root': state(project_id)['remote_root'], 'op': op, 'control_id': state(project_id).get('control_id'), **values}
    message['_source'] = (ROOT / 'remote_session.py').read_text(encoding='utf-8')
    if op in ('session_operation','task_output','runtime_settings','control_roundtrip','recover_workbench_mcp'):
        message['_features_source'] = (ROOT / 'native_features.py').read_text(encoding='utf-8')
    if op=='message' and values['message'].get('attachments'):
        message['_attachments_source'] = (ROOT / 'attachments.py').read_text(encoding='utf-8')
    if op in ('capture','sync_apply') or op.startswith('git_sync_'):message['_git_source']=(ROOT/'git_history.py').read_text(encoding='utf-8')
    if op.startswith('cli_update_'):message['_updates_source'] = (ROOT / 'cli_updates.py').read_text(encoding='utf-8')
    bootstrap = ("import json,sys; x=json.load(sys.stdin); source=x.pop('_source'); "
                 "import types; m=types.ModuleType('native_features'); exec(x.pop('_features_source',''),m.__dict__); sys.modules['native_features']=m; "
                 "a=types.ModuleType('attachments'); exec(x.pop('_attachments_source',''),a.__dict__); sys.modules['attachments']=a; "
                 "u=types.ModuleType('cli_updates'); exec(x.pop('_updates_source',''),u.__dict__); sys.modules['cli_updates']=u; "
                 "g=types.ModuleType('git_history'); exec(x.pop('_git_source',''),g.__dict__); sys.modules['git_history']=g; "
                 "scope={'__name__':'remote_session'}; exec(compile(source,'remote_session.py','exec'),scope); "
                 "print(json.dumps(scope['dispatch'](x),ensure_ascii=False))")
    try:
        transport=live.control_ssh() if op in ('control_roundtrip','runtime_settings','recover_workbench_mcp') else bridge.SSH
        if op.startswith('git_sync_'):transport=[*transport,'-C']
        result = bridge.command(transport + [config(project_id)['host'], 'python3 -c ' + shlex.quote(bootstrap)],
                                data=json.dumps(message, ensure_ascii=False).encode(), timeout=180 if op.startswith('git_sync_') else 90 if op in ('capture','cli_update_health','cli_update_models') else 45 if op.startswith('cli_update_') or op=='runtime_settings' else 30)
    except subprocess.TimeoutExpired:
        raise subprocess.SubprocessError('SSH ' + op + ' 请求超时，正在重新连接') from None
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or error.stdout or b'').decode(errors='replace')[-2500:]
        text = 'SSH ' + op + ' 失败，退出码 ' + str(error.returncode) + '：' + detail
        if error.returncode == 255 or (error.returncode == 1 and not detail):
            raise subprocess.SubprocessError(text) from None
        raise RuntimeError(text) from None
    return json.loads(result.stdout)


def local_files(workspace, includes, excludes=()):
    result = {}
    for relative in includes:
        source = workspace / relative
        candidates = [source] if source.is_file() else None
        if relative=='.' and (workspace/'.git').exists():
            tracked=subprocess.run(['git','-C',str(workspace),'ls-files','--cached','--others','--exclude-standard','-z'],capture_output=True,check=True)
            candidates=[workspace/os.fsdecode(name) for name in tracked.stdout.split(b'\0') if name]
        if candidates is None:
            candidates = []
            for base, dirs, names in os.walk(source):
                base = Path(base)
                dirs[:] = [d for d in dirs if d not in bridge.SKIP | {'.state', '.workbench'} and
                           (base / d).relative_to(workspace).as_posix() not in set(excludes)|bridge.SKIP_PATHS]
                candidates.extend(base / name for name in names)
        for path in candidates:
            name = path.relative_to(workspace).as_posix()
            if any(part in bridge.SKIP for part in path.relative_to(workspace).parts) or any(name==p or name.startswith(p+'/') for p in excludes):
                continue
            if any(name==p or name.startswith(p+'/') for p in bridge.SKIP_PATHS):
                continue
            if not path.exists():
                continue
            if path.is_symlink() or any(parent.is_symlink() for parent in path.parents if parent.is_relative_to(workspace)):
                raise ValueError('同步范围包含符号链接：' + name)
            if path.name.startswith('.env') or path.name.endswith(('.pyc', '.pyo')):
                continue
            if path.is_file():
                result[name] = path
    return result


def prepare(project_id):
    parent = sessions.project_id(project_id)
    if parent != project_id:
        prepare(parent)
        update_state(project_id,prepared=True,remote_root=state(parent)['remote_root'])
        return
    if state(project_id).get('prepared'):
        return
    if NODE_STATE:
        with session_start_lock('prepare:'+project_id):
            s=state(project_id)
            if not s.get('prepared'):
                bridge.save(Path(s['remote_root'])/'control'/'workspace.json', {'directory':config(project_id)['workspace']})
                rpc(project_id,'prepare')
                update_state(project_id,prepared=True,phase='stopped')
        return
    with sync_merge.locked(project_id):
        c, s = config(project_id), state(project_id)
        if s.get('prepared'):
            return
        update_state(project_id, phase='syncing')
        rpc(project_id, 'prepare')
        runtime = runtime_folder(project_id)
        with tempfile.TemporaryDirectory(prefix='initial-', dir=runtime) as directory:
            baseline = Path(directory) / 'baseline'
            baseline.mkdir()
            posix_modes=bridge.filesystem_permissions(c['workspace'])[1]
            executables=bridge.indexed_executables(c['workspace']) if not posix_modes else set()
            for relative, source in local_files(Path(c['workspace']), c['include_paths'], c['data_paths']).items():
                target = baseline / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(source, target)
                if not posix_modes:target.chmod(0o700 if relative in executables else 0o600)
            for relative, source in c['reference_files'].items():
                target = baseline / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(bridge.reference_path(source), target)
            bridge.transfer(str(baseline) + '/', c['host'] + ':' + s['remote_root'] + '/project/', c['host'], delete=True)
            for relative in c['data_paths']:
                check_source(c, relative)
                bridge.transfer(c['workspace'] + '/' + relative + '/', c['host'] + ':' + s['remote_root'] + '/project/' + relative + '/', c['host'])
            target = runtime / 'baseline'
            previous = Path(directory) / 'previous'
            if target.exists():target.rename(previous)
            try:baseline.rename(target)
            except OSError:
                if previous.exists():previous.rename(target)
                raise
        _sync_context(project_id, initializing=True)
        update_state(project_id, prepared=True, phase='stopped')


def sync_context(project_id):
    if not state(project_id).get('prepared'):
        return _sync_context(project_id)
    with sync_merge.locked(project_id):
        return _sync_context(project_id)


def _sync_context(project_id, initializing=False):
    c,s = config(project_id),state(project_id)
    if not initializing and not s.get('prepared'):
        prepare(project_id)
        return state(project_id).get('project_context', {})
    baseline = baseline_path(project_id)
    staging = runtime_folder(project_id) / ('context-' + uuid.uuid4().hex)
    staging.mkdir()
    try:
        # Complete the project around an existing handoff without putting back
        # files deliberately deleted in the cloud or overwriting cloud edits.
        added = []
        workspace=Path(c['workspace'])
        posix_modes=bridge.filesystem_permissions(str(workspace))[1]
        executables=bridge.indexed_executables(workspace) if not posix_modes else set()
        context_files=local_files(workspace,['.'],c['data_paths'])
        config_paths=[p for p in ('.claude','.mcp.json','CLAUDE.md','AGENTS.md') if (workspace/p).exists()]
        context_files.update(local_files(workspace,config_paths,c['data_paths']))
        legacy=folder(project_id)/'baseline'
        if not (workspace/'CLAUDE.md').exists() and (legacy/'CLAUDE.md').is_file() and (legacy/'AGENTS.md').is_file():
            generated=(legacy/'AGENTS.md').read_text().replace('# AGENTS.md','# CLAUDE.md',1)
            if (legacy/'CLAUDE.md').read_text()==generated and (baseline/'CLAUDE.md').is_file() and bridge.fingerprint(baseline/'CLAUDE.md')==bridge.fingerprint(legacy/'CLAUDE.md'):
                imported=runtime_folder(project_id)/'native-rule-import.md';imported.write_text('@AGENTS.md\n')
                context_files['CLAUDE.md']=imported
        changed_configs=[]
        for relative,source in context_files.items():
            if (baseline / relative).exists():
                if (relative.startswith('.claude/') or relative in ('.mcp.json','CLAUDE.md','AGENTS.md')) and bridge.local_fingerprint(bridge.fingerprint(source),bridge.fingerprint(baseline/relative),posix_modes)!=bridge.fingerprint(baseline/relative):
                    changed_configs.append({'path':relative,'expected':bridge.fingerprint(baseline/relative)})
                continue
            target = staging / relative
            target.parent.mkdir(parents=True,exist_ok=True)
            shutil.copy2(source,target)
            if not posix_modes:target.chmod(0o700 if relative in executables else 0o600)
            added.append(relative)
        if added:
            bridge.transfer(str(staging)+'/',c['host']+':'+s['remote_root']+'/project/',c['host'],ignore_existing=True)
            shutil.copytree(staging,baseline,dirs_exist_ok=True)
        if changed_configs:
            changed_dir=staging/'changed-configs';changed_dir.mkdir()
            for item in changed_configs:
                target=changed_dir/item['path'];target.parent.mkdir(parents=True,exist_ok=True)
                shutil.copy2(context_files[item['path']],target)
                if not posix_modes:target.chmod(0o700 if bridge.fingerprint(baseline/item['path']).endswith(':x') else 0o600)
            bridge.transfer(str(changed_dir)+'/',c['host']+':'+s['remote_root']+'/control/'+staging.name+'/',c['host'])
            rpc(project_id,'context_config',incoming=staging.name,files=changed_configs)
            shutil.copytree(changed_dir,baseline,dirs_exist_ok=True)
        mode_changes=[]
        for relative,source in context_files.items():
            old=legacy/relative;current=baseline/relative
            if posix_modes and old.is_file() and current.is_file():
                expected=old.stat().st_mode&0o777;desired=source.stat().st_mode&0o777
                if expected!=desired and current.stat().st_mode&0o777==expected:
                    mode_changes.append({'path':relative,'expected':expected,'mode':desired})
        repaired=[]
        if mode_changes:
            repaired=rpc(project_id,'file_modes',files=mode_changes)['updated']
            by_path={item['path']:item['mode'] for item in mode_changes}
            for relative in repaired:(baseline/relative).chmod(by_path[relative])
        def verify_receipt(head, refs):
            return rpc(project_id, 'git_context_status', head=head, refs=refs)
        metadata,bundle = project_context.export_git(c['workspace'],staging,s.get('project_context'),verify_receipt)
        while bundle:
            bridge.transfer(str(bundle),c['host']+':'+s['remote_root']+'/control/project.bundle',c['host'])
            receipt = rpc(project_id,'git_context',**metadata)
            bundle.unlink()
            if metadata.get('prerequisite') and receipt.get('need_full'):
                metadata,bundle = project_context.export_git(c['workspace'],staging)
                continue
            metadata = {**receipt,'source_signature':metadata['source_signature']}
            break
        update_state(project_id,project_context={**metadata,'added_files':len(added),'updated_configs':len(changed_configs),'repaired_modes':len(repaired),'updated_at':now()})
        return state(project_id)['project_context']
    finally:
        shutil.rmtree(staging)


def check_source(c, relative, commit=None):
    expected = commit or c['source_commit']
    if expected:
        actual = bridge.command(['git', '-C', str(Path(c['workspace']) / relative), 'rev-parse', 'HEAD']).stdout.decode().strip()
        if actual != expected:
            if commit:
                raise ValueError(f'本机固定数据 {relative} 的提交 {actual} 与工作树要求的 {commit} 不一致')
            raise ValueError('来源提交与项目配置不一致：' + relative)


def materialize_data(c, workspace, stack=None, cache=None, data_commits=None):
    views = {}
    for relative in c['data_paths']:
        commit = (data_commits or {}).get(relative)
        check_source(c, relative, commit)
        source = Path(c['workspace']) / relative
        target = workspace / relative
        if source.is_symlink() or not source.resolve().is_relative_to(Path(c['workspace']).resolve()):
            raise ValueError('固定数据来源已变为符号链接或超出项目目录：' + relative)
        if target.exists() or target.is_symlink():
            raise ValueError('固定数据与代码快照路径冲突：' + relative)
        target.parent.mkdir(parents=True, exist_ok=True)
        # Real directories preserve resolve()/relative_to() semantics. Reflinks
        # share storage when supported; ordinary copies still isolate writes.
        if stack is not None:
            import fixed_data
            mounted = stack.enter_context(fixed_data.mounted(source, target, cache))
            if mounted is not None:views[relative] = mounted
        else:
            bridge.command(['cp', '--archive', '--reflink=auto', '--', str(source), str(target)])
        check_source(c, relative, commit)
    return views


def token(project_id):
    secret = read(folder(project_id) / 'private.json')['mcp_token']
    if NODE_STATE:
        session = state(project_id).get('session_id')
        if not session:
            raise ValueError('此项目尚未启动原生会话')
        return hmac.digest(secret.encode(), session.encode(), 'sha256').hex()
    return secret


def windows_ssh_forward(forward, *, retire=False):
    """Look up the actual Windows SSH client behind the WSL interop process."""
    executable = bridge.command(['wslpath', '-w', bridge.SSH[0]], timeout=5).stdout.decode().strip()
    pattern = r'(?:^|\s)-R\s+"?' + re.escape(forward) + r'"?(?:\s|$)'
    script = r"""$ErrorActionPreference='Stop'
$client='%s'
$forward='%s'
$hostPattern='%s'
$forwardProcesses = @(Get-CimInstance Win32_Process -Filter "Name='ssh.exe'" | Where-Object {
    $_.ExecutablePath -eq $client -and $_.CommandLine -match $forward -and $_.CommandLine -match $hostPattern
})
""" % (executable.replace("'", "''"), pattern.replace("'", "''"),
           r'\s' + re.escape(legacy_ssh_host(STATE)) + r'"?$')
    if retire:
        script += """$forwardProcesses | ForEach-Object {
    $result = Invoke-CimMethod -InputObject $_ -MethodName Terminate
    if ($result.ReturnValue -notin 0,9) { throw '旧 MCP 转发仍在使用管理端口' }
}
"""
    script += "$forwardProcesses.Count"
    encoded = base64.b64encode(script.encode('utf-16le')).decode()
    result = bridge.command(['/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe',
                             '-NoProfile', '-NonInteractive', '-EncodedCommand', encoded],
                            timeout=20 if retire else 5)
    return int(result.stdout.strip()) > 0


def retire_legacy_tunnel():
    pid_file = STATE / 'reverse-tunnel.pid'
    legacy = f'127.0.0.1:{FORWARD_PORT}:127.0.0.1:{WEB_PORT}'
    try:
        pid = int(pid_file.read_text())
        args = Path('/proc', str(pid), 'cmdline').read_bytes().split(b'\0')
        if legacy.encode() in args and b'-R' in args and any(arg.lower().endswith(b'ssh.exe') for arg in args):
            os.kill(pid, signal.SIGTERM)
            pid_file.unlink(missing_ok=True)
    except (FileNotFoundError, ProcessLookupError, ValueError):
        pass
    # A Windows ssh.exe can outlive its WSL relay and its recorded Linux PID.
    # Retire only this client's old forwarding specification, before serving HTTP.
    if os.environ.get('WSL_DISTRO_NAME') and Path(bridge.SSH[0]).is_file():
        windows_ssh_forward(legacy, retire=True)


def ensure_tunnel():
    global TUNNEL, TUNNEL_CHECK_AT
    if NODE_STATE:
        return
    with TUNNEL_LOCK:
        if time.monotonic() < TUNNEL_CHECK_AT:
            return
        pid_file = STATE / 'reverse-tunnel.pid'
        forward = f'127.0.0.1:{FORWARD_PORT}:127.0.0.1:{MCP_PORT}'
        TUNNEL_CHECK_AT = time.monotonic() + 15
        try:
            host = legacy_ssh_host(STATE)
            if os.environ.get('WSL_DISTRO_NAME') and Path(bridge.SSH[0]).suffix.lower() == '.exe':
                # /init may remain alive with the original argv after ssh.exe exits.
                alive = windows_ssh_forward(forward)
            else:
                alive = TUNNEL is not None and TUNNEL.poll() is None
                if not alive and pid_file.exists():
                    with suppress(OSError, ValueError):
                        previous = int(pid_file.read_text())
                        command = Path('/proc', str(previous), 'cmdline').read_bytes().split(b'\0')
                        alive = bool(command and Path(os.fsdecode(command[0])).name == 'ssh'
                                     and b'-R' in command and forward.encode() in command and command[-2:] == [host.encode(), b''])
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            # A failed inspection cannot justify starting a competing forward.
            TUNNEL_CHECK_AT = time.monotonic() + 3
            _warn(f'MCP 隧道检查失败：{error}')
            return
        if alive:
            return True
        with (STATE / 'reverse-tunnel.log').open('ab') as log:
            TUNNEL = subprocess.Popen(bridge.SSH + ['-N', '-T', '-o', 'ExitOnForwardFailure=yes',
                '-R', forward, host],
                stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
        pid_file.write_text(str(TUNNEL.pid))


def record_queued_input(project_id, message):
    if 'history_offset' not in message:  # Queued by an older node or an automatic continuation.
        return
    path = folder(project_id) / 'messages.jsonl'
    recorded = False
    try:
        with path.open('rb') as history:
            history.seek(message['history_offset'])
            for line in history:
                try:
                    if json.loads(line).get('id') == message['id']:
                        recorded = True
                        break
                except (ValueError, AttributeError):
                    continue
    except FileNotFoundError:
        pass
    if not recorded:
        append(project_id, 'user', message['text'], id=message['id'], at=message['at'],
               session_id=message['history_session'], delivery='queued', message_mode=message['message_mode'],
               **({'attachments': message['attachments']} if message.get('attachments') else {}))
    if (state(project_id).get('last_input_at') or '') < message['at']:
        sessions.note_input(project_id, message)


def await_input(project_id, message, receipt, *, notice_seq=None):
    """Keep the original message until the native CLI confirms its identity."""
    bound = (receipt.get('session_id') or message.get('expected_session_id')
             or message.get('history_session') or state(project_id).get('session_id'))
    record = {'version': 2, 'message': message, 'session_id': bound,
              'delivery_state': receipt.get('delivery_state', 'legacy_unverified')}
    if notice_seq is not None:
        record.update(notice_seq=notice_seq, notice_started=time.time())
    if receipt.get('reason'):
        record['reason'] = receipt['reason']
    bridge.save(folder(project_id) / 'awaiting-cli' / message['id'], record)
    if record['delivery_state'] in ('queued', 'submitted'):
        update_state(project_id, input_receipts_pending=True)
    return record


def confirm_awaiting_input(project_id, identifier, session_id):
    with LOCK:
        path = folder(project_id) / 'awaiting-cli' / identifier
        if not path.is_file() or not session_id:
            return False
        receipt = read(path, {})
        bound = receipt.get('session_id') or state(project_id).get('session_id')
        if bound != session_id:
            return False
        activity.confirm_input(project_id, identifier)
        if receipt.get('notice_seq'):
            try:
                github_events.Store(STATE).sent(receipt['notice_seq'], identifier)
            except sqlite3.Error as error:
                # Keep the durable receipt for the next check. A notification
                # store failure cannot be allowed to stop the output stream.
                _warn(f'通知交付回执暂未更新：{error}')
                return False
        for item in receipt.get('message', {}).get('attachments', ()):
            (attachments.path(project_id, item['id']) / 'draft').unlink(missing_ok=True)
        confirmed = now()
        update_state(project_id, last_delivered_at=confirmed, last_delivered_message_id=identifier,
                     cli_confirmed_at=confirmed)
        path.unlink(missing_ok=True)
        return confirmed


def awaiting_inputs(project_id):
    for path in (folder(project_id) / 'awaiting-cli').glob('*'):
        if path.is_file() and re.fullmatch(r'[a-f0-9-]{36}', path.name):
            yield path


def refresh_input_receipts(project_id, after='', *, stopped=False):
    """One bounded batch per watcher tick, including after a lost RPC reply."""
    base = folder(project_id) / 'awaiting-cli'
    keys = sorted(path.name for path in awaiting_inputs(project_id) if path.name > after)
    if not keys:
        return ''
    batch = keys[:200]
    values = rpc(project_id, 'message_status', ids=batch)['messages']
    with LOCK:
        for identifier in batch:
            path = base / identifier
            if not path.exists():
                continue
            value = values[identifier]
            if value.get('delivery_state') == 'confirmed':
                confirm_awaiting_input(project_id, identifier, value.get('session_id'))
                continue
            previous = read(path, {})
            updated = {**previous, 'delivery_state': value.get('delivery_state', 'uncertain')}
            if updated['delivery_state'] == 'missing':
                updated.update(delivery_state='uncertain', reason='执行端没有找到收据，原消息已保留')
            if previous.get('session_id') and value.get('session_id') and previous['session_id'] != value['session_id']:
                updated.update(delivery_state='uncertain', reason='收据的原生会话不匹配，原消息已保留')
            elif value.get('session_id'):
                updated['session_id'] = value['session_id']
            if value.get('reason'):
                updated['reason'] = value['reason']
            if previous.get('notice_seq') and not previous.get('notice_checked'):
                try:
                    if github_events.Store(STATE).check_managed(
                            previous['notice_seq'], identifier, previous['notice_started'], stopped=stopped):
                        updated['notice_checked'] = True
                except sqlite3.Error as error:
                    _warn(f'通知交付状态暂未更新：{error}')
            if updated != previous:
                bridge.save(path, updated)
    return batch[-1] if len(keys) > len(batch) else ''


def send(project_id, text, message_mode=None, attachment_ids=None, sync_before=False):
    sync_before = sync_before and not NODE_STATE
    with LOCK:
        if NODE_STATE:
            from cc_terminal import check_managed_writer
            check_managed_writer(state(project_id))
        files = attachments.select(project_id, attachment_ids or [])
        if not isinstance(text, str) or (not text.strip() and not files):
            raise ValueError('请输入项目指令')
        mode = config(project_id)['message_mode'] if message_mode is None else message_mode
        if mode not in ('steer', 'queue'):
            raise ValueError('发送方式必须是 steer（引导）或 queue（排队）')
        identifier = str(uuid.uuid4())
        item = {'id': identifier, 'native_uuid': identifier, 'at': now(), 'kind': 'user', 'delivery': 'queued',
                'session_id': state(project_id).get('session_id'), 'text': text, 'message_mode': mode,
                **({'attachments': files} if files else {})}
        outbox = folder(project_id) / 'outbox'
        history = folder(project_id) / 'messages.jsonl'
        queued = {key: item[key] for key in ('id', 'text', 'at', 'message_mode', 'attachments') if key in item}
        if not NODE_STATE:
            queued.update(sync_before_explicit=bool(sync_before), sync_before=bool(sync_before))
        queued.update(history_offset=history.stat().st_size if history.exists() else 0, history_session=item['session_id'])
        # This one durable record owns delivery and can reconstruct a missing transcript entry.
        bridge.save(outbox / (identifier + '.json'), queued)
        try:
            record_queued_input(project_id, queued)
        except OSError:
            pass  # The watcher retries the recorded input before delivering it.
        # A user message goes straight to the CLI. Usage checks only schedule
        # automatic continuations; an in-flight lookup must not reinstate a wait.
        phase = 'working' if state(project_id).get('phase') == 'working' else 'queued'
        update_state(project_id, phase=phase, quota_wait=None, quota_error_seen=False, turn_rate_limit=None)
    ensure_watch(project_id)
    if not NODE_STATE and config(project_id).get('automatic_sync',True):
        import project_sync
        project_sync.wake(project_id)
    return item


def offer_github_event(route):
    """Hand one pending event to the original live CLI without starting it."""
    state_now = state(route)
    native = state_now.get('native') or {}
    if (state_now.get('quota_wait') or state_now.get('phase') not in ('idle', 'working')
            or not state_now.get('session_id') or not state_now.get('cli_alive') or state_now.get('connected') is False
            or not native.get('github_event_watch') or native.get('input_delivery_version') != 2):
        return
    store = github_events.Store(STATE)
    event = store.claim(route, state_now['session_id'])
    if not event:
        return
    seq = event['seq']
    identifier = github_events.message_id(event)
    # One durable CLI receipt owns delivery until acknowledged, including
    # after a restart. A lost RPC reply may only retry the same UUID.
    with LOCK:
        pending = read(folder(route) / 'awaiting-cli' / identifier, {})
        if pending.get('notice_seq') == seq:
            store.check_managed(seq, identifier, pending['notice_started'])
            return
    text = github_events.notification(store.members(seq))
    message = {'id': identifier, 'text': text, 'at': now(), 'origin': 'github_event', 'message_mode': 'queue',
               'expected_session_id': state_now['session_id']}
    receipt = rpc(route, 'message', message=message)
    if not receipt.get('queued'):
        store.release(seq)
        return
    with LOCK:
        await_input(route, message, receipt, notice_seq=seq)
        if not any(row['id'] == identifier for row in messages(route)):
            append(route, 'user', text, id=identifier, delivery='queued', origin='github_event',
                   message_mode='queue', session_id=state_now['session_id'])
        if receipt.get('delivery_state') == 'confirmed':
            confirm_awaiting_input(route, identifier, receipt.get('session_id'))


def github_watches(route):
    return github_events.Store(STATE).list(route, state(route).get('session_id'))


def ensure_watch(project_id):
    with LOCK:
        WATCH_EVENTS.setdefault(project_id, threading.Event()).set()
        if project_id in WATCHERS and WATCHERS[project_id].is_alive():
            return
        thread = threading.Thread(target=watch, args=(project_id,),name='watch-'+project_id, daemon=True)
        WATCHERS[project_id] = thread
        thread.start()


def reconcile_connections():
    """Repair local subscriptions only; never restart a CLI or create a prompt."""
    global MCP_RECOVERY, NODE_MCP_RECOVERY_AT
    active=False
    mcp_routes = []
    # Share only this round's route/path metadata; state() still reads current
    # state under LOCK when update_state writes. New watchers get their own view.
    with read_scope():
        for project in projects():
            for route in sessions.runtimes(project['id']):
                s=state(route)
                receipts_pending = s.get('input_receipts_pending')
                if not s.get('prepared') or (not receipts_pending and s.get('phase') not in ('starting','working','queued','waiting_input','idle','syncing','quota_wait','quota_paused')):continue
                if s.get('cli_alive') is False and not receipts_pending and not s.get('quota_wait') and not any((folder(route)/'outbox').glob('*.json')):continue
                active=True
                if s.get('phase') == 'idle' and s.get('cli_alive') and s.get('native', {}).get('initialized'):
                    mcp_routes.append(route)
                with LOCK:
                    thread=WATCHERS.get(route)
                    if thread is not None and thread.is_alive():continue
                    recovery=s.get('connection_recovery') or {}
                    update_state(route,connected=False,connection_recovery={'status':'connecting','attempt':recovery.get('attempt',0)+1,
                        'since':recovery.get('since') or now(),'reason':'输出订阅进程已退出，正在恢复'})
                    ensure_watch(route)
    if active and (NODE_STATE or ensure_tunnel()) and mcp_routes and not (MCP_RECOVERY and MCP_RECOVERY.is_alive()):
        if NODE_STATE:
            if time.monotonic() < NODE_MCP_RECOVERY_AT:
                return
            NODE_MCP_RECOVERY_AT = time.monotonic()+15
        MCP_RECOVERY = threading.Thread(target=recover_workbench_connections, args=(mcp_routes,),
                                        name='workbench-mcp-recovery', daemon=True)
        MCP_RECOVERY.start()


def recover_workbench_connections(routes):
    import native_runtime
    for route in routes:
        if live.STOPPING.is_set():
            return
        if not NODE_STATE and live.control_channel(route) is None:
            continue
        try:
            native_runtime.recover_workbench_mcp(route)
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
            # The next tunnel check retries if the channel or session was changing.
            continue


def start_connection_monitor():
    def loop():
        while not live.STOPPING.wait(3):
            try:reconcile_connections()
            except Exception as error:
                _warn(f'连接自愈检查失败：{error}')
    threading.Thread(target=loop,name='connection-health',daemon=True).start()


def session_start_lock(project_id):
    with LOCK:
        return START_LOCKS.setdefault(project_id, threading.RLock())


def start_remote(project_id):
    with session_start_lock(project_id):
        if NODE_STATE and (sid := state(project_id).get('session_id')):
            from cc_terminal import check_managed_writer
            with session_start_lock('interactive:' + sid):
                check_managed_writer(state(project_id))
                return _start_remote(project_id)
        return _start_remote(project_id)


def _start_remote(project_id):
    import native_runtime
    c, s = config(project_id), state(project_id)
    native_cwd = sessions.native_workspace(project_id) if NODE_STATE else None
    if NODE_STATE and s.get('session_id') and not s.get('fresh_session'):
        import remote_session
        if remote_session.legacy_session_running(Path(native_cwd or c['workspace']), s['session_id']):
            raise ValueError('此会话正在项目同步协作台运行，请在那里继续。')
    prepare(project_id)
    ensure_tunnel()
    c, s = config(project_id), state(project_id)
    selection = native_runtime.launch_selection(c, s)
    if not s.get('session_id'):
        update_state(project_id, session_id=str(uuid.uuid4()), fresh_session=True)
        s = state(project_id)
    if NODE_STATE:
        from wevia_update import PORT
        mcp_url = f'http://127.0.0.1:{PORT}/mcp/{project_id}'
    else:
        mcp_url = f'http://127.0.0.1:{FORWARD_PORT}/mcp/{project_id}'
    binding = (sessions.route_info(project_id) or {}).get('weviar_project') if NODE_STATE else None
    update_state(project_id, phase='starting', error=None)
    result = rpc(project_id, 'start', id=project_id, source=(ROOT / 'remote_session.py').read_text(),
        model=selection.get('model'), effort=selection.get('effort'), session_id=None if s.get('fresh_session') else s.get('session_id'),
        permission_mode=s.get('launch_permission') or ((s.get('native') or {}).get('permission_mode') if not s.get('fresh_session') else None),
        new_session_id=s.get('session_id') if s.get('fresh_session') else None,
        session_name=sessions.launch_title(project_id), system_prompt=c['system_prompt'],
        features_source=(ROOT / 'native_features.py').read_text(encoding='utf-8'),
        sync_source=(ROOT / 'sync_runtime.py').read_text(encoding='utf-8'),
        mcp_url=mcp_url,
        mcp_token=token(project_id),
        weviar_project=binding, native_cwd=native_cwd,
        project_snapshot=read(folder(project_id) / 'project-snapshot.json', None) if binding else None)
    if result.get('started'):
        update_state(project_id, active_prompt=c['system_prompt'], **selection, launch_pending=False,launch_permission=None)
    elif result.get('already_running') and s.get('launch_pending'):
        # A stale local connection can look stopped while the remote CLI lives.
        # Apply the saved selection before the watcher delivers the first input.
        native_runtime.apply_running(project_id, selection)
    append(project_id, 'event', '常驻会话已连接。')
    return result


def native_control(project_id, request):
    if not isinstance(request,dict):
        raise ValueError('原生控制请求必须是对象')
    value = rpc(project_id,'native_control',id=str(uuid.uuid4()),request=request)
    ensure_watch(project_id)
    return {**value,'message':'已发送给 Claude Code：'+str(request.get('subtype',''))}


def native_response(project_id, identifier, response):
    if not isinstance(identifier,str) or not isinstance(response,dict):
        raise ValueError('请提供原生请求 id 和响应对象')
    value = rpc(project_id,'native_response',id=str(uuid.uuid4()),request_id=identifier,response=response)
    with LOCK:
        native = state(project_id).get('native',{})
        native['requests'] = [r for r in native.get('requests',[]) if r['id']!=identifier]
        update_state(project_id,native=native)
    append(project_id,'event','已将你的选择返回 Claude Code。')
    ensure_watch(project_id)
    return {**value,'message':'已返回原生会话'}


def reset_seconds(value):
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return float(value) if value > 0 else None
    if isinstance(value, str):
        try:
            return datetime.fromisoformat(value.replace('Z', '+00:00')).timestamp()
        except ValueError:
            return None
    return None


def wait_for_quota(project_id, event):
    s = state(project_id)
    info = s.get('turn_rate_limit') or {}
    if info.get('status') != 'rejected' or info.get('rateLimitType') != 'five_hour' or info.get('isUsingOverage'):
        return False
    waiting = s.get('quota_wait')
    if not waiting:
        reset = reset_seconds(info.get('resetsAt'))
        if reset is not None and reset <= time.time():return False
        waiting = {'id': event.get('uuid') or str(uuid.uuid4()), 'session_id': s.get('session_id'),
                   'detected_at': now(), 'reset_at': reset, 'next_check_at': max(time.time() + 15, reset + 15) if reset else time.time() + 300,
                   'cancelled': False}
        append(project_id, 'event', '五小时额度已耗尽，保留原任务；额度恢复后自动续接可在项目设置中关闭。')
    enabled = config(project_id)['auto_resume_on_limit'] and not waiting['cancelled']
    update_state(project_id, phase='quota_wait' if enabled else 'quota_paused', quota_wait=waiting,
                 error=None, quota_error_seen=False)
    return True


def cancel_quota_resume(project_id):
    with LOCK:
        waiting = state(project_id).get('quota_wait')
        if waiting:
            waiting.update(cancelled=True)
            update_state(project_id, quota_wait=waiting, phase='quota_paused')
            append(project_id, 'event', '已取消本次自动续接；任务与会话保留。')


def resume_quota_if_ready(project_id):
    with LOCK:
        s, c = state(project_id), config(project_id)
        waiting = s.get('quota_wait')
        if not waiting:
            return
        if not c['auto_resume_on_limit'] or waiting['cancelled']:
            update_state(project_id, phase='quota_paused')
            return
        update_state(project_id, phase='quota_wait')
        if time.time() < waiting['next_check_at']:
            return
        if waiting['session_id'] != s.get('session_id'):
            cancel_quota_resume(project_id)
            return
    retry = None
    try:
        usage = subscription.query(STATE, fresh_after=waiting['next_check_at']).get('usage', {})
        required = ['five_hour', 'seven_day']
        if 'opus' in (s.get('model') or c['model']).lower():
            required.append('seven_day_opus')
        if 'sonnet' in (s.get('model') or c['model']).lower():
            required.append('seven_day_sonnet')
        five = usage.get('five_hour', {}).get('utilization')
        if not isinstance(five, (int, float)):
            raise RuntimeError('订阅接口未提供五小时额度，稍后重新核验')
        blocked = [usage[key] for key in required if isinstance(usage.get(key, {}).get('utilization'), (int, float))
                   and usage[key]['utilization'] >= 100]
        if blocked:
            resets = [reset_seconds(row.get('resets_at')) for row in blocked]
            retry = {'next_check_at':max([time.time() + 300] + [v + 15 for v in resets if v]),
                     'last_error':'额度尚未恢复，继续等待'}
    except Exception as error:
        retry = {'next_check_at':time.time() + 300, 'last_error':str(error)}
    with LOCK:
        latest = state(project_id).get('quota_wait')
        if not latest or latest['id'] != waiting['id'] or latest['cancelled']:
            return
        if not config(project_id)['auto_resume_on_limit']:
            update_state(project_id, phase='quota_paused')
            return
        if retry:
            latest.update(retry)
            update_state(project_id, quota_wait=latest)
            return
        outbox = folder(project_id) / 'outbox'
        outbox.mkdir(exist_ok=True)
        if not any(outbox.glob('*.json')):
            identifier = str(uuid.uuid5(uuid.NAMESPACE_URL, 'workbench-quota:' + project_id + ':' + waiting['id']))
            text = c['quota_resume_prompt']
            completed = [row for row in jobs(project_id) if row['status'] == 'completed' and row['updated_at'] >= waiting['detected_at']]
            if completed:
                text += '\n\n等待期间完成的验证（只对应各自快照）：\n' + json.dumps([
                    {k: row.get(k) for k in ('id', 'name', 'passed', 'exit_code')} for row in completed], ensure_ascii=False)
            bridge.save(outbox / (identifier + '.json'), {'id': identifier, 'text': text, 'at': now(), 'origin': 'quota_resume'})
            if not any(row['id'] == identifier for row in messages(project_id)):
                append(project_id, 'user', text, id=identifier, delivery='queued', origin='quota_resume')
        update_state(project_id, phase='queued', quota_wait=None, quota_error_seen=False, last_rate_limit=None)
        append(project_id, 'event', '已确认额度恢复，正在续接原会话。')
        WATCH_EVENTS.setdefault(project_id, threading.Event()).set()


def check_quota_in_background(project_id):
    with LOCK:
        waiting = state(project_id).get('quota_wait')
        if not waiting:
            return
        enabled = config(project_id)['auto_resume_on_limit'] and not waiting['cancelled']
        update_state(project_id, phase='quota_wait' if enabled else 'quota_paused')
        if not enabled or time.time() < waiting['next_check_at']:
            return
        previous = QUOTA_CHECKERS.get(project_id)
        if previous is not None and previous.is_alive():
            return
        # Subscription queries can take much longer than a poll. Keep the
        # delivery loop available for user messages and native controls.
        thread = threading.Thread(target=resume_quota_if_ready, args=(project_id,), daemon=True)
        QUOTA_CHECKERS[project_id] = thread
        thread.start()


def parse_stream(project_id):
    with LOCK:
        _parse_stream(project_id)


def _parse_stream(project_id):
    path = folder(project_id) / 'stream.jsonl'
    if not path.exists():
        return
    s = state(project_id)
    offset = s.get('parsed_offset', 0)
    partial = s.get('partial_text', '')
    updates = {}
    base = folder(project_id)
    journal = base/'stream-append.json'
    checkpoint = read(journal)
    replayed = set()
    if checkpoint:
        messages_path = base/'messages.jsonl'
        if messages_path.exists():
            with messages_path.open('rb') as history:
                history.seek(checkpoint['messages_size'])
                for raw in history:
                    try:record = json.loads(raw)
                    except ValueError:continue
                    if 'stream_key' in record:replayed.add(record['stream_key'])

    def append_block(index, kind, text, **fields):
        nonlocal checkpoint
        key = f'{offset}:{index}'
        if key in replayed:return
        if checkpoint is None:
            messages_path = base/'messages.jsonl'
            checkpoint = {'messages_size':messages_path.stat().st_size if messages_path.exists() else 0}
            bridge.save(journal, checkpoint)
        append(project_id, kind, text, stream_key=key, **fields)
        replayed.add(key)

    def apply(**values):
        s.update(values)
        updates.update(values)

    def remember_tool(identifier):
        if identifier:
            # Keep the boundary, not a rolling list. Activity deduplicates by
            # (session, tool id) and preserves rowid through progress updates.
            if not s.get('turn_tool_ids'):
                apply(turn_tool_ids=[identifier])

    with path.open('rb') as stream:
        stream.seek(offset)
        while True:
            line = stream.readline()
            if not line or not line.endswith(b'\n'):
                break
            offset = stream.tell()
            try:
                event = json.loads(line)
            except ValueError:
                continue
            kind = event.get('type')
            if kind == 'rate_limit_event':
                apply(last_rate_limit=event.get('rate_limit_info', {}), turn_rate_limit=event.get('rate_limit_info', {}),
                      last_rate_limit_at=event.get('timestamp') or now())
            elif kind == 'system' and event.get('subtype') == 'init':
                if s.get('session_id') and event.get('session_id') and event['session_id']!=s['session_id']:
                    partial = ''
                    apply(turn_tool_ids=[], completed_tool_ids=[], conversation_started=False,draft=True,first_prompt=None,conversation_started_at=None,
                          last_delivered_message_id=None,last_delivered_at=None,cli_confirmed_at=None,turn_rate_limit=None)
                apply(session_id=event.get('session_id'), model=event.get('model'),
                      mcp_servers=event.get('mcp_servers', []), fresh_session=False)
            elif kind == 'tool_progress' and not event.get('heartbeat'):
                remember_tool(event.get('tool_use_id'))
            elif kind == 'stream_event':
                delta = event.get('event', {}).get('delta', {})
                progress = event.get('event', {}).get('type') == 'message_start' or delta.get('type') in ('text_delta', 'thinking_delta', 'input_json_delta')
                if progress and s.get('completed_tool_ids'):
                    apply(completed_tool_ids=[])
                if progress and s.get('quota_wait'):
                    apply(quota_wait=None, quota_error_seen=False, phase='working')
                    append(project_id, 'event', 'CLI 已自行继续，保留本次执行，不再追加续接指令。')
                if delta.get('type') == 'text_delta':
                    partial += delta.get('text', '')
                    apply(phase='working')
            elif kind == 'user':
                if s.get('completed_tool_ids'):
                    apply(completed_tool_ids=[])
                identifier = event.get('uuid')
                if isinstance(identifier,str) and re.fullmatch(r'[0-9a-f-]{36}',identifier):
                    # Use the session already established by this stream's
                    # init record when an old local marker has no binding.
                    receipt = base/'awaiting-cli'/identifier
                    if receipt.is_file() and not read(receipt, {}).get('session_id') and s.get('session_id'):
                        bridge.save(receipt, {**read(receipt, {}), 'session_id':s['session_id']})
                    confirmed = confirm_awaiting_input(project_id, identifier, event.get('session_id'))
                    if confirmed:
                        apply(last_delivered_at=confirmed,last_delivered_message_id=identifier,cli_confirmed_at=confirmed)
            elif kind == 'assistant':
                if event.get('error') == 'rate_limit':
                    apply(quota_error_seen=True)
                elif not event.get('error') and s.get('quota_wait'):
                    apply(quota_wait=None, quota_error_seen=False)
                    append(project_id, 'event', 'CLI 已自行继续，保留本次执行，不再追加续接指令。')
                apply(phase='working')
                for index,item in enumerate(event.get('message', {}).get('content', [])):
                    if item.get('type') == 'text':
                        append_block(index, 'assistant', item.get('text', ''), native_uuid=event.get('uuid'), session_id=event.get('session_id') or s.get('session_id'))
                        partial = ''
                    elif item.get('type') == 'tool_use':
                        remember_tool(item.get('id'))
                        data = item.get('input', {})
                        detail = data.get('file_path') or data.get('path') or data.get('suite') or data.get('name') or data.get('argv') or data.get('job_id') or data.get('pattern') or ''
                        append_block(index, 'tool', item.get('name', '') + (' · ' + str(detail) if detail else ''),
                               tool_use_id=item.get('id'), native_uuid=event.get('uuid'), session_id=event.get('session_id') or s.get('session_id'))
            elif kind == 'result':
                # Tool results are user blocks within a turn. Only the CLI result ends it.
                apply(turn_tool_ids=[], completed_tool_ids=s.get('turn_tool_ids', []))
                limited = event.get('api_error_status') == 429 or s.get('quota_error_seen')
                failed = bool(event.get('is_error') or limited)
                waiting = False
                if limited:
                    # The quota handler reads persisted state. Flush at this
                    # semantic boundary, rather than once per token delta.
                    update_state(project_id, **updates)
                    updates.clear()
                    waiting = wait_for_quota(project_id, event)
                    s = state(project_id)
                if not waiting:
                    apply(phase='attention' if failed else 'idle',
                          error=(event.get('result') or ('CLI 因限额停止，请查看订阅用量' if limited else 'CLI 执行失败，请查看会话日志')) if failed else None,
                          quota_error_seen=False)
                apply(turn_rate_limit=None, session_id=event.get('session_id') or s.get('session_id'), last_usage=event.get('usage', {}))
                if not NODE_STATE:
                    import cloud_changes
                    cloud_changes.dirty(project_id)
                partial = ''
    if offset != s.get('parsed_offset', 0) or updates or partial != s.get('partial_text', ''):
        apply(parsed_offset=offset, partial_text=partial)
        update_state(project_id, **updates)

    if checkpoint:journal.unlink(missing_ok=True)
    activity.scan(project_id)


def watch(project_id):
    outbox = folder(project_id) / 'outbox'
    wake = WATCH_EVENTS.setdefault(project_id, threading.Event())
    feed = None
    awaiting_start = False
    next_quota = 0
    next_github = 0
    next_receipts = 0
    receipt_cursor = ''
    try:
        starting_watch = True
        while not live.STOPPING.is_set():
            wake.clear()
            try:
                if starting_watch and any(outbox.glob('*.json')):
                    prepare(project_id)
                    if any(not read(p, {}).get('sync_before') for p in outbox.glob('*.json')):
                        start_remote(project_id)
                        awaiting_start = True
                starting_watch = False
                for path in sorted(outbox.glob('*.json'), key=lambda p: p.stat().st_mtime_ns):
                    with LOCK:
                        s = state(project_id)
                        if s.get('phase') == 'stopping':
                            break
                        message = read(path)
                        if not message:
                            continue
                        record_queued_input(project_id, message)
                        if not NODE_STATE and message.get('sync_before'):
                            import project_sync
                            project_sync.wake(project_id)
                            continue
                        # Also release messages queued by older service versions.
                        if s.get('quota_wait') and message.get('origin') != 'quota_resume':
                            update_state(project_id, quota_wait=None, quota_error_seen=False, phase='queued')
                    if not awaiting_start and (s.get('phase') in ('stopped', 'error') or not s.get('cli_alive',False)):
                        # A subscription opened while waiting for file sync may
                        # still contain a pre-launch not_started/stopped frame.
                        # Reconnect after launch instead of applying that frame
                        # to the newly delivered turn.
                        if feed is not None:
                            feed.close()
                            feed = None
                        start_remote(project_id)
                        awaiting_start = True
                    outgoing = {key: value for key, value in message.items()
                                if key not in ('history_offset', 'history_session', 'attempted')}
                    try:
                        payload = attachments.wire(project_id, outgoing)
                    except (ValueError, FileNotFoundError, PermissionError, IsADirectoryError, KeyError) as error:
                        # No RPC on this pass. A previous interrupted attempt may
                        # have reached the CLI, so retain its identity for review.
                        with LOCK:
                            reason = '附件无法读取，请重新添加：' + str(error)
                            if message.get('attempted'):
                                reason = '上次送达结果未知，请先核对原生会话。' + reason
                                await_input(project_id, message, {'delivery_state':'uncertain'})
                            else:
                                bridge.save(folder(project_id)/'failed-input'/message['id'],
                                            {'delivery_state':'failed', 'error':reason, 'message':message})
                            path.unlink()
                            update_state(project_id, failed_input={'id':message['id'], 'error':reason})
                            append(project_id, 'event', reason)
                        continue
                    if message.get('attachments') and not message.get('attempted'):
                        bridge.save(path, {**message, 'attempted':True})
                    receipt = rpc(project_id, 'message', message=payload)
                    if not receipt.get('queued'):
                        raise ValueError('执行端未接受消息，原消息仍在本机队列中')
                    with LOCK:
                        await_input(project_id, message, receipt)
                        path.unlink()
                        if receipt.get('delivery_state') == 'confirmed':
                            confirm_awaiting_input(project_id, message['id'], receipt.get('session_id'))
                    update_state(project_id, last_queued_at=now(), last_queued_message_id=path.stem)
                if time.monotonic() >= next_github:
                    next_github = time.monotonic() + 1
                    try:
                        offer_github_event(project_id)
                    except (sqlite3.Error, ValueError, KeyError, OSError) as error:
                        # A webhook database failure must not stop the Claude output feed.
                        _warn(f'GitHub 通知暂未投递：{error}')
                        next_github = time.monotonic() + 5
                if feed is None:
                    recovery=state(project_id).get('connection_recovery') or {}
                    if recovery.get('status')=='retrying':update_state(project_id,connection_recovery={**recovery,'status':'connecting'})
                    feed = live.RemoteFollow(project_id, state(project_id).get('stream_offset',0), wake)
                value = feed.next(timeout=.25)
                if value is None:
                    if state(project_id).get('native', {}).get('input_delivery_version') == 2 and time.monotonic() >= next_receipts:
                        receipt_cursor = refresh_input_receipts(project_id, receipt_cursor)
                        next_receipts = time.monotonic() + 1
                    if time.monotonic() >= next_quota:
                        check_quota_in_background(project_id)
                        next_quota = time.monotonic()+1
                    continue
                s = state(project_id)
                data = zlib.decompress(base64.b64decode(value['chunk']))
                if value['offset'] != s.get('stream_offset', 0) + len(data):
                    raise ValueError('会话日志偏移不一致')
                if data:
                    log = folder(project_id) / 'stream.jsonl'
                    with log.open('a+b') as output:
                        start = value['offset'] - len(data)
                        size = output.tell()
                        if size < start:raise ValueError('本地会话日志短于已保存偏移')
                        # A crash can persist bytes before state.json advances.
                        output.seek(start)
                        present = output.read(len(data))
                        if not data.startswith(present):raise ValueError('本地与云端日志内容不一致')
                        output.write(data[len(present):])
                expected=s.get('expected_native_generation')
                if expected and value.get('native',{}).get('generation')!=expected:
                    update_state(project_id,stream_offset=value['offset'])
                    continue
                if expected:update_state(project_id,expected_native_generation=None)
                if value['alive']:awaiting_start = False
                update_state(project_id, stream_offset=value['offset'], connected=True,
                             tmux_session=value['state'].get('tmux_session'), cli_exit_code=value['state'].get('returncode'),
                             stderr=value['stderr'], connection_error=None, last_poll_at=now(), cli_alive=value['alive'],
                             native=value.get('native',{}), stream_transport='ssh_stream')
                recovery=s.get('connection_recovery') or {}
                if recovery.get('status') in ('connecting','retrying'):
                    update_state(project_id,connection_recovery={**recovery,'status':'recovered','recovered_at':now(),'retry_at':None})
                if value.get('native',{}).get('requests') and not state(project_id).get('quota_wait'):
                    update_state(project_id,phase='waiting_input')
                elif s.get('phase')=='starting' and value.get('native',{}).get('initialized'):
                    update_state(project_id,phase=value['state'].get('phase','idle'))
                if s.get('phase') == 'error' and str(s.get('error', '')).startswith('SSH '):
                    update_state(project_id, phase=value['state'].get('phase', 'idle'),
                                 error=None, connection_error=None)
                parse_stream(project_id)
                if value.get('native', {}).get('input_delivery_version') == 2 and (not value['alive'] or time.monotonic() >= next_receipts):
                    receipt_cursor = refresh_input_receipts(project_id, receipt_cursor if value['alive'] else '',
                                                            stopped=not value['alive'])
                    # A stopped worker has no next tick. Finish this pass in
                    # bounded requests before closing the output subscription.
                    while not value['alive'] and receipt_cursor:
                        receipt_cursor = refresh_input_receipts(project_id, receipt_cursor, stopped=True)
                    if not value['alive']:
                        update_state(project_id, input_receipts_pending=False)
                    next_receipts = time.monotonic() + 1
                # Drain native progress before deciding to add a continuation.
                check_quota_in_background(project_id)
                waiting = state(project_id).get('quota_wait')
                pending = any(outbox.glob('*.json')) and state(project_id).get('phase') != 'stopping'
                if not waiting and not pending and not value['alive'] and value['eof'] and value['state'].get('phase') not in ('starting', 'not_started'):
                    remote = value['state']
                    failure = remote.get('error') or value.get('native', {}).get('initialize_error')
                    update_state(project_id, phase=remote['phase'], connected=False,
                                 error=str(failure)[:2048] if remote['phase']=='error' and failure else None)
                    return
                if not waiting and not pending and value['state'].get('phase') == 'not_started':
                    update_state(project_id, phase='stopped', connected=False)
                    return
            except (subprocess.SubprocessError, OSError) as error:
                if feed is not None:
                    feed.close()
                    feed = None
                recovery=state(project_id).get('connection_recovery') or {}
                attempt=recovery.get('attempt',0)+1 if recovery.get('status') in ('connecting','retrying') else 1
                delay=min(30,2**min(attempt-1,5))
                update_state(project_id, connected=False, connection_error=str(error),connection_recovery={
                    'status':'retrying','attempt':attempt,'since':recovery.get('since') if attempt>1 else now(),
                    'retry_at':time.time()+delay,'reason':str(error)})
                ensure_tunnel()
                wake.wait(delay)
    except Exception as error:
        recovery=state(project_id).get('connection_recovery') or {}
        update_state(project_id, phase='error', error=str(error),connection_recovery={**recovery,'status':'failed','reason':str(error)})
        append(project_id, 'event', '会话连接错误：' + str(error))
    finally:
        if feed is not None:
            feed.close()


def stop(project_id):
    with LOCK:
        update_state(project_id, phase='stopping', quota_wait=None, quota_error_seen=False)
        for path in (folder(project_id) / 'outbox').glob('*.json'):
            if read(path, {}).get('origin') == 'quota_resume':
                path.unlink()
    rpc(project_id, 'stop')
    append(project_id, 'event', '已请求停止会话，项目文件保留。')


def jobs(project_id):
    rows = {}
    for base in (folder(project_id) / 'validations', runtime_folder(project_id) / 'validations'):
        try:
            entries = list(os.scandir(base))
        except FileNotFoundError:
            continue
        for entry in entries:
            if entry.name.startswith('j_'):
                value = read_cached(Path(entry.path) / 'status.json')
                if value is not None:
                    rows[entry.name] = value
    return sorted(rows.values(), key=lambda row: row['created_at'], reverse=True)


def job_path(project_id, job_id):
    if not isinstance(job_id, str) or not JOB_ID.fullmatch(job_id):
        raise ValueError('无效的验证记录')
    path = runtime_folder(project_id) / 'validations' / job_id
    if not path.exists():
        path = folder(project_id) / 'validations' / job_id
    if not path.is_dir() or path.is_symlink():
        raise ValueError('验证记录不存在')
    return path


@contextmanager
def job_lock(path, blocking=True):
    with (path/'runner.lock').open('a') as lock:
        try:fcntl.flock(lock,fcntl.LOCK_EX | (0 if blocking else fcntl.LOCK_NB))
        except BlockingIOError:
            yield None;return
        yield lock


def mark_validation_snapshot(project_id,path):
    s=state(project_id)
    bridge.save(path/'snapshot.pending.json',{'root':s['remote_root'],'control_id':s.get('control_id')})


def release_validation_snapshot(project_id,path):
    marker=path/'snapshot.pending.json'
    pending=read(marker)
    if pending is None:return True
    if time.time()<pending.get('retry_after',0):return False
    try:
        rpc(project_id,'release',snapshot=path.name,**{k:pending[k] for k in ('root','control_id')})
        marker.unlink(missing_ok=True)
        return True
    except (subprocess.SubprocessError,RuntimeError,OSError,ValueError) as error:
        bridge.save(marker,{**pending,'retry_after':time.time()+30,'error':str(error)})
        return False


def validation_runner_alive(project_id,path):
    try:
        process=Path('/proc',str(int((path/'runner.pid').read_text())))
        args=process.joinpath('cmdline').read_bytes().split(b'\0')
        return (str(ROOT/'workbench.py').encode() in args and b'validate' in args and
                args[args.index(b'--project')+1]==project_id.encode() and
                args[args.index(b'--job')+1]==path.name.encode() and
                process.joinpath('stat').read_text().rsplit(')',1)[1].split()[0]!='Z')
    except (OSError,ValueError,IndexError):return False


def reconcile_validations():
    pending = False
    for project in projects():
        for route in sessions.runtimes(project['id']):
            for row in jobs(route):
                path=job_path(route,row['id'])
                if row['status']!='working' and not (path/'snapshot.pending.json').exists():continue
                with job_lock(path,blocking=False) as acquired:
                    if not acquired:
                        pending = True
                        continue
                    status=read(path/'status.json')
                    if status['status']=='working':
                        if validation_runner_alive(route,path):
                            pending = True
                            continue
                        status.update(status='cancelled' if (path/'cancel').exists() else 'failed',stage='finished',
                                      error='验证执行器已退出，未取得完整验证结果。',updated_at=now())
                        bridge.save(path/'status.json',status)
                        live.notify(route)
                        if not (path/'snapshot.pending.json').exists():mark_validation_snapshot(route,path)
                    if not release_validation_snapshot(route,path):
                        pending = True
    return pending


def start_validation_monitor():
    def run():
        while True:
            try:
                if not reconcile_validations():
                    return
            except Exception as error:
                _warn(f'验证任务状态核对失败：{error}')
            time.sleep(5)
    threading.Thread(target=run,name='validation-monitor',daemon=True).start()


def validate_job(project_id, job_id, *, data_overlay=False):
    path = job_path(project_id, job_id)
    with job_lock(path):
        if read(path/'status.json')['status']!='working':return
        # Legacy jobs may predate the durable cleanup marker.
        if not (path/'snapshot.pending.json').exists():mark_validation_snapshot(project_id,path)
        try:
            if data_overlay:_validate_job(project_id,job_id,path,data_overlay=True)
            else:_validate_job(project_id,job_id,path)
        finally:release_validation_snapshot(project_id,path)


def _validate_job(project_id,job_id,path,*,data_overlay=False):
    import verification
    request, status = read(path / 'request.json'), read(path / 'status.json')
    c = request['config']
    c.setdefault('validation_python',verification.default_python(c['workspace']))
    c.setdefault('validation_env',verification.default_environment(c['workspace']))
    data_stack = ExitStack()
    data_views = {}
    try:
        if (path / 'cancel').exists():
            raise InterruptedError('Verification cancelled')
        status.update(stage='syncing', updated_at=now())
        bridge.save(path / 'status.json', status)
        workspace = path / 'snapshot'
        workspace.mkdir()
        capture = request['capture']
        source = capture.get('source')
        snapshot_check = {'expected_manifest': capture['content_manifest']} if source else {}
        download_snapshot(project_id,c,capture['path'],workspace,**snapshot_check)
        release_validation_snapshot(project_id,path)
        git=capture.get('git')
        if git:
            with (runtime_folder(project_id)/'git-cache.lock').open('a') as lock:
                fcntl.flock(lock,fcntl.LOCK_EX)
                bundle=None
                available=any(subprocess.run(['git','-C',str(source),'cat-file','-e',git['head']+'^{commit}'],capture_output=True).returncode==0
                              for source in (runtime_folder(project_id)/('git-objects-sha256' if len(git['head'])==64 else 'git-objects'),Path(c['workspace'])))
                if not available:
                    exported=rpc(project_id,'git_objects',head=git['head'])
                    bundle=path/'git.pack'
                    bridge.transfer(c['host']+':'+exported['path'],str(bundle),c['host'])
                project_context.restore_snapshot_git(c['workspace'],workspace,runtime_folder(project_id),git,bundle)
        if c['data_paths']:
            status.update(stage='preparing_data', updated_at=now())
            bridge.save(path / 'status.json', status)
            data_views = materialize_data(c, workspace, data_stack if data_overlay else None,
                runtime_folder(sessions.project_id(project_id))/'fixed-data' if data_overlay else None,
                data_commits=source.get('data_commits') if source else None)
        if (path / 'cancel').exists():
            raise InterruptedError('Verification cancelled')
        check = verification.stored_check(c, request['check'])
        argv,cwd,env,stdin_path,execution = verification.prepare(c,check,workspace,path,
            request.get('remote_project',state(project_id)['remote_root']+'/project'))
        test_config = {**c, 'checks': [argv], 'include_paths': c['data_paths'], 'reference_files': {},
                       'verify_snapshot_tree': True,
                       'test_timeout_seconds':check['timeout_seconds'], 'isolated_data_views':data_views}
        status.update(stage='testing', updated_at=now())
        bridge.save(path / 'status.json', status)
        results = bridge.run_tests(test_config, workspace, path, 1, lambda: (path / 'cancel').exists(),
                                   cwd=cwd,env=env,stdin_path=stdin_path)
        result = results[0]
        if stdin_path and hashlib.sha256(stdin_path.read_bytes()).hexdigest()!=execution['stdin_sha256']:
            raise RuntimeError('临时验证脚本在执行期间发生变化，结果不接受')
        payload = {'snapshot_id': job_id, 'suite': request['check']['name'], 'passed': result['returncode'] == 0,
                   'exit_code': result['returncode'], 'seconds': result['wall_seconds'],
                   'timed_out':result.get('timed_out',False),'argv':argv,'cwd':check['cwd'],
                   'python_executable':execution['python'],'stdin_sha256':execution['stdin_sha256'],
                   'budget':request.get('budget'),'executor':'validation_machine',
                   'log': result['feedback'], 'log_bytes':result.get('log_bytes'),
                   'log_offset':result.get('log_offset',0),'log_truncated':result.get('log_truncated',False),
                   'log_location': '协作台 → 验证记录 → ' + request['check']['name']}
        if source:
            payload['source'] = source
        status.update(status='completed', stage='finished', passed=payload['passed'],
                      result={'resultType': 'complete', 'content': [{'type': 'text', 'text': json.dumps(payload, ensure_ascii=False)}], 'isError': False},
                      seconds=payload['seconds'], exit_code=payload['exit_code'],timed_out=payload['timed_out'], updated_at=now())
    except InterruptedError:
        status.update(status='cancelled', stage='finished', updated_at=now())
    except Exception as error:
        status.update(status='failed', stage='finished', error=str(error), updated_at=now())
    finally:
        try:data_stack.close()
        except Exception as error:
            status.update(status='failed',stage='finished',error='固定数据视图清理失败：'+str(error),updated_at=now())
    bridge.save(path / 'status.json', status)


def test_output(project_id, job_id, offset=0, max_bytes=16000, stream='test'):
    path=job_path(project_id,job_id)
    if stream not in ('test','worker'):
        raise ValueError('stream 只能是 test 或 worker')
    page=bridge.read_text_chunk(path/('round-1-check-1.log' if stream=='test' else 'worker.log'),offset,max_bytes)
    return {'snapshot_id':job_id,'status':read(path/'status.json')['status'],'stream':stream,**page}


def test_details(project_id,job_id):
    path=job_path(project_id,job_id)
    request=read(path/'request.json',{})
    return {'snapshot_id':job_id,'request':request.get('check'),
            'budget':request.get('budget'),
            **({'source':request['capture']['source']} if request.get('capture',{}).get('source') else {}),
            'execution':read(path/'execution.json')}


def task(project_id, job_id, creation=False):
    path = job_path(project_id, job_id)
    return task_response(read(path / 'status.json'), creation)


def task_response(value, creation=False):
    result = {'resultType': 'task' if creation else 'complete', 'taskId': value['id'], 'status': value['status'],
              'statusMessage': value.get('error') or value['name'] + ' · ' + value.get('stage', ''),
              'createdAt': value['created_at'], 'lastUpdatedAt': value['updated_at'], 'ttlMs': None, 'pollIntervalMs': 3000}
    if value['status'] == 'completed':
        result['result'] = value['result']
    if value['status'] == 'failed':
        result['error'] = {'code': -32603, 'message': value.get('error') or value['name'] + '失败'}
    return result


def refresh_changes(project_id,reporter=None,cloud_generation=None):
    with sync_merge.locked(project_id):
        return _refresh_changes(project_id,reporter,cloud_generation)


def _refresh_changes(project_id,reporter=None,cloud_generation=None):
    import cloud_changes
    c, s = config(project_id), state(project_id)
    if not s.get('prepared'):
        return []
    candidate = runtime_folder(project_id) / 'candidate'
    baseline = baseline_path(project_id)
    capture_id = 's_' + uuid.uuid4().hex[:24]
    cloud_generation=cloud_generation or cloud_changes.status(project_id).get('generation')
    sync_merge.report(reporter,'capturing',snapshot=capture_id)
    try:
        capture = rpc(project_id, 'capture', snapshot=capture_id, data_paths=c['data_paths'])
        captured_at=now()
        candidate.mkdir(exist_ok=True)
        sync_merge.report(reporter,'transferring')
        sync_merge.transfer_snapshot(c, capture, candidate, delete=True, copy_dest=baseline)
    finally:
        with suppress(subprocess.SubprocessError, RuntimeError, OSError):
            try:sync_merge.report(reporter,'releasing')
            finally:rpc(project_id, 'release', snapshot=capture_id)
            sync_merge.report(reporter,'snapshot_released')
    patch = folder(project_id) / 'changes.patch'
    sync_merge.report(reporter,'comparing')
    changed = bridge.patch_for(baseline, candidate, baseline, patch)
    bridge.save(folder(project_id) / 'changes.json', changed)
    cloud_changes.checked(project_id,cloud_generation,bridge.manifest(candidate),captured_at)
    return changed


def apply_changes(project_id):
    plan = sync_merge.prepare(project_id)
    if plan['unresolved']:
        raise ValueError('存在同步冲突，请在协作台的同步预览中合并')
    sync_merge.apply(project_id, plan['id'], plan['revision'])
    return [row['path'] for row in plan['files']]


def standalone_overview(project_id):
    import project_sync
    import sync_tasks
    import cloud_changes
    import cache_manager
    return {
        'sync_waiting_message_ids':[p.stem for p in (folder(project_id)/'outbox').glob('*.json') if read(p, {}).get('sync_before')],
        'changes':read(folder(sessions.project_id(project_id))/'changes.json', []),
        'local_changes':local_changes.for_view(project_id), 'sync_task':sync_tasks.latest(project_id),
        'cloud_diff':cloud_changes.status(project_id), 'project_sync':project_sync.status(project_id),
        'cache_management':cache_manager.status(project_id), 'sync':sync_merge.current(sessions.project_id(project_id)),
    }


def overview(project_id):
    import updater
    import session_service
    import model_catalog
    import usage_ledger
    return {'id': project_id, 'config': config(project_id), 'state': state(project_id),
            'messages': activity.with_input_receipts(project_id,messages(project_id)),
            'jobs': [] if NODE_STATE else [{k:v for k,v in row.items() if k!='result'} for row in jobs(project_id)],
            'pending_message_ids': [p.stem for p in (folder(project_id) / 'outbox').glob('*.json')],
            'awaiting_cli_ids':[p.name for p in (folder(project_id)/'awaiting-cli').glob('*')],
            **({} if NODE_STATE else standalone_overview(project_id)),
            'usage_ledger':usage_ledger.cached(), 'activity':session_service.session_activity(project_id),
            'context': read(folder(project_id)/'context.json'), 'runtime': read(folder(project_id)/'runtime.json'),
            'github_watches': github_watches(project_id),
            'updates': updater.status(project_id), 'model_catalog':model_catalog.status(project_id), 'now': now()}


def restore_watchers():
    for route in sessions.routes():
        if state(route).get('phase') not in ('stopped','error') or any((folder(route)/'outbox').glob('*.json')):
            ensure_tunnel()
            ensure_watch(route)
    for project in projects():
        identifier = project['id']
        if state(identifier).get('phase') == 'attention' and not state(identifier).get('quota_wait'):
            # Adopt a terminal limit already recorded before a service upgrade.
            path = folder(identifier) / 'stream.jsonl'
            if path.exists():
                with path.open('rb') as log:
                    log.seek(max(0, path.stat().st_size - 1024 * 1024))
                    tail = log.read().decode(errors='replace')
                info, terminal = None, None
                for line in tail.splitlines():
                    try:
                        event = json.loads(line)
                    except ValueError:
                        continue
                    if event.get('type') == 'rate_limit_event':
                        info = event.get('rate_limit_info')
                    elif event.get('type') == 'result':
                        terminal, terminal_info = event, info
                        info = None
                if terminal and (terminal.get('is_error') or terminal.get('api_error_status') == 429):
                    update_state(identifier, turn_rate_limit=terminal_info)
                    wait_for_quota(identifier, terminal)
        if (any((folder(identifier) / 'outbox').glob('*.json')) or
                state(identifier).get('phase') in ('starting', 'working', 'waiting_input', 'idle', 'syncing', 'queued', 'quota_wait', 'quota_paused')):
            ensure_tunnel()
            ensure_watch(project['id'])


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=['initialize', 'validate'])
    parser.add_argument('--project')
    parser.add_argument('--job')
    parser.add_argument('--data-overlay', action='store_true', help=argparse.SUPPRESS)
    args = parser.parse_args()
    initialize()
    if args.action == 'validate':
        validate_job(args.project, args.job, data_overlay=args.data_overlay)
