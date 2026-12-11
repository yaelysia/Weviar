"""Web views/actions for native sessions; browsing never starts an agent."""
import json
import time
from pathlib import Path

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
        value.update(id=project,route_id=route,historical=False,session_title=sessions.title(route),
                     draft=not sessions.has_conversation(route),codex_questions=__import__('codex_tasks').questions_for(route))
        if current_id:
            value['messages'] = [r for r in value['messages'] if (r.get('session_id') or original) == current_id]
            value['jobs'] = [r for r in value['jobs'] if (r.get('session_id') or original) == current_id]
            if value['state'].get('inherited_history') == current_id:
                history = initial_history(project, current_id)
                value['messages'] = history['messages'] + value['messages']
                value['history_page'] = {k:v for k,v in history.items() if k!='messages'}
        return value
    identifier = sessions.validate_id(identifier)
    history = initial_history(project, identifier)
    jobs = []
    for route in ([] if w.NODE_STATE else sessions.runtimes(project)):
        jobs.extend({k:v for k,v in row.items() if k!='result'} for row in w.jobs(route)
                    if (row.get('session_id') or original) == identifier)
    return {'id': project, 'route_id': None, 'historical': True, 'config': w.config(project),
            'state': {'phase': 'history', 'session_id': identifier, 'cli_alive': False, 'connected': True},
            'messages': history['messages'], 'jobs': jobs, 'activity': {'tools': [], 'tasks': [], 'context': None},
            'context': None, 'history_page': {k:v for k,v in history.items() if k!='messages'},
            'pending_message_ids': [], **({} if w.NODE_STATE else {'changes': w.read(w.folder(project)/'changes.json', []),
            'local_changes': w.local_changes.for_view(project),
            'project_sync':__import__('project_sync').status(project),
            'sync': w.sync_merge.current(project)}), 'updates': __import__('updater').status(project),
            'model_catalog':__import__('model_catalog').status(project), 'now': w.now()}


def live_messages(route):
    w = wb()
    original = legacy_id(sessions.project_id(route))
    current_id = w.state(route).get('session_id')
    return activity.with_input_receipts(route,[row for row in w.messages(route) if not current_id or (row.get('session_id') or original)==current_id])


def live_jobs(route):
    w = wb()
    original = legacy_id(sessions.project_id(route))
    current_id = w.state(route).get('session_id')
    return [{k:v for k,v in row.items() if k!='result'} for row in w.jobs(route)
            if not current_id or (row.get('session_id') or original)==current_id]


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
