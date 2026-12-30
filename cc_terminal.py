"""Interactive Claude Code terminals on the execution account."""
from __future__ import annotations

import hashlib
from dataclasses import dataclass
from functools import lru_cache
import json
import os
from pathlib import Path
import re
import shlex
import shutil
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


def catalog(project, *, refresh=True):
    page = sessions.catalog(project, refresh=refresh)
    rows = {row['session_id']:row for row in page['sessions']}
    routes = sessions.routes()
    for route in sessions.runtimes(project):
        state = wb.state(route)
        sid = state.get('session_id')
        if sid and sid not in rows:
            rows[sid] = {'session_id':sid,'title':sessions.title(route),'draft':bool(state.get('fresh_session')),
                         'route_id':route}
        if sid and routes.get(route, {}).get('weviar_project'):
            rows[sid] = {**rows[sid], 'project_bound':True}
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


def _queued_prompt(row):
    # A queue operation can be cancelled. Only the committed human prompt
    # attachment belongs to the conversation, even if renderedRole is system.
    if row.get('type')!='attachment' or row.get('isMeta'):
        return None
    item = row.get('attachment')
    if not isinstance(item,dict) or item.get('type')!='queued_command':
        return None
    origin = item.get('origin')
    if (item.get('commandMode')=='prompt' and item.get('humanTurn') is True
            and isinstance(origin,dict) and origin.get('kind')=='human'
            and isinstance(item.get('prompt'),(str,list))):
        return item['prompt']


def last_settings(project, sid):
    """Model, effort and permission mode the CLI recorded last. A conversation
    started outside this console has no other record of them."""
    path = transcript(project, sessions.validate_id(sid))
    found = {}
    if not path:
        return found
    with path.open('rb') as stream:
        end = stream.seek(0, 2)
        for offset, raw in _previous_lines(stream, end):
            if end-offset > 4*1024*1024 or {'model','mode'} <= found.keys():
                break
            try:
                row = json.loads(raw or b'null')
            except (ValueError, RecursionError):
                continue
            if not isinstance(row,dict) or row.get('sessionId') != sid or row.get('isSidechain'):
                continue
            message = row.get('message')
            model = message.get('model') if isinstance(message,dict) else None
            # The CLI labels its own notices <synthetic>.
            if 'model' not in found and isinstance(model,str) and model and not model.startswith('<'):
                found['model'] = model
                if row.get('effort') in ('low','medium','high','xhigh','max'):
                    found['effort'] = row['effort']
            if 'mode' not in found and isinstance(row.get('permissionMode'),str):
                found['mode'] = row['permissionMode']
    if found.get('mode') not in ('default','auto','acceptEdits','plan'):
        found.pop('mode',None)
    return found


def _question_blocks(row, part, position):
    # Only project the public question fields and the matching native reply.
    # The input receipt reader must never mistake a tool result for a prompt.
    for block in row['message']['content']:
        if not isinstance(block,dict):
            yield block
            continue
        if (row['type'] == 'assistant' and block.get('type') == 'tool_use'
                and block.get('name') == 'AskUserQuestion' and isinstance(block.get('input'),dict)):
            questions = block['input'].get('questions')
            lines = []
            for q in questions if isinstance(questions,list) else []:
                if not isinstance(q,dict) or not isinstance(q.get('question'),str):
                    continue
                lines.append(q['question'])
                for opt in q['options'] if isinstance(q.get('options'),list) else []:
                    if isinstance(opt,dict) and isinstance(opt.get('label'),str):
                        desc = opt.get('description')
                        lines.append('- ' + opt['label'] + (' · ' + desc if isinstance(desc,str) and desc else ''))
            if lines:
                yield {'type':'text','text':'\n'.join(lines)}
                continue
        if (row['type'] == 'user' and block.get('type') == 'tool_result'
                and isinstance(block.get('tool_use_id'),str)
                and part.questions.get(block['tool_use_id'], position) < position):
            content = block.get('content')
            if isinstance(content,list):
                content = '\n'.join(b['text'] for b in content if isinstance(b,dict)
                                    and b.get('type') == 'text' and isinstance(b.get('text'),str))
            result = row.get('toolUseResult') or row.get('tool_use_result')
            answers = result.get('answers') if isinstance(result,dict) else None
            if isinstance(answers,dict) and answers:
                content = '\n'.join(f'{key}：{value}' for key,value in answers.items() if isinstance(value,str))
            if isinstance(content,str) and content.strip():
                yield {'type':'text','text':content}
                continue
        yield block


def _chat_rows(raw, sid, position, inherited=(), part=None):
    try:
        row = json.loads(raw)
    except (ValueError, RecursionError):
        print(f'跳过无法解析的原生记录 {sid[:8]}@{position}',file=sys.stderr)
        return []
    if isinstance(row,dict) and (prompt:=_queued_prompt(row)) is not None:
        row = {**row,'type':'user','message':{'content':prompt},'origin':{'kind':'human'}}
    if (not isinstance(row,dict) or row.get('sessionId') != sid or row.get('isSidechain')
            or row.get('isMeta') or row.get('type') not in ('user','assistant')
            or not isinstance(row.get('uuid',''),str) or row.get('uuid') in inherited
            or not isinstance(row.get('message'),dict)):
        return []
    row['session_id'] = sid
    content = row['message'].get('content')
    if not isinstance(content,(str,list)):
        print(f'跳过无效的消息正文 {sid[:8]}@{position}',file=sys.stderr)
        return []
    if 'uuid' not in row:
        row['uuid'] = str(position)
    if row['type']=='user':
        import native_features
        text = content if isinstance(content,str) else (
            content[0].get('text') if len(content)==1 and isinstance(content[0],dict) else None)
        notice = native_features.native_notice(row,text if isinstance(text,str) else '')
        if notice is not None:
            return [{'id':row['uuid']+':notice','kind':'notice','text':notice}] if notice else []
    replies = set()
    if part and isinstance(content,list):
        row['message']['content'] = list(_question_blocks(row,part,position))
        replies = {f"{row['uuid']}:{i}" for i,b in enumerate(content) if isinstance(b,dict) and b.get('type')=='tool_result'}
    messages = sessions.message_rows([row])
    if isinstance(content,list) and any(not isinstance(block,dict) for block in content):
        print(f'跳过无效的消息块 {sid[:8]}@{position}',file=sys.stderr)
    for item in messages:
        if item['kind']=='user':
            if item['id'] in replies:
                item.pop('native_uuid',None)
                continue
            item['position'] = position
            item['text'] = _PASTED_CONTENT.sub(r'\2',item['text'])
            if github_events.is_notification(item['text']):
                item['kind'] = 'github'
    return messages


def transcript(project, sid):
    import native_features
    return native_features.project_transcript(Path(wb.config(project)['workspace']),sid)


def log_source(stat):
    return f'{stat.st_dev}.{stat.st_ino}'


@dataclass(frozen=True)
class LogPart:
    path: Path
    sid: str
    source: str
    base: int
    size: int
    inherited: frozenset
    questions: dict
    start: int = 0

    def check(self, stream):
        stat = os.fstat(stream.fileno())
        if log_source(stat)!=self.source.rsplit('/',1)[-1] or stat.st_size<self.start+self.size:
            raise ValueError('原生记录已更换，请重新读取')


class _Links:
    """Index committed handoffs and question IDs in the same incremental pass."""
    def __init__(self):
        self.lock = threading.Lock()
        self.size = self.modified = self.offset = self.last_message = 0
        self.children = []
        self.parents = set()
        self.questions = {}

    def read(self,path,sid,stat):
        with self.lock:
            if stat.st_size<self.size or (stat.st_size==self.size and stat.st_mtime_ns!=self.modified):
                self.offset = self.last_message = 0
                self.children.clear()
                self.parents.clear()
                self.questions.clear()
            if self.size!=stat.st_size or self.modified!=stat.st_mtime_ns:
                with path.open('rb') as stream:
                    if log_source(os.fstat(stream.fileno()))!=log_source(stat):
                        raise ValueError('日志已变化，请重新读取')
                    for start,raw in _committed_lines(stream,self.offset,stat.st_size):
                        self.offset=start+len(raw)
                        if (not self.children and b'"continued-in"' not in raw and b'"derived-from"' not in raw
                                and b'"AskUserQuestion"' not in raw):
                            continue
                        try:
                            row=json.loads(raw)
                            if not isinstance(row,dict) or row.get('sessionId')!=sid or row.get('isSidechain'):
                                continue
                            if (row.get('type')=='assistant' and not row.get('isMeta') and isinstance(row.get('message'),dict)
                                    and isinstance(row['message'].get('content'),list) and isinstance(row.get('uuid',''),str)):
                                for block in row['message']['content']:
                                    if (isinstance(block,dict) and block.get('type')=='tool_use' and block.get('name')=='AskUserQuestion'
                                            and isinstance(block.get('id'),str) and block['id']):
                                        self.questions[block['id']] = (start,row.get('uuid'))
                            if row.get('type')=='continued-in':
                                self.children.append((self.offset,sessions.validate_id(row.get('continuedInSessionId'))))
                            elif row.get('type')=='derived-from' and isinstance(row.get('sessions'),list):
                                self.parents.update(ref['id'] for ref in row['sessions'] if isinstance(ref,dict)
                                    and ref.get('type')=='claude_code_session' and isinstance(ref.get('id'),str))
                            elif (row.get('type') in ('user','assistant') and not row.get('isMeta')) or _queued_prompt(row) is not None:
                                self.last_message=self.offset
                        except (ValueError,RecursionError):
                            continue
                self.size,self.modified=stat.st_size,stat.st_mtime_ns
            return tuple(self.children),frozenset(self.parents),self.last_message,self.questions.copy()


@lru_cache(maxsize=128)
def _links(path, sid, identity):
    return _Links()


@lru_cache(maxsize=12)
def _message_ids(path, sid, identity, size, modified):
    # Continuations may include a large subset of the original messages.
    # Cache only their UUIDs, keyed by the immutable parent snapshot.
    ids = set()
    with path.open('rb') as stream:
        for _,raw in _committed_lines(stream,0,size):
            if b'"uuid"' not in raw:
                continue
            try:
                row=json.loads(raw)
            except (ValueError,RecursionError):
                continue
            if (isinstance(row,dict) and row.get('sessionId')==sid and not row.get('isSidechain')
                    and (row.get('type') in ('user','assistant') or _queued_prompt(row) is not None)
                    and isinstance(row.get('uuid'),str)):
                ids.add(row['uuid'])
    return frozenset(ids)


def log_parts(project,sid,*,history_only=False):
    """Freeze each segment at the handoff line, not the parent's current EOF."""
    path = transcript(project,sid)
    if not path:
        return []
    parts = []
    visited=set()
    def append(file,identifier,stat,start,end,inherited,questions):
        last=parts[-1] if parts else None
        base=last.base+last.size if last else 0
        prefix=last.source+'@'+str(last.size)+'/' if last else ''
        asks = {key:base+offset-start for key,(offset,uid) in questions.items() if start<=offset<end and uid not in inherited}
        parts.append(LogPart(file,identifier,prefix+log_source(stat),base,end-start,inherited,asks,start))
    def visit(file,identifier,stat,links,inherited):
        visited.add(identifier)
        start=0
        children,_,last_message,questions=links
        for end,child in children:
            if child in visited or len(visited)>=64:
                continue
            target=transcript(project,child)
            if not target or target.parent!=file.parent:
                continue
            snapshot=target.stat()
            linked=_links(target,child,log_source(snapshot)).read(target,child,snapshot)
            if identifier not in linked[1]:
                continue
            append(file,identifier,stat,start,end,inherited,questions)
            # Ownership checks need the two handoff links, not every message UUID.
            seen=inherited
            if not history_only:
                seen=inherited|_message_ids(file,identifier,log_source(stat),end,stat.st_mtime_ns)
            visit(target,child,snapshot,linked,seen)
            start=end
        if not start or last_message>start:
            append(file,identifier,stat,start,stat.st_size,inherited,questions)
    stat=path.stat()
    visit(path,sid,stat,_links(path,sid,log_source(stat)).read(path,sid,stat),frozenset())
    if not history_only and len(parts)>1:
        route=sessions.runtime(sessions.project_id(project),sid)
        info=wb.read(record(route),{}) if route else {}
        marker=foreground(info.get('pid'))
        if marker.get('sessionId')==sid and marker.get('parkedJobId') and not _parked_process(marker,parts[-1].sid):
            return parts[:1]
    return parts


def _forward_rows(parts, after, *, chat=False):
    for part in parts:
        if part.base+part.size<=after:
            continue
        with part.path.open('rb') as stream:
            part.check(stream)
            for offset,raw in _committed_lines(stream,part.start+max(0,after-part.base),part.start+part.size):
                position = part.base+offset-part.start
                yield position+len(raw), _chat_rows(raw,part.sid,position,part.inherited,part if chat else None)


def input_cursor(info):
    parts = log_parts(info['route'],info['session'])
    if not parts:
        return {'source':None, 'after':0}
    last = parts[-1]
    return {'source':last.source, 'after':last.base+last.size}


def input_confirmed(route, sid, cursor, text, *, notification=False):
    """Do not mistake old, partial, sidechain or assistant messages for a receipt."""
    parts = log_parts(route,sid)
    if not parts:
        return False
    if cursor['source'] is not None and not any(
            p.source==cursor['source'] and cursor['after']<=p.base+p.size for p in parts):
        if not notification:
            return False
        cursor['after'] = 0
    if notification:
        cursor['source'] = parts[-1].source
    for end,rows in _forward_rows(parts,cursor['after']):
        if any((item['kind']=='user' or (notification and item['kind']=='github'))
               and item['text'].strip()==text.strip() for item in rows):
            return True
        if notification:
            cursor['after'] = end
    return False


def chat_page(project, identifier, *, before=None, after=None, source=None):
    """Page backwards on open, then follow committed lines of the native JSONL."""
    sid = sessions.validate_id(identifier)
    if before is not None and after is not None:
        raise ValueError('只能选择一个读取方向')
    parts = log_parts(project,sid)
    if not parts:
        return {'messages':[], 'before':0, 'after':0, 'source':None}
    generation = parts[-1].source
    offset = before if before is not None else after
    if offset is not None and (type(offset) is not int or offset < 0):
        raise ValueError('无效的历史读取位置')
    reset = offset is not None and not any(p.source==source and offset<=p.base+p.size for p in parts)
    if reset:
        before = after = None
    messages = []
    if after is not None:
        cursor = after
        for cursor,rows in _forward_rows(parts,after,chat=True):
            messages.extend(rows)
            if len(messages) >= 80:
                break
        return {'messages':messages,'source':generation,'after':cursor}
    end = parts[-1].base+parts[-1].size if before is None else before
    cursor = end
    for part in reversed(parts):
        if part.base>=end:
            continue
        with part.path.open('rb') as stream:
            part.check(stream)
            for local,raw in _previous_lines(stream,part.start+min(part.size,end-part.base)):
                if local<part.start:
                    break
                cursor = part.base+local-part.start
                if raw is None or not raw.endswith(b'\n'):
                    end = cursor
                    continue
                messages[0:0] = _chat_rows(raw,part.sid,cursor,part.inherited,part)
                if len(messages) >= 80:
                    break
        if len(messages)>=80:
            break
    return {'messages':messages,'before':cursor,'after':end,'source':generation,'reset':reset}


_CUP = re.compile(r'\x1b\[(?:(\d{1,3});(\d{1,3}))?H')
_DIM_HINT = re.compile(
    r'❯[ \xa0]\x1b\[2m((?:[^\r\n\x1b]|\x1b\[\d*C)+)(?:\x1b\[(?:0|22)?m)?(?=\r?\n|\x1b\[\d+;\d+H)')
_CURSOR_TAIL = re.compile(r'(?:\x1b(?:[=>]|\[[\d;?]*[mhl]))*\Z')


def _without_prompt_hint(screen):
    """Recognize Claude's unaccepted inline completion in a vt100 full frame."""
    start = screen.rfind('❯')
    if start < 0 or not (hint := _DIM_HINT.match(screen,start)):
        return screen
    # vt100 paints the footer, then restores the real cursor before the
    # style and input-mode resets. An empty prompt parks it just after "❯ ".
    cursor = next((m for m in _CUP.finditer(screen,hint.end())
                   if _CURSOR_TAIL.fullmatch(screen,m.end())),None)
    if cursor is None:
        # Older frames without a cursor report only support the literal example.
        if not re.fullmatch(r'Try "[^"]+"',hint[1]):
            return screen
    else:
        row, offset = 1, 0
        for move in _CUP.finditer(screen,0,start):
            row, offset = int(move[1] or 1), move.end()
        row += screen.count('\n',offset,start)
        if cursor[1]!=str(row) or cursor[2]!='3':
            return screen
    return screen[:start]+'❯'+screen[hint.end():]


def prompt_ready(screen):
    # Confirm an empty input line between Claude's two separators. A selection
    # arrow in an approval dialog, a partial draft, or a startup banner is not a prompt.
    # vt100 jumps over blank rows with CUP rather than writing newlines.
    positioned = _CUP.sub('\n', _without_prompt_hint(screen or ''))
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


@dataclass(frozen=True)
class WriteIdentity:
    pid: int
    owner_start: str
    cwd: str
    parked_job: str | None
    worker_pid: int
    worker_start: str
    task_session: str


def write_identity(info):
    """A PTY can survive /resume and can delegate work to a different process."""
    from cli_updates import process_stamp
    marker = bound_foreground(info)
    task = execution_marker(info, marker)
    if marker.get('cwd'):
        import native_features
        native_features.validated_workspace(wb.config(info['route'])['workspace'],marker['cwd'])
    pid = info.get('pid')
    owner = process_stamp(pid)
    worker = process_stamp(task.get('pid'))
    if (not owner or not worker or not task.get('sessionId') or not marker.get('cwd')
            or wb.state(info['route']).get('session_id') != info['session']
            or wb.read(record(info['route']), {}) != info or foreground(pid) != marker):
        raise ValueError('无法核对当前终端的会话，请重新接回后再操作')
    return WriteIdentity(pid,owner,marker['cwd'],marker.get('parkedJobId'),task['pid'],worker,task['sessionId'])


def paste_message(info, text, identity, *, automatic=False):
    # Each chunk is a complete paste, so a lost connection cannot leave the
    # terminal inside paste mode. Only the final chunk submits the message.
    for start in range(0,len(text),2000):
        end = start+2000
        packet = '\x1b[200~' + text[start:end] + '\x1b[201~'
        if end >= len(text):
            packet += '\r'
        try:
            if write_identity(info) != identity:
                raise ValueError('终端执行任务已切换，请重新接回')
            if automatic and not start and execution_marker(info,foreground(info['pid'])).get('status') != 'idle':
                raise ValueError('终端已开始处理其他任务')
        except (RuntimeError,OSError,ValueError,subprocess.SubprocessError):
            if not start or automatic:
                raise
            return False
        try:
            rpc('cc-write',info['terminal'],packet.encode())
        except (RuntimeError,OSError,ValueError,subprocess.SubprocessError):
            if automatic:
                raise
            return False
    return True


def submit_message(info, text):
    text = message_text(text)
    identity = write_identity(info)
    key = info['terminal']
    frame = rpc('cc-screen',key)
    if frame.get('ended') or not prompt_ready(frame.get('screen')):
        return {'accepted':False,'needs_terminal':True}
    cursor = input_cursor(info)
    bridge.save(Path(info['run'])/'input.json', {'at':time.time()})
    if 'upload' in text and 'attachments' in text:
        import attachments
        attachments.claim_terminal_files(info['route'], text, info['session'])
    if not paste_message(info,text,identity):
        return {'accepted':False,'partial':True,'needs_terminal':True,'cursor':cursor}
    return {'accepted':True,'cursor':cursor}


def session_files(project, sid):
    route = sessions.resolve(project, sid)
    if not route:
        return []
    result = []
    for path in (wb.folder(route)/'attachments').glob('*/metadata.json'):
        item = wb.read(path, {})
        if item and item.get('session_id') in (sid,None):
            import attachments
            try:
                _, body = attachments.get(route,item['id'])
            except ValueError:
                continue
            view = {k:item.get(k) for k in ('id','name','size')}
            if item.get('terminal_upload') and (path.parent/'draft').is_file():
                view.update(draft=True,path=str(body))
            result.append(view)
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
    marker = foreground(info.get('pid'))
    if marker.get('parkedJobId') and marker.get('sessionId')==sid:
        sid = execution_marker(info,marker).get('sessionId')
        if not sid:
            return {}
    event = wb.read(run/'sessions'/sid/name, {}) or wb.read(run/name, {})
    return event if event.get('session') == sid else {}


def terminal_entries():
    # Use the authenticated socket directly on the hot input path. The list
    # operation also exists on older, still running PTY servers.
    env = environment()
    try:
        return wevia_process.keyed_call(env,'list','')
    except (RuntimeError,subprocess.SubprocessError) as exc:
        raise RuntimeError('无法核验运行中的终端，请稍后重试') from exc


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


def execution_marker(info, marker):
    """Read the parked job's state without transferring ownership of the PTY."""
    job = marker.get('parkedJobId')
    if not job:
        return marker
    if marker.get('sessionId')!=info['session'] or not marker_is_live(marker):
        return {}
    parts = log_parts(info['route'],info['session'],history_only=True)
    if len(parts)<2:
        return {}
    return _parked_process(marker,parts[-1].sid)


def screen_status(info):
    """Display only. Never authorize input from this lightweight status."""
    owner=foreground(info.get('pid'))
    job=owner.get('parkedJobId')
    if not job:
        return owner.get('status')
    if owner.get('sessionId')!=info['session'] or not marker_is_live(owner):
        return None
    return _parked_process(owner,None).get('status')


def _parked_process(marker,sid):
    job=marker.get('parkedJobId')
    for path in marker_dir().glob('*.json'):
        other = wb.read(path,{})
        if (isinstance(other,dict) and other.get('kind')=='bg' and other.get('jobId')==job
                and (sid is None or other.get('sessionId')==sid) and other.get('cwd')==marker.get('cwd')
                and path.stem==str(other.get('pid')) and marker_is_live(other)):
            return other
    return {}


def automatic_prompt(info, frame):
    if frame.get('ended') or not prompt_ready(frame.get('screen')) or 'esc to interrupt' in frame['screen'].lower():
        return False
    if execution_marker(info,bound_foreground(info)).get('status') != 'idle':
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


def cli_update():
    root = os.environ.get('WEVIA_NODE_STATE_DIR')
    if root:
        job = wb.read(Path(root)/'management-jobs/claude-code/status.json', {})
        if (isinstance(job,dict) and job.get('action') == 'update' and job.get('phase') == 'complete'
                and job.get('id') and isinstance(job.get('version'),str)
                and re.fullmatch(r'\d+\.\d+\.\d+(?: \(Claude Code\))?', job['version'])):
            return job['id'], job['version'].split()[0]


def older_cli(worker, update):
    version = worker.get('version') or ''
    if update and re.fullmatch(r'\d+\.\d+\.\d+', version):
        return tuple(map(int, version.split('.'))) < tuple(map(int, update[1].split('.')))
    return False


def apply_cli_update(info, update):
    """Switch the actual worker once. Never stop a PTY or replay a launch prompt."""
    if not update or not info.get('pid'):
        return
    owner = foreground(info['pid'])
    if owner.get('sessionId') != info['session'] or not marker_is_live(owner):
        return
    worker = execution_marker(info, owner)
    if not older_cli(worker, update) or worker.get('status') != 'idle':
        return
    run = Path(info['run'])
    receipt = run/'cli-switch.json'
    sid = worker['sessionId']
    attempt = {'update':update[0], 'session':sid}
    if wb.read(receipt, {}) == attempt:
        return
    cli, prefix = cli_command()
    # A native installation points at a versioned binary. Do not execute an
    # arbitrary shell wrapper, a pinned older CLI or a different installation.
    if prefix or cli.name.removesuffix('.exe') != update[1]:
        return
    job = owner.get('parkedJobId')
    if job:
        if job != sid[:8] or not re.fullmatch('[a-f0-9]{8}', job):
            return
        state = wb.read(marker_dir().parent/'jobs'/job/'state.json', {})
        active = state.get('inFlight') or {}
        if (state.get('sessionId') != sid or active.get('queued')
                or set(active.get('kinds') or ()) - {'mcp_task','session_cron'}
                or (active.get('tasks') and not active.get('kinds'))):
            return
    elif sys.platform not in ('linux','darwin') or tuple(map(int,worker['version'].split('.'))) < (2,1,288):
        return
    path = transcript(info['route'],sid)
    if not path:
        return
    stat = path.stat()
    if not _message_ids(path,sid,log_source(stat),stat.st_size,stat.st_mtime_ns):
        return
    with wb.session_start_lock('interactive:' + info['session']):
        if wb.read(receipt,{}) == attempt or cli_update() != update:
            return
        identity = write_identity(info)
        if identity.task_session != sid or identity.worker_pid != worker['pid'] or identity.parked_job != job:
            return
        limit = run_event(info,'limit.json')
        if limit and wb.read(run/'handled.json',{}).get('id') != limit['id']:
            return
        if notification_status(info['route'],info['session'])['pending']:
            return
        frame = rpc('cc-screen',info['terminal'])
        if not automatic_prompt(info,frame) or write_identity(info) != identity:
            return
        if not job:
            # Only use the native command when the installed CLI advertises
            # restart in its footer. Never infer support from chat text.
            footer = re.sub(r'\x1b\[[0-?]*[ -/]*[@-~]', '', frame['screen']).rsplit('❯',1)[-1]
            if not re.search(r'Update installed\s*·\s*(?:/restart|Restart to update)',footer,re.I):
                return
        latest = path.stat()
        if (not os.path.samestat(stat,latest) or latest.st_size != stat.st_size
                or latest.st_mtime_ns != stat.st_mtime_ns or cli_command() != (cli,prefix)):
            return
        # Persist before invoking Claude. A lost response must not restart it twice.
        bridge.save(receipt,attempt)
        if job:
            subprocess.run([str(cli),'respawn',job],cwd=identity.cwd,timeout=20,check=True,
                           stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        else:
            rpc('cc-write',info['terminal'],b'/restart\r')


def running_sessions():
    """Report sessions that can reattach to an existing PTY without launching Claude."""
    home = Path(environment()['WORKBENCH_TERMINAL_HOME'])
    if not (home/'server.info').is_file():
        return []
    terminals = terminal_entries()
    projects = {row['id']:row['workspace'] for row in wb.read(wb.STATE/'projects.json', {}).get('projects',[])}
    active = {}
    update = cli_update()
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
        worker = execution_marker(info,marker)
        active[project,sid] = {'project':project,'session_id':sid,'terminal':entry['id'],'cwd':marker.get('cwd') or projects[project],
                               'title':sessions.title(route) if route else sid,'status':worker.get('status'),
                               'cli_version':worker.get('version'),'cli_target':update[1] if older_cli(worker,update) else None}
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
        if sid!=info['session']:
            binding.pop('cwd',None)
            if marker.get('cwd') and marker['cwd']!=wb.config(target)['workspace']:
                binding['cwd']=marker['cwd']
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


def parked_binding(project, identifier, pids, terminal):
    for path in binding_paths():
        info = wb.read(path,{})
        if (not info.get('terminal') or not info.get('route') or not info.get('session')
                or terminal and info['terminal']!=terminal or sessions.project_id(info['route'])!=project):
            continue
        marker = foreground(info.get('pid'))
        if not marker.get('parkedJobId') or marker.get('sessionId')!=info['session']:
            continue
        task = execution_marker(info,marker)
        if (task.get('sessionId')==identifier and task.get('pid') in pids
                and not rpc('cc-screen',info['terminal']).get('ended')):
            write_identity(info)
            return info


def review_stopped_inputs(route, sid, reviewed):
    """Only an interactive user may release unknown receipts. Never mark them sent."""
    import attachments
    if not isinstance(reviewed, list):
        raise ValueError('原会话仍有待交付的消息，请先核对交付状态')
    # cc-open runs on the execution account. Check for a late native receipt
    # before offering a review and again before accepting the user's decision.
    wb.refresh_input_receipts(route, stopped=True)
    base = wb.folder(route)
    with wb.LOCK:
        if any((base/'outbox').glob('*.json')):
            raise ValueError('原会话仍有待交付的消息，请先核对交付状态')
        pending = sorted(wb.awaiting_inputs(route))
        if not pending:
            return
        batch = [(path, wb.read(path, {})) for path in pending[:5]]
        entries = []
        for path, receipt in batch:
            if (receipt.get('session_id') or wb.state(route).get('session_id')) != sid:
                raise ValueError('待核对的消息不属于当前会话，请检查原会话')
            if receipt.get('delivery_state') not in ('uncertain', 'legacy_unverified'):
                raise ValueError('原会话仍有待交付的消息，请先在受管会话核对交付状态')
            message = receipt.get('message', {})
            text = ' '.join(message.get('text', '').split())
            entries.append({'id':path.name, 'preview':text[:120] + ('…' if len(text)>120 else ''),
                            'attachments':len(message.get('attachments', ()))})
        if not reviewed:
            return {'input_review':entries}
        if reviewed != [path.name for path, _ in batch]:
            raise ValueError('待核对的消息已变化，请重新打开会话')
        archive = base/'reviewed-cli'
        archive.mkdir(exist_ok=True)
        for path, receipt in batch:
            for item in receipt.get('message', {}).get('attachments', ()):
                (attachments.path(route, item['id'])/'draft').unlink(missing_ok=True)
            path.replace(archive/path.name)
        if len(pending) > len(batch):
            return {'more_inputs':True}
        wb.update_state(route, input_receipts_pending=False)


def open_session(project, identifier, fresh, rows, cols, *, continuation=None, terminal=None, reviewed_inputs=None):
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
            recovered = (recover_binding(project, identifier, pids, terminal)
                         or parked_binding(project,identifier,pids,terminal))
            if recovered:
                return recovered
            raise ValueError('这条会话正在另一个 Claude 终端运行。织域未找到可接回的终端，请在原终端继续。')
        if terminal:
            raise ValueError('原终端已结束或切换会话，请刷新列表后从历史继续')
        row = None
        if not fresh:
            if any(part.sid!=identifier and active_cli(part.sid)
                   for part in log_parts(project,identifier,history_only=True)):
                raise ValueError('这条会话仍有后台续接任务在运行，无法重复启动，请从原终端接回')
            listing = sessions.catalog(project, refresh=True)
            row = next((r for r in listing['sessions'] if r['session_id'] == identifier), None)
            if not route and not row:
                raise ValueError('当前项目找不到所选会话，请刷新历史')
            pinned = sessions.native_workspace(route) if route else None
            native_cwd = (row or {}).get('cwd') or pinned
            if native_cwd:
                import native_features
                cwd = native_features.validated_workspace(cwd,native_cwd)
                if pinned and str(cwd) != pinned:
                    raise ValueError('原会话工作树已变化，请重新核对')
        if route:
            state = wb.state(route)
            control = remote_session.session_paths({'root':state['remote_root'], 'control_id':state.get('control_id')})[2]
            if ((control/'session.json').exists() and remote_session.alive(control)
                    or remote_session.legacy_session_running(cwd, identifier)):
                raise ValueError('该会话仍在原进程中运行，退出后可从这里接续')
            if any((wb.folder(route)/'outbox').glob('*.json')):
                raise ValueError('原会话仍有待交付的消息，请先核对交付状态')
            if any(wb.awaiting_inputs(route)):
                review = review_stopped_inputs(route, identifier, reviewed_inputs)
                if review:
                    return review
            fresh = bool(state.get('fresh_session') and not sessions.has_conversation(route) and not row)
        cli, prefix = cli_command()
        if not route:
            route = sessions.create(project, identifier, fresh=fresh, native_cwd=str(cwd))
        intent = wb.read(record(route), {})
        run = Path(intent['run']) if intent.get('run') and not intent.get('terminal') else wb.folder(route) / 'terminal-runs' / uuid.uuid4().hex
        run.mkdir(parents=True, exist_ok=True, mode=0o700)
        bridge.save(run/'settings.json', hook_settings(run))
        args = ['--session-id' if fresh else '--resume', identifier, '--settings', str(run/'settings.json')]
        binding = (sessions.route_info(route) or {}).get('weviar_project')
        if binding:
            import weviar_project_session as projects
            binding = {**binding, 'working_directory': str(cwd)}
            context = projects.current(binding)
            extra = projects.native_dirs(context)
            for directory in extra:
                args.extend(['--add-dir',directory])
            # Keep the hook independent of the dashboard process. It checks
            # the binding on every submit, including after a context reset.
            bridge.save(run/'project.json', {'session':identifier, 'binding':binding, 'extra':extra,
                                            'app':str(Path(__file__).resolve().parent)})
        if continuation is not None:
            args.extend(['--',continuation])
        intent = {'route':route,'session':identifier,'run':str(run)}
        if cwd != Path(wb.config(project)['workspace']):
            intent['cwd'] = str(cwd)
        bridge.save(record(route), intent)
        key = launch_key(run)
        value = rpc('cc-open', key, {'program':str(cli),'cwd':str(cwd),'argv':prefix+args,'rows':rows,'cols':cols})
        info = {**intent,'terminal':value['id'],'pid':value['pid']}
        bridge.save(record(route), info)
        return info


def _with_preview(info, value, result):
    """Piggyback the first changed frame. A failed preview never invalidates input."""
    revision = value.get('preview')
    if type(revision) is not int or not isinstance(result,dict) or not result.get('accepted'):
        return result
    try:
        for delay in (0.012,0.018):
            time.sleep(delay)
            frame = rpc('cc-screen',info['terminal'],{'revision':revision})
            if frame.get('ended'):
                break
            if frame.get('screen') is not None:
                if foreground(info['pid']).get('sessionId') == info['session']:
                    frame['prompt_ready'] = prompt_ready(frame['screen'])
                    return {**result,'preview':frame}
                break
    except (RuntimeError,ValueError,OSError,subprocess.SubprocessError):
        pass
    return result


def operate(project, value, *, upload=None):
    route = sessions.resolve(project, value.get('session'), require=True)
    if value.get('action') == 'attachment':
        import attachments
        if upload is None:
            import base64, io
            data = base64.b64decode(value.get('data',''), validate=True)
            upload = io.BytesIO(data), len(data)
        with attachments.terminal_upload(route, value.get('name'), *upload) as publish:
            return _operate(project, route, value, publish)
    return _operate(project, route, value)


def _operate(project, route, value, publish=None):
    with wb.session_start_lock('interactive:' + wb.state(route)['session_id']):
        info = wb.read(record(route), {})
        key = value.get('terminal')
        action = value.get('action')
        if not key or key != info.get('terminal'):
            # Only a screen read may rediscover a binding after a lost /resume response.
            matches = [item for path in binding_paths() if (item:=wb.read(path,{})).get('terminal')==key
                       and item.get('route') and path==record(item['route'])] if key and action=='screen' else []
            if len(matches)!=1 or not bound_foreground(matches[0]) or (
                    wb.state(matches[0]['route']).get('session_id')!=matches[0]['session']):
                if action=='screen':
                    return {'binding_lost':True}
                raise ValueError('终端已更换，请重新打开这条会话')
            info = matches[0]
        actual = current_binding(info)
        if action == 'screen':
            run = Path(info['run'])
            waiting = wb.read(run/'waiting.json', {})
            handled=wb.read(run/'handled.json',{})
            review=bool(handled.get('review') and handled.get('id')==waiting.get('id'))
            if waiting and (waiting.get('id') != run_event(actual,'limit.json').get('id')
                            or waiting.get('id') == handled.get('id') and not review):
                waiting = {}
            frame = rpc('cc-screen', key, {'revision':value.get('revision')})
            if frame.get('screen') is not None:
                frame['prompt_ready'] = prompt_ready(frame['screen'])
            return {**frame,'session':actual['session'],'project':sessions.project_id(actual['route']),
                    'quota_wait':waiting.get('after'),'quota_pending':bool(waiting.get('cursor')),
                    'quota_id':waiting.get('id'),'quota_review':bool(waiting and review),
                    'status':screen_status(actual)}
        if actual['session'] != info['session'] or actual['route'] != route:
            raise ValueError('Claude 已切换会话，请在当前终端中继续')
        if action == 'review-notification':
            return review_notification(actual,value)
        if action == 'message':
            return _with_preview(actual,value,submit_message(actual,value.get('text')))
        if action == 'resize':
            return rpc('cc-size', key, {'rows':value.get('rows'),'cols':value.get('cols')})
        if action == 'attachment':
            write_identity(actual)
            return publish(actual['session'])
        if action == 'cancel-wait':
            run = Path(info['run'])
            failure = run_event(info, 'limit.json')
            if (not failure or value.get('failure_id')!=failure['id']
                    or wb.read(run/'waiting.json',{}).get('id')!=failure['id']):
                raise ValueError('额度等待已变化，请刷新后核对')
            bridge.save(run/'handled.json', {'id':failure['id']})
            return {'cancelled':True}
        if action in ('write','stop'):
            data = value.get('data')
            if action=='write' and (not isinstance(data,str) or not 0<len(data.encode())<=8192):
                raise ValueError('终端输入长度无效')
            write_identity(actual)
            bridge.save(Path(info['run'])/'input.json', {'at':time.time()})
            if action == 'stop':
                return rpc('cc-stop', key)
            return _with_preview(actual,value,rpc('cc-write',key,data.encode()))
        raise ValueError('未知终端操作')


def stream_start(project, value):
    """Only attach to the exact running foreground selected by the browser."""
    sid, key = value['session'], value['terminal']
    frame = operate(project, dict(session=sid, terminal=key, action='screen'))
    route = sessions.resolve(project, sid, require=True)
    info = wb.read(record(route), {})
    if (frame.get('ended') or frame.get('project') != project or frame.get('session') != sid
            or info.get('session') != sid or info.get('terminal') != key or not bound_foreground(info)):
        raise ValueError('终端已变化，请重新接回')
    return frame, info


def stream_terminal(sock, project, value, initial):
    """One TLS owner. A slow write must not block reading already painted frames."""
    from concurrent.futures import ThreadPoolExecutor
    import select

    frame, info = initial
    sid, key = value['session'], value['terminal']
    revision = frame['revision']
    sock.settimeout(10)

    def emit(**packet):
        sock.sendall(json.dumps(packet, ensure_ascii=False, separators=(',', ':')).encode()+b'\n')

    emit(ready=True, frame=frame)
    seq, pending, writing = 0, b'', None
    active_until = 0
    heartbeat = time.monotonic()+10
    with ThreadPoolExecutor(max_workers=1, thread_name_prefix='cc-input') as worker:
        while True:
            now = time.monotonic()
            if writing and writing.done():
                if not writing.result().get('accepted'):
                    return
                emit(ack=seq)
                writing = None
            if now >= heartbeat:
                if not bound_foreground(info) or wb.read(record(info['route']), {}) != info:
                    return
                emit(heartbeat=True)
                heartbeat = now+10
            if not writing and b'\n' in pending:
                line, pending = pending.split(b'\n', 1)
                item = json.loads(line)
                if type(item.get('seq')) is not int or item['seq'] != seq+1:
                    return
                seq += 1
                # Keep the normal lock, identity checks and input receipt for every write.
                writing = worker.submit(operate, project, dict(
                    session=sid, terminal=key, action='write', data=item['data']))
                active_until = now+1.2
            wait = .012 if writing or now < active_until else .15
            if len(pending) >= 65536 and b'\n' not in pending:
                return
            if len(pending) >= 65536:
                time.sleep(wait)
            elif getattr(sock, 'pending', lambda: 0)() or select.select([sock], [], [], wait)[0]:
                data = sock.recv(65536)
                if not data:
                    return
                pending += data
                if not writing:
                    continue
            frame = rpc('cc-screen', key, {'revision': revision})
            if frame.get('ended'):
                return
            if frame.get('screen') is not None:
                if (foreground(info['pid']).get('sessionId') != sid
                        or wb.read(record(info['route']), {}) != info):
                    return
                revision = frame['revision']
                frame['prompt_ready'] = prompt_ready(frame['screen'])
                emit(frame=frame)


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
        return (activity.get('session') == failure['session'] and activity['at'] <= failure['at']
                and wb.read(run/'input.json', {}).get('at', 0) <= failure['at']
                and wb.config(route)['auto_resume_on_limit'])
    def finish():
        bridge.save(run/'handled.json', {'id':failure['id']})
    lock = wb.session_start_lock('interactive:' + info['session'])
    if waiting.get('cursor'):
        attempted=waiting.get('attempted_at') or (run/'waiting.json').stat().st_mtime
        with lock:
            if not current():
                return
            if (wb.read(run/'input.json',{}).get('at',0)>failure['at']
                    or not wb.config(route)['auto_resume_on_limit']):
                finish()
                return
            try:
                if input_confirmed(route,info['session'],waiting['cursor'],waiting['prompt']):
                    finish()
            finally:
                if current() and time.time()>=attempted+github_events.NATIVE_CONFIRM_SECONDS:
                    bridge.save(run/'handled.json', {'id':failure['id'],'review':True})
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
        refreshed = wb.reset_seconds(wb.read(subscription.cache_path(wb.STATE),{}).get('checked_at'))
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
            if failure['session']!=info['session'] or active_cli(failure['session']):
                finish()
                return
        elif not automatic_prompt(info,frame):
            return
        else:
            identity=write_identity(info)
        cursor = input_cursor(info)
        if not current() or not still_waiting():
            return
        # Persist the attempt first. A lost PTY acknowledgement is not permission to retry.
        bridge.save(run/'waiting.json',{**waiting,'cursor':cursor,'prompt':prompt,'attempted_at':time.time()})
        if frame.get('ended'):
            open_session(sessions.project_id(route),failure['session'],False,32,100,continuation=prompt)
        else:
            paste_message(info,prompt,identity,automatic=True)


def notification_text(store, row):
    return message_text(github_events.notification(store.members(row['seq'])))


def notification_ready(info):
    failure = run_event(info,'limit.json')
    if failure and wb.read(Path(info['run'])/'handled.json',{}).get('id')!=failure['id']:
        return False
    return automatic_prompt(info,rpc('cc-screen',info['terminal']))


def notification_binding(route, sid):
    """Keep the watch on its original ID, even when a parent PTY hosts it."""
    if wb.state(route).get('session_id')!=sid:
        return None
    info=wb.read(record(route),{})
    if (info.get('route')==route and info.get('session')==sid and info.get('terminal')
            and foreground(info.get('pid')).get('sessionId')==sid):
        return info
    pids=live_cli_pids(sid)
    if pids:
        return parked_binding(sessions.project_id(route),sid,pids,None)


def linked_watch(info, task_id=None):
    """The UI and queue may span two IDs only for a verified, active handoff."""
    if not task_id and foreground(info.get('pid')).get('parkedJobId'):
        task_id=execution_marker(info,bound_foreground(info)).get('sessionId')
    if task_id and task_id!=info['session']:
        route=sessions.runtime(sessions.project_id(info['route']),task_id)
        if route:
            return route,task_id
    return None,None


def notification_status(route,sid):
    info=wb.read(record(route),{})
    linked=(None,None)
    if info.get('route')==route and info.get('session')==sid:
        linked=linked_watch(info)
    return github_events.Store(wb.STATE).notification_status(route,sid,linked=linked)


def delivery_peer(info, identity, route, sid):
    # Claims are serialized across the two queues sharing this one prompt.
    parent=info['route'],info['session']
    child=linked_watch(info,identity.task_session)
    if (route,sid)==parent:
        return child
    if (route,sid)!=child:
        raise ValueError('GitHub 通知所绑定的后台会话已变化，请重新核对')
    return parent


def review_notification(info, value):
    store = github_events.Store(wb.STATE)
    row = store.review_entry(info['route'],info['session'],value.get('sequence'),value.get('attempt'),
                             linked=linked_watch(info))
    route, sid = row['route'],row['session']
    decision = value.get('decision')
    if decision not in ('retry','skip','check'):
        raise ValueError('无效的通知操作')
    cursor = json.loads(row['native_cursor'])
    try:
        text = notification_text(store,row)
    except ValueError:
        if decision!='skip':
            raise
        text = None
    confirmed = bool(text and input_confirmed(route,sid,cursor,text,notification=True))
    if confirmed or decision!='retry':
        if not store.check_native(row,cursor,confirmed=confirmed,skip=decision=='skip'):
            raise ValueError('通知状态已变化，请刷新后核对')
        return {'status':'sent' if confirmed else 'skipped' if decision=='skip' else 'review'}
    if not notification_ready(info):
        raise ValueError('请等待终端空闲，并确认没有未提交的输入或审批')
    identity = write_identity(info)
    cursor.pop('reason',None)
    attempt=store.begin_native(row['seq'],cursor,retry=row,linked=delivery_peer(info,identity,route,sid))
    if not attempt:
        raise ValueError('通知状态已变化，请刷新后核对')
    # The previous receipt can arrive while checking the prompt or claiming
    # this retry. Complete only this precise claim if that happened.
    claimed={**row,'native_cursor':json.dumps(attempt),'state':'unconfirmed'}
    if input_confirmed(route,sid,attempt,text,notification=True):
        if not store.check_native(claimed,attempt,confirmed=True):
            raise ValueError('通知状态已变化，请刷新后核对')
        return {'status':'sent'}
    paste_message(info,text,identity,automatic=True)
    return {'status':'unconfirmed'}


def offer_native_event(store, row):
    route, sid = row['route'], row['session']
    cursor = json.loads(row['native_cursor']) if row['native_cursor'] else {'source':None,'after':0}
    if row['state']=='sending':
        # A previous managed writer may have stopped between claim and receipt.
        import remote_session
        info=notification_binding(route,sid)
        if not info:
            return
        with wb.session_start_lock('interactive:' + info['session']):
            delivery_peer(info,write_identity(info),route,sid)
            state=wb.state(route)
            if state.get('session_id')!=sid:
                return
            control=remote_session.session_paths({'root':state['remote_root'],'control_id':state.get('control_id')})[2]
            if remote_session.alive(control):
                return
            key=github_events.message_id(row)
            confirmed=False
            try:
                receipt=wb.rpc(route,'message_status',ids=[key])['messages'].get(key,{})
                confirmed=receipt.get('delivery_state')=='confirmed' and receipt.get('session_id')==sid
                if not confirmed:
                    confirmed=input_confirmed(route,sid,cursor,notification_text(store,row),notification=True)
            finally:
                store.check_native(row,cursor,confirmed=confirmed,reason='原受管会话投递未确认，请先核对记录')
        return
    try:
        text = notification_text(store,row)
    except ValueError as exc:
        store.check_native(row,cursor,reason=str(exc))
        return
    if row['state'] in ('unconfirmed','review'):
        confirmed = False
        try:
            confirmed = input_confirmed(route,sid,cursor,text,notification=True)
        finally:
            # Trouble reading one log must not keep its queue blocked forever.
            store.check_native(row,cursor,confirmed=confirmed)
        return
    info=notification_binding(route,sid)
    if not info:
        return
    with wb.session_start_lock('interactive:' + info['session']):
        if not notification_ready(info):
            return
        identity=write_identity(info)
        linked=delivery_peer(info,identity,route,sid)
        if store.begin_native(row['seq'],input_cursor(row),linked=linked):
            # The claim may have gathered further events that were waiting.
            paste_message(info,notification_text(store,row),identity,automatic=True)


def monitor():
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
                    except Exception as exc:
                        print(f"GitHub 通知 #{row.get('seq')}：{type(exc).__name__}",file=sys.stderr,flush=True)
            except Exception as exc:
                print('GitHub 监听队列：'+type(exc).__name__,file=sys.stderr,flush=True)
            time.sleep(1)
    def poll():
        while True:
            try:
                paths=binding_paths()
                update=cli_update()
            except Exception as exc:
                print('额度续接列表：'+type(exc).__name__,file=sys.stderr,flush=True)
                paths=()
            for path in paths:
                try:
                    info = wb.read(path,{})
                    if info.get('terminal'):
                        resume_limit(info['route'], info)
                        apply_cli_update(info,update)
                except Exception as exc:
                    print(f'会话维护 {path.parent.name}：{type(exc).__name__}',file=sys.stderr,flush=True)
            time.sleep(15)
    threading.Thread(target=poll, name='claude-terminal-quota', daemon=True).start()
    threading.Thread(target=events, name='claude-terminal-github', daemon=True).start()


if __name__ == '__main__' and len(sys.argv) == 3 and sys.argv[1] == 'hook':
    hook(Path(sys.argv[2]), json.load(sys.stdin))
