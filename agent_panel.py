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
        native_runtime.apply(route,settings)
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


def tool_summary(row):
    summary = {k:row.get(k) for k in ('id','name','status','duration','exit_code')}
    args = json.loads(row.get('hint_input') or '{}')
    if isinstance(args, dict):
        # Commands, edit contents and arbitrary MCP arguments are detail only.
        if row['name'] in ('Bash','PowerShell','Agent','Task'):
            hint = args.get('description')
        elif row['name'] in ('Read','Edit','Write','MultiEdit','Glob','Grep','LS','NotebookEdit'):
            hint = args.get('file_path') or args.get('path') or args.get('notebook_path')
            if isinstance(hint,str):
                hint = hint.replace('\\','/').rstrip('/').rsplit('/',1)[-1]
        else:
            hint = None
        if isinstance(hint,str) and hint.strip():
            summary['detail'] = ' '.join(hint.split())[:120]
    return summary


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
        # A forward read stops after 80 blocks, including invisible tool calls.
        # Drain the next page even if the worker has already gone idle.
        tail['more'] = not page.get('reset') and len(page['messages']) >= 80
        tail['messages'] = [{'role':m['kind'],'text':'[图片]' if m.get('native_images') else m.get('text',''),
                             **({'input_id':m['native_uuid']} if m['kind']=='user' and m.get('native_uuid') else {})}
                            for m in page['messages'] if m['kind'] in ('assistant','user')]
    native = state.get('native') or {}
    ids = state.get('turn_tool_ids', [])
    if not ids and state.get('phase') == 'idle':
        ids = state.get('completed_tool_ids', [])
    info = activity.snapshot(route,sid,turn_start=ids[0] if ids else '')
    context = info.get('context') or {}
    pending, omitted, budget = [], 0, 256 * 1024
    for item in native.get('requests') or []:
        request = item.get('request') or {}
        if request.get('subtype') != 'can_use_tool':
            continue
        body = json.dumps(request.get('input',{}),ensure_ascii=False,separators=(',',':'))
        limit = 48 * 1024 if request.get('tool_name') == 'AskUserQuestion' else 8192
        details = body[:limit] if len(body) <= limit else body[:8192]
        size = len(details.encode('utf-8'))
        if len(pending) >= 32 or size > budget:
            omitted += 1
            continue
        budget -= size
        pending.append({'id':item['id'],'name':request.get('tool_name'),'details':details,
                        'truncated':len(body)>limit})
    queued = [path.stem for path in (wb.folder(route)/'outbox').glob('*.json')]
    suggest = (state.get('phase') == 'idle' and state.get('cli_alive') and not queued
               and not native.get('requests') and not state.get('failed_input'))
    return {'session_id':state.get('session_id'),'phase':state.get('phase'),'revision':stamp,'tail':tail,
            'partial':(state.get('partial_text') or '')[-24000:],
            'suggestion':native.get('suggestion') if suggest else None,
            'pending':pending, 'pending_more':omitted, 'generation':native.get('generation'), 'queued':len(queued), 'queued_ids':queued[:80],
            'delivered_id':state.get('last_delivered_message_id'),
            'failed_input':state.get('failed_input'),
            'error':state.get('error') if state.get('phase') == 'error' else None,
            # Previously saved turns with 30 IDs may already have lost the start.
            'tool_count':None if len(ids)>=30 else (info['tools'][0]['turn_count'] if info['tools'] else 0),
            'tools':[tool_summary(row) for row in info['tools']],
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
            'output':row.get('output',''), 'truncated':not row.get('eof',True)}
