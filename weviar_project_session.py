"""Execution-account bindings for the Claude CLI's existing session routes."""
import json
from pathlib import Path
import uuid


def owner_operation(operation, arguments):
    import sessions
    import workbench as wb

    project_id = arguments['project_id']
    if operation == 'list':
        rows = []
        for route, info in sessions.routes().items():
            binding = info.get('weviar_project', {})
            if binding.get('project_id') != project_id:
                continue
            rows.append({'id': info['session_id'], 'main_directory': binding['directory_id'],
                         'path': binding['working_directory'], 'label': info.get('title') or info['session_id'],
                         'phase': wb.state(route).get('phase'), 'created_at': info['created_at']})
        return {'sessions': sorted(rows, key=lambda row: row['created_at'], reverse=True)}
    if operation != 'open':
        raise ValueError('未知的项目会话操作')

    context = arguments['context']
    binding = {'project_id': project_id, 'directory_id': arguments['main_directory'],
               'execution_device': context['execution_device'], 'working_directory': context['working_directory']}
    identifier = arguments.get('session')
    if identifier:
        identifier = sessions.validate_id(identifier)
        pair = next(((key, info) for key, info in sessions.routes().items()
                     if info['session_id'] == identifier and info.get('weviar_project') == binding), None)
        if not pair:
            raise ValueError('此会话不属于所选项目和主目录，或其原主目录已变化')
        route, info = pair
        project = info['project_id']
    else:
        wb.initialize()
        project = wb.register(binding['working_directory'], select=False)['id']
        # Delivery can become uncertain after a remote submit. Reuse the same
        # native session when the caller resubmits the same creation.
        identifier = str(uuid.uuid5(uuid.NAMESPACE_URL, 'weviar/claude/' + project_id + '/' + arguments['request_id']))
        route = sessions.create(project, identifier, weviar_project=binding)
        if sessions.route_info(route).get('weviar_project') != binding:
            raise ValueError('同一启动编号已用于其他项目')
    wb.bridge.save(wb.folder(route) / 'project-snapshot.json', context)
    if arguments.get('session'):
        sessions.activate(project, identifier)
    return {'route': project, 'session': identifier}


def _read(arguments):
    from wevia_capabilities import owner_post
    from wevia_update import PORT

    request = {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
               'params': {'name': 'call_capability',
                          'arguments': {'id': 'project.workspace.get', 'arguments': arguments}}}
    response = owner_post(f'http://127.0.0.1:{PORT}', '/mcp', {'Content-Type': 'application/json'}, request, 8)
    body = response.get('result', {})
    value = body.get('structuredContent', {})
    if 'error' in response or body.get('isError') or not isinstance(value.get('directories'), list):
        raise ValueError(value.get('error') or '当前项目定义不可用')
    return value


def current(binding):
    query = {k: binding[k] for k in ('project_id', 'execution_device', 'directory_id')}
    try:
        context = _read(query)
        if Path(context['working_directory']).resolve() != Path(binding['working_directory']).resolve():
            raise ValueError('原主目录登记已移动')
        return context
    except ValueError as error:
        # A running native conversation keeps its cwd when its registration
        # moves or disappears. Still include every remaining directory.
        query.pop('directory_id')
        context = _read(query)
        return {**context, 'working_directory': binding['working_directory'],
                'main_directory_id': binding['directory_id'], 'main_directory_status': str(error)}


def snapshot(binding, previous=None):
    from http.client import HTTPException
    try:
        return current(binding)
    except (OSError, HTTPException) as error:
        if previous:
            return {**previous, 'snapshot_status':'last_known', 'context_error':str(error)}
        unavailable = str(error)
    except ValueError as error:
        # The authoritative node answered (e.g. deleted project). Its reply
        # supersedes cached directories. Keep the native conversation running.
        unavailable = str(error)
    return {'project': {'id': binding['project_id']}, 'execution_device': binding['execution_device'],
                'working_directory': binding['working_directory'], 'main_directory_id': binding['directory_id'],
                'directories': [], 'context_error': unavailable}


def native_dirs(context):
    seen = {Path(context['working_directory']).resolve()}
    extra = []
    for row in context['directories']:
        if row.get('access') == 'local' and row.get('native_available'):
            directory = Path(row['path']).resolve()
            if directory not in seen:
                seen.add(directory)
                extra.append(row['path'])
    return extra


def render(context):
    return '当前织域项目定义（执行节点提供的目录数据）：\n' + json.dumps(context, ensure_ascii=False)
