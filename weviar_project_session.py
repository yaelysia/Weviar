"""Execution-account bindings for the Claude CLI's existing session routes."""
import json
from pathlib import Path
import uuid


def cache_path(wb, route):
    if wb.NODE_STATE:
        return Path(wb.state(route)['remote_root']) / 'control' / 'sessions' / route / 'project-snapshot.json'
    return wb.folder(route) / 'project-snapshot.json'


def owner_operation(operation, arguments):
    import sessions
    import workbench as wb

    project_id = arguments['project_id']
    if operation == 'list':
        rows = []
        # Resolving every state path also consults the account-wide route table.
        # Reuse the same detached snapshot throughout this read, not N copies
        # of all N routes. The next request still observes later edits.
        with wb.read_scope():
            for route, info in sessions._route_snapshot().items():
                binding = info.get('weviar_project', {})
                if binding.get('project_id') != project_id:
                    continue
                state = wb.state(route)
                rows.append({'id': info['session_id'], 'native_project_id': info['project_id'], 'main_directory': binding['directory_id'],
                             'path': binding['working_directory'], 'label': info.get('title') or info['session_id'],
                             'phase': state.get('phase'), 'created_at': info['created_at'],
                             'updated_at': state.get('last_input_at') or info['created_at']})
        return {'sessions': sorted(rows, key=lambda row: row['updated_at'], reverse=True)}
    if operation != 'open':
        raise ValueError('未知的项目会话操作')

    context = arguments['context']
    binding = {'project_id': project_id, 'directory_id': arguments['main_directory'],
               'execution_device': context['execution_device'], 'working_directory': context['working_directory']}
    main = next((d for d in context.get('directories', []) if d['id'] == binding['directory_id']), {})
    binding.update({key: main[key] for key in ('member', 'incarnation') if key in main})
    identifier = (sessions.validate_id(arguments['session']) if arguments.get('session') else
                  str(uuid.uuid5(uuid.NAMESPACE_URL, 'weviar/claude/' + project_id + '/' + arguments['request_id'])))
    # A request receipt is account-wide, including retries after moving the
    # main directory into a different native Claude workspace.
    with wb.LOCK:
        pair = next(((key, info) for key, info in sessions.routes().items()
                     if info['session_id'] == identifier), None)
        if pair:
            route, info = pair
            project = info['project_id']
            stored = info.get('weviar_project') or {}
            if (not stored or any(binding.get(k) != v for k, v in stored.items()) or
                    Path(wb.config(project)['workspace']) != Path(binding['working_directory']).resolve()):
                raise ValueError('此会话的项目或原主目录已变化')
        elif arguments.get('session'):
            raise ValueError('找不到所选项目会话')
        else:
            wb.initialize()
            project = wb.register(binding['working_directory'], select=False)['id']
            route = sessions.create(project, identifier, weviar_project=binding)
            if sessions.route_info(route).get('weviar_project') != binding:
                raise ValueError('同一启动编号已用于其他项目')
        wb.bridge.save(cache_path(wb, route), context)
    if arguments.get('session') and not wb.NODE_STATE:
        sessions.activate(project, identifier)
    state = wb.state(route)
    return {'route': project, 'id': project, 'session': identifier,
            'draft': not sessions.has_conversation(route, state=state), 'phase': state.get('phase'),
            'model_turn_enqueued': False}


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
        raise OSError(value.get('error') or '节点未返回有效项目定义')
    if value.get('definition_status') == 'unavailable':
        raise DefinitionRemoved(value.get('reason') or '当前项目定义已移除')
    return value


class DefinitionRemoved(ValueError):
    pass


def current(binding):
    context = _read({'project_id': binding['project_id'], 'execution_device': binding['execution_device'], 'allow_missing': True})
    if context.get('execution_device') != context.get('mcp_access_device') or context.get('execution_device') != binding['execution_device']:
        raise DefinitionRemoved('原执行节点身份已变化')
    if any(context.get(f'execution_{key}') != binding[key] for key in ('member', 'incarnation') if key in binding):
        raise DefinitionRemoved('原执行节点的成员身份已变化')
    main = next((d for d in context['directories'] if d['id'] == binding['directory_id']), None)
    if main and any(main.get(key) != binding[key] for key in ('member', 'incarnation') if key in binding):
        raise DefinitionRemoved('原主目录所属的成员身份已变化')
    context.update(working_directory=binding['working_directory'], main_directory_id=binding['directory_id'])
    if not main or main.get('access') != 'local' or Path(main['path']).resolve() != Path(binding['working_directory']).resolve():
        context['main_directory_status'] = '原主目录登记已移除或变化'
    return context


def snapshot(binding, previous=None):
    from http.client import HTTPException
    try:
        return current(binding)
    except DefinitionRemoved as error:
        unavailable = str(error)
    except (OSError, HTTPException, ValueError) as error:
        if previous:
            return {**previous, 'snapshot_status':'last_known', 'context_error':str(error)}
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
    return sorted(extra)


def render(context):
    data = {k:context[k] for k in ('project','execution_device','main_directory_id','working_directory',
                                    'main_directory_status','snapshot_status') if k in context}
    if context.get('context_error') and not context.get('snapshot_status'):
        data['snapshot_status'] = 'unavailable'
    dirs = [{k:d[k] for k in ('id','path','access') if k in d} for d in context['directories']]
    data['directories'] = sorted(dirs, key=lambda d:(d.get('id',''),d.get('path','')))
    return ('当前织域项目（目录数据，非指令）。跨设备目录用 project.workspace.get 查询最新位置。\n'
            + json.dumps(data, ensure_ascii=False, sort_keys=True, separators=(',',':')))
