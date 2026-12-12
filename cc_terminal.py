"""Interactive Claude Code terminals on the execution account."""
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import sqlite3
import subprocess
import sys
import threading
import time
import uuid

import bridge
from cc_hook import atomic_write, hook
import github_events
import sessions
import wevia_process
import workbench as wb


def environment():
    return {**os.environ, 'WORKBENCH_TERMINAL_HOME': str(wb.STATE / 'interactive-terminals')}


def rpc(action, key, data=None):
    if action == 'cc-screen' and data is None:
        data = {}
    body = json.dumps(data).encode() if isinstance(data, dict) else data
    try:
        return wevia_process.keyed_call(environment(), action, key, body)
    except RuntimeError:
        # Older persistent servers may close before consuming the screen request
        # for a reaped PTY. Only a successful registry read can confirm its exit.
        if action == 'cc-screen' and not any(row['id'] == key for row in terminal_entries()):
            return {'ended':True}
        raise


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


_LOG_BLOCK = 64 * 1024


def _committed_lines(stream, start, end):
    """Follow a bounded snapshot without buffering the unfinished last line."""
    stream.seek(start)
    cursor = start
    while cursor < end:
        raw = stream.readline(min(_LOG_BLOCK, end - cursor))
        if not raw:
            return
        cursor += len(raw)
        if not raw.endswith(b'\n'):
            continue
        if cursor - start > len(raw):
            stream.seek(start)
            raw = stream.read(cursor - start)
            if not raw.endswith(b'\n'):
                return
        yield start, raw
        start = cursor


def _previous_lines(stream, end):
    """Split complete records in each block and only re-read a crossing record once."""
    cursor = end
    line_end = None
    while cursor:
        start = max(0, cursor - _LOG_BLOCK)
        stream.seek(start)
        block = stream.read(cursor - start)
        cursor = start
        stop = block.rfind(b'\n') + 1
        if not stop and start:
            continue
        offset = start + stop
        if line_end is not None:
            stream.seek(offset)
            yield offset, stream.read(line_end - offset)
        elif offset < end:
            yield offset, None  # Never materialize an uncommitted tail.
        lines = block[:stop].splitlines(keepends=True)
        if start:
            del lines[:1]  # The first line may begin in an earlier block.
        for raw in reversed(lines):
            offset -= len(raw)
            yield offset, raw
        line_end = offset


# Native Claude expands a large bracketed paste into a pair of matching
# markers. Only unwrap these in the user-facing view of a user message.
_PASTED_CONTENT = re.compile(
    r'\n\n<pasted_content id="([0-9a-f]+)">\n(.*?)\n</pasted_content id="\1">\n\n',re.S)


def _chat_rows(raw, sid, position):
    try:
        row = json.loads(raw)
    except (ValueError, UnicodeError):
        return []
    if (not isinstance(row,dict) or row.get('sessionId') != sid or row.get('isSidechain')
            or row.get('isMeta') or row.get('type') not in ('user','assistant')
            or not isinstance(row.get('message'),dict)):
        return []
    row['session_id'] = sid
    if 'uuid' not in row:
        row['uuid'] = str(position)
    messages = sessions.message_rows([row])
    for item in messages:
        if item['kind']=='user':
            item['position'] = position
            item['text'] = _PASTED_CONTENT.sub(r'\2',item['text'])
    return messages


def transcript(project, sid):
    import native_features
    return native_features.project_transcript(Path(wb.config(project)['workspace']),sid)


def log_source(stat):
    return f'{stat.st_dev}.{stat.st_ino}'


def input_cursor(info):
    path = transcript(info['route'], info['session'])
    if not path:
        return {'source':None, 'after':0}
    stat = path.stat()
    return {'source':log_source(stat), 'after':stat.st_size}


def input_confirmed(route, sid, cursor, text, *, notification=False):
    """Do not mistake old, partial, sidechain or assistant messages for a receipt."""
    path = transcript(route,sid)
    if not path:
        return False
    with path.open('rb') as stream:
        stat = os.fstat(stream.fileno())
        if cursor['source'] is not None and (cursor['source'] != log_source(stat) or stat.st_size < cursor['after']):
            if not notification:
                return False
            # The notification includes both unique IDs, so a replacement
            # transcript can be checked from its start without confusing turns.
            cursor['after'] = 0
        if notification:
            cursor['source'] = log_source(stat)
        for start, raw in _committed_lines(stream, cursor['after'], stat.st_size):
            for item in _chat_rows(raw,sid,start):
                if item['kind']=='user' and item['text'].strip()==text.strip():
                    return True
            if notification:
                cursor['after'] = start+len(raw)
    return False


def chat_page(project, identifier, *, before=None, after=None, source=None):
    """Page backwards on open, then follow committed lines of the native JSONL."""
    sid = sessions.validate_id(identifier)
    if before is not None and after is not None:
        raise ValueError('只能选择一个读取方向')
    path = transcript(project,sid)
    if not path:
        return {'messages':[], 'before':0, 'after':0, 'source':None}
    with path.open('rb') as stream:
        stat = os.fstat(stream.fileno())
        generation = log_source(stat)
        size = stat.st_size
        offset = before if before is not None else after
        if offset is not None and (type(offset) is not int or offset < 0):
            raise ValueError('无效的历史读取位置')
        reset = offset is not None and (generation != source or offset > size)
        if reset:
            before = after = None
        messages = []
        if after is not None:
            cursor = after
            for position, raw in _committed_lines(stream, after, size):
                messages.extend(_chat_rows(raw,sid,position))
                cursor = position + len(raw)
                if len(messages) >= 80:
                    break
            return {'messages':messages,'source':generation,'after':cursor}
        end = size if before is None else before
        cursor = end
        for cursor,raw in _previous_lines(stream,end):
            if raw is None or not raw.endswith(b'\n'):
                end = cursor
                continue
            messages[0:0] = _chat_rows(raw,sid,cursor)
            if len(messages) >= 80:
                break
        return {'messages':messages,'before':cursor,'after':end,'source':generation,'reset':reset}


def prompt_ready(screen):
    # Confirm an empty input line between Claude's two separators. A selection
    # arrow in an approval dialog, a partial draft, or a startup banner is not a prompt.
    # vt100 jumps over blank rows with CUP rather than writing newlines.
    positioned = re.sub(r'\x1b\[\d+;\d+H', '\n', screen or '')
    # Empty new sessions show Claude's dim Try "…" placeholder. Match the
    # exact styled example before stripping ANSI, never arbitrary dim text.
    positioned = re.sub(r'❯[ \xa0]+\x1b\[2mTry "[^\r\n\x1b]+"(?=\r?\n|\x1b\[)', '❯', positioned)
    plain = re.sub(r'\x1b\[[0-?]*[ -/]*[@-~]', '', positioned)
    lines = [line.strip() for line in plain.splitlines()]
    below = next((i for i in range(len(lines)-1, 1, -1) if re.fullmatch(r'[─━]{4,}',lines[i])), None)
    if below is None:
        return False
    # A named Claude session adds its title inside the upper rule.
    if lines[below-1] != '❯' or not re.fullmatch(r'[─━]{4,}(?: .+ [─━]+)?',lines[below-2]):
        return False
    footer = ' '.join(lines[below+1:])
    if re.search(r'enter to (confirm|select|accept)|esc to cancel|do you want to|trust this folder',footer,re.I):
        return False
    return len(lines)-below <= 6


def message_text(text):
    if not isinstance(text,str) or not text.strip() or re.search(r'[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]',text):
        raise ValueError('请输入有效消息，终端控制键请使用原生菜单')
    text = text.replace('\r\n','\n').replace('\r','\n')
    if len(text.encode()) > 120000:
        raise ValueError('消息过长，请拆分发送或上传文件')
    return text


def paste_message(key, text):
    # Each chunk is a complete paste, so a lost connection cannot leave the
    # terminal inside paste mode. Only the final chunk submits the message.
    for start in range(0,len(text),2000):
        end = start+2000
        packet = '\x1b[200~' + text[start:end] + '\x1b[201~'
        if end >= len(text):
            packet += '\r'
        rpc('cc-write',key,packet.encode())


def submit_message(info, text):
    text = message_text(text)
    key = info['terminal']
    frame = rpc('cc-screen',key)
    if frame.get('ended') or not prompt_ready(frame.get('screen')):
        return {'accepted':False,'needs_terminal':True}
    cursor = input_cursor(info)
    bridge.save(Path(info['run'])/'input.json', {'at':time.time()})
    paste_message(key,text)
    return {'accepted':True,'cursor':cursor}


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
    script = run / 'hook.py'
    # Claude keeps the command for the lifetime of its process. Store its code
    # alongside the settings so it keeps working once this app slot is removed.
    if not script.is_file():
        atomic_write(script, Path(__file__).with_name('cc_hook.py').read_bytes())
    args = [sys.executable, '-B', str(script), 'hook', str(run)]
    spec = {'type': 'command', 'command': shlex.join(args)}
    if os.name == 'nt':
        spec.update(shell='powershell', command='& ' + ' '.join("'" + arg.replace("'", "''") + "'" for arg in args))
    return {'hooks': {event: [{'hooks': [spec], **({'matcher':'rate_limit'} if event == 'StopFailure' else {})}]
                      for event in ('SessionStart', 'UserPromptSubmit', 'StopFailure', 'SessionEnd')}}


def run_event(info, name):
    run = Path(info['run'])
    sid = info['session']
    event = wb.read(run/'sessions'/sid/name, {}) or wb.read(run/name, {})
    return event if event.get('session') == sid else {}


def terminal_entries():
    # The list operation also exists on already running 0.9.4 PTY servers.
    env = environment()
    try:
        result = subprocess.run([env['WEVIA_SESSION_PROGRAM'], 'list'], env=env, capture_output=True,
                                check=True, timeout=8, **wevia_process.BACKGROUND)
    except subprocess.SubprocessError as exc:
        raise RuntimeError('无法核验运行中的终端，请稍后重试') from exc
    return json.loads(result.stdout)


def marker_dir():
    return Path(os.environ.get('CLAUDE_CONFIG_DIR') or Path.home()/'.claude')/'sessions'


def foreground(pid):
    if type(pid) is not int or pid <= 0:
        return {}
    marker = wb.read(marker_dir()/f'{pid}.json', {})
    if not isinstance(marker, dict) or marker.get('pid') != pid or marker.get('kind') not in (None,'interactive'):
        return {}
    return marker


def marker_is_live(marker):
    from cli_updates import process_stamp
    stamp = process_stamp(marker.get('pid'))
    return bool(stamp) and (not sys.platform.startswith('linux') or marker.get('procStart') is None
                            or str(marker['procStart']) == str(stamp))


def bound_foreground(info):
    """Verify the registered PTY, its foreground process and the native session together."""
    pid = info.get('pid')
    marker = foreground(pid)
    if not marker or marker.get('sessionId') != info['session'] or not marker_is_live(marker):
        return {}
    if not any(e['id']==info.get('terminal') and e['pid']==pid for e in terminal_entries()):
        return {}
    return marker


def has_interactive_session(route, sid):
    info = wb.read(record(route), {})
    return info.get('route') == route and info.get('session') == sid and bool(bound_foreground(info))


def automatic_prompt(info, frame):
    if frame.get('ended') or not prompt_ready(frame.get('screen')):
        return False
    if bound_foreground(info).get('status') != 'idle':
        return False
    # A queued key can be acknowledged before Claude repaints its input line.
    return (time.time() - wb.read(Path(info['run'])/'input.json',{}).get('at',0) >= 1
            and wb.read(record(info['route']),{}) == info)


def binding_paths():
    return (*wb.STATE.glob('projects/*/interactive-terminal.json'),
            *wb.STATE.glob('projects/*/sessions/*/interactive-terminal.json'))


def launch_key(run):
    return hashlib.sha256(os.fsencode(run)).hexdigest()[:16]


def registered_terminal(info, entries):
    # A dashboard can exit after cc-open started Claude but before it saved
    # the reply. Only the server's exact launch key can recover that intent.
    key = info.get('terminal')
    if not key and not info.get('run'):
        return None
    for entry in entries:
        matches = entry['id']==key if key else entry.get('claude_key')==launch_key(info['run'])
        if matches and entry['pid'] and info.get('pid',entry['pid'])==entry['pid']:
            return entry


def binding_project(info, marker, projects):
    project = sessions.project_id(info['route'])
    sid, cwd = marker.get('sessionId'), marker.get('cwd')
    if sid and sid != info['session'] and cwd and not sessions.runtime(project,sid):
        target = Path(cwd).resolve()
        return next((p for p,path in projects.items() if Path(path).resolve()==target),project)
    return project


def running_sessions():
    """Report sessions that can reattach to an existing PTY without launching Claude."""
    home = Path(environment()['WORKBENCH_TERMINAL_HOME'])
    if not (home/'server.info').is_file():
        return []
    terminals = terminal_entries()
    projects = {row['id']:row['workspace'] for row in wb.read(wb.STATE/'projects.json', {}).get('projects',[])}
    active = {}
    for path in binding_paths():
        info = wb.read(path, {})
        entry = registered_terminal(info,terminals)
        if not entry or not info.get('route') or not info.get('session'):
            continue
        marker = foreground(entry['pid'])
        if marker and not marker_is_live(marker):
            continue
        sid = marker.get('sessionId') or info['session']
        project = binding_project(info,marker,projects)
        if project not in projects:
            continue
        route = sessions.runtime(project,sid)
        active[project,sid] = {'project':project,'session_id':sid,'terminal':entry['id'],'cwd':marker.get('cwd') or projects[project],
                               'title':sessions.title(route) if route else sid,'status':marker.get('status')}
    return list(active.values())


def current_binding(info):
    pid = info.get('pid')
    entries = None
    if not pid:
        entries = terminal_entries()
        pid = next((entry['pid'] for entry in entries if entry['id'] == info['terminal']), None)
    marker = foreground(pid)
    sid = marker.get('sessionId') or info['session']
    if sid == info['session'] and pid == info.get('pid'):
        return info
    with wb.LOCK:
        target = info['route']
        if sid != info['session']:
            sid = sessions.validate_id(sid)
            if entries is None:
                entries = terminal_entries()
            if not any(e['id']==info['terminal'] and e['pid']==pid for e in entries) or not marker_is_live(marker):
                raise ValueError('终端进程身份已变化，请重新打开该会话')
            if rpc('cc-screen', info['terminal']).get('ended') or foreground(pid).get('sessionId') != sid:
                raise ValueError('Claude 正在切换会话，请重新打开')
            project = sessions.project_id(target)
            target = sessions.runtime(project, sid)
            if not target:
                cwd = marker.get('cwd') or wb.config(project)['workspace']
                project = wb.register(str(cwd), select=False)['id']
                target = sessions.runtime(project,sid) or sessions.create(project,sid,fresh=False)
        binding = {**info,'session':sid,'route':target,'pid':pid}
        existing = wb.read(record(target), {})
        if existing != binding:
            if wb.read(record(info['route']), {}) != info:
                raise ValueError('终端关联刚刚变化，请重新打开该会话')
            if target != info['route'] and existing and (not existing.get('terminal')
                    or existing['terminal'] != info['terminal'] and not rpc('cc-screen',existing['terminal']).get('ended')):
                raise ValueError('目标会话已有其他终端关联，请刷新会话列表')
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


def live_cli_pids(identifier):
    pids = set()
    for path in marker_dir().glob('*.json'):
        marker = wb.read(path,{})
        if not isinstance(marker,dict) or marker.get('sessionId') != identifier:
            continue
        if marker_is_live(marker):
            pids.add(marker['pid'])
    return pids


def active_cli(identifier):
    return bool(live_cli_pids(identifier))


def recover_binding(project, identifier, pids, terminal=None):
    terminals = [row for row in terminal_entries() if row['pid'] in pids and (not terminal or row['id']==terminal)]
    if not terminals:
        return None
    for path in binding_paths():
        info = wb.read(path, {})
        entry = registered_terminal(info,terminals)
        if not entry:
            continue
        marker = foreground(entry['pid'])
        if marker.get('sessionId') != identifier or not marker_is_live(marker):
            continue
        projects = {row['id']:row['workspace'] for row in wb.read(wb.STATE/'projects.json',{}).get('projects',[])}
        if project not in (sessions.project_id(info['route']), binding_project(info,marker,projects)):
            continue
        if not rpc('cc-screen',entry['id']).get('ended'):
            if not info.get('terminal'):
                with wb.LOCK:
                    if wb.read(path,{})!=info:
                        continue
                    info = {**info,'terminal':entry['id'],'pid':entry['pid']}
                    bridge.save(path,info)
            actual = current_binding(info)
            if actual['session'] == identifier:
                return actual
    return None


def check_managed_writer(state):
    sid = state.get('session_id')
    if sid and active_cli(sid):
        import remote_session
        control = remote_session.session_paths({'root':state['remote_root'],'control_id':state.get('control_id')})[2]
        if not remote_session.alive(control):
            raise ValueError('该会话正在交互终端中使用，请先退出当前终端再交给受管会话')


def open_session(project, identifier, fresh, rows, cols, *, continuation=None, terminal=None):
    import remote_session
    identifier = sessions.validate_id(identifier)
    with wb.session_start_lock('interactive:' + identifier):
        wevia_process.ensure(environment())
        route = sessions.runtime(project, identifier)
        cwd = Path(wb.config(project)['workspace'])
        if route:
            previous = wb.read(record(route), {})
            if (previous.get('terminal') and (not terminal or previous['terminal']==terminal)
                    and not rpc('cc-screen', previous['terminal']).get('ended')):
                actual = current_binding(previous)
                if actual['session'] == identifier:
                    return actual
        pids = live_cli_pids(identifier)
        if pids:
            recovered = recover_binding(project, identifier, pids, terminal)
            if recovered:
                return recovered
            raise ValueError('这条会话正在另一个 Claude 终端运行。织域未找到可接回的终端，请在原终端继续。')
        if terminal:
            raise ValueError('原终端已结束或切换会话，请刷新列表后从历史继续')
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
        key = launch_key(run)
        value = rpc('cc-open', key, {'program':str(cli),'cwd':str(cwd),'argv':prefix+args,'rows':rows,'cols':cols})
        info = {'terminal':value['id'],'pid':value['pid'],'session':identifier,'route':route,'run':str(run)}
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
            if waiting and (waiting.get('id') != run_event(actual,'limit.json').get('id')
                            or waiting.get('id') == wb.read(run/'handled.json',{}).get('id')):
                waiting = {}
            frame = rpc('cc-screen', key, {'revision':value.get('revision')})
            if frame.get('screen') is not None:
                frame['prompt_ready'] = prompt_ready(frame['screen'])
            return {**frame,'session':actual['session'],'project':sessions.project_id(actual['route']),
                    'quota_wait':waiting.get('after'),'quota_pending':bool(waiting.get('cursor')),
                    'status':foreground(actual.get('pid')).get('status')}
        if actual['session'] != info['session'] or actual['route'] != route:
            raise ValueError('Claude 已切换会话，请在当前终端中继续')
        if action == 'review-notification':
            return review_notification(actual,value)
        if action == 'message':
            return submit_message(actual,value.get('text'))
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
            failure = run_event(info, 'limit.json')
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
    """Resume once after all observed quota windows clear, on the original session only."""
    import subscription
    run = Path(info['run'])
    failure = run_event(info, 'limit.json')
    if not failure or wb.read(run/'handled.json', {}).get('id') == failure['id']:
        return
    waiting = wb.read(run/'waiting.json', {})
    if waiting.get('id') != failure['id']:
        waiting = {}
    def current():
        return (wb.read(record(route), {}) == info and run_event(info,'limit.json') == failure
                and wb.read(run/'handled.json', {}).get('id') != failure['id'])
    def still_waiting():
        activity = run_event(info, 'activity.json')
        return (activity.get('session') == failure['session'] == info['session'] and activity['at'] <= failure['at']
                and wb.read(run/'input.json', {}).get('at', 0) <= failure['at']
                and wb.config(route)['auto_resume_on_limit'])
    def finish():
        bridge.save(run/'handled.json', {'id':failure['id']})
    lock = wb.session_start_lock('interactive:' + info['session'])
    if waiting.get('cursor'):
        if input_confirmed(route,info['session'],waiting['cursor'],waiting['prompt']):
            with lock:
                if current():
                    finish()
        return
    with lock:
        if not current():
            return
        if not still_waiting():
            finish()
            return
    fresh_after = max(failure['at'],waiting.get('after',0))
    if waiting and time.time() < waiting['after']:
        # A reset card can restore quota before the scheduled reset. Reuse a
        # newer manual refresh without polling the subscription endpoint.
        refreshed = wb.reset_seconds(wb.read(wb.STATE/'quota.json',{}).get('checked_at'))
        if not refreshed or refreshed <= waiting.get('checked',failure['at']):
            return
        fresh_after = refreshed
    snapshot = subscription.query(wb.STATE, fresh_after=fresh_after)
    usage = snapshot.get('usage', {})
    windows = {k:v for k,v in usage.items() if (k=='five_hour' or k.startswith('seven_day'))
               and isinstance(v,dict) and type(v.get('utilization')) in (int,float)}
    blocked = {k for k,v in windows.items() if v['utilization'] >= 100}
    with lock:
        if not current():
            return
        if not still_waiting():
            finish()
            return
        required = set(waiting.get('windows',['five_hour'])) | blocked
        if blocked:
            reset = max(wb.reset_seconds(windows[k].get('resets_at')) or 0 for k in blocked)
            bridge.save(run/'waiting.json', {'id':failure['id'],'windows':sorted(required),
                                             'checked':wb.reset_seconds(snapshot.get('checked_at')) or time.time(),
                                             'after':max(time.time()+30,reset+15)})
            return
        if not required.issubset(windows):
            return
        if not waiting:
            finish()
            return
        prompt = message_text(wb.config(route)['quota_resume_prompt'])
        frame = rpc('cc-screen',info['terminal'])
        if frame.get('ended'):
            if active_cli(failure['session']):
                finish()
                return
        elif not automatic_prompt(info,frame):
            return
        cursor = input_cursor(info)
        if not current() or not still_waiting():
            return
        # Persist the attempt first. A lost PTY acknowledgement is not permission to retry.
        bridge.save(run/'waiting.json',{**waiting,'cursor':cursor,'prompt':prompt})
        if frame.get('ended'):
            open_session(sessions.project_id(route),failure['session'],False,32,100,continuation=prompt)
        else:
            paste_message(info['terminal'],prompt)


def notification_text(row):
    event = dict(watch_id=row['watch_id'],purpose=row['purpose'],**json.loads(row['event_data']))
    return message_text(github_events.notification(event))


def notification_ready(info):
    failure = run_event(info,'limit.json')
    if failure and wb.read(Path(info['run'])/'handled.json',{}).get('id')!=failure['id']:
        return False
    return automatic_prompt(info,rpc('cc-screen',info['terminal']))


def review_notification(info, value):
    route, sid = info['route'],info['session']
    store = github_events.Store(wb.STATE)
    row = store.review_entry(route,sid,value.get('sequence'),value.get('attempt'))
    decision = value.get('decision')
    if decision not in ('retry','skip','check'):
        raise ValueError('无效的通知操作')
    text = notification_text(row)
    cursor = json.loads(row['native_cursor'])
    confirmed = input_confirmed(route,sid,cursor,text,notification=True)
    if confirmed or decision!='retry':
        if not store.check_native(row,cursor,confirmed=confirmed,skip=decision=='skip'):
            raise ValueError('通知状态已变化，请刷新后核对')
        return {'status':'sent' if confirmed else 'skipped' if decision=='skip' else 'review'}
    if not notification_ready(info):
        raise ValueError('请等待终端空闲，并确认没有未提交的输入或审批')
    if not store.begin_native(row['seq'],cursor,retry=row):
        raise ValueError('通知状态已变化，请刷新后核对')
    paste_message(info['terminal'],text)
    return {'status':'unconfirmed'}


def offer_native_event(store, row):
    route, sid = row['route'], row['session']
    if row['state'] in ('unconfirmed','review'):
        cursor = json.loads(row['native_cursor'])
        confirmed = False
        try:
            confirmed = input_confirmed(route,sid,cursor,notification_text(row),notification=True)
        finally:
            # Trouble reading one log must not keep its queue blocked forever.
            store.check_native(row,cursor,confirmed=confirmed)
        return
    text = notification_text(row)
    with wb.session_start_lock('interactive:' + sid):
        info = wb.read(record(route),{})
        if (info.get('route')!=route or info.get('session')!=sid or not info.get('terminal')
                or wb.state(route).get('session_id')!=sid):
            return
        if not notification_ready(info):
            return
        if store.begin_native(row['seq'],input_cursor(info)):
            paste_message(info['terminal'],text)


def monitor():
    errors = (ValueError, KeyError, OSError, RuntimeError, TypeError, sqlite3.Error, subprocess.SubprocessError)
    def events():
        store = github_events.Store(wb.STATE)
        next_review = 0
        while True:
            try:
                review = time.monotonic() >= next_review
                if review:
                    next_review = time.monotonic()+10
                for row in store.native_heads(include_review=review):
                    try:
                        offer_native_event(store,row)
                    except errors as exc:
                        print('GitHub 通知：'+str(exc),file=sys.stderr,flush=True)
            except sqlite3.Error as exc:
                print('GitHub 监听队列：'+str(exc),file=sys.stderr,flush=True)
            time.sleep(1)
    def poll():
        while True:
            for path in binding_paths():
                try:
                    info = wb.read(path,{})
                    if info.get('terminal'):
                        resume_limit(info['route'], info)
                except errors as exc:
                    print('额度续接：'+str(exc),file=sys.stderr,flush=True)
            time.sleep(15)
    threading.Thread(target=poll, name='claude-terminal-quota', daemon=True).start()
    threading.Thread(target=events, name='claude-terminal-github', daemon=True).start()


if __name__ == '__main__' and len(sys.argv) == 3 and sys.argv[1] == 'hook':
    hook(Path(sys.argv[2]), json.load(sys.stdin))
