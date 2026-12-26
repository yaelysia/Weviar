"""Live output transport and local view updates. Uses the existing SSH connection settings."""
from collections import deque
from functools import lru_cache
import base64
import json
import os
import queue
import shlex
import subprocess
import threading
import time
import weakref
import uuid
import zlib

import bridge
import direct_ssh


CHANGED = threading.Condition()
VERSIONS = {}
SOURCES = weakref.WeakValueDictionary()
SOURCE_LOCK = threading.Lock()
METADATA_REVISION = 0
FOLLOWERS = {}
FOLLOW_LOCK = threading.Lock()
STOPPING = threading.Event()
FRAME_TIMEOUT = 30


def invalidate_metadata():
    global METADATA_REVISION
    with SOURCE_LOCK:METADATA_REVISION += 1


def notify(project_id):
    with CHANGED:
        VERSIONS[project_id] = VERSIONS.get(project_id, 0) + 1
        CHANGED.notify_all()


def revision(project_id):
    with CHANGED:
        return VERSIONS.get(project_id, 0)


def wait(project_id, previous, timeout=1):
    with CHANGED:
        CHANGED.wait_for(lambda: VERSIONS.get(project_id, 0) != previous, timeout)
        return VERSIONS.get(project_id, 0)


def control_ssh():
    # Keep stdio controls on the system client, independently of rsync's client.
    if bridge.SSH[0] == str(bridge.WINDOWS_SSH):
        return ['/mnt/c/Windows/System32/OpenSSH/ssh.exe', *bridge.SSH[1:]]
    return bridge.SSH


def close_channels():
    STOPPING.set()
    with FOLLOW_LOCK:feeds=list(FOLLOWERS.values())
    for feed in feeds:feed.close()


# 控制台和远端可能没有共享安装。启动脚本只从本次随附的固定模块加载代码。
_LOAD = """
import base64, json, sys, types, zlib
x = json.loads(sys.stdin.readline())
data = zlib.decompress(base64.b64decode(x.pop('_bundle'))).decode()
files = dict(part.split('\\n', 1) for part in data.split(chr(0)))
for name in ('sync_runtime', 'cli_updates', 'native_features', 'attachments', 'git_history'):
    module = sys.modules[name] = types.ModuleType(name)
    if name in files and (x.get('op') != 'start' or x.get('native_cwd')):
        exec(compile(files[name], name + '.py', 'exec'), module.__dict__)
scope = {'__name__': 'remote_session', '_sources': files}
exec(compile(files['remote_session'], 'remote_session.py', 'exec'), scope)
"""
SINGLE = _LOAD + "print(json.dumps(scope['dispatch'](x), ensure_ascii=False))"
FOLLOW = _LOAD + "scope['follow'](x, request_stream=sys.stdin)"


@lru_cache(maxsize=8)
def _bundle(files, level):
    # Only the fixed module sources are cached. Session data stays in the request.
    # Python sources cannot contain NUL. Keep the module names with their
    # source and skip escaping a second copy of every string as JSON.
    if any('\0' in source for _, source in files):
        raise SyntaxError('source code string cannot contain null bytes')
    data = '\0'.join(name + '\n' + source for name, source in files).encode()
    return base64.b64encode(zlib.compress(data, level)).decode()


def frame_value(frame):
    return json.loads(zlib.decompress(base64.b64decode(frame['chunk']))) if 'chunk' in frame else frame['value']


def worker_sources(root, op=None, values=None):
    names = ['remote_session']
    if op in (None, 'start', 'capture', 'sync_apply', 'context_config'):
        names.append('sync_runtime')
    if op is None or op == 'message' and values['message'].get('attachments'):
        names.append('attachments')
    if op in (None, 'start', 'session_operation', 'task_output', 'runtime_settings', 'control_roundtrip', 'recover_workbench_mcp'):
        names.append('native_features')
    if op in (None, 'capture', 'sync_apply') or op.startswith('git_sync_'):
        names.append('git_history')
    if op and op.startswith('cli_update_'):
        names.append('cli_updates')
    files = tuple((name, (root / (name + '.py')).read_text(encoding='utf-8')) for name in names)
    return {'_bundle': _bundle(files, 6 if op is None else 1)}


def subscribe(project_id, state, wake):
    import workbench as wb
    offset = state.get('stream_offset', 0)
    if wb.NODE_STATE:
        import remote_session
        request = {'root': state['remote_root'], 'control_id': state.get('control_id'), 'offset': offset}
        try:
            _, _, control = remote_session.session_paths(request)
            for frame in remote_session.output_frames(request, control, wake.wait):
                yield {**frame[0], **frame[2]} if frame else None
        except (RuntimeError, ValueError) as error:
            raise subprocess.SubprocessError(str(error)) from error
        return
    channel = RemoteFollow(project_id, offset, wake)
    try:
        while True:
            value = channel.next(timeout=.25)
            if value:
                value = {**value, 'chunk': zlib.decompress(base64.b64decode(value['chunk']))}
            yield value
    finally:
        channel.close()


class RemoteFollow:
    """Read durable remote log offsets over one SSH process, independently of CLI stdin."""
    def __init__(self, project_id, offset, wake, control_only=False):
        import workbench as wb
        self.wake = wake
        self.closed = threading.Event()
        self.frames = queue.Queue(maxsize=16)
        self.errors = deque(maxlen=20)
        self.status = None
        self.last_frame_at = time.monotonic()
        self.pending = {}
        self.pending_lock = threading.Lock()
        self.write_lock = threading.Lock()
        self.project_id = project_id
        self.control_only=control_only
        self.identity_fd = None
        state = wb.state(project_id)
        message = {'root': state['remote_root'], 'offset': offset, 'control_only': control_only,
                   'control_id': state.get('control_id'), **worker_sources(wb.ROOT)}
        host = wb.config(project_id)['host']
        command = [*control_ssh(), host]
        recovery = state.get('connection_recovery') or {}
        if (not control_only and bridge.SSH[0] == str(bridge.WINDOWS_SSH)
                and host == wb.legacy_ssh_host(wb.STATE) and recovery.get('status') in ('connecting','retrying')
                and recovery.get('attempt',0) % 2 == 1):
            command, self.identity_fd = direct_ssh.recovery_command(control_ssh(), host)
        launch = [*command, 'python3 -u -c ' + shlex.quote(FOLLOW)]
        try:
            self.process = subprocess.Popen(launch,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
        except BaseException:
            self.close_identity()
            raise
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.stderr_reader = threading.Thread(target=self._stderr, daemon=True)
        self.reader.start()
        self.stderr_reader.start()
        try:
            self.process.stdin.write((json.dumps(message,ensure_ascii=False)+'\n').encode())
            self.process.stdin.flush()
            if not control_only:
                with FOLLOW_LOCK:FOLLOWERS[project_id]=self
        except BaseException:
            self.close()
            raise

    def _put(self, value):
        while not self.closed.is_set():
            try:
                self.frames.put(value, timeout=.2)
                self.wake.set()
                return
            except queue.Full:
                pass

    def _stderr(self):
        with self.process.stderr as source:
            for line in source:
                self.errors.append(line.decode(errors='replace'))

    def _read(self):
        try:
            with self.process.stdout as source:
                for line in source:
                    if self.closed.is_set():
                        return
                    frame=json.loads(line)
                    if not isinstance(frame,dict):raise ValueError('SSH 输出帧不是对象')
                    if getattr(self,'identity_fd',None) is not None:
                        self.close_identity()
                    self.last_frame_at=time.monotonic()
                    if frame.get('type')=='rpc':
                        value=frame['value']
                        if 'chunk' in value:
                            value = {**value, 'result': frame_value(value)}
                        with self.pending_lock:
                            pending=self.pending.get(value.get('request_id'))
                            if pending is not None:pending['value']=value;pending['ready'].set()
                    elif getattr(self,'control_only',False):
                        # Control channels have no log consumer while a file
                        # transfer waits. Heartbeats must not fill the log queue
                        # and block the reader in front of a pending RPC reply.
                        if frame.get('type')=='status':
                            self.status = frame_value(frame)
                        elif frame.get('type')!='data':raise ValueError('SSH 控制通道状态帧无效')
                        self.wake.set()
                    else:self._put(frame)
        except (OSError, KeyError, TypeError, ValueError, zlib.error) as error:
            self._put(error)
        finally:
            self._fail_pending('同步控制连接已断开，恢复后重新核对' if getattr(self,'control_only',False) else 'SSH 长连接已断开；设置结果尚未确认，请重新读取当前设置')
            if not self.closed.is_set():
                self._put(EOFError('SSH 输出订阅结束'))

    def _fail_pending(self, text):
        with self.pending_lock:
            for pending in self.pending.values():
                if not pending['ready'].is_set():
                    pending['value']={'error':text,'error_kind':'transport'};pending['ready'].set()

    def roundtrip(self, request, timeout=40):
        identifier=str(uuid.uuid4());pending={'ready':threading.Event()}
        with self.pending_lock:self.pending[identifier]=pending
        try:
            with self.write_lock:
                if self.closed.is_set() or self.process.poll() is not None:
                    raise subprocess.SubprocessError('SSH 长连接已断开，请等待重新连接')
                self.process.stdin.write((json.dumps({'request_id':identifier,'request':request},ensure_ascii=False)+'\n').encode())
                self.process.stdin.flush()
            if not pending['ready'].wait(timeout):
                message='项目同步检查超时，正在重新连接' if request.get('op','').startswith('project_sync_') else '原生设置请求超时，结果尚未确认；请重新读取当前设置'
                raise subprocess.SubprocessError(message)
            value=pending['value']
        except (OSError,ValueError) as error:
            message='项目同步连接写入失败，正在重新连接：' if request.get('op','').startswith('project_sync_') else 'SSH 长连接写入失败，设置结果尚未确认：'
            raise subprocess.SubprocessError(message+str(error)) from error
        finally:
            with self.pending_lock:self.pending.pop(identifier,None)
        if value.get('error'):
            if value.get('error_kind')=='transport':raise subprocess.SubprocessError(value['error'])
            if value.get('error_kind')=='cloud_version_changed':
                raise ValueError(value['error'])
            raise RuntimeError(value['error'])
        return value['result']

    def next(self, timeout=.25):
        try:
            frame = self.frames.get(timeout=timeout)
        except queue.Empty:
            if self.closed.is_set() or self.process.poll() is not None or not self.reader.is_alive():
                raise subprocess.SubprocessError('SSH 输出订阅已结束，正在自动重连')
            if time.monotonic()-self.last_frame_at>=FRAME_TIMEOUT:
                raise subprocess.SubprocessError('SSH 输出超过 '+str(FRAME_TIMEOUT)+' 秒无心跳，正在自动重连')
            return None
        if isinstance(frame, BaseException):
            detail = ''.join(self.errors)[-2000:]
            raise subprocess.SubprocessError(str(frame) + (': '+detail if detail else ''))
        if frame.get('type') == 'status':
            try:
                self.status = frame_value(frame)
            except (KeyError, TypeError, ValueError, zlib.error) as error:
                raise subprocess.SubprocessError('SSH 状态帧无效，正在重新连接：'+str(error)) from error
        elif frame.get('type') == 'data' and self.status is not None:
            return {**self.status, **frame['value']}
        else:
            raise subprocess.SubprocessError('SSH 输出订阅协议无效')
        return self.status

    def close(self):
        self.closed.set()
        with FOLLOW_LOCK:
            if FOLLOWERS.get(self.project_id) is self:FOLLOWERS.pop(self.project_id,None)
        self._fail_pending('SSH 长连接正在恢复，设置结果尚未确认；请重新读取当前设置')
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        if self.process.stdin is not None:
            try:self.process.stdin.close()
            except OSError:pass
        self.close_identity()

    def close_identity(self):
        with self.pending_lock:
            fd = getattr(self,'identity_fd',None)
            self.identity_fd = None
        if fd is not None:
            os.close(fd)


def control_channel(project_id):
    with FOLLOW_LOCK:
        feed=FOLLOWERS.get(project_id)
        return feed if feed and not feed.closed.is_set() and feed.process.poll() is None and (feed.status or {}).get('rpc_api_version',0)>=1 else None


def file_version(path):
    try:
        import workbench as wb
        return wb.file_version(path)
    except FileNotFoundError:
        return None


class ProjectSource:
    """One file reader per route, shared by all connected viewers."""
    def __init__(self, project_id):
        import workbench as wb
        wb.folder(project_id)
        self.project_id = project_id
        self.versions = {}
        self.value = {}
        self.next_jobs = 0
        self.next_metadata = 0
        self.next_read = 0
        self.revision = -1
        self.metadata_revision = -1
        self.lock = threading.Lock()

    def read(self):
        import workbench as wb
        with self.lock:
            version = revision(self.project_id)
            if time.monotonic() < self.next_read and self.revision == version and self.metadata_revision == METADATA_REVISION:
                return self.value
            with wb.read_scope():
                value = self._read()
            self.revision = version
            self.next_read = time.monotonic() + .05
            return value

    def _read(self):
        import workbench as wb
        import session_service
        import subscription
        import activity
        route = self.project_id
        value = {**self.value, 'id': route, 'now': wb.now()}
        versions = {}
        metadata_revision = METADATA_REVISION
        next_jobs, next_metadata = self.next_jobs, self.next_metadata

        def update(key, path, load, *depends):
            versions[key] = (file_version(path), *depends)
            if versions[key] != self.versions.get(key):
                value[key] = load()

        for key, path, load in session_service.view_files(route):
            if key == 'activity':
                update(key, path, load, value['state'].get('session_id'))
            else:
                update(key, path, load)
        state = value['state']
        session = state.get('session_id')
        changed_session = session != self.value.get('state', {}).get('session_id')

        def messages():
            original = session_service.legacy_id(wb.sessions.project_id(route))
            rows = wb.messages(route)
            if session:
                rows = session_service.session_rows(rows, session, original)
            return activity.with_input_receipts(route, rows)

        update('messages', wb.folder(route) / 'messages.jsonl', messages,
               session, state.get('cli_confirmed_at'), versions['awaiting_cli_ids'])
        quota = subscription.cache_path(wb.STATE)
        update('quota', quota, lambda: wb.read(quota))

        if (changed_session or time.monotonic() >= next_metadata or metadata_revision != self.metadata_revision
                or versions['config'] != self.versions.get('config')):
            value.update(session_service.metadata(route), **wb.sessions.label(route, state))
            next_metadata = time.monotonic() + 1
        if changed_session or time.monotonic() >= next_jobs:
            original = None if wb.NODE_STATE else session_service.legacy_id(wb.sessions.project_id(route))
            value['jobs'] = session_service.job_summaries(route, session, original)
            value['codex_questions'] = __import__('codex_tasks').questions_for(route)
            value['github_watches'] = wb.github_watches(route)
            next_jobs = time.monotonic() + 1

        # Commit the observed versions only if the full snapshot was read.
        self.versions, self.value = versions, value
        self.metadata_revision = metadata_revision
        self.next_metadata, self.next_jobs = next_metadata, next_jobs
        return value


def message_append(previous, current):
    """Describe an append to the bounded live window when the retained rows are identical."""
    if not previous or not current:
        return None
    old_ids = [row.get('id') for row in previous]
    new_ids = [row.get('id') for row in current]
    if (not all(isinstance(key, str) and key for key in old_ids + new_ids)
            or len(set(old_ids)) != len(old_ids) or len(set(new_ids)) != len(new_ids)
            or new_ids[0] not in old_ids):
        return None
    drop = old_ids.index(new_ids[0])
    kept = len(previous) - drop
    if kept >= len(current) or previous[drop:] != current[:kept]:
        return None
    return {'after': old_ids[-1], 'length': len(previous), 'drop': drop, 'rows': current[kept:]}


class ProjectView:
    """Per-connection deltas over a shared source; reconnect always gets a snapshot."""
    def __init__(self, project_id, *, message_deltas=False):
        import workbench as wb
        key = (str(wb.STATE), project_id)
        with SOURCE_LOCK:
            source = SOURCES.get(key)
            if source is None:
                source = ProjectSource(project_id)
                SOURCES[key] = source
        self.message_deltas = message_deltas
        self.source = source
        self.value = {}

    def refresh(self):
        previous = self.value
        value = self.source.read()
        self.value = value
        if not previous:
            return 'snapshot', value
        if value is previous:
            return None, None
        patch = {'now': value['now']}
        for key, field in value.items():
            if key not in ('id', 'now', 'state', 'messages') and field != previous.get(key):
                patch[key] = field
        old, new = previous.get('state',{}), value['state']
        same_session = old.get('session_id') == new.get('session_id')
        if not same_session or previous['messages'] != value['messages']:
            delta = None
            if self.message_deltas and same_session:
                delta = message_append(previous['messages'], value['messages'])
            if delta:
                patch['messages_append'] = delta
            else:
                patch['messages'] = value['messages']
        changed = {k:v for k,v in new.items() if k not in old or v != old[k]}
        removed = [k for k in old if k not in new]
        text = changed.get('partial_text')
        before = old.get('partial_text', '')
        if isinstance(text, str) and isinstance(before, str) and before and text.startswith(before):
            changed.pop('partial_text')
            patch['partial_append'] = {'offset':len(before.encode('utf-16-le'))//2, 'text':text[len(before):]}
        if changed or removed:
            patch['state_update'] = {'set':changed, 'remove':removed}
        return ('update',patch) if len(patch) > 1 else (None,None)
