"""Web views/actions for native sessions; browsing never starts an agent."""
import time

import activity
import sessions


def wb():
    import workbench
    return workbench


def session_activity(route):
    value = activity.snapshot(route)
    project = sessions.project_id(route)
    if route != project and not value.get('native', {}).get('models'):
        if (wb().runtime_folder(project)/'activity.sqlite').exists():
            models = activity.native(project).get('models')
            if models:
                # Models belong to the same installation/account; tools,
                # permissions, plugins and execution history remain session-local.
                value['native'] = {**value.get('native', {}), 'models':models}
    return value


def legacy_id(project):
    w = wb()
    path = w.folder(project) / 'original-session.json'
    value = w.read(path)
    if value is None:
        identifier = w.state(project).get('session_id')
        if identifier:
            w.bridge.save(path, {'session_id': identifier})
            return identifier
        return None
    return value.get('session_id')


def initial_history(project, identifier):
    w = wb()
    path = w.folder(project) / 'history-cache' / (identifier + '.json')
    value = w.read(path)
    if value is None or time.time() - value.get('checked_at', 0) >= 60:
        try:
            history = sessions.history(project, identifier)
        except ModuleNotFoundError as error:
            if not w.NODE_STATE or error.name != 'claude_agent_sdk':
                raise
            if not value and sessions.runtime(project, identifier) is None:
                raise ValueError(str(error)) from error
            return {**(value or {'messages': [], 'offset': 0, 'next_offset': 0, 'more': False}),
                    'warning': str(error)}
        value = {**history, 'checked_at': time.time()}
        w.bridge.save(path, value)
    return value


def view(project, identifier=None):
    w = wb()
    original = legacy_id(project)
    route = sessions.resolve(project, identifier)
    if route:
        value = w.overview(route)
        current_id = value['state'].get('session_id')
        value.update(id=project, route_id=route, historical=False,
                     codex_questions=__import__('codex_tasks').questions_for(route),
                     **sessions.label(route, value['state'], messages=value['messages']))
        if current_id:
            for key in ('messages', 'jobs'):
                value[key] = session_rows(value[key], current_id, original)
            if value['state'].get('inherited_history') == current_id:
                history = initial_history(project, current_id)
                value['messages'] = history['messages'] + value['messages']
                value['history_page'] = {k:v for k,v in history.items() if k!='messages'}
        return value
    identifier = sessions.validate_id(identifier)
    history = initial_history(project, identifier)
    jobs = [] if w.NODE_STATE else [row for route in sessions.runtimes(project)
                                   for row in job_summaries(route, identifier, original)]
    return {'id': project, 'route_id': None, 'historical': True, 'config': w.config(project),
            'state': {'phase': 'history', 'session_id': identifier, 'cli_alive': False, 'connected': True},
            'messages': history['messages'], 'jobs': jobs, 'activity': {'tools': [], 'tasks': [], 'context': None},
            'context': None, 'history_page': {k:v for k,v in history.items() if k!='messages'},
            'pending_message_ids': [], **({} if w.NODE_STATE else {'changes': w.read(w.folder(project)/'changes.json', []),
            'project_sync':__import__('project_sync').status(project),
            'sync': w.sync_merge.current(project)}), **metadata(project), 'now': w.now()}


def view_files(route):
    """A snapshot loads every field. The event stream watches the same files."""
    import subscription
    import usage_ledger
    w = wb()
    project = sessions.project_id(route)
    root, base = w.folder(project), w.folder(route)
    outbox = base / 'outbox'
    yield 'state', base / 'state.json', lambda: w.state(route)
    yield 'config', root / 'config.json', lambda: w.config(route)
    yield 'awaiting_cli_ids', base / 'awaiting-cli', lambda: [p.name for p in (base / 'awaiting-cli').glob('*')]
    yield 'pending_message_ids', outbox, lambda: [p.stem for p in outbox.glob('*.json')]
    yield 'usage_ledger', subscription.cache_path(w.STATE, 'usage-ledger.json'), usage_ledger.cached
    yield 'activity', base / 'activity-stamp.json', lambda: session_activity(route)
    yield 'context', base / 'context.json', lambda: w.read(base / 'context.json')
    yield 'runtime', base / 'runtime.json', lambda: w.read(base / 'runtime.json')
    if not w.NODE_STATE:
        import cache_manager
        import project_sync
        yield 'changes', root / 'changes.json', lambda: w.read(root / 'changes.json', [])
        yield 'sync', root / 'sync.json', lambda: w.sync_merge.current(project)
        yield 'sync_task', root / 'sync-task.json', lambda: w.read(root / 'sync-task.json')
        yield 'cloud_diff', root / 'cloud-diff.json', lambda: w.read(root / 'cloud-diff.json', {})
        yield 'project_sync', root / 'project-sync.json', lambda: project_sync.status(route)
        yield 'cache_management', root / 'cache-management.json', lambda: cache_manager.status(route)
        yield 'sync_waiting_message_ids', outbox, lambda: [
            p.stem for p in outbox.glob('*.json') if w.read(p, {}).get('sync_before')]


def metadata(route):
    import updater
    import model_catalog
    value = {'updates': updater.status(route), 'model_catalog': model_catalog.status(route)}
    if not wb().NODE_STATE:
        value['local_changes'] = wb().local_changes.for_view(route)
    return value


def session_rows(rows, current_id, original):
    return [row for row in rows if (row.get('session_id') or original) == current_id]


def job_summaries(route, session=None, original=None):
    w = wb()
    if w.NODE_STATE:
        return []
    return [{k:v for k,v in row.items() if k != 'result'} for row in w.jobs(route)
            if not session or (row.get('session_id') or original) == session]


def job_route(project, identifier, job_id):
    w = wb()
    for route in sessions.runtimes(project):
        try:
            path = w.job_path(route,job_id)
        except ValueError:
            continue
        status = w.read(path/'status.json',{})
        if not identifier or (status.get('session_id') or legacy_id(project))==identifier:
            return route
    raise ValueError('此会话中没有找到验证记录')


def context_usage(route):
    w = wb()
    identifier = w.state(route).get('session_id')
    value = w.rpc(route, 'control_roundtrip', session_id=identifier,
                  request={'subtype': 'get_context_usage', 'detail': 'summary'})
    value = {**value, 'source': 'native', 'at': w.now(), 'session_id': identifier}
    w.bridge.save(w.folder(route)/'context.json', value)
    w.live.notify(route)
    return value


def tool(project, session_id, tool_id, offset=0):
    w = wb()
    route = sessions.resolve(project, session_id)
    if route:
        try:
            activity.scan(route)
            return activity.tool(route, tool_id, session_id, offset)
        except ValueError as error:
            if '没有找到' not in str(error):
                raise
    identifier = sessions.validate_id(session_id)
    return activity.historical_tool(project,identifier,tool_id,offset,
        lambda:w.rpc(project,'session_operation',action='tool',session_id=identifier,tool_id=tool_id))



def tool_image(project, session_id, tool_id, index, maximum=None):
    route = sessions.resolve(project, session_id)
    if not route:
        raise ValueError('没有找到本地会话图片')
    return activity.tool_image(route,session_id,tool_id,index,maximum)


def tool_image_chunk(project, session_id, tool_id, index, offset=0, limit=65536, revision=None):
    route = sessions.resolve(project, session_id)
    if not route:
        raise ValueError('没有找到本地会话图片')
    return activity.tool_image_chunk(route,session_id,tool_id,index,offset,limit,revision)


def task_action(route, action, task_id=None, tool_id=None):
    w = wb()
    if action == 'stop':
        if not task_id:
            raise ValueError('缺少原生任务 ID')
        request = {'subtype': 'stop_task', 'task_id': task_id}
    elif action == 'background':
        request = {'subtype': 'background_tasks'}
        if tool_id:
            request['tool_use_id'] = tool_id
    else:
        raise ValueError('未知的原生任务操作')
    result = w.rpc(route, 'control_roundtrip', request=request, session_id=w.state(route).get('session_id'))
    return {'result': result, 'message': '已将请求交给原生 CLI'}
