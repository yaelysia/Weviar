"""Bounded read models for the node panel. CLI, catalog and sessions own the data."""
import json
import activity
import model_catalog
import native_runtime
import sessions
import workbench as wb


def options(value):
    project = value.get('id')
    sid = value.get('session')
    if project:
        wb.folder(project)
    route = sessions.runtime(project, sid) if project and sid else None
    state = wb.state(route) if route else {}
    config = wb.config(project) if project else {}
    native = activity.snapshot(route)['native'] if route else {}
    catalog = model_catalog.refresh(project, force=value.get('refresh') is True)
    models = (native.get('models') if state.get('cli_alive') else None) or catalog.get('models') or native.get('models') or []
    selection = native_runtime.launch_selection(config, state) if project and not state.get('cli_alive') else {}
    defaults, recorded = catalog.get('defaults') or {}, {}
    if project and sid and not state.get('model'):
        import cc_terminal
        try:
            recorded = cc_terminal.last_settings(project, sid)
        except (OSError, ValueError):
            pass
    known = {} if state.get('model') else {**defaults, **recorded}
    if defaults.get('effort_fixed'):
        known['effort'] = defaults.get('effort')
    # The next message starts the CLI again. Resuming restores the model but not
    # the effort or permission mode, so the panel sends the ones it shows.
    resuming = bool(sid) and not any(state.get(key) for key in ('cli_alive','fresh_session','launch_pending','launch_permission')) \
        and state.get('phase') not in ('starting','working','stopping')
    return {'models':[{k:m[k] for k in ('value','displayName','supportsEffort','supportedEffortLevels','resolvedModel') if k in m}
                      for m in models if isinstance(m,dict) and m.get('value')][:100],
            'refreshing':bool(catalog.get('refreshing')),
            'warning':'原生模型目录读取失败，可刷新重试' if not models and catalog.get('error') else None,
            'model':selection.get('model',state.get('model')) or known.get('model'),
            'effort':(None if defaults.get('effort_fixed') else selection.get('effort',state.get('effort'))) or known.get('effort'),
            'mode':state.get('launch_permission') or (state.get('native') or {}).get('permission_mode') or known.get('mode'),
            'effort_fixed':defaults.get('effort_fixed') is True, 'resuming':resuming,
            'commands':[c for c in native.get('commands') or [] if isinstance(c,str)][:100]}


def attach(route, value):
    import attachments
    files = value['files']
    if not isinstance(files,list) or not 1 <= len(files) <= 8 or sum(len(f['data']) for f in files)>3000000:
        raise ValueError('附件数量或体积超过上限')
    uploaded=[]
    try:
        for item in files:
            uploaded.append(attachments.upload(route,item['name'],item['data'])['id'])
        return wb.send(route,value['text'],value.get('message_mode'),uploaded)
    except Exception:
        for key in uploaded:
            try:attachments.discard(route,key)
            except (OSError, ValueError):pass
        raise


def configure(route, values):
    import cc_terminal
    cc_terminal.check_managed_writer(wb.state(route))
    mode = values.get('mode')
    if mode is not None and mode not in ('default','auto','acceptEdits','plan'):
        raise ValueError('无效的 Claude 权限模式')
    settings = {k:values[k] for k in ('model','effort') if k in values}
    if settings:
        result = native_runtime.apply(route,settings)['runtime']
        applied = result.get('applied')
        if applied is not None and settings.get('model') and applied.get('model') != settings['model']:
            aliases = model_catalog.status(sessions.project_id(route)).get('models',[])
            if not any(row.get('value') == settings['model'] and row.get('resolvedModel') == applied.get('model')
                       and applied.get('model') for row in aliases):
                raise ValueError('执行端未确认所选模型，请刷新后核对')
    if mode:
        with wb.session_start_lock(route):
            state = wb.state(route)
            if state.get('phase') in ('starting','stopping'):
                raise ValueError('会话切换中，请稍后调整权限')
            if state.get('cli_alive'):
                native_runtime.control(route,{'subtype':'set_permission_mode','mode':mode})
            else:
                wb.update_state(route, launch_permission=mode)
    return {'ok':True}


def live(project,sid,*,after=None,source=None,revision=None):
    import live_updates
    import cc_terminal
    route = sessions.resolve(project,sid,require=True)
    if revision is not None:
        # Wake on the same notification as the console. External CLI writes
        # need a bounded timeout because they can bypass the state journal.
        live_updates.wait(route,revision,timeout=.5)
    stamp = live_updates.revision(route)
    state = wb.state(route)
    tail = None
    if after is not None:
        page = cc_terminal.chat_page(project,sid,after=after,source=source)
        tail = {key:page.get(key) for key in ('source','after','before','reset')}
        tail['messages'] = [{'role':m['kind'],'text':'[图片]' if m.get('native_images') else m.get('text','')}
                            for m in page['messages'] if m['kind'] in ('assistant','user')]
    native = state.get('native') or {}
    ids = state.get('turn_tool_ids', [])
    if not ids and state.get('phase') == 'idle':
        ids = state.get('completed_tool_ids', [])
    info = activity.snapshot(route,sid,turn_start=ids[0] if ids else '')
    context = info.get('context') or {}
    pending = []
    for item in native.get('requests') or []:
        request = item.get('request') or {}
        if request.get('subtype') != 'can_use_tool':
            continue
        body=json.dumps(request.get('input',{}),ensure_ascii=False)
        pending.append({'id':item['id'],'name':request.get('tool_name'),'details':body[:8192],
                        'truncated':len(body)>8192})
    return {'session_id':state.get('session_id'),'phase':state.get('phase'),'revision':stamp,'tail':tail,
            'partial':(state.get('partial_text') or '')[-24000:],
            'pending':pending[:8], 'queued':sum(1 for _ in (wb.folder(route)/'outbox').glob('*.json')),
            # Previously saved turns with 30 IDs may already have lost the start.
            'tool_count':None if len(ids)>=30 else (info['tools'][0]['turn_count'] if info['tools'] else 0),
            'tools':[{k:row.get(k) for k in ('id','name','status','duration','exit_code')}
                     for row in info['tools']],
            'tasks':[{k:row.get(k) for k in ('id','status','description')} for row in info['tasks'][:20]],
            'context':{k:context.get(k) for k in ('totalTokens','maxTokens','model')},
            'model':state.get('model'),'effort':state.get('effort'),'mode':native.get('permission_mode')}


def tool(project,sid,identifier):
    route = sessions.resolve(project,sid,require=True)
    row = activity.tool(route,identifier,sid)
    args = row.get('input') or {}
    if not isinstance(args,dict):args={}
    return {'name':row['name'],'path':args.get('file_path'),'command':str(args.get('command') or '')[:4096],
            'before':str(args.get('old_string') or '')[:16000],'after':str(args.get('new_string') or args.get('content') or '')[:16000],
            'output':row.get('output','')}
