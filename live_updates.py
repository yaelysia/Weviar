"""Live output transport and local view updates. Uses the existing SSH connection settings."""
from collections import deque
from functools import lru_cache
import base64
import json
import os
import queue
import shlex
import subprocess
import sys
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
_LOAD = ("source=x.pop('_source'); "
         "m=types.ModuleType('native_features'); exec(x.pop('_features_source',''),m.__dict__); sys.modules['native_features']=m; "
         "a=types.ModuleType('attachments'); exec(x.pop('_attachments_source',''),a.__dict__); sys.modules['attachments']=a; "
         "g=types.ModuleType('git_history'); exec(x.pop('_git_source',''),g.__dict__); sys.modules['git_history']=g; "
         "scope={'__name__':'remote_session','_worker_source':source}; exec(compile(source,'remote_session.py','exec'),scope); ")
SINGLE = ("import json,sys,types; x=json.load(sys.stdin); "
          "u=types.ModuleType('cli_updates'); exec(x.pop('_updates_source',''),u.__dict__); sys.modules['cli_updates']=u; "
          + _LOAD + "print(json.dumps(scope['dispatch'](x),ensure_ascii=False))")
FOLLOW = ("import json,sys,types,base64,zlib; x=json.loads(sys.stdin.readline()); "
          "x.update(json.loads(zlib.decompress(base64.b64decode(x.pop('_bundle'))))); "
          "s=types.ModuleType('sync_runtime'); s.SOURCE=x.pop('_sync_source'); exec(s.SOURCE,s.__dict__); sys.modules['sync_runtime']=s; "
          + _LOAD + "scope['follow'](x,request_stream=sys.stdin)")


@lru_cache(maxsize=1)
def _bundle(files):
    data = json.dumps(dict(files), ensure_ascii=False).encode()
    return base64.b64encode(zlib.compress(data)).decode()


def frame_value(frame):
    return json.loads(zlib.decompress(base64.b64decode(frame['chunk']))) if 'chunk' in frame else frame['value']


def worker_sources(root, op=None, values=None):
    def read(name):
        return (root / name).read_text(encoding='utf-8')

    sources = {'_source': read('remote_session.py')}
    if op is None:
        sources['_sync_source'] = read('sync_runtime.py')
    if op is None or op == 'message' and values['message'].get('attachments'):
        sources['_attachments_source'] = read('attachments.py')
    if op in (None, 'session_operation', 'task_output', 'runtime_settings', 'control_roundtrip', 'recover_workbench_mcp'):
        sources['_features_source'] = read('native_features.py')
    if op in (None, 'capture', 'sync_apply') or op.startswith('git_sync_'):
        sources['_git_source'] = read('git_history.py')
    if op is None:
        return {'_bundle': _bundle(tuple(sources.items()))}
    if op.startswith('cli_update_'):
        sources['_updates_source'] = read('cli_updates.py')
    return sources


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
        if (not wb.NODE_STATE and not control_only and bridge.SSH[0] == str(bridge.WINDOWS_SSH)
                and host == wb.legacy_ssh_host(wb.STATE) and recovery.get('status') in ('connecting','retrying')
                and recovery.get('attempt',0) % 2 == 1):
            command, self.identity_fd = direct_ssh.recovery_command(control_ssh(), host)
        launch = ([sys.executable, '-u', '-c', FOLLOW] if wb.NODE_STATE else
                  [*command, 'python3 -u -c '+shlex.quote(FOLLOW)])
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
        self.project_id = project_id
        self.base = wb.folder(project_id)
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
        with self.lock, wb.read_scope():
            version = revision(self.project_id)
            if time.monotonic() < self.next_read and self.revision == version and self.metadata_revision == METADATA_REVISION:
                return self.value
            value = self._read()
            self.revision = version
            self.next_read = time.monotonic() + .05
            return value

    def _read(self):
        import workbench as wb
        import session_service
        import subscription
        import updater
        import model_catalog
        previous = self.value
        value = {**previous, 'id':self.project_id, 'now':wb.now()}
        if time.monotonic() >= self.next_metadata or self.metadata_revision != METADATA_REVISION:
            value.update(session_title=wb.sessions.title(self.project_id),draft=not wb.sessions.has_conversation(self.project_id),
                         updates=updater.status(self.project_id),
                         model_catalog=model_catalog.status(self.project_id))
            if not wb.NODE_STATE:
                value["local_changes"] = wb.local_changes.for_view(self.project_id)
            self.next_metadata = time.monotonic() + 1
            self.metadata_revision = METADATA_REVISION
        sources = {
            'state':('state.json', lambda:wb.state(self.project_id)),
            'config':(wb.folder(wb.sessions.project_id(self.project_id))/'config.json', lambda:wb.config(self.project_id)),
            'messages':('messages.jsonl', lambda:session_service.live_messages(self.project_id)),
            'usage_ledger':(subscription.cache_path(wb.STATE,'usage-ledger.json'),lambda:__import__('usage_ledger').cached()),
            'activity':('activity-stamp.json', lambda:session_service.session_activity(self.project_id)),
            'context':('context.json', lambda:wb.read(self.base/'context.json')),
            'runtime':('runtime.json', lambda:wb.read(self.base/'runtime.json')),
            'awaiting_cli_ids':('awaiting-cli',lambda:[p.name for p in (self.base/'awaiting-cli').glob('*')]),
            'pending_message_ids':('outbox', lambda:[p.stem for p in (self.base/'outbox').glob('*.json')]),
        }
        if not wb.NODE_STATE:
            sources.update({
                'changes':(wb.folder(wb.sessions.project_id(self.project_id))/'changes.json', lambda:wb.read(wb.folder(wb.sessions.project_id(self.project_id))/'changes.json', [])),
                'sync':(wb.folder(wb.sessions.project_id(self.project_id))/'sync.json', lambda:wb.sync_merge.current(wb.sessions.project_id(self.project_id))),
                'sync_task':(wb.folder(wb.sessions.project_id(self.project_id))/'sync-task.json', lambda:wb.read(wb.folder(wb.sessions.project_id(self.project_id))/'sync-task.json')),
                'cloud_diff':(wb.folder(wb.sessions.project_id(self.project_id))/'cloud-diff.json', lambda:wb.read(wb.folder(wb.sessions.project_id(self.project_id))/'cloud-diff.json',{})),
                'project_sync':(wb.folder(wb.sessions.project_id(self.project_id))/'project-sync.json',lambda:__import__('project_sync').status(self.project_id)),
                'cache_management':(wb.folder(wb.sessions.project_id(self.project_id))/'cache-management.json',lambda:__import__('cache_manager').status(self.project_id)),
                'sync_waiting_message_ids':('outbox',lambda:[p.stem for p in (self.base/'outbox').glob('*.json') if wb.read(p, {}).get('sync_before')]),
            })
        for key,(name,load) in sources.items():
            version = file_version(self.base/name)
            if key not in value or self.versions.get(key) != version:
                value[key] = load()
                self.versions[key] = version
                if key=='state' and value[key].get('cli_confirmed_at')!=previous.get('state',{}).get('cli_confirmed_at'):
                    self.versions.pop('messages',None)
                if key=='awaiting_cli_ids':
                    self.versions.pop('messages',None)
                if key == 'config':self.next_metadata = 0
                if key=='state' and value[key].get('session_id')!=previous.get('state',{}).get('session_id'):
                    self.versions.pop('messages',None)
                    self.versions.pop('activity',None)
                    self.next_jobs=0
        quota_version = file_version(subscription.cache_path(wb.STATE))
        if 'quota' not in value or self.versions.get('quota') != quota_version:
            value['quota'] = wb.read(subscription.cache_path(wb.STATE))
            self.versions['quota'] = quota_version
        if time.monotonic() >= self.next_jobs or 'jobs' not in value:
            value['jobs'] = [] if wb.NODE_STATE else session_service.live_jobs(self.project_id)
            value['codex_questions'] = __import__('codex_tasks').questions_for(self.project_id)
            value['github_watches'] = wb.github_watches(self.project_id)
            self.next_jobs = time.monotonic() + 1
        self.value = value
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
        patch = {'now':value['now']}
        for key in ('config','changes','local_changes','sync','sync_task','cloud_diff','project_sync','usage_ledger','cache_management','activity','context','runtime','updates','model_catalog','jobs','codex_questions','github_watches','pending_message_ids','awaiting_cli_ids','sync_waiting_message_ids','quota','session_title','draft'):
            if key in value and value[key] != previous.get(key):
                patch[key] = value[key]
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
        if isinstance(text, str) and text.startswith(before) and text and before:
            changed.pop('partial_text')
            patch['partial_append'] = {'offset':len(before.encode('utf-16-le'))//2, 'text':text[len(before):]}
        if changed or removed:
            patch['state_update'] = {'set':changed, 'remove':removed}
        return ('update',patch) if len(patch) > 1 else (None,None)
