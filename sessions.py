"""Native session catalog and independent runtime routes inside each project."""
import uuid
import secrets
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone


def wb():
    import workbench
    return workbench


def routes():
    return wb().read_cached(wb().STATE / 'session-routes.json', {})


def _route_snapshot():
    # Read views share one detached route table. Writers take their own copy via routes().
    w = wb()
    scope = w.READ_SCOPE.get()
    if scope is None:
        return routes()
    key = ('session-routes', w.STATE)
    if key not in scope:
        scope[key] = routes()
    return scope[key]


def route_info(identifier):
    return _route_snapshot().get(identifier)


def project_id(identifier):
    return (route_info(identifier) or {}).get('project_id', identifier)


def validate_id(value):
    try:
        return str(uuid.UUID(value))
    except (ValueError, AttributeError, TypeError):
        raise ValueError('无效的原生会话 ID') from None


def runtimes(project):
    return [project] + [key for key, row in _route_snapshot().items() if row['project_id'] == project]


def runtime(project, identifier):
    w = wb()
    identifier = validate_id(identifier)
    with w.read_scope():
        for route in runtimes(project):
            if w.state(route).get('session_id') == identifier:
                return route
    return None


def resolve(project, identifier=None, require=False):
    wb().folder(project)
    if not identifier:
        return project
    route = runtime(project, identifier)
    if require and route is None:
        raise ValueError('请先点击“继续此会话”，再发送指令或操作运行状态')
    return route


def _catalog_entry(route, identifier):
    w = wb()
    catalog = w.read_cached(w.folder(project_id(route)) / 'session-catalog.json', {})
    return next((row for row in catalog.get('sessions', []) if row['session_id'] == identifier), {})


def has_conversation(route, native=None, *, state=None, messages=None):
    """A process, chosen model or name alone does not constitute a conversation."""
    w = wb()
    if state is None:
        state = w.state(route)
    if state.get('conversation_started') or state.get('last_delivered_message_id'):
        return True
    identifier=state.get('session_id')
    if messages is None:
        messages = w.messages(route)
    if any(row.get('kind') in ('user','assistant') and (not row.get('session_id') or row['session_id']==identifier)
           for row in messages):
        return True
    if native is None:
        native = _catalog_entry(route, identifier)
    if native.get('has_messages') is not None:
        return native['has_messages']
    if state.get('inherited_history'):return True
    if state.get('draft') or state.get('fresh_session') or not identifier:return False
    # Unknown old/native records are retained until the official history has
    # supplied evidence; do not mistake a missing local log for an empty history.
    return True


def label(route, state, native=None, *, messages=None):
    if native is None:
        native = _catalog_entry(route, state.get('session_id'))
    active = has_conversation(route, native, state=state, messages=messages)
    title = _conversation_title(state, route_info(route) or {}, native) if active else '新会话'
    return {'session_title': title, 'draft': not active}


def title(route, native=None):
    return label(route, wb().state(route), native)['session_title']


def _conversation_title(state, info, native):
    local_title=info.get('title') if info.get('title_session_id',info.get('session_id'))==state.get('session_id') else None
    return (native.get('custom_title') or (local_title if info.get('title_source')=='user' else None)
            or native.get('summary') or state.get('first_prompt') or local_title or '未命名会话')


def launch_title(route):
    info=route_info(route) or {}
    return info.get('title') if info.get('title_source')=='user' and info.get('title_session_id',info.get('session_id'))==wb().state(route).get('session_id') else None


def note_input(route, item):
    w=wb();state=w.state(route)
    if not state.get('conversation_started'):
        text=' '.join(item.get('text','').split())
        if not text:
            files=item.get('attachments',[])
            text=('图片' if files and all(f.get('kind')=='image' for f in files) else '附件')+(' · '+files[0]['name'] if files else '')
        w.update_state(route,conversation_started=True,draft=False,first_prompt=text[:80]+('…' if len(text)>80 else ''),
                       conversation_started_at=item['at'])
    w.update_state(route,last_input_at=item['at'])
    w.live.invalidate_metadata()
    w.live.notify(project_id(route))


_catalog_workers = ThreadPoolExecutor(max_workers=2, thread_name_prefix='session-catalog')
_catalog_lock = threading.Lock()
_catalog_refreshes = {}


def _refresh_catalog(project, path):
    w = wb()
    with w.session_start_lock('catalog:' + project):
        value = w.rpc(project, 'session_operation', action='list')
        saved = {'sessions': value['sessions'], 'checked_at': w.now(), 'version': 2}
        w.bridge.save(path, saved)
        return saved


def _schedule_catalog(project, path):
    # Do not wait for the project scan lock when reading a published snapshot.
    with _catalog_lock:
        for key, (job, queued) in list(_catalog_refreshes.items()):
            if job.done() and (not job.exception() or time.monotonic() - queued > 30):
                del _catalog_refreshes[key]
        if path not in _catalog_refreshes:
            _catalog_refreshes[path] = (_catalog_workers.submit(_refresh_catalog, project, path), time.monotonic())
        job, _ = _catalog_refreshes[path]
        if job.done() and job.exception():
            return '目录更新失败，正在显示上次的会话。可单独重试。'
    return None


def catalog(project, refresh=False):
    w = wb()
    with w.read_scope():
        project = project_id(project)
        path = w.folder(project) / 'session-catalog.json'
        saved = w.read(path, {})
        try:
            age = (datetime.now(timezone.utc) - datetime.fromisoformat(saved['checked_at'])).total_seconds()
        except (KeyError, ValueError, TypeError):
            age = float('inf')
        warning, refreshing = None, False
        if not refresh and w.NODE_STATE and saved.get('version') == 2 and not 0 <= age < 60:
            warning = _schedule_catalog(project, path)
            refreshing = not warning
        elif refresh or saved.get('version') != 2 or not 0 <= age < 60:
            try:
                saved = _refresh_catalog(project, path)
            except ModuleNotFoundError as error:
                if not w.NODE_STATE or error.name != 'claude_agent_sdk':
                    raise
                warning = '节点 Python 缺少 claude-agent-sdk，当前显示织域记录和上次读取的会话。'
        by_id = {row['session_id']: {**row, 'title': row.get('custom_title') or row.get('summary') or row.get('first_prompt') or '未命名会话'}
                 for row in saved.get('sessions', []) if row.get('has_messages') is not False}
        native={row['session_id']:row for row in saved.get('sessions', [])}
        for route in runtimes(project):
            state = w.state(route)
            identifier = state.get('session_id')
            if not identifier:
                continue
            native_row = native.get(identifier, {})
            if not has_conversation(route, native_row, state=state):
                by_id.pop(identifier,None)
                continue
            info = route_info(route) or {}
            row = by_id.setdefault(identifier, {'session_id': identifier, 'title': info.get('title') or '当前会话', 'last_modified': 0})
            if info.get('native_cwd'):
                row['cwd'] = info['native_cwd']
            row.update(route_id=route,phase=state.get('phase'),alive=state.get('cli_alive',False),title=_conversation_title(state, info, native_row))
            if state.get('last_input_at'):
                row['last_modified']=max(row.get('last_modified') or 0,int(datetime.fromisoformat(state['last_input_at']).timestamp()*1000))
        return {'sessions': sorted(by_id.values(), key=lambda row: row.get('last_modified') or 0, reverse=True), 'checked_at': saved.get('checked_at'),
                **({'refreshing': True} if refreshing else {}), **({'warning': warning} if warning else {})}


def create(project, identifier=None, title=None, fresh=True, *, weviar_project=None, native_cwd=None):
    w = wb()
    project = project_id(project)
    with w.LOCK:
        parent = w.state(project)
        identifier = validate_id(identifier) if identifier else str(uuid.uuid4())
        existing = runtime(project, identifier)
        if existing:
            return existing
        route = 'v_' + uuid.uuid4().hex
        info = {'project_id': project, 'session_id': identifier, 'title': title or '', 'created_at': w.now()}
        if native_cwd and w.NODE_STATE:
            info['native_cwd'] = native_cwd
        if weviar_project is not None:
            info['weviar_project'] = weviar_project
        data = routes()
        path = w.folder(project) / 'sessions' / route
        path.mkdir(parents=True)
        (path / 'outbox').mkdir()
        w.bridge.save(path / 'state.json', {'phase': 'stopped', 'session_id': identifier, 'fresh_session': fresh, 'inherited_history': identifier if not fresh else None,
            'remote_root': parent['remote_root'], 'control_id': route, 'prepared': parent.get('prepared',False), 'cli_alive': False,
            'stream_offset': 0, 'parsed_offset': 0, 'created_at': w.now()})
        w.bridge.save(path / 'private.json', {'mcp_token': secrets.token_urlsafe(32)})
        data[route] = info
        w.bridge.save(w.STATE / 'session-routes.json', data)
        w.live.notify(project)
        return route


def new_draft(project):
    """Reuse one unsubmitted composer per project without starting a CLI."""
    w=wb();project=project_id(project)
    with w.LOCK:
        for route in runtimes(project)[1:]:
            if (route_info(route) or {}).get("weviar_project"):
                continue
            state=w.state(route)
            started=state.get('native',{}).get('generation') or state.get('stream_offset',0) or state.get('phase') in ('starting','stopping')
            if not state.get('cli_alive') and not started and state.get('fresh_session') and not has_conversation(route, state=state):
                if any((w.folder(route)/'outbox').glob('*.json')):continue
                w.update_state(route,draft=True)
                return route
        route=create(project)
        w.update_state(route,draft=True)
        return route


def native_workspace(route):
    """Recover old routes from their terminal metadata or native catalog."""
    w = wb()
    if not w.NODE_STATE:
        return None
    import native_features
    info = route_info(route) or {}
    project = project_id(route)
    root = w.config(project)['workspace']
    cwd = info.get('native_cwd')
    if not cwd and info:
        state = w.state(route)
        identifier = state.get('session_id')
        terminal = w.read_cached(w.folder(route) / 'interactive-terminal.json', {})
        if terminal.get('route') == route and terminal.get('session') == identifier:
            cwd = terminal.get('cwd')
        if not cwd and state.get('inherited_history'):
            cached = w.read_cached(w.folder(project) / 'session-catalog.json', {})
            cwd = next((row.get('cwd') for row in cached.get('sessions', ())
                        if row['session_id'] == identifier), None)
            if not cwd and identifier:
                # A previous release may have created the route without first
                # visiting the catalog. Prefer the native transcript to guessing
                # that the session belongs to the parent directory.
                from pathlib import Path
                log = native_features.project_transcript(Path(root), identifier)
                if log:
                    cwd = (native_features._transcript_entry(log, log.stat()) or {}).get('cwd')
    return str(native_features.validated_workspace(root, cwd)) if cwd else None


def activate(project, identifier):
    w = wb()
    identifier = validate_id(identifier)
    route = runtime(project, identifier)
    if route is None:
        history = w.rpc(project, 'session_operation', action='history', session_id=identifier, offset=0, limit=1)
        route = create(project, identifier, fresh=False, native_cwd=history.get('cwd'))
    if not has_conversation(route):
        return {'session_id':identifier,'route_id':route,'message':'已打开会话草稿；发送首条消息后启动'}
    if not w.state(route).get('cli_alive'):
        w.start_remote(route)
    w.ensure_watch(route)
    return {'session_id': identifier, 'route_id': route, 'message': '已连接此会话；其他会话保留'}


def rename(project, identifier, title):
    w = wb()
    identifier = validate_id(identifier)
    if not isinstance(title, str) or not title.strip():
        raise ValueError('请输入会话名称')
    with w.session_start_lock('catalog:' + project):
        route = runtime(project, identifier)
        if not (w.state(route) if route else {}).get('fresh_session'):
            w.rpc(project, 'session_operation', action='rename', session_id=identifier, title=title)
        with w.LOCK:
            data = routes()
            if route in data:
                data[route]['title'] = title
                data[route]['title_source']='user'
                data[route]['title_session_id']=identifier
                w.bridge.save(w.STATE / 'session-routes.json', data)
            path = w.folder(project) / 'session-catalog.json'
            cache = w.read(path, {'sessions': []})
            for row in cache['sessions']:
                if row['session_id'] == identifier:
                    row.update(custom_title=title, summary=title)
            if not any(row['session_id'] == identifier for row in cache['sessions']):
                cache['sessions'].append({'session_id': identifier, 'custom_title': title, 'summary': title})
            w.bridge.save(path, cache)
            w.live.notify(project)
    return {'renamed': True}


def fork(project, identifier, message_id=None, title=None):
    value = wb().rpc(project, 'session_operation', action='fork', session_id=validate_id(identifier), message_id=message_id, title=title)
    source = runtime(project, identifier)
    binding = (route_info(source) or {}).get('weviar_project') if source else None
    cwd = value.get('cwd') or ((route_info(source) or {}).get('native_cwd') if source else None)
    route = create(project, value['session_id'], title=title, fresh=False, weviar_project=binding, native_cwd=cwd)
    if binding:
        from weviar_project_session import cache_path
        snapshot = wb().read(cache_path(wb(), source), None)
        if snapshot is not None:
            wb().bridge.save(cache_path(wb(), route), snapshot)
    return {'session_id': value['session_id'], 'route_id': route, 'message': '已分叉对话；项目文件仍共享'}


def message_rows(records):
    rows = []
    for record in records:
        if not isinstance(record,dict) or not isinstance(record.get('message'),dict):
            continue
        role, content = record.get('type'), record['message'].get('content', [])
        native_id = record.get('uuid')
        common = {'native_uuid': native_id, 'session_id': record.get('session_id'), 'at': record.get('timestamp'), 'historical': True}
        if isinstance(content, str):
            content = [{'type': 'text', 'text': content}]
        if not isinstance(content,list):
            continue
        for index, block in enumerate(content):
            if not isinstance(block,dict):
                continue
            identifier = str(native_id) + ':' + str(index)
            if block.get('type') == 'text' and isinstance(block.get('text'),str):
                rows.append({'id': identifier, 'kind': role, 'text': block.get('text', ''), **common})
            elif block.get('type') == 'tool_use' and isinstance(block.get('id'),str) and isinstance(block.get('name',''),str):
                rows.append({'id': identifier, 'kind': 'tool', 'text': block.get('name', ''), 'tool_use_id': block['id'], **common})
            elif block.get('type') == 'image' and isinstance(block.get('source'),dict):
                rows.append({'id': identifier, 'kind': role, 'text': '', 'native_images': [block.get('source', {})], **common})
    return rows


def history(project, identifier, offset=0, limit=100):
    w = wb()
    identifier = validate_id(identifier)
    route = runtime(project, identifier)
    if route and w.state(route).get('fresh_session'):
        return {'messages': [], 'offset': 0, 'next_offset': 0, 'more': False}
    value = w.rpc(project, 'session_operation', action='history', session_id=identifier, offset=offset, limit=limit)
    value['messages'] = message_rows(value['messages'])
    return value
