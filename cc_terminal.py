"""Interactive Claude Code terminals on the execution account."""
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import sys
import threading
import time
import uuid

import bridge
import sessions
import wevia_process
import workbench as wb


def environment():
    return {**os.environ, 'WORKBENCH_TERMINAL_HOME': str(wb.STATE / 'interactive-terminals')}


def rpc(action, key, data=None):
    if action == 'cc-screen' and data is None:
        data = {}
    body = json.dumps(data).encode() if isinstance(data, dict) else data
    return wevia_process.keyed_call(environment(), action, key, body)


def record(route):
    return wb.folder(route) / 'interactive-terminal.json'


def catalog(project):
    page = sessions.catalog(project, refresh=True)
    rows = {row['session_id']:row for row in page['sessions']}
    for route in sessions.runtimes(project):
        state = wb.state(route)
        sid = state.get('session_id')
        if sid and sid not in rows:
            rows[sid] = {'session_id':sid,'title':sessions.title(route),'draft':bool(state.get('fresh_session')),
                         'route_id':route}
    return {**page,'sessions':list(rows.values())}


def session_files(project, sid):
    route = sessions.resolve(project, sid)
    if not route:
        return []
    result = []
    for path in (wb.folder(route)/'attachments').glob('*/metadata.json'):
        item = wb.read(path, {})
        if item and item.get('session_id') in (sid,None) and (path.parent/'data').is_file():
            result.append({k:item.get(k) for k in ('id','name','size')})
    return result


def hook_settings(run):
    args = [sys.executable, '-B', str(Path(__file__).resolve()), 'hook', str(run)]
    spec = {'type': 'command', 'command': shlex.join(args)}
    if os.name == 'nt':
        spec.update(shell='powershell', command='& ' + ' '.join("'" + arg.replace("'", "''") + "'" for arg in args))
    return {'hooks': {event: [{'hooks': [spec], **({'matcher':'rate_limit'} if event == 'StopFailure' else {})}]
                      for event in ('SessionStart', 'UserPromptSubmit', 'StopFailure', 'SessionEnd')}}


def hook(run, event):
    sid = sessions.validate_id(event['session_id'])
    kind = event.get('hook_event_name')
    stamp = time.time()
    if kind in ('SessionStart','UserPromptSubmit','SessionEnd'):
        bridge.save(run/'activity.json', {'session':sid,'event':kind,'at':stamp,'cwd':event.get('cwd')})
    elif kind == 'StopFailure' and event.get('error') == 'rate_limit':
        bridge.save(run/'limit.json', {'session':sid,'at':stamp,'id':uuid.uuid4().hex})


def current_binding(info):
    event = wb.read(Path(info['run'])/'activity.json', {})
    sid = event.get('session')
    if not sid or sid == info['session'] or event.get('event') == 'SessionEnd':
        return info
    cwd = Path(event.get('cwd') or wb.config(info['route'])['workspace'])
    project = wb.register(str(cwd),select=False)['id']
    with wb.LOCK:
        target = sessions.runtime(project,sid) or sessions.create(project,sid,fresh=False)
        binding = {**info,'session':sid,'route':target}
        bridge.save(record(target),binding)
        if target != info['route'] and wb.read(record(info['route'])) == info:
            record(info['route']).unlink(missing_ok=True)
        return binding


def cli_command():
    from wevia_claude import cli_path
    cli = cli_path()
    if not cli:
        raise ValueError('执行账户未找到 Claude Code CLI')
    path = Path(cli).resolve()
    if os.name != 'nt' or path.suffix.lower() not in ('.cmd','.bat'):
        return path, []
    package = path.parent/'node_modules/@anthropic-ai/claude-code'
    manifest = wb.read(package/'package.json', {})
    entry = manifest.get('bin', {})
    target = (package/(entry.get('claude','') if isinstance(entry,dict) else entry)).resolve()
    if target.is_file() and target.is_relative_to(package.resolve()):
        if target.suffix.lower() == '.exe':
            return target, []
        node = shutil.which('node.exe')
        if node and target.suffix.lower() in ('.js','.cjs','.mjs'):
            return Path(node).resolve(), [str(target)]
    raise ValueError('无法解析此 Windows 启动脚本。请将 WEVIA_CLAUDE_CLI 指向 Claude 原生程序。')


def active_cli(identifier):
    from cli_updates import process_stamp
    directory = Path(os.environ.get('CLAUDE_CONFIG_DIR') or Path.home()/'.claude')/'sessions'
    for path in directory.glob('*.json'):
        marker = wb.read(path,{})
        if isinstance(marker,dict) and marker.get('sessionId') == identifier and process_stamp(marker.get('pid')):
            return True
    return False


def check_managed_writer(state):
    sid = state.get('session_id')
    if sid and active_cli(sid):
        import remote_session
        control = remote_session.session_paths({'root':state['remote_root'],'control_id':state.get('control_id')})[2]
        if not remote_session.alive(control):
            raise ValueError('该会话正在交互终端中使用，请先退出当前终端再交给受管会话')


def open_session(project, identifier, fresh, rows, cols, *, continuation=None):
    import remote_session
    identifier = sessions.validate_id(identifier)
    with wb.session_start_lock('interactive:' + identifier):
        wevia_process.ensure(environment())
        route = sessions.runtime(project, identifier)
        cwd = Path(wb.config(project)['workspace'])
        if route:
            previous = wb.read(record(route), {})
            if previous.get('terminal') and not rpc('cc-screen', previous['terminal']).get('ended'):
                actual = current_binding(previous)
                if actual['session'] == identifier:
                    return actual
        if active_cli(identifier):
            raise ValueError('这条会话已在另一个 Claude 终端运行。请先退出那个终端，再从这里继续。')
        row = None
        if not fresh:
            listing = sessions.catalog(project, refresh=True)
            row = next((r for r in listing['sessions'] if r['session_id'] == identifier), None)
            if not route and not row:
                raise ValueError('当前项目找不到所选会话，请刷新历史')
            if row and row.get('cwd') and Path(row['cwd']).is_dir():
                cwd = Path(row['cwd'])
        if route:
            state = wb.state(route)
            control = remote_session.session_paths({'root':state['remote_root'], 'control_id':state.get('control_id')})[2]
            if ((control/'session.json').exists() and remote_session.alive(control)
                    or remote_session.legacy_session_running(cwd, identifier)):
                raise ValueError('该会话仍在原进程中运行，退出后可从这里接续')
            if any(any((wb.folder(route)/d).glob('*.json')) for d in ('outbox','awaiting-cli')):
                raise ValueError('原会话仍有待交付的消息，请先核对交付状态')
            fresh = bool(state.get('fresh_session') and not sessions.has_conversation(route) and not row)
        cli, prefix = cli_command()
        if not route:
            route = sessions.create(project, identifier, fresh=fresh)
        intent = wb.read(record(route), {})
        run = Path(intent['run']) if intent.get('run') and not intent.get('terminal') else wb.folder(route) / 'terminal-runs' / uuid.uuid4().hex
        run.mkdir(parents=True, exist_ok=True, mode=0o700)
        bridge.save(run/'settings.json', hook_settings(run))
        args = ['--session-id' if fresh else '--resume', identifier, '--settings', str(run/'settings.json')]
        if continuation is not None:
            args.extend(['--',continuation])
        bridge.save(record(route), {'route':route,'session':identifier,'run':str(run)})
        key = hashlib.sha256(os.fsencode(run)).hexdigest()[:16]
        value = rpc('cc-open', key, {'program':str(cli),'cwd':str(cwd),'argv':prefix+args,'rows':rows,'cols':cols})
        info = {'terminal':value['id'],'session':identifier,'route':route,'run':str(run)}
        bridge.save(record(route), info)
        return info


def operate(project, value):
    route = sessions.resolve(project, value.get('session'), require=True)
    with wb.session_start_lock('interactive:' + wb.state(route)['session_id']):
        info = wb.read(record(route), {})
        key = value.get('terminal')
        if not key or key != info.get('terminal'):
            raise ValueError('终端已更换，请重新打开这条会话')
        action = value.get('action')
        actual = current_binding(info)
        if action == 'screen':
            run = Path(info['run'])
            waiting = wb.read(run/'waiting.json', {})
            if waiting.get('id') == wb.read(run/'handled.json',{}).get('id'):
                waiting = {}
            return {**rpc('cc-screen', key, {'revision':value.get('revision')}),'session':actual['session'],
                    'project':sessions.project_id(actual['route']),'quota_wait':waiting.get('after')}
        if actual != info:
            raise ValueError('Claude 已切换会话，请在当前终端中继续')
        if action == 'resize':
            return rpc('cc-size', key, {'rows':value.get('rows'),'cols':value.get('cols')})
        if action == 'attachment':
            import attachments
            name = value.get('name')
            if (not isinstance(name,str) or not name or Path(name).name != name or
                    os.name == 'nt' and (':' in name or Path(name).is_reserved() or name.endswith((' ','.')))):
                raise ValueError('执行设备不支持此附件名')
            item = attachments.upload(route,name,value.get('data'))
            meta, source = attachments.get(route,item['id'])
            target = source.parent/'upload'/meta['name']
            target.parent.mkdir()
            shutil.copyfile(source,target)
            return {'path':str(target),'name':meta['name']}
        if action == 'cancel-wait':
            run = Path(info['run'])
            failure = wb.read(run/'limit.json', {})
            if failure:
                bridge.save(run/'handled.json', {'id':failure['id']})
            return {'cancelled':True}
        if action in ('write','stop'):
            bridge.save(Path(info['run'])/'input.json', {'at':time.time()})
            if action == 'stop':
                return rpc('cc-stop', key)
            data = value.get('data')
            if not isinstance(data, str) or not 0 < len(data.encode()) <= 8192:
                raise ValueError('终端输入长度无效')
            return rpc('cc-write', key, data.encode())
        raise ValueError('未知终端操作')


def resume_limit(route, info):
    """Only deliver to the unchanged live terminal after a native rate-limit failure."""
    import subscription
    run = Path(info['run'])
    failure = wb.read(run/'limit.json', {})
    if not failure or wb.read(run/'handled.json', {}).get('id') == failure['id']:
        return
    def still_waiting():
        activity = wb.read(run/'activity.json', {})
        return (activity.get('session') == failure['session'] == info['session'] and activity['at'] <= failure['at']
                and wb.read(run/'input.json', {}).get('at', 0) <= failure['at']
                and wb.read(record(route), {}) == info and wb.config(route)['auto_resume_on_limit'])
    def finish():
        bridge.save(run/'handled.json', {'id':failure['id']})
    if not still_waiting():
        finish()
        return
    waiting = wb.read(run/'waiting.json', {})
    if waiting.get('id') == failure['id'] and time.time() < waiting['after']:
        return
    usage = subscription.query(wb.STATE, fresh_after=max(failure['at'],waiting.get('after',0))).get('usage', {})
    five = usage.get('five_hour', {})
    if not isinstance(five.get('utilization'), (float, int)):
        return
    if waiting.get('id') != failure['id']:
        if five['utilization'] < 100:
            finish()
            return
        waiting = {'id':failure['id'], 'after':max(time.time()+30, (wb.reset_seconds(five.get('resets_at')) or 0)+15)}
        bridge.save(run/'waiting.json', waiting)
        return
    if any(isinstance(v,dict) and isinstance(v.get('utilization'),(int,float)) and v['utilization'] >= 100
           for k,v in usage.items() if k == 'five_hour' or k.startswith('seven_day')):
        bridge.save(run/'waiting.json', {**waiting, 'after':time.time()+60})
        return
    with wb.session_start_lock('interactive:' + info['session']):
        if not still_waiting():
            finish()
            return
        prompt = wb.config(route)['quota_resume_prompt']
        if not prompt.strip() or re.search(r'[\x00-\x08\x0b-\x1f\x7f]',prompt):
            raise ValueError('自动续接提示词含终端控制字符')
        # Record before delivery so a timeout or service restart cannot replay a prompt.
        ended = rpc('cc-screen',info['terminal']).get('ended')
        if ended and active_cli(failure['session']):
            finish()
            return
        finish()
        if ended:
            open_session(sessions.project_id(route),failure['session'],False,32,100,continuation=prompt)
        else:
            rpc('cc-write', info['terminal'], ('\x1b[200~'+prompt+'\x1b[201~\r').encode())


def monitor():
    def poll():
        while True:
            for path in (*wb.STATE.glob('projects/*/interactive-terminal.json'),
                         *wb.STATE.glob('projects/*/sessions/*/interactive-terminal.json')):
                try:
                    info = wb.read(path,{})
                    if info.get('terminal'):
                        resume_limit(info['route'], info)
                except (ValueError, KeyError, OSError, RuntimeError) as exc:
                    print('额度续接：'+str(exc),file=sys.stderr,flush=True)
            time.sleep(15)
    threading.Thread(target=poll, name='claude-terminal-quota', daemon=True).start()


if __name__ == '__main__' and len(sys.argv) == 3 and sys.argv[1] == 'hook':
    hook(Path(sys.argv[2]), json.load(sys.stdin))
