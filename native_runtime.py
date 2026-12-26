"""Native runtime settings and extension controls. No model messages are generated."""
import time
import threading
from functools import lru_cache
from itertools import islice

import activity
from native_features import failed_workbench


def wb():
    import workbench
    return workbench


def control(route, request):
    w = wb()
    state=w.state(route)
    return w.rpc(route,'control_roundtrip',session_id=state.get('session_id'),
                 expected_generation=state.get('native',{}).get('generation'),request=request)


def clean_servers(servers):
    # MCP config may contain Authorization headers. The UI needs status/tools only.
    fields = ('name', 'status', 'serverInfo', 'error', 'scope', 'source', 'tools', 'transport')
    return [{key: row[key] for key in fields if key in row} for row in servers]


def identity(route):
    state = wb().state(route)
    return state.get('session_id'), state.get('native', {}).get('generation')


def require_identity(route, expected):
    if identity(route) != expected:
        raise ValueError('CLI 会话或进程已变化，请重新读取当前设置')


def save(route, *, expected=None, **values):
    w = wb()
    with w.LOCK:
        current = identity(route)
        if expected is not None:require_identity(route, expected)
        old = w.read(w.folder(route) / 'runtime.json', {})
        if (old.get('session_id'),old.get('generation')) != current:
            old = {}
        value = {**old, **values, 'session_id':current[0], 'generation':current[1], 'at':w.now()}
        w.bridge.save(w.folder(route) / 'runtime.json', value)
        w.live.notify(route)
        return value


def settings(route, value=None, expected=None):
    expected = expected or identity(route)
    if value is None:value = control(route, {'subtype':'get_settings'})
    applied = {k:v for k,v in value.get('applied', {}).items() if k in ('model','effort')}
    with wb().LOCK:
        result = save(route, expected=expected, applied=applied, settings_read_error=None, settings_at=wb().now())
        wb().update_state(route, **applied)
    return result


def settings_request(values):
    if not isinstance(values, dict) or not values or set(values) - {'model', 'effort'}:
        raise ValueError('请选择当前会话的模型或思考强度')
    request = {}
    if 'model' in values:
        if values['model'] is not None and (not isinstance(values['model'], str) or not values['model'].strip()):
            raise ValueError('模型 ID 无效')
        request['model'] = values['model']
    if 'effort' in values:
        if values['effort'] not in (None, 'low', 'medium', 'high', 'xhigh', 'max'):
            raise ValueError('思考强度无效')
        request['effortLevel'] = values['effort']
    return request


def launch_selection(config, state):
    # Native resume restores the session. Only a fresh session's defaults or a
    # choice explicitly made while stopped should override it at launch.
    selection = {key:config[key] for key in ('model','effort') if config[key]} if state.get('fresh_session') or not state.get('session_id') else {}
    if state.get('launch_pending'):
        selection.update(state.get('launch_settings') or {})
    return selection


def apply(route, values):
    settings_request(values)
    w = wb()
    with w.session_start_lock(route):
        state = w.state(route)
        if not state.get('cli_alive'):
            if state.get('phase') in ('starting','stopping'):
                raise ValueError('会话正在启动或停止，请稍候再调整模型')
            config = w.config(route)
            selection = launch_selection(config, state)
            selection.update(values)
            w.update_state(route, launch_settings=selection, launch_pending=True, **selection)
            result = save(route, planned=selection, applied=None, settings_read_error=None)
            return {'runtime':result, 'message':'已保存此会话的启动设置，发送首条消息或继续会话时生效'}
        return apply_running(route, values)


def apply_running(route, values):
    expected = identity(route)
    try:
        result=wb().rpc(route,'runtime_settings',session_id=expected[0],expected_generation=expected[1],settings=settings_request(values))
        value = settings(route,result['settings'],expected)
    except Exception as error:
        save(route, expected=expected, applied=None, settings_read_error=str(error), requested=values)
        raise ValueError('切换未确认；请刷新当前设置：' + str(error)) from error
    error = (result.get('application') or {}).get('error')
    model = values.get('model')
    actual_model = value['applied'].get('model')
    if not error and model and model != actual_model:
        import model_catalog, sessions
        aliases = model_catalog.status(sessions.project_id(route)).get('models', [])
        if not actual_model or not any(row.get('value') == model and row.get('resolvedModel') == actual_model
                                       for row in aliases):
            error = f'执行端未确认所选模型 {model}，当前为 {actual_model or "未知"}，请刷新后核对'
    if error:
        save(route, expected=expected, settings_read_error=str(error), requested=values)
        raise ValueError(str(error))
    actual=value['applied'].get('effort')
    if values.get('effort') is not None and actual!=values['effort']:
        message='思考强度未生效：请求 '+values['effort']+'，CLI 实际仍为 '+str(actual)+'。'
        application=result.get('application') or {}
        message+=' '+str(application.get('error') or '可能被启动环境变量或原生上限覆盖；旧版协作台启动的进程需要在空闲时停止后继续原会话。')
        save(route,expected=expected,settings_read_error=message,requested=values)
        raise ValueError(message)
    with wb().LOCK:
        require_identity(route, expected)
        selection = {**(wb().state(route).get('launch_settings') or {}), **values}
        wb().update_state(route, launch_settings=selection, launch_pending=False)
        value = save(route, planned=None, settings_read_error=None, requested=values)
    return {'runtime': value, 'message': 'CLI 已应用设置；正在生成的响应保持原模型，后续模型请求按原生规则使用新设置'}


def extensions(route):
    expected = identity(route)
    servers = control(route, {'subtype': 'mcp_status'})
    skills = control(route, {'subtype': 'get_skills_dialog'})
    return save(route, expected=expected, mcp_servers=clean_servers(servers.get('mcpServers', [])),
                skills=skills.get('skills', []), extensions_at=wb().now())


def recover_workbench_mcp(route):
    w = wb()
    current = w.state(route)
    session, generation = current.get('session_id'), current.get('native', {}).get('generation')
    if not session or not generation or not current.get('cli_alive') or current.get('phase') != 'idle':
        return
    identity_args = {'session_id': session, 'expected_generation': generation}
    if w.NODE_STATE:
        previous = w.read(w.folder(route)/'runtime.json',{})
        if (previous.get('session_id'),previous.get('generation')) != (session,generation):
            previous = {}
        result = w.rpc(route,'recover_workbench_mcp',known_revision=previous.get('wevia_toolset_revision'),**identity_args)
        if 'mcpServers' in result:
            servers = clean_servers(result['mcpServers'])
            revision = result.get('wevia_toolset_revision')
            if previous.get('mcp_servers') != servers or previous.get('wevia_toolset_revision') != revision or result.get('wevia_reconnected'):
                save(route,expected=(session,generation),mcp_servers=servers,
                     wevia_toolset_revision=revision,extensions_at=w.now())
            if result.get('wevia_reconnected'):
                print(f'Wevia MCP 已恢复或刷新工具（{route}）',flush=True)
        return
    status = w.rpc(route, 'control_roundtrip', request={'subtype': 'mcp_status'}, **identity_args)
    if failed_workbench(status.get('mcpServers', [])):
        result = w.rpc(route, 'recover_workbench_mcp', **identity_args)
        if 'mcpServers' in result:
            save(route, expected=(session, generation), mcp_servers=clean_servers(result['mcpServers']),
                 extensions_at=w.now())
            if any(server.get('name') == 'workbench' and server.get('status') == 'connected'
                   for server in result['mcpServers']):
                print(f'Workbench MCP 已重新连接（{route}）', flush=True)


def extension_action(route, action, server=None):
    if action == 'reconnect':
        if not isinstance(server, str) or not server:
            raise ValueError('缺少 MCP 服务名称')
        control(route, {'subtype': 'mcp_reconnect', 'serverName': server})
    elif action == 'reload-skills':
        control(route, {'subtype': 'reload_skills'})
    elif action == 'reload-plugins':
        result = control(route, {'subtype': 'reload_plugins'})
        save(route, plugins=result.get('plugins', []), plugin_errors=result.get('error_count', 0),
             plugin_checked_at=wb().now())
        catalog = activity.native(route)
        activity.save_native(route, {**catalog, **{k: result[k] for k in ('commands', 'agents', 'plugins') if k in result}})
    else:
        raise ValueError('未知的扩展操作')
    return {'runtime': extensions(route), 'message': '原生操作已完成'}


_index_locks = [threading.Lock() for _ in range(16)]


@lru_cache(maxsize=3)
def _file_index(path, version):
    data = wb().read(path, {})
    files = [(name.casefold(), name) for name in data.get('files', ())]
    files.sort(key=lambda item: (len(item[1]), item[0]))
    return data.get('checked_at', 0), data.get('cwd'), tuple(files)


def file_suggestions(route, query):
    w = wb()
    import sessions
    project = sessions.project_id(route)
    options = {}
    path = w.folder(project) / 'file-suggestions.json'
    if w.NODE_STATE:
        import cc_terminal, native_features
        info = w.read(cc_terminal.record(route),{})
        if info.get('terminal'):
            marker=cc_terminal.foreground(info.get('pid'))
            if (info.get('route')!=route or info.get('session')!=w.state(route).get('session_id')
                    or marker and marker.get('sessionId')!=info['session']):
                raise ValueError('会话已切换，请重新接回后选择文件')
            root = w.config(project)['workspace']
            cwd = native_features.validated_workspace(root,marker.get('cwd') or info.get('cwd') or root)
            options['cwd']=str(cwd)
            path=w.folder(route)/'file-suggestions.json'
        elif cwd := sessions.native_workspace(route):
            options['cwd'] = str(cwd)
            path = w.folder(route) / 'file-suggestions.json'
    with _index_locks[hash(path) % len(_index_locks)]:
        try:
            checked, cwd, files = _file_index(path, w.file_version(path))
        except FileNotFoundError:
            checked, cwd = 0, None
        if time.time() - checked > 30 or cwd != options.get('cwd'):
            value = w.rpc(project, 'project_files', **options)
            w.bridge.save(path, {'checked_at': time.time(), 'files': value['files'], **options})
            checked, cwd, files = _file_index(path, w.file_version(path))
    needle = query.casefold()
    found = list(islice((name for key, name in files if key.startswith(needle)), 41))
    if needle and len(found) < 41:
        found.extend(islice((name for key, name in files if needle in key and not key.startswith(needle)),
                            41 - len(found)))
    return {'files': found[:40], 'more': len(found) > 40, 'checked_at': checked}
