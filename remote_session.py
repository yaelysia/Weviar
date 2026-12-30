"""VPS session worker and file operations. Deployed by the local workbench."""
import base64
from contextlib import contextmanager
import hashlib
try:
    import fcntl
    from os import replace as replace_file
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
    from wevia_windows_lock import replace_file
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import sys
import threading
import time
import zlib
import uuid
import tempfile

SKIP = {'.git', '.venv', '.state', '.codegraph', '.codex', '.agents', '.aws', '.ssh', '.DS_Store',
        '__pycache__', '.pytest_cache', 'node_modules', '.workbench'}
SKIP_PATHS = {'.claude/worktrees','.claude/projects','.claude/cache'}


@contextmanager
def atomic_output(path, mode, encoding=None):
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode, dir=path.parent, delete=False, encoding=encoding) as stream:
            temporary = Path(stream.name)
            yield stream
        replace_file(temporary, path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def save(path, value):
    with atomic_output(path, 'w', 'utf-8') as stream:
        json.dump(value, stream, ensure_ascii=False)


def root_paths(value):
    root = Path(value)
    node_state = os.environ.get('WEVIA_CLAUDE_STATE')
    base = Path(node_state).expanduser().resolve() / 'workspaces' if node_state else Path('/root/claude-workspaces')
    legacy_workspace = (not node_state and root.parent == base
                        and re.fullmatch(r'[a-zA-Z0-9_]+-bridge-[a-zA-Z0-9_-]+', root.name)
                        and root.resolve() == root and (root / 'control').is_dir()
                        and (root / 'project').is_dir())
    if root.parent != base or not (re.fullmatch(r'project-[a-zA-Z0-9_-]+', root.name) or legacy_workspace):
        raise ValueError('Invalid remote workspace')
    control = root / 'control'
    if node_state:
        project = Path(json.loads((control / 'workspace.json').read_text(encoding='utf-8'))['directory'])
        if not project.is_absolute() or not project.is_dir():
            raise ValueError('该节点上的项目文件夹已不可用')
        return root, project, control
    return root, root / 'project', control


def session_paths(request):
    root, project, control = root_paths(request['root'])
    lane = request.get('control_id')
    if lane is not None:
        if not isinstance(lane, str) or not re.fullmatch(r'v_[a-f0-9]{32}', lane):
            raise ValueError('Invalid session runtime')
        control = control / 'sessions' / lane
        if os.environ.get('WEVIA_CLAUDE_STATE') and request.get('native_cwd'):
            import native_features
            project = native_features.validated_workspace(project, request['native_cwd'])
    return root, project, control


def validation_checkout(root, project, worktree):
    if worktree is None:
        return project
    if not isinstance(worktree, str) or not worktree.strip() or '\0' in worktree:
        raise ValueError('worktree 必须是云端 Git 工作树路径')
    candidate = root / worktree
    resolved = candidate.resolve()
    if (resolved != candidate or resolved == root or not resolved.is_relative_to(root.resolve())
            or resolved.is_relative_to(root / 'control') or not resolved.is_dir()):
        raise ValueError('worktree 必须指向当前云端项目目录内的 Git 工作树：' + worktree)

    def git(directory, *args):
        result = subprocess.run(['git', '--no-optional-locks', '-C', str(directory), *args], capture_output=True)
        if result.returncode:
            raise ValueError('无法识别当前项目的 Git 工作树：' + worktree)
        return Path(os.fsdecode(result.stdout).removesuffix('\n'))

    common_dir = ('rev-parse', '--path-format=absolute', '--git-common-dir')
    common = git(project, *common_dir).resolve()
    if (git(resolved, 'rev-parse', '--show-toplevel') != resolved
            or git(resolved, *common_dir).resolve() != common):
        raise ValueError('worktree 不属于当前项目的 Git 仓库：' + worktree)
    if resolved != project:
        # Verify Git's reciprocal checkout pointer. Some supported Git versions
        # do not offer NUL-terminated worktree listing.
        git_dir = git(resolved, 'rev-parse', '--absolute-git-dir').resolve()
        try:
            if git_dir.parent == common / 'worktrees':
                pointer = os.fsdecode((git_dir / 'gitdir').read_bytes()).removesuffix('\n')
                if (git_dir / pointer).resolve() == resolved / '.git':
                    return resolved
        except OSError:
            pass
        raise ValueError('worktree 未登记在当前项目的 Git 仓库中：' + worktree)
    return resolved


def alive(control):
    try:
        state = json.loads((control / 'session.json').read_text())
        if state.get('manager') == 'wevia':
            import wevia_process
            return wevia_process.call('process-status', control)['running']
        process = Path('/proc') / str(int(state['worker_pid']))
        return str(control / 'session_worker.py').encode() in (process / 'cmdline').read_bytes()
    except (OSError, ValueError, KeyError):
        return False


def legacy_session_running(project, identifier):
    root = project.parent
    if project.name != 'project' or root.parent != Path.home() / 'claude-workspaces':
        return False
    control = root / 'control'
    for lane in (control, *(control / 'sessions').glob('v_*')):
        try:
            state = json.loads((lane / 'session.json').read_text(encoding='utf-8'))
        except (OSError, ValueError):
            continue
        if state.get('session_id') == identifier and alive(lane):
            return True
    return False


def files(project, excluded):
    found = {}
    for directory, dirs, names in os.walk(project):
        base = Path(directory)
        dirs[:] = [name for name in dirs if name not in SKIP and not any(
            (base / name).relative_to(project).as_posix() == p for p in set(excluded)|SKIP_PATHS)]
        for name in names:
            path = base / name
            relative = path.relative_to(project).as_posix()
            if name in SKIP or relative in excluded or name.startswith('.env') or name.endswith(('.pyc', '.pyo')):
                continue
            if path.is_symlink():
                raise ValueError('Snapshot does not support source symlinks: ' + str(path))
            stat = path.stat()
            found[relative] = (stat.st_size, stat.st_mtime_ns)
    return found


def answer_id(generation, request_id):
    return str(uuid.uuid5(uuid.NAMESPACE_URL, generation + ':' + request_id))


def native_request_path(control, identifier):
    return control / 'requests' / (hashlib.sha256(identifier.encode()).hexdigest() + '.json')


@contextmanager
def input_lock(control):
    with (control / 'message.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def input_record(control, identifier):
    """Caller holds message.lock. Only an explicit receipt proves delivery."""
    old_receipt = None
    queued = None
    for directory in ('sent', 'inflight', 'native-sent', 'inbox', 'native-inbox'):
        path = control / directory / (identifier + '.json')
        try:
            data = json.loads(path.read_text(encoding='utf-8'))
        except FileNotFoundError:
            continue
        delivery = data.get('delivery', {})
        if delivery.get('version') == 2 and delivery.get('state') == 'confirmed':
            return path, data
        if directory in ('sent', 'native-sent'):
            old_receipt = old_receipt or (path, data)
        elif directory == 'inflight':
            return path, data
        else:
            queued = queued or (path, data)
    return old_receipt or queued or (None, None)


def input_receipt(path, data):
    if data is None:
        return {'delivery_state': 'missing'}
    delivery = data.get('delivery', {})
    state = delivery.get('state') if delivery.get('version') == 2 else None
    if path.parent.name in ('sent', 'native-sent') and state != 'confirmed':
        state = 'legacy_unverified'
    if state not in ('queued', 'submitted', 'uncertain', 'confirmed'):
        state = 'queued' if path.parent.name in ('inbox', 'native-inbox') else 'legacy_unverified'
    return {'delivery_state': state, 'session_id': delivery.get('session_id'),
            **({'reason': delivery['reason']} if delivery.get('reason') else {})}


def confirm_input(control, event, offset):
    identifier = event.get('uuid')
    if (event.get('type') != 'user' or not isinstance(identifier, str)
            or not re.fullmatch(r'[a-f0-9-]{36}', identifier) or not event.get('session_id')):
        return False
    with input_lock(control):
        _path, data = input_record(control, identifier)
        delivery = (data or {}).get('delivery', {})
        if delivery.get('version') != 2 or delivery.get('session_id') != event['session_id']:
            return False
        if delivery.get('state') not in ('submitted', 'uncertain', 'confirmed'):
            return False
        sent = control / 'sent'
        sent.mkdir(exist_ok=True)
        save(sent / (identifier + '.json'), {'id': identifier, 'delivery': {
            'version': 2, 'state': 'confirmed', 'session_id': event['session_id'], 'confirmed_offset': offset}})
        # Receipt publication is the commit point. A crash during cleanup is
        # harmless: retries consult confirmed before any duplicate queue copy.
        for directory in ('inflight', 'inbox', 'native-inbox'):
            (control / directory / (identifier + '.json')).unlink(missing_ok=True)
        return True


def claim_input(control, path, state):
    """Persist the attempt before the first possible stdin byte; never replay it."""
    with input_lock(control):
        existing, data = input_record(control, path.stem)
        if existing != path or input_receipt(existing, data)['delivery_state'] != 'queued':
            if existing != path and existing is not None and input_receipt(existing, data)['delivery_state'] in ('submitted', 'uncertain', 'confirmed'):
                path.unlink(missing_ok=True)
            return None
        wire = dict(data['wire']) if 'wire' in data else user_input(data, state)
        identifier = wire.get('uuid') or path.stem
        if identifier != path.stem:
            raise ValueError('Queued user message identity does not match its filename')
        previous = data.get('delivery', {}).get('session_id') or wire.get('session_id')
        current = state.get('session_id')
        if not current:
            raise ValueError('原生会话尚未确认，消息仍在队列中')
        log = (control / 'stream.jsonl').stat()
        delivery = {'version': 2, 'state': 'submitted', 'session_id': previous or current,
                    'generation': state['generation'], 'stream_offset': log.st_size,
                    'stream_identity': [log.st_dev, log.st_ino]}
        if previous and previous != current:
            delivery.update(state='uncertain', reason='原生会话已变化，原消息已保留')
        data.update(id=identifier, delivery=delivery)
        save(path, data)
        inflight = control / 'inflight'
        inflight.mkdir(exist_ok=True)
        replace_file(path, inflight / path.name)
        if delivery['state'] == 'uncertain':
            return None
        wire['session_id'] = current
        return wire


def uncertain_input(control, identifier, reason):
    with input_lock(control):
        path, data = input_record(control, identifier)
        if data is not None and input_receipt(path, data)['delivery_state'] == 'submitted':
            data['delivery'].update(state='uncertain', reason=reason)
            save(path, data)


def queued_order(path):
    try:
        return path.stat().st_mtime_ns
    except FileNotFoundError:
        return -1


def submit_input(control, path, state, write):
    wire = claim_input(control, path, state)
    if wire is None:
        return False
    try:
        write(wire)
    except BaseException:
        uncertain_input(control, path.stem, '写入 CLI 时中断，是否接收尚未确认')
        raise
    return True


def records(stream, offset=0, end=None):
    """All delivery and display cursors advance only at a committed newline."""
    stream.seek(offset)
    while end is None or offset < end:
        line = stream.readline()
        if not line.endswith(b'\n'):
            return
        start = offset
        offset += len(line)
        try:
            value = json.loads(line)
        except (ValueError, RecursionError):
            value = None
        yield start, offset, value if isinstance(value, dict) else {}


def recover_inputs(control, state, reason=None, identifiers=None):
    """Search only for positive echoes, once at a lifecycle boundary."""
    pending = {}
    with input_lock(control):
        if identifiers is None:
            identifiers = {p.stem for directory in ('inflight', 'inbox', 'native-inbox')
                           for p in (control / directory).glob('*.json')}
        for identifier in identifiers:
            path, data = input_record(control, identifier)
            if data is not None and input_receipt(path, data)['delivery_state'] == 'confirmed':
                for directory in ('inflight', 'inbox', 'native-inbox'):
                    (control / directory / (identifier + '.json')).unlink(missing_ok=True)
                continue
            if data is None or input_receipt(path, data)['delivery_state'] not in ('submitted', 'uncertain'):
                continue
            # A crash between metadata publication and rename must not turn
            # the attempted message back into an automatically replayable one.
            if path.parent.name != 'inflight':
                (control / 'inflight').mkdir(exist_ok=True)
                replace_file(path, control / 'inflight' / path.name)
            pending[identifier] = data['delivery']
    if not pending:
        return
    try:
        with (control / 'stream.jsonl').open('rb') as stream:
            meta = os.fstat(stream.fileno())
            eligible = {key: value for key, value in pending.items()
                        if value.get('stream_identity') == [meta.st_dev, meta.st_ino]
                        and isinstance(value.get('stream_offset'), int) and 0 <= value['stream_offset'] <= meta.st_size}
            if eligible:
                first = min(value['stream_offset'] for value in eligible.values())
                for at, end, event in records(stream, first):
                    identifier = event.get('uuid')
                    if isinstance(identifier, str) and identifier in eligible and at >= eligible[identifier]['stream_offset']:
                        confirm_input(control, event, end)
    except OSError:
        pass  # Missing history is not evidence that the CLI never received it.
    for identifier, delivery in pending.items():
        if reason or delivery.get('generation') != state.get('generation'):
            uncertain_input(control, identifier, reason or '原 CLI 进程已更换，交付结果尚未确认')


def read_native_output(control, state, lifecycle=None):
    log = control / 'stream.jsonl'
    offset = state['control_offset']
    with log.open('rb') as stream:
        for _, offset, event in records(stream, offset):
            kind = event.get('type')
            if kind == 'prompt_suggestion':
                # The suggestion is optional, never a prompt, receipt or question.
                text = event.get('suggestion')
                if (state.get('phase') == 'idle' and state.get('completed_prompt_turn')
                        and event.get('session_id') == state.get('session_id') and not state.get('pending_requests')
                        and isinstance(text,str) and 0 < len(text.strip()) <= 2048):
                    state['suggestion'] = {'turn_id':state['completed_prompt_turn'], 'text':text.strip()}
                continue
            if kind in ('user','assistant','control_request','result') or (
                    kind == 'stream_event' and event.get('event',{}).get('type')=='message_start'):
                state.pop('suggestion',None)
                state.pop('completed_prompt_turn',None)
            if kind == 'user':
                confirm_input(control, event, offset)
            if event.get('session_id') and (kind != 'user' or not state.get('session_id') or event['session_id'] == state['session_id']):
                state['session_id']=event['session_id']
            if event.get('permissionMode'):
                state['permission_mode']=event['permissionMode']
            if kind == 'control_request':
                if lifecycle and lifecycle(event):
                    continue
                identifier = event.get('request_id')
                if isinstance(identifier,str):
                    path = native_request_path(control,identifier)
                    path.parent.mkdir(exist_ok=True)
                    save(path,{'id':identifier,'request':event['request'],'generation':state['generation'],
                               'status':'pending','created_at':time.time()})
                    if 'pending_requests' in state:
                        state['pending_requests'][identifier] = True
                    state['phase'] = 'waiting_input'
            elif kind == 'control_cancel_request':
                path = native_request_path(control,event.get('request_id',''))
                if path.exists():
                    request = json.loads(path.read_text());request['status']='cancelled';save(path,request)
                    state.get('pending_requests', {}).pop(event.get('request_id'), None)
            elif kind == 'control_response':
                response = event.get('response',{})
                identifier = response.get('request_id','')
                if identifier == state.get('initialize_id'):
                    state['initialized'] = response.get('subtype') == 'success'
                    if state['initialized'] and state.get('phase')=='starting':state['phase']='idle'
                    state['initialize_error'] = None if state['initialized'] else response.get('error') or 'CLI 拒绝初始化请求'
                    state['commands'] = response.get('response',{}).get('commands',[])
                else:
                    state['last_control_result'] = {'id':identifier,'subtype':response.get('subtype'),
                        'error':response.get('error'),'at':time.time()}
                    mode=state.get('pending_modes',{}).pop(identifier,None)
                    if mode and response.get('subtype')=='success':state['permission_mode']=mode
            elif kind == 'stream_event' and event.get('event',{}).get('type')=='message_start':
                state['phase']='working'
            elif kind == 'result':
                state['phase']='idle'
                if not event.get('is_error') and event.get('subtype','success') == 'success':
                    state['completed_prompt_turn'] = event.get('uuid') or str(offset)
            if lifecycle:lifecycle(event)
    if offset != state['control_offset']:
        if state.get('pending_requests') and state.get('phase') == 'working':
            state['phase'] = 'waiting_input'
        elif state.get('phase') == 'waiting_input' and state.get('pending_requests') == {}:
            state['phase'] = 'working'
        state['control_offset']=offset
        save(control/'session.json',state)


def native_status(control, state):
    pending = []
    # Only the worker writes session.json. It indexes its own generation, while
    # older workers remain readable via the original history scan.
    paths = ((native_request_path(control, key) for key in state['pending_requests'])
             if 'pending_requests' in state else (control/'requests').glob('*.json'))
    for path in paths:
        try:
            item = json.loads(path.read_text())
        except FileNotFoundError:
            continue
        if item.get('generation')==state.get('generation') and item['status']=='pending':
            if not item.get('generation'):
                pending.append(item)
                continue
            name = answer_id(item['generation'],item['id'])+'.json'
            if not any((control/folder/name).exists() for folder in ('native-inbox','native-sent')):
                pending.append(item)
    return {'api_version':state.get('api_version',1),'requests':pending,'generation':state.get('generation'),
            'input_delivery_version':state.get('input_delivery_version'),
            'suggestion':state.get('suggestion') if state.get('phase') == 'idle' and not pending else None,
            **({'github_event_watch':True} if state.get('github_event_watch') else {}),
            'commands':state.get('commands',[]),'permission_mode':state.get('permission_mode','auto'),
            'last_control_result':state.get('last_control_result'),
            'initialized':state.get('initialized',False),'initialize_error':state.get('initialize_error')}


def user_input(message, state):
    mode = message.get('message_mode', 'steer')
    if mode not in ('steer', 'queue'):
        raise ValueError('Invalid message mode')
    wire = {'type':'user', 'uuid':message['id'],
            'message':{'role':'user', 'content':message.get('content', message['text'])},
            'parent_tool_use_id':None, 'session_id':state.get('session_id') or '',
            'priority':'next' if mode == 'steer' else 'later'}
    if message.get('origin') not in ('quota_resume', 'github_event'):
        wire['origin'] = {'kind':'human'}
    return wire


def workspace_background_event(event, tools, active):
    """Track tasks that can still write this VPS working tree."""
    blocks=event.get('message',{}).get('content',[]) if event.get('type')=='assistant' else []
    if event.get('type')=='stream_event' and event.get('event',{}).get('type')=='content_block_start':
        blocks=[event['event'].get('content_block',{})]
    for block in blocks if isinstance(blocks,list) else []:
        if block.get('type')=='tool_use':tools[block['id']]=block.get('name')
    if event.get('type')=='system':
        task=event.get('task_id')
        if event.get('subtype')=='task_started' and task and tools.get(event.get('tool_use_id')) not in (
                'mcp__workbench__delegate_to_codex', 'mcp__workbench__answer_codex_question',
                'mcp__workbench__wait_for_github_event',
                'mcp__wevia__delegate_to_codex', 'mcp__wevia__answer_codex_question',
                'mcp__wevia__wait_for_github_event'):
            active.add(task)
        if event.get('subtype')=='task_notification' and task:active.discard(task)


def file_fingerprint(path):
    from sync_runtime import fingerprint
    return fingerprint(path)


def log_tail(path, characters=5000):
    try:
        with path.open('rb') as stream:
            stream.seek(max(0,stream.seek(0,2)-4*characters))
            return stream.read().decode(errors='replace')[-characters:]
    except FileNotFoundError:return ''


def read_page(control, offset, max_bytes):
    log = control/'stream.jsonl'
    try:
        total = log.stat().st_size
    except FileNotFoundError:
        total = 0
    if not 0 <= offset <= total:
        raise ValueError('Invalid log offset')
    data = b''
    if total > offset:
        with log.open('rb') as source:
            source.seek(offset)
            data = source.read(max_bytes)
    return {'offset': offset + len(data), 'eof': offset + len(data) >= total, 'chunk': data}


def session_status(control):
    try:
        state = json.loads((control/'session.json').read_bytes())
    except FileNotFoundError:
        state = {'phase': 'not_started'}
    return {'state': state, 'alive': alive(control), 'native': native_status(control, state),
            'stderr': log_tail(control/'cli.stderr')}


def log_chunk(control, offset, max_bytes=1024*1024):
    return wire_page(read_page(control, offset, max_bytes))


def wire_page(page):
    return {**page, 'chunk': base64.b64encode(zlib.compress(page['chunk'])).decode()}


# 本地代理允许转发的操作和常驻 SSH 通道所需的最低协议版本。
# 消息只能由持有会话输出队列的进程发送，不经本地代理。
def broker_version(op, values):
    if op in ('runtime_settings', 'control_roundtrip'):
        return 1
    if op == 'release':
        return 2
    if op == 'capture':
        return 6 if values.get('worktree') is not None else 3
    if op == 'git_sync_action' and values.get('action') in ('check', 'describe'):
        return 3
    return 4 if op.startswith('project_sync_') else 0


def output_frames(x, control, wait):
    """One cursor on the execution account for node readers and SSH subscriptions."""
    offset = int(x.get('offset', 0))
    status = version = None
    heartbeat = 0
    pause = .1
    while True:
        try:
            stamp = (control/'session.json').stat().st_mtime_ns
        except FileNotFoundError:
            stamp = None
        due = time.monotonic() >= heartbeat
        changed = False
        if status is None or version != stamp or due:
            # Revalidate the workspace before publishing a fresh status.
            _, _, control = session_paths(x)
            current = session_status(control)
            comparable = {**current, 'state': {k: v for k, v in current['state'].items() if k != 'control_offset'}}
            changed = comparable != status
            status, version, heartbeat = comparable, stamp, time.monotonic() + 5
        # Large records must also fit through a slow SSH/Windows stdio path.
        page = (dict(offset=offset, eof=True, chunk=b'') if x.get('control_only')
                else read_page(control, offset, 64*1024))
        if due or changed or page['offset'] != offset:
            offset = page['offset']
            yield current, changed, page
        else:
            yield None
        if page['eof']:
            # A local command wakes the subscription. Check promptly for its reply,
            # then resume the normal cadence even when the worker is silent.
            pause = .02 if wait(pause) else min(.1, pause * 2)


def follow(x, stopping=lambda:False, on_frame=None, request_stream=None):
    root, _, control = session_paths(x)
    frames = output_frames(x, control, time.sleep)
    output_lock = threading.Lock()
    disconnected = threading.Event()
    def emit(kind,value):
        with output_lock:
            if on_frame is not None:
                on_frame(kind,value)
            else:
                frame={'type':kind,'value':value}
                if kind=='status':
                    frame={'type':kind,'chunk':base64.b64encode(zlib.compress(json.dumps(value,ensure_ascii=False).encode())).decode()}
                print(json.dumps(frame,ensure_ascii=False),flush=True)
    def requests():
        from sync_runtime import CloudVersionChanged
        for line in request_stream:
            message={}
            try:
                message=json.loads(line)
                request=message['request']
                op = request.get('op', '')
                if op not in ('message', 'message_status') and not broker_version(op, request):
                    if op == 'git_sync_action':
                        raise ValueError('Git mutations require a separate request')
                    raise ValueError('Unsupported live control operation')
                value=dispatch({**request,'root':x['root'],'control_id':x.get('control_id'),'_sync_live':True})
                emit('rpc',{'request_id':message['request_id'],
                            'chunk':base64.b64encode(zlib.compress(json.dumps(value,ensure_ascii=False).encode())).decode()})
            except Exception as error:
                response = {'request_id':message.get('request_id') if isinstance(message,dict) else None,
                            'error':str(error)}
                if isinstance(error, CloudVersionChanged):
                    response['error_kind'] = 'cloud_version_changed'
                emit('rpc',response)
        disconnected.set()
    if request_stream is not None:
        threading.Thread(target=requests,daemon=True).start()
    try:
        while not stopping() and not disconnected.is_set():
            frame = next(frames)
            if frame is None:
                continue
            status, changed, page = frame
            data = wire_page(page)
            if changed:
                if request_stream is not None:
                    data['rpc_api_version'] = 7
                data.update(status)
            emit('status' if changed else 'data', data)
    finally:
        import sync_runtime
        for token, (owner, handle) in list(sync_runtime.LEASES.items()):
            if owner == str(root):
                handle.close()
                sync_runtime.LEASES.pop(token, None)


def worker(config_path):
    config = json.loads(Path(config_path).read_text(encoding='utf-8'))
    while config is not None:
        config = _worker(config)


def _prompt_suggestions_supported(cli, env):
    # Older CLIs exit on unknown flags. Probe only the executable we will run.
    if not shutil.which(cli) or env.get('CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION','').lower() in ('0','false'):
        return False
    try:
        result = subprocess.run([cli,'--help'], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, env=env, timeout=4,
                                creationflags=getattr(subprocess,'CREATE_NO_WINDOW',0))
    except (OSError, subprocess.SubprocessError):
        return False
    return result.returncode == 0 and b'--prompt-suggestions' in result.stdout.split()


def _worker(config):
    import sync_runtime
    root, project, control = session_paths(config)
    if not config.get('session_id') and not config.get('new_session_id'):
        config = {**config, 'new_session_id': str(uuid.uuid4())}
        save(control / 'launch.json', config)
    endpoint = {'type': 'http', 'url': config['mcp_url']}
    if config.get('mcp_token'):
        endpoint['headers'] = {'Authorization': 'Bearer ' + config['mcp_token']}
    (control / 'mcp.json').write_text(json.dumps({'mcpServers': {
        ('wevia' if os.environ.get('WEVIA_CLAUDE_STATE') else 'workbench'): endpoint}}))
    (control / 'mcp.json').chmod(0o600)
    binding = config.get('weviar_project')
    extra_dirs = []
    prompt = config['system_prompt']
    if binding:
        import weviar_project_session as projects
        binding = {**binding, 'working_directory': str(project)}
        cache = control / 'project-snapshot.json'
        last_known = json.loads(cache.read_text(encoding='utf-8')) if cache.exists() else config.get('project_snapshot')
        def current_project():
            nonlocal last_known
            value = projects.snapshot(binding, last_known)
            if value.get('snapshot_status') != 'last_known' and value != last_known:
                save(cache, value)
                last_known = value
            return value
        context = current_project()
        extra_dirs = projects.native_dirs(context)
    (control / 'system.md').write_text(prompt, encoding='utf-8')
    cli = os.environ.get('WEVIA_CLAUDE_CLI') or shutil.which('claude') or str(Path.home() / '.local/bin/claude')
    args = [cli, '-p', '--input-format', 'stream-json',
            '--output-format', 'stream-json', '--verbose', '--include-partial-messages', '--replay-user-messages',
            '--mcp-config', str(control / 'mcp.json'),
            '--permission-prompt-tool', 'stdio']
    if config.get('permission_mode'):
        args += ['--permission-mode', config['permission_mode']]
    for folder in extra_dirs:
        args += ['--add-dir', folder]
    if prompt.strip():
        args += ['--append-system-prompt-file', str(control / 'system.md')]
    if config.get('model'):
        args += ['--model', config['model']]
    if config.get('effort'):
        args += ['--effort', config['effort']]
    if config.get('session_id'):
        args += ['--resume', config['session_id']]
    elif config.get('new_session_id'):
        args += ['--session-id', config['new_session_id']]
    if config.get('session_name'):
        args += ['--name', config['session_name']]
    env = os.environ.copy()
    if not os.environ.get('WEVIA_CLAUDE_STATE'):
        for key in ('ANTHROPIC_API_KEY', 'ANTHROPIC_AUTH_TOKEN', 'ANTHROPIC_BASE_URL', 'CLAUDE_CODE_OAUTH_TOKEN',
                    'CLAUDE_CODE_USE_BEDROCK', 'CLAUDE_CODE_USE_VERTEX', 'CLAUDE_CODE_USE_FOUNDRY',
                    'CLAUDE_CODE_DISABLE_BACKGROUND_TASKS', 'CLAUDE_CODE_DISABLE_MCP_TASK_BACKGROUND',
                    'MCP_SDK_GENERATION', 'MCP_PROTOCOL_NEGOTIATION'):
            env.pop(key, None)
    env['CLAUDE_AUTO_BACKGROUND_TASKS'] = '1'
    if _prompt_suggestions_supported(cli, env):
        args.append('--prompt-suggestions')
    # --effort seeds the session and remains overridable by native controls.
    # The environment variable would pin every subsequent request to one level.
    state = {'phase': 'starting', 'worker_pid': os.getpid(), 'session_id': config.get('session_id') or config.get('new_session_id'),
             'model': config.get('model'), 'effort': config.get('effort'), 'tmux_session': config.get('tmux_session'),
             'manager': config.get('manager'),
             'api_version':2,'input_delivery_version':2,'github_event_watch':True,'sync_guard_version':sync_runtime.GUARD_VERSION,'generation':uuid.uuid4().hex,'permission_mode':config.get('permission_mode'),'initialized':False,
             'initialize_id':'initialize-'+uuid.uuid4().hex,'pending_requests':{},
             'control_offset':(control/'stream.jsonl').stat().st_size if (control/'stream.jsonl').exists() else 0}
    lease = sync_runtime.TurnLease(root)
    child = None
    restarting = False
    try:
        recover_inputs(control, state)
        save(control/'session.json',state)
        while not lease.acquire():
            if (control/'stop').exists():return
            time.sleep(.1)
        with (control / 'stream.jsonl').open('ab') as output, (control / 'cli.stderr').open('ab') as error:
            if os.name == 'nt':
                from wevia_windows_job import JobProcess as launch
            else:
                launch = subprocess.Popen
            child = launch(args, cwd=project, env=env, stdin=subprocess.PIPE,
                                     stdout=output, stderr=error, start_new_session=os.name != 'nt')
            state.update(phase='starting', cli_pid=child.pid)
            save(control / 'session.json', state)
            # A write usually brings an immediate echo, approval or first chunk. Back off to
            # the existing idle interval without redirecting CLI output through another reader.
            pause = .3

            def write(message):
                nonlocal pause
                child.stdin.write((json.dumps(message, ensure_ascii=False) + '\n').encode())
                child.stdin.flush()
                pause = .035

            hooks={};active_tasks=set();task_tools={};turn_active=False
            delivered_project = None
            def lifecycle(event):
                nonlocal turn_active, delivered_project
                if event.get('type')=='system' and event.get('subtype')=='compact_boundary':
                    delivered_project = None
                request=event.get('request',{})
                callback=request.get('callback_id','')
                if event.get('type')=='control_request' and request.get('subtype')=='hook_callback' and callback.startswith('wb-sync-'):
                    hooks[event['request_id']]=callback
                    return True
                if event.get('type')=='result':turn_active=False
                workspace_background_event(event,task_tools,active_tasks)
                return False
            write({'type':'control_request','request_id':state['initialize_id'],
                   'request':{'subtype':'initialize','hooks':{event:[{'matcher':None,'hookCallbackIds':['wb-sync-'+event],
                        'timeout':600,**({'onFailure':'block'} if event=='UserPromptSubmit' else {})}]
                        for event in ('UserPromptSubmit','Stop','StopFailure')}}})
            sent = control / 'sent'
            sent.mkdir(exist_ok=True)
            has_history = bool(config.get('session_id')) or any(sent.glob('*.json')) or any((control/'inflight').glob('*.json'))
            waiting_for_roots = False
            native_inbox = control/'native-inbox';native_inbox.mkdir(exist_ok=True)
            native_sent = control/'native-sent';native_sent.mkdir(exist_ok=True)
            deadline = time.monotonic() + 45
            while child.poll() is None:
                read_native_output(control, state, lifecycle)
                if not state['initialized']:
                    if state.get('initialize_error'):
                        raise RuntimeError(str(state['initialize_error']))
                    if time.monotonic() >= deadline:
                        raise TimeoutError('Claude Code 初始化超时，待发送消息已保留')
                for identifier,callback in list(hooks.items()):
                    response = {}
                    if callback=='wb-sync-UserPromptSubmit':
                        if not lease.acquire():
                            state['phase']='waiting_sync';continue
                        turn_active=True;state['phase']='working'
                        if binding:
                            fragment = projects.render(current_project())
                            if fragment != delivered_project:
                                response = {'hookSpecificOutput': {'hookEventName': 'UserPromptSubmit',
                                                                   'additionalContext': fragment}}
                                delivered_project = fragment
                    # Stop hooks are acknowledged promptly. Release at result,
                    # after the native stop-hook sequence actually finishes.
                    write({'type':'control_response','response':{'subtype':'success','request_id':identifier,'response':response}})
                    hooks.pop(identifier)
                if state['initialized'] and not turn_active and not active_tasks and not hooks:lease.release()
                if (control / 'stop').exists():
                    finish_child(child, gentle=True)
                    break
                waiting = native_inbox.stat().st_mtime_ns if state['pending_requests'] else None
                pending = list(native_inbox.glob('*.json'))
                if state['initialized']:pending.extend((control/'inbox').glob('*.json'))
                for message in sorted(pending,key=queued_order):
                    try:data=json.loads(message.read_text(encoding='utf-8'))
                    except FileNotFoundError:continue
                    # Older workers also queued user messages in native-inbox. Both use
                    # the same session receipt. Only control messages bind to a generation.
                    user = message.parent != native_inbox or data['wire'].get('type') == 'user'
                    if user and not state['initialized']:
                        continue
                    if binding and user:
                        busy = turn_active or bool(active_tasks) or bool(hooks)
                        if waiting_for_roots and busy:
                            continue
                        latest = current_project()
                        waiting_for_roots = set(projects.native_dirs(latest)) != set(extra_dirs)
                        if waiting_for_roots:
                            if busy:
                                continue
                            # --add-dir changes at launch. Leave the message queued
                            # and resume the same transcript at the idle boundary.
                            finish_child(child, gentle=True)
                            restarting = True
                            renewed = {**config, 'project_snapshot':last_known}
                            if has_history:
                                renewed.update(session_id=state['session_id'], new_session_id=None,
                                               model=None, effort=None, permission_mode=state.get('permission_mode'))
                            return renewed
                    if user:
                        if lease.acquire() and submit_input(control, message, state, write):
                            has_history = turn_active = True
                            state.pop('suggestion',None)
                            state.pop('completed_prompt_turn',None)
                            state['phase'] = 'working'
                            save(control/'session.json', state)
                        continue
                    wire = data['wire']
                    if data['generation'] == state['generation']:
                        if wire.get('type')=='control_response':
                            path=native_request_path(control,wire['response']['request_id'])
                            if path.exists() and json.loads(path.read_text()).get('status')=='cancelled':
                                replace_file(message, native_sent/message.name)
                                continue
                        write(wire)
                        if wire.get('type') == 'control_response':
                            state['pending_requests'].pop(wire['response']['request_id'], None)
                            if not state['pending_requests'] and state['phase'] == 'waiting_input':
                                state['phase'] = 'working'
                        if data.get('permission_mode'):
                            state.setdefault('pending_modes',{})[data['wire']['request_id']]=data['permission_mode']
                        save(control/'session.json',state)
                    replace_file(message, native_sent/message.name)
                # While waiting for an answer inspect only the directory stamp between
                # regular polls. Coarse timestamps can delay a wake, never lose a reply.
                if waiting is not None and state['pending_requests']:
                    for _ in range(10):
                        time.sleep(.03)
                        if native_inbox.stat().st_mtime_ns != waiting:
                            break
                else:
                    time.sleep(pause)
                pause = min(.3, pause * 2)
    except Exception as failure:
        state['error'] = str(failure)
        raise
    finally:
        try:
            if child is not None:
                if child.poll() is None:
                    finish_child(child, gentle=False)
                child.stdin.close()
        finally:
            if child is not None and os.name == 'nt':
                child.close_job()
            lease.close()
            code = child.returncode if child is not None else None
            state.update(phase='starting' if restarting else 'stopped' if (control / 'stop').exists() else 'error',
                         returncode=code, signal=signal.Signals(-code).name if code is not None and code < 0 else None)
            recover_inputs(control, state, reason='CLI 已结束，交付结果尚未确认')
            save(control / 'session.json', state)


def finish_child(child, gentle):
    try:
        if os.name == 'nt':
            if gentle:
                child.stdin.close()
            else:
                child.terminate()
        else:
            os.killpg(child.pid, signal.SIGINT if gentle else signal.SIGTERM)
        child.wait(timeout=10)
    except ProcessLookupError:
        child.wait()
    except subprocess.TimeoutExpired:
        if os.name == 'nt':
            child.kill()
        else:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        child.wait()


def worker_source(name):
    if '_sources' in globals():
        return _sources[name]
    return Path(__file__).with_name(name + '.py').read_text(encoding='utf-8')


def start_tmux(project, control, tmux, *, forward_env=False):
    command = ['python3', str(control / 'session_worker.py'), 'worker', str(control / 'launch.json')]
    if forward_env:
        keys = ('WEVIA_CLAUDE_STATE', 'WEVIA_CLAUDE_CLI', 'PATH', 'CLAUDE_CONFIG_DIR')
        command = ['env', *(key + '=' + os.environ[key] for key in keys if os.environ.get(key)), *command]
    cmd = shlex.join(command) + ' > ' + shlex.quote(str(control / 'worker.log')) + ' 2>&1'
    subprocess.run(['tmux', 'new-session', '-d', '-s', tmux, '-c', str(project), cmd],
                   check=True, capture_output=True)


def start_session(project, control, request, *, managed):
    if alive(control):
        return {'already_running': True}
    (control / 'inbox').mkdir(exist_ok=True)
    (control / 'stop').unlink(missing_ok=True)
    fields = {'source':'remote_session', 'features_source':'native_features', 'sync_source':'sync_runtime'}
    launch = {key: value for key, value in request.items() if key not in fields}
    starting = {'phase':'starting', 'input_delivery_version':2,
                'session_id':request.get('session_id') or request.get('new_session_id')}
    if managed:
        import wevia_process
        launch['manager'] = starting['manager'] = 'wevia'
    else:
        # Old callers supplied scripts explicitly. New ones use the attached modules.
        for field, module in fields.items():
            code = request.get(field) if 'source' in request else worker_source(module)
            if field == 'source' or code:
                name = 'session_worker' if field == 'source' else module
                (control / (name + '.py')).write_text(code, encoding='utf-8')
        tmux = 'claude-project-' + request['id']
        if not re.fullmatch(r'[a-z0-9_-]{1,80}', tmux):
            raise ValueError('Invalid project id')
        launch['tmux_session'] = tmux
        starting.update(tmux_session=tmux, launch_id=uuid.uuid4().hex)
    save(control / 'launch.json', launch)
    (control / 'launch.json').chmod(0o600)

    # Subscribers may poll before the worker has published its first state.
    # Roll back only our own start marker, preserving any newer worker update.
    path = control / 'session.json'
    previous = path.read_bytes() if path.exists() else None
    save(path, starting)
    try:
        if managed:
            result = wevia_process.start(project, control)
        else:
            start_tmux(project, control, tmux, forward_env=bool(os.environ.get('WEVIA_CLAUDE_STATE')))
    except BaseException:
        if path.exists() and json.loads(path.read_text(encoding='utf-8')) == starting:
            if previous is None:
                path.unlink()
            else:
                with atomic_output(path, 'wb') as stream:
                    stream.write(previous)
        raise
    if managed:
        return {'started':result['started'], 'already_running':not result['started'], 'manager':'wevia'}
    return {'started':True, 'tmux_session':tmux}


def reload_idle(root, project, lane, x):
    import sync_runtime
    control,_=sync_runtime.locations(root)
    with (control/'publication.lock').open('a') as handle:
        try:fcntl.flock(handle,fcntl.LOCK_EX|fcntl.LOCK_NB)
        except BlockingIOError:return {'busy':True}
        return _reload_idle(root,project,lane,x,handle)


def _reload_idle(root, project, lane, x, handle):
    import sync_runtime
    marker=lane/'sync-reload.json'
    state=json.loads((lane/'session.json').read_text())
    pending=json.loads(marker.read_text()) if marker.exists() else None
    if not pending:
        if not alive(lane) and not x.get('restore'):return {'reload':False}
        if alive(lane) and state.get('sync_guard_version')==sync_runtime.GUARD_VERSION:return {'reload':False}
        if alive(lane):
            stopped=dispatch({'root':str(root),'control_id':x.get('route'),'op':'stop','if_idle':True,'generation':state['generation']})
            if not stopped.get('stopping'):return {'busy':True}
        save(marker,{'session_id':state['session_id'],'generation':state['generation']})
        pending=json.loads(marker.read_text())
    deadline=time.monotonic()+20
    while alive(lane):
        latest=json.loads((lane/'session.json').read_text())
        if latest.get('generation')!=pending['generation']:break
        if time.monotonic()>deadline:raise RuntimeError('正在等待旧进程退出，下一次连接会继续恢复')
        time.sleep(.1)
    # The old worker has left its idle boundary. Release before the replacement
    # acquires its startup read lease; other turns still gate on the same lock.
    handle.close()
    if not alive(lane):
        launch=json.loads((lane/'launch.json').read_text())
        for key in ('new_session_id','model','effort','permission_mode'):launch.pop(key,None)
        launch.update(session_id=pending['session_id'],system_prompt=x.get('system_prompt',''))
        save(lane/'launch.json',launch)
        (lane/'stop').unlink(missing_ok=True)
        if launch.get('manager') == 'wevia' or os.environ.get('WEVIA_SESSION_PROGRAM'):
            import wevia_process
            launch['manager'] = 'wevia'
            save(lane/'launch.json',launch)
            wevia_process.start(project, lane)
            marker.unlink(missing_ok=True)
            return {'reload': True}
        (lane/'session_worker.py').write_text(worker_source('remote_session'), encoding='utf-8')
        (lane/'sync_runtime.py').write_text(worker_source('sync_runtime'), encoding='utf-8')
        tmux=launch['tmux_session']
        while subprocess.run(['tmux','has-session','-t',tmux],capture_output=True).returncode==0:
            if time.monotonic()>deadline:raise RuntimeError('正在等待旧 tmux 会话退出')
            time.sleep(.1)
        start_tmux(project, lane, tmux)
    deadline=time.monotonic()+25
    while time.monotonic()<deadline:
        state=json.loads((lane/'session.json').read_text())
        if state.get('generation')!=pending['generation'] and state.get('initialized'):
            marker.unlink(missing_ok=True)
            return {'reload':True,'state':state,'native':native_status(lane,state)}
        time.sleep(.2)
    raise RuntimeError('新进程尚在初始化，连接恢复后将继续核对')


def receive_git_context(project, bundle, x, initialize=False):
    def git(*args, input=None):
        return subprocess.run(['git','-C',str(project),*args],input=input,check=True,capture_output=True,
                              encoding='utf-8').stdout.removesuffix('\n')
    has_directory = (project / '.git').exists()

    def imported_ref(ref):
        if ref.startswith('refs/heads/'):
            return 'refs/remotes/workbench/' + ref[len('refs/heads/'):]
        if ref.startswith('refs/tags/'):
            return 'refs/workbench/context-tags/' + ref[len('refs/tags/'):]

    def imported_tips():
        rows = git('for-each-ref','--format=%(refname) %(objectname) %(symref)',
                   'refs/remotes/workbench/', 'refs/workbench/context-tags/', 'refs/tags/')
        return {ref:(oid, symbolic) for ref,oid,symbolic in (row.split(' ',2) for row in rows.split('\n') if row)}

    def has_imports(expected, tips):
        return all(tips.get(imported_ref(ref)) == (oid, '') and (not ref.startswith('refs/tags/') or ref in tips)
                   for ref, oid in expected.items())

    def receipt():
        symbolic = subprocess.run(['git','-C',str(project),'symbolic-ref','--quiet','HEAD'],capture_output=True,encoding='utf-8')
        if symbolic.returncode != 1:
            symbolic.check_returncode()
        ref = symbolic.stdout.removesuffix('\n') if symbolic.returncode == 0 else 'HEAD'
        head = subprocess.run(['git','-C',str(project),'rev-parse','--verify','--quiet',ref],capture_output=True)
        if head.returncode != 1:
            head.check_returncode()
        return {'git':True,'head':head.stdout.decode().removesuffix('\n') or None,'branch':ref.removeprefix('refs/heads/'),
                'existing':has_directory,'received_head':x['head']}

    if x['op'] == 'git_context_status':
        if (has_directory and subprocess.run(['git','-C',str(project),'cat-file','-e',x['head']+'^{commit}'],
                                        capture_output=True).returncode == 0 and has_imports(x['refs'], imported_tips())):
            return receipt()
        return {'need_full': True}
    if x.get('prerequisite'):
        def has_prerequisites():
            return subprocess.run(['git','-C',str(project),'bundle','verify',str(bundle)],
                                  capture_output=True).returncode == 0

        if not has_directory or not has_prerequisites():
            return {'need_full': True}
        omitted = x.get('omitted_refs', {})
        if omitted:
            # Wildcard fetch pruning interprets a tip excluded by the
            # prerequisite as a deleted source ref. Let a full pack prune.
            if git('config','--bool','--default=false','--get','fetch.prune') == 'true':
                return {'need_full': True}
    specs=['HEAD','+refs/heads/*:refs/remotes/workbench/*','+refs/tags/*:refs/workbench/context-tags/*']
    heads = {ref: oid for oid, ref in (row.split(' ', 1) for row in git('bundle','list-heads',str(bundle)).split('\n') if row)}
    if heads.get('HEAD') != x['head']:
        raise ValueError('项目 Git 引用在打包期间发生变化，请重新同步上下文')
    if initialize:
        git('init','--object-format='+('sha256' if len(x['head'])==64 else 'sha1'))
    tips = imported_tips()
    expected = {ref:oid for ref,oid in heads.items() if ref != 'HEAD'}
    expected.update(x.get('omitted_refs', {}))
    # A wildcard fetch can silently skip symbolic destinations. They may also
    # point at the cloud user's checked-out branch.
    for ref in expected:
        destination = imported_ref(ref)
        if destination in tips and tips[destination][1]:
            raise ValueError('云端 Git 导入目标是符号引用，未更新：' + destination)
    if x.get('omitted_refs') and not has_imports(x['omitted_refs'], tips):
        return {'need_full': True}
    specs.extend(ref+':'+ref for ref in heads if ref.startswith('refs/tags/') and ref not in tips)
    try:
        # Keep all updates atomic without a process per tag or OS argument-size limit.
        git('fetch','--atomic','--stdin',*(['--no-prune'] if x.get('omitted_refs') else []),
            str(bundle),input='\n'.join(specs)+'\n')
    except subprocess.CalledProcessError:
        if x.get('prerequisite') and not has_prerequisites():
            return {'need_full': True}
        raise
    if not has_imports(expected, imported_tips()):
        raise ValueError('部分 Git 引用未导入，请检查云端引用后重试')
    if initialize:
        git('read-tree',x['head'])
        if x.get('branch'):
            git('check-ref-format','--branch',x['branch'])
            git('symbolic-ref','HEAD','refs/heads/'+x['branch'])
            git('update-ref','HEAD',x['head'],'0' * len(x['head']))
        else:
            git('update-ref','--no-deref','HEAD',x['head'])
    return receipt()


def dispatch(x):
    if x['op'].startswith('cli_update_'):
        import cli_updates
        if x['op'] == 'cli_update_start' and 'worker_source' not in x:
            x['worker_source'] = worker_source('cli_updates')
        return cli_updates.dispatch(x)
    root, project, control = session_paths(x)
    project.mkdir(parents=True, exist_ok=True)
    control.mkdir(parents=True, exist_ok=True)
    op = x['op']
    if op=='project_sync_reload':
        if not x.get('_sync_live'):raise ValueError('空闲重载需要持续连接')
        _r,_p,lane=session_paths({**x,'control_id':x.get('route')})
        with (lane/'sync-reload.lock').open('a') as lock:
            try:fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
            except BlockingIOError:return {'busy':True}
            return reload_idle(root,project,lane,x)
    if op.startswith('project_sync_'):
        if not x.get('_sync_live'):raise ValueError('项目同步必须使用持续连接，连接恢复后重新核对')
        import sync_runtime
        return sync_runtime.dispatch(root,x)
    if op == 'git_sync_action':
        import git_history
        return git_history.action(project,x['action'],x.get('expected'),x.get('target'),
                                  x.get('allow_unrelated',False),x.get('object_format'),x.get('import_refs'))
    if op == 'prepare':
        return {'ready': True}
    if op == 'session_operation':
        import native_features
        return native_features.session_operation(project, x)
    if op == 'task_output':
        import native_features
        return native_features.task_output(project, x['session_id'], x['task_id'], x.get('offset',0), x.get('max_bytes',16000))
    if op == 'recover_workbench_mcp':
        import native_features
        if not alive(control):
            return {}
        if os.environ.get('WEVIA_CLAUDE_STATE'):
            from wevia_update import PORT
            return native_features.recover_node_mcp(control,x['session_id'],x['expected_generation'],
                                                    PORT,x.get('known_revision'))
        return native_features.recover_workbench_mcp(control, x['session_id'], x['expected_generation'])
    if op in ('runtime_settings', 'control_roundtrip'):
        import native_features
        if not alive(control):
            raise ValueError('此会话没有正在运行的 CLI')
        applying = op == 'runtime_settings'
        request = {'subtype': 'apply_flag_settings', 'settings': x['settings']} if applying else x['request']
        kind = request.get('subtype')
        if kind == 'set_permission_mode':
            if request.get('mode') not in ('default', 'auto', 'acceptEdits', 'plan'):
                raise ValueError('无效的权限模式')
        elif kind not in ('get_context_usage', 'background_tasks', 'stop_task', 'get_settings', 'apply_flag_settings',
                          'mcp_status', 'mcp_reconnect', 'get_skills_dialog', 'reload_skills', 'reload_plugins'):
            raise ValueError('Unknown native operation')

        def generation():
            return json.loads((control / 'session.json').read_text()).get('generation')

        expected = x.get('expected_generation')
        current = generation() if expected or applying else None
        if expected and current != expected:
            raise ValueError('CLI 进程已变化，请重新读取当前设置')
        identity = {'session_id': x.get('session_id'), 'expected_generation': current}
        value = native_features.control_roundtrip(control, request, **identity)
        if applying:
            applied = value
            value = native_features.control_roundtrip(control, {'subtype': 'get_settings'}, **identity)
        if (expected or applying) and generation() != current:
            raise ValueError('切换期间 CLI 进程已变化，请重新读取当前设置' if applying else 'CLI 进程已变化，请重新读取当前设置')
        if applying or kind == 'get_settings':
            value = {'applied': {k: v for k, v in value.get('applied', {}).items() if k in ('model', 'effort')}}
        return {'application': applied, 'settings': value} if applying else value
    if op == 'project_files':
        if 'cwd' in x:
            if not os.environ.get('WEVIA_CLAUDE_STATE'):
                raise ValueError('当前执行端不支持工作树选择')
            import native_features
            project=native_features.validated_workspace(project,x['cwd'])
        git = subprocess.run(['git', 'ls-files', '-co', '--exclude-standard', '-z'], cwd=project, capture_output=True)
        if git.returncode == 0:
            found = {p for p in git.stdout.decode('utf-8', errors='replace').split('\0') if p and (project / p).is_file()}
        else:
            found = set()
            for directory, dirs, names in os.walk(project):
                dirs[:] = [d for d in dirs if d not in SKIP]
                found.update((Path(directory) / name).relative_to(project).as_posix() for name in names)
        return {'files': sorted(found)}
    if op == 'rules':
        paths=[project/name for name in ('CLAUDE.md','AGENTS.md','.claude/CLAUDE.md')]
        paths+=sorted((project/'.claude/rules').rglob('*.md'))
        return {'files':[{'path':str(path.relative_to(project)),'text':path.read_text()} for path in paths if path.is_file() and path.resolve().is_relative_to(project.resolve())]}
    if op == 'sync_apply':
        def check_git():
            if 'git_expected' in x:
                import git_history
                current=git_history.describe(project)
                if any(current.get(k)!=x['git_expected'].get(k) for k in ('available','head','branch')):
                    raise ValueError('云端 Git 分支在预览后变化，请重新扫描')
        check_git()
        # Compare the reviewed snapshot before publishing any merged file. The
        # worker/CLI is independent of this operation and stays running.
        entries = x['files']
        upload = x.get('upload')
        if upload is not None and (not isinstance(upload, str) or not re.fullmatch(r'u_[0-9a-f]{24}', upload)):
            raise ValueError('无效的合并内容暂存编号')
        paths = set()
        from sync_runtime import fingerprint, target as sync_target

        def destination(item):
            return sync_target(project, item['path'], reviewed=True)

        def check(item):
            actual = fingerprint(destination(item))
            acceptable = (item['expected'], item['result']) if 'content' in item or item.get('staged') else (item['expected'],)
            if actual not in acceptable:
                raise ValueError('云端文件在预览后有新改动，未覆盖；请重新扫描：' + item['path'])
            return actual
        for item in entries:
            if item['path'] in paths:
                raise ValueError('重复的同步文件路径')
            paths.add(item['path'])
            for key in ('expected', 'result'):
                if item[key] is not None and not re.fullmatch(r'[a-f0-9]{64}:[x-]', item[key]):
                    raise ValueError('无效的同步文件指纹')
            if item.get('staged') and (not upload or 'content' in item or not item['result']):
                raise ValueError('合并文件暂存记录无效')
            if 'content' not in item and not item.get('staged') and item['expected'] != item['result']:
                raise ValueError('缺少合并内容')
            check(item)
        staging = control / ('sync-' + uuid.uuid4().hex)
        staging.mkdir()
        try:
            for index, item in enumerate(entries):
                if item.get('staged') or item.get('content') is not None:
                    file = staging / str(index)
                    if item.get('staged'):
                        uploaded = control / 'snapshots' / upload / str(index)
                        if uploaded.resolve() != uploaded or not uploaded.is_file():
                            raise ValueError('合并文件暂存尚未就绪')
                        shutil.copyfile(uploaded, file)
                    else:
                        file.write_bytes(base64.b64decode(item['content'], validate=True))
                    file.chmod(0o755 if (item['result'] or '').endswith(':x') else 0o644)
                    if fingerprint(file) != item['result']:
                        raise ValueError('合并内容与文件指纹不一致')
                elif 'content' in item and item['result'] is not None:
                    raise ValueError('删除文件的指纹必须为空')
            for item in entries:
                check(item)
            updated = 0
            check_git()
            for index, item in enumerate(entries):
                actual = check(item)
                if ('content' not in item and not item.get('staged')) or actual == item['result']:
                    continue
                file = destination(item)
                if item['result'] is None:
                    file.unlink(missing_ok=True)
                else:
                    file.parent.mkdir(parents=True, exist_ok=True)
                    os.replace(staging / str(index), file)
                updated += 1
            for item in entries:
                if fingerprint(destination(item)) != item['result']:
                    raise ValueError('云端文件在写回时发生变化，请重新扫描：' + item['path'])
            check_git()
            return {'updated': updated}
        finally:
            shutil.rmtree(staging)
    if op == 'context_config':
        if not re.fullmatch(r'context-[a-f0-9]{32}',x['incoming']):raise ValueError('Invalid context directory')
        incoming=control/x['incoming']
        for item in x['files']:
            relative=Path(item['path']);target=project/relative
            if relative.is_absolute() or '..' in relative.parts or target.is_symlink() or not target.resolve().is_relative_to(project.resolve()):
                raise ValueError('Invalid project configuration path')
            actual=file_fingerprint(target)
            if actual!=item['expected']:
                raise ValueError('项目配置在云端也有改动，请先合并：'+item['path'])
        for item in x['files']:
            shutil.copy2(incoming/item['path'],project/item['path'])
        shutil.rmtree(incoming)
        return {'updated':len(x['files'])}
    if op == 'file_modes':
        updated=[]
        for item in x['files']:
            relative=Path(item['path']);target=project/relative
            if relative.is_absolute() or '..' in relative.parts or target.is_symlink() or not target.resolve().is_relative_to(project.resolve()):
                raise ValueError('Invalid project file mode path')
            if type(item['mode']) is not int or not 0<=item['mode']<=0o777:raise ValueError('Invalid file mode')
            # A mode different from the handoff belongs to the cloud user.
            # Repair only the inherited transport mode; never alter content.
            if target.is_file() and target.stat().st_mode&0o777==item['expected']:
                target.chmod(item['mode']);updated.append(item['path'])
        return {'updated':updated}
    if op in ('git_context','git_context_status'):
        bundle = control / 'project.bundle'
        gitdir = project / '.git'
        if op == 'git_context_status':
            return receive_git_context(project, bundle, x)
        if not os.path.lexists(gitdir) and not x.get('prerequisite'):
            # Prepare HEAD, refs and index together before the repository becomes
            # visible. Never publish one of them over an existing repository.
            parent = control if control.stat().st_dev == project.stat().st_dev else project
            with tempfile.TemporaryDirectory(prefix='.wevia-context-', dir=parent) as staging:
                checkout = Path(staging)
                result = receive_git_context(checkout, bundle, x, initialize=True)
                if not os.path.lexists(gitdir):
                    try:
                        (checkout / '.git').rename(gitdir)
                    except OSError:
                        if not os.path.lexists(gitdir):
                            raise
                    else:
                        bundle.unlink()
                        return result
        result = receive_git_context(project, bundle, x)
        bundle.unlink(missing_ok=True)
        return result
    if op == 'start':
        # An attempted input may have created native history even without an
        # echo. Continue that identity; never re-open it as a new conversation.
        with input_lock(control):
            attempted = [json.loads(path.read_text(encoding='utf-8')).get('delivery', {})
                         for directory in ('inflight', 'inbox', 'native-inbox')
                         for path in (control / directory).glob('*.json')]
            bound = {item['session_id'] for item in attempted if item.get('session_id')
                     and item.get('state') in ('submitted', 'uncertain')}
        selected = x.get('session_id') or x.get('new_session_id')
        if not selected and len(bound) == 1:
            selected = next(iter(bound))
        if selected in bound:
            x = {**x, 'session_id': selected, 'new_session_id': None}
        elif bound:
            raise ValueError('此运行通道有未确认输入，请继续其原生会话后核对日志')
        if os.environ.get('WEVIA_CLAUDE_STATE') and os.environ.get('WEVIA_SESSION_PROGRAM'):
            with (control / 'launch.lock').open('a') as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                return start_session(project, control, x, managed=True)
        return start_session(project, control, x, managed=False)
    if op == 'message':
        x = {**x,'message':dict(x['message'])}
        if not re.fullmatch(r'[a-f0-9-]{36}', x['message']['id']):
            raise ValueError('Invalid message id')
        name = x['message']['id'] + '.json'
        with input_lock(control):
            state = json.loads((control/'session.json').read_text()) if (control/'session.json').exists() else {}
            if state.get('input_delivery_version') != 2 and (alive(control) or state.get('phase') in
                    ('starting', 'working', 'idle', 'waiting_input', 'waiting_sync')):
                if x['message'].get('origin') == 'github_event':
                    return {'queued': False}
                raise ValueError('当前 CLI 仍运行旧版输入协议；消息保留在本机队列，请在空闲时停止并继续会话以加载新版')
            existing, data = input_record(control, x['message']['id'])
            if existing is not None:
                return {'queued': True, **input_receipt(existing, data)}
            if x['message'].get('origin') == 'github_event' and (
                    not state.get('session_id') or x['message'].get('expected_session_id') != state['session_id']
                    or not alive(control) or (control/'stop').exists()):
                return {'queued': False}
            if x['message'].get('attachments'):
                import attachments
                x['message']['content'] = attachments.remote_content(control, x['message'])
                x['message'].pop('attachments')
            user_input(x['message'], state)  # Validate mode before acknowledging.
            inbox = control / 'inbox'
            data = x['message']
            data['delivery'] = {'version': 2, 'state': 'queued', 'session_id': state.get('session_id')}
            inbox.mkdir(exist_ok=True)
            save(inbox / name, data)
            return {'queued': True, **input_receipt(inbox / name, data)}
    if op == 'message_status':
        identifiers = x.get('ids')
        if (not isinstance(identifiers, list) or len(identifiers) > 200
                or any(not isinstance(key, str) or not re.fullmatch(r'[a-f0-9-]{36}', key) for key in identifiers)):
            raise ValueError('Invalid message status batch')
        state = json.loads((control/'session.json').read_text()) if (control/'session.json').exists() else {}
        stopped = not alive(control)
        with input_lock(control):
            retry = [key for key in identifiers if (record := input_record(control, key))[1] is not None
                     and input_receipt(*record)['delivery_state'] == 'submitted'
                     and (stopped or record[1].get('delivery', {}).get('generation') != state.get('generation'))]
        if retry:
            recover_inputs(control, state, reason='原 CLI 进程已结束，交付结果尚未确认', identifiers=retry)
        with input_lock(control):
            return {'messages': {key: input_receipt(*input_record(control, key)) for key in identifiers}}
    if op in ('native_control','native_response'):
        state=json.loads((control/'session.json').read_text())
        if not alive(control) or state.get('api_version',1)<2:
            raise ValueError('当前会话需要加载新版原生交互接口')
        identifier=x['id']
        if not re.fullmatch(r'[a-f0-9-]{36}',identifier):
            raise ValueError('Invalid command id')
        if x.get('expected_generation') and x['expected_generation'] != state['generation']:
            raise ValueError('Claude Code 已重启，请重新核对当前请求')
        queued={'generation':state['generation']}
        if op=='native_control':
            request=x['request']
            if request.get('subtype') not in ('interrupt','set_permission_mode','mcp_reconnect'):
                raise ValueError('Unknown native control')
            queued['wire']={'type':'control_request','request_id':identifier,'request':request}
            if request['subtype']=='set_permission_mode':queued['permission_mode']=request['mode']
        else:
            path = native_request_path(control, x['request_id'])
            with (control/'answer.lock').open('a') as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                item = json.loads(path.read_text())
                if item['generation'] != state['generation'] or item['status'] == 'cancelled':
                    raise ValueError('这条原生请求已结束，请刷新后查看当前请求')
                identifier = answer_id(state['generation'], item['id'])
                inbox = control/'native-inbox'
                inbox.mkdir(exist_ok=True)
                destination = inbox/(identifier+'.json')
                archived = control/'native-sent'/destination.name
                queued['wire'] = {'type':'control_response', 'response':{'subtype':'success',
                                  'request_id':item['id'], 'response':x['response']}}
                # The worker atomically moves the queue item to native-sent.
                try:
                    existing = json.loads(destination.read_text())
                except FileNotFoundError:
                    existing = json.loads(archived.read_text()) if archived.exists() else None
                if (existing is not None and existing != queued) or (existing is None and item['status'] != 'pending'):
                    raise ValueError('这条原生请求已结束，请刷新后查看当前请求')
                if existing is None:
                    save(destination, queued)
                if item['status'] == 'pending':
                    item['status'] = 'answered'
                    save(path,item)
                return {'queued':True,'id':identifier}
        inbox=control/'native-inbox';inbox.mkdir(exist_ok=True)
        destination=inbox/(identifier+'.json')
        if not destination.exists() and not (control/'native-sent'/destination.name).exists():save(destination,queued)
        return {'queued':True,'id':identifier}
    if op == 'stop':
        if x.get('if_idle'):
            state = json.loads((control / 'session.json').read_text())
            if state.get('generation') != x.get('generation'):
                raise ValueError('CLI 进程已变化，取消空闲重载')
            if state.get('phase') != 'idle':
                return {'stopping': False}
            if any(next((control / name).glob('*.json'), None) for name in ('inbox', 'native-inbox')):
                return {'stopping': False}
        (control / 'stop').touch()
        return {'stopping': True}
    if op == 'poll':
        offset = int(x.get('offset', 0))
        page = (wire_page(dict(offset=offset, eof=True, chunk=b'')) if x.get('control_only')
                else log_chunk(control, offset, x.get('max_bytes', 1024*1024)))
        return {**session_status(control), **page}
    if op == 'capture':
        if not re.fullmatch(r'[a-z]_[a-f0-9]{24}', x['snapshot']):
            raise ValueError('Invalid snapshot id')
        target = control / 'snapshots' / x['snapshot']
        if target.exists():
            raise ValueError('Snapshot already exists')
        import git_history
        worktree = x.get('worktree')
        project = validation_checkout(root, project, worktree)
        git_state=git_history.describe(project)
        git={'head':git_state['head'],'branch':git_state['branch'],'format':git_state['format']} if git_state.get('head') else None
        source = None
        if worktree is not None:
            data_commits = {}
            if x['data_paths']:
                entries = git_history.run(project, '--literal-pathspecs', 'ls-files', '--stage', '-z', '--', *x['data_paths']).stdout
                for entry in entries.split(b'\0'):
                    if not entry:
                        continue
                    metadata, name = entry.split(b'\t', 1)
                    mode, oid, stage = metadata.split()
                    name = os.fsdecode(name)
                    if mode == b'160000' and name in x['data_paths']:
                        if stage != b'0':
                            raise ValueError('工作树的固定数据子模块有未解决的冲突：' + name)
                        data_commits[name] = oid.decode()
            source = {'worktree': str(project), 'branch': git_state.get('branch'), 'commit': git_state.get('head'),
                      'data_commits': data_commits}
        before = files(project, x['data_paths'])
        target.mkdir(parents=True)
        try:
            for relative in before:
                destination = target / relative
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(project / relative, destination)
            manifest={name:file_fingerprint(target/name) for name in before}
            if source is not None and any(file_fingerprint(project/name) != version for name, version in manifest.items()):
                raise RuntimeError('工作树内容在捕获快照时发生变化，请在编辑完成后重试')
            if before != files(project, x['data_paths']):
                raise RuntimeError('Code changed during snapshot capture; retry after current edits finish')
            git_history.assert_state(project,git_state,index=True)
        except BaseException:
            shutil.rmtree(target,ignore_errors=True)
            raise
        result = {'path': str(target), 'files': len(before),'content_manifest':manifest,'git':git,'git_state':git_state}
        if source is not None:
            result['source'] = source
        return result
    if op == 'git_objects':
        if not re.fullmatch(r'[a-f0-9]{40,64}',x['head']):raise ValueError('Invalid Git commit')
        destination=control/('objects-'+x['head']+'.pack')
        if not destination.exists():
            temporary=destination.with_suffix('.tmp')
            with temporary.open('wb') as output:
                subprocess.run(['git','-C',str(project),'pack-objects','--stdout','--revs'],input=(x['head']+'\n').encode(),stdout=output,stderr=subprocess.PIPE,check=True)
            temporary.replace(destination)
        return {'path':str(destination)}
    if op == 'release':
        if not re.fullmatch(r'[a-z]_[a-f0-9]{24}', x['snapshot']):
            raise ValueError('Invalid snapshot id')
        target = control / 'snapshots' / x['snapshot']
        if target.is_symlink() or target.resolve().parent != (control / 'snapshots').resolve():
            raise ValueError('Invalid snapshot path')
        if target.exists():
            shutil.rmtree(target)
        return {'released': True}
    raise ValueError('Unknown remote operation')


if __name__ == '__main__':
    if len(sys.argv) > 1 and sys.argv[1] == 'worker':
        worker(sys.argv[2])
    else:
        print(json.dumps(dispatch(json.load(sys.stdin)), ensure_ascii=False))
