"""Remote native session helpers. Session files are handled by the official SDK."""
import codecs
import dataclasses
from functools import lru_cache
from http.client import HTTPConnection, HTTPException
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import time
import uuid

SDK_DIRECTORY = str(Path.home() / '.local/share/claude-workbench/sdk')


def sdk():
    if SDK_DIRECTORY in sys.path and SDK_DIRECTORY in sys.path_importer_cache and sys.path_importer_cache[SDK_DIRECTORY] is None:
        # A running dashboard may have probed before the SDK was installed.
        sys.path_importer_cache.pop(SDK_DIRECTORY, None)
    if SDK_DIRECTORY not in sys.path:
        sys.path.insert(0, SDK_DIRECTORY)
    if os.name == 'nt':
        # The embedded Python ignores .pth files. Resolve pywin32's private
        # paths without executing arbitrary .pth directives.
        for relative in ('win32', 'win32/lib', 'pythonwin'):
            path = Path(SDK_DIRECTORY) / relative
            if path.is_dir() and str(path) not in sys.path:
                sys.path.insert(1, str(path))
    try:
        if os.name == 'nt' and (Path(SDK_DIRECTORY) / 'win32/lib/pywin32_bootstrap.py').is_file():
            __import__('pywin32_bootstrap')
        import claude_agent_sdk
        if not all(callable(getattr(claude_agent_sdk, name, None)) for name in ('list_sessions', 'get_session_messages')):
            raise ImportError('SDK 缺少原生会话读取接口')
    except (ImportError, OSError) as error:
        raise ModuleNotFoundError('原生历史需要在控制台 Python 中安装支持会话读取的 claude-agent-sdk。',
                                  name='claude_agent_sdk') from error
    return claude_agent_sdk


def session_capabilities():
    try:
        api = sdk()
    except ModuleNotFoundError:
        api = None
    return {'native_history': api is not None,
            'native_rename': callable(getattr(api, 'rename_session', None)),
            'native_fork': callable(getattr(api, 'fork_session', None))}


def plain(value):
    return dataclasses.asdict(value) if dataclasses.is_dataclass(value) else vars(value)


def native_notice(row, text):
    """None is human input. Empty string is an internal record with no UI row."""
    if row.get('isCompactSummary'):
        return '上下文已压缩'
    origin = row.get('origin')
    kind = origin.get('kind') if isinstance(origin,dict) else None
    if kind == 'task-notification' or (not kind and text.startswith('<task-notification>')
            and '<task-id>' in text and text.rstrip().endswith('</task-notification>')):
        status = re.search(r'<status>(\w+)</status>',text)
        if status:
            return {'completed':'', 'failed':'后台任务失败', 'killed':'后台任务已停止'}.get(status[1],'后台任务状态已更新')
        if 'cannot follow' in text:
            return '暂时无法跟踪后台任务，Claude 会继续检查'
        return '后台任务状态已更新'
    if kind == 'human':
        return None
    if row.get('isVisibleInTranscriptOnly') or text.startswith('<local-command-caveat>'):
        return ''
    if re.fullmatch(r'<command-name>/[^<]+</command-name>\s*<command-message>.*?</command-message>'
                    r'(?:\s*<command-args>.*?</command-args>)?\s*',text,re.S):
        return ''
    result = re.fullmatch(r'<local-command-(stdout|stderr)>(.*?)</local-command-\1>\s*',text,re.S)
    if result:
        value = result[2].strip()
        if result[1]=='stderr':
            return '命令执行出错，请查看原生交互'
        model = re.match(r'Set model to \x60([^\x60\n]{1,80})\x60',value)
        if model:
            return '模型已切换为 '+model[1]
        effort = re.match(r'Set effort level to (\w+)',value)
        if effort:
            level = effort[1]
            return '思考强度已设为 '+{'low':'低','medium':'中','high':'高','xhigh':'更高','max':'最高'}.get(level,level)
        return ''
    return None


def _transcript_entry(path, info):
    # An atomic replacement can preserve both size and modification time.
    return _transcript_metadata(path, info.st_mtime_ns, info.st_size, info.st_dev, info.st_ino)


@lru_cache(maxsize=4096)
def _transcript_metadata(path, modified, size, _device, _inode):
    """Read only native project metadata when the optional SDK is unavailable."""
    identifier = path.stem
    try:
        uuid.UUID(identifier)
    except ValueError:
        return None
    cwd = prompt = title = None
    with path.open('rb') as stream:
        for raw in stream:
            try:
                item = json.loads(raw)
            except (ValueError, RecursionError):
                continue
            if not isinstance(item, dict) or item.get('sessionId') != identifier or item.get('isSidechain'):
                continue
            if isinstance(item.get('cwd'),str) and '\0' not in item['cwd'] and Path(item['cwd']).is_absolute():
                cwd = cwd or item['cwd']
            if item.get('type') == 'custom-title':
                if isinstance(item.get('customTitle'),str):
                    title = item['customTitle']
            if prompt is None and item.get('type') == 'user' and not item.get('isMeta'):
                message = item.get('message')
                content = message.get('content') if isinstance(message,dict) else None
                if isinstance(content, list):
                    content = ' '.join(b['text'] for b in content if isinstance(b,dict) and b.get('type') == 'text'
                                       and isinstance(b.get('text'),str)) or '附件'
                if isinstance(content, str) and native_notice(item,content) is None:
                    prompt = content[:160]
            if cwd and prompt is not None:
                break
        stream.seek(max(0, size - 131072))
        if stream.tell():
            stream.readline(131072)
        for raw in stream:
            if b'"custom-title"' not in raw:
                continue
            try:
                item = json.loads(raw)
            except (ValueError, RecursionError):
                continue
            if isinstance(item,dict) and item.get('type') == 'custom-title' and item.get('sessionId') == identifier:
                if isinstance(item.get('customTitle'),str):
                    title = item['customTitle']
    if cwd and prompt is not None:
        return {'session_id':identifier,'cwd':cwd,'first_prompt':prompt,'custom_title':title,
                'last_modified':modified//1_000_000,'has_messages':True}


def _project_directories(project):
    directories = None
    if project is not None:
        directories = {Path(project).resolve()}
        if (Path(project)/'.git').exists():
            try:
                trees = subprocess.run(['git','--no-optional-locks','-C',str(project),'worktree','list','--porcelain','-z'],
                                       capture_output=True, check=True, timeout=3)
                directories.update(Path(os.fsdecode(item[9:])).resolve() for item in trees.stdout.split(b'\0')
                                   if item.startswith(b'worktree '))
            except (OSError,subprocess.SubprocessError):
                pass
    return directories


def validated_workspace(project, cwd):
    target=Path(cwd)
    if target.is_absolute() and target.is_dir():
        resolved=target.resolve()
        if resolved==Path(project).resolve() or resolved in _project_directories(project):
            return resolved
    raise ValueError('会话目录已不可用或不属于当前项目，请重新核对工作树')


def _transcript_root():
    return Path(os.environ.get('CLAUDE_CONFIG_DIR') or Path.home()/'.claude')/'projects'


def transcript_sessions(project=None):
    root = _transcript_root()
    directories = _project_directories(project)
    rows = []
    for path in root.glob('*/*.jsonl'):
        try:
            row = _transcript_entry(path, path.stat())
            if row and (directories is None or Path(row['cwd']).resolve() in directories):
                rows.append(dict(row))
        except (OSError, RuntimeError):
            continue
    return rows


def project_transcript(project, identifier):
    """Locate only the main log owned by this project or one of its worktrees."""
    identifier = str(uuid.UUID(identifier))
    for path in _transcript_root().glob('*/' + identifier + '.jsonl'):
        try:
            info = path.lstat()
        except FileNotFoundError:
            continue
        if not stat.S_ISREG(info.st_mode) or path.parent.is_symlink():
            continue
        entry = _transcript_entry(path, info)
        if entry:
            if entry['cwd'] == str(project):
                return path
            cwd = Path(entry['cwd']).resolve()
            if cwd == project.resolve() or cwd in _project_directories(project):
                return path
    return None


def session_workspaces():
    workspaces = {}
    try:
        directories = [getattr(s,'cwd',None) for s in sdk().list_sessions(include_worktrees=False)]
    except ModuleNotFoundError:
        if not os.environ.get('WEVIA_CLAUDE_STATE'):
            raise
        directories = [r['cwd'] for r in transcript_sessions()]
    for cwd in directories:
        if not cwd:
            continue
        path = Path(cwd)
        if path.is_absolute() and path.is_dir():
            workspaces[path.resolve()] = None
    return tuple(workspaces)


def session_operation(project, request):
    action = request['action']
    try:
        api = sdk()
    except ModuleNotFoundError:
        if action == 'list' and os.environ.get('WEVIA_CLAUDE_STATE'):
            return {'sessions':transcript_sessions(project)}
        raise
    directory = str(project)
    if action == 'list':
        rows=[]
        for row in api.list_sessions(directory=directory,include_worktrees=bool(os.environ.get('WEVIA_CLAUDE_STATE'))):
            value=plain(row)
            # Official message reads distinguish metadata-only transcripts from
            # image-only conversations, whose first text prompt may be absent.
            value['has_messages']=bool(value.get('first_prompt')) or bool(api.get_session_messages(
                row.session_id,directory=getattr(row, 'cwd', None) or directory,offset=0,limit=1))
            rows.append(value)
        return {'sessions':rows}
    identifier = str(uuid.UUID(request['session_id']))
    # Scope mutations and reads to this project's native store, including when
    # SDK versions implement a global lookup fallback for a missing session.
    owner = next((row for row in api.list_sessions(directory=directory, include_worktrees=bool(os.environ.get('WEVIA_CLAUDE_STATE')))
                  if row.session_id == identifier), None)
    if owner is None:
        raise ValueError('此项目中没有找到原生会话')
    cwd = getattr(owner, 'cwd', None)
    location = {}
    if cwd and os.environ.get('WEVIA_CLAUDE_STATE'):
        location['cwd'] = str(validated_workspace(project, cwd))
    directory = location.get('cwd') or cwd or directory
    if action in ('rename', 'fork') and not callable(getattr(api, action + '_session', None)):
        raise ValueError(f'当前 Claude Agent SDK 缺少 {action}_session 接口。')
    if action == 'rename':
        title = request.get('title')
        if not isinstance(title, str) or not title.strip():
            raise ValueError('请输入会话名称')
        api.rename_session(identifier, title, directory=directory)
        return {'renamed': True}
    if action == 'fork':
        point = request.get('message_id') or None
        if point:
            point = str(uuid.UUID(point))
        result = api.fork_session(identifier, directory=directory, up_to_message_id=point, title=request.get('title') or None)
        return {'session_id': result.session_id, **location}
    if action in ('history', 'tool'):
        offset, limit = request.get('offset', 0), request.get('limit', 100)
        if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 500:
            raise ValueError('历史分页参数无效')
        if action == 'history':
            records = api.get_session_messages(identifier, directory=directory, offset=offset, limit=limit + 1)
            return {**location, 'messages': [plain(row) for row in records[:limit]], 'offset': offset,
                    'next_offset': offset + min(len(records), limit), 'more': len(records) > limit}
        tool = None
        for message in api.get_session_messages(identifier, directory=directory):
            content = message.message.get('content', [])
            for block in content if isinstance(content, list) else []:
                if block.get('type') == 'tool_use' and block.get('id') == request['tool_id']:
                    tool = {'tool_use_id': block['id'], 'name': block['name'], 'input': block.get('input', {}),
                            'session_id': identifier, 'native_uuid': message.uuid, 'status': 'unknown', 'output': None}
                elif block.get('type') == 'tool_result' and block.get('tool_use_id') == request['tool_id'] and tool:
                    tool.update(output=block.get('content'), status='failed' if block.get('is_error') else 'completed')
        if not tool:
            raise ValueError('原生历史中没有找到该工具调用')
        return tool
    raise ValueError('未知的原生会话操作')


def control_roundtrip(control, request, session_id=None, timeout=18, *, expected_generation=None):
    state = json.loads((control / 'session.json').read_text())
    if ((session_id and state.get('session_id') != session_id)
            or (expected_generation and state.get('generation') != expected_generation)):
        raise ValueError('运行中的会话已变化，请重新选择')
    identifier = str(uuid.uuid4())
    log = control / 'stream.jsonl'
    offset = log.stat().st_size if log.exists() else 0
    inbox = control / 'native-inbox'
    inbox.mkdir(exist_ok=True)
    payload = {'generation': state['generation'], 'wire': {'type': 'control_request', 'request_id': identifier, 'request': request}}
    if request.get('subtype')=='set_permission_mode':
        payload['permission_mode']=request['mode']
    temporary = inbox / (identifier + '.tmp')
    temporary.write_text(json.dumps(payload, ensure_ascii=False))
    temporary.replace(inbox / (identifier + '.json'))
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if log.exists():
            with log.open('rb') as stream:
                stream.seek(offset)
                for line in stream:
                    if not line.endswith(b'\n'):
                        break
                    offset = stream.tell()
                    try:
                        value = json.loads(line)
                    except ValueError:
                        continue
                    response = value.get('response', {})
                    if value.get('type') == 'control_response' and response.get('request_id') == identifier:
                        if response.get('subtype') == 'error' or response.get('error'):
                            raise ValueError(response.get('error') or 'CLI 未接受原生控制请求')
                        return response.get('response', {})
        time.sleep(.1)
    raise ValueError('原生控制请求尚未返回；请求编号 ' + identifier)


def failed_workbench(servers):
    return any(server.get('name') == 'workbench' and server.get('status') in ('failed', 'disconnected')
               for server in servers)


def workbench_forward_ready(control):
    try:
        server = json.loads((control / 'mcp.json').read_text())['mcpServers']['workbench']
        match = re.fullmatch(r'http://127\.0\.0\.1:18866(/mcp/[a-z0-9][a-z0-9_-]{0,63})', server['url'])
        if not match:
            return False
        connection = HTTPConnection('127.0.0.1', 18866, timeout=2)
        try:
            connection.request('POST', match[1], json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': 'server/discover'}),
                               {'Content-Type': 'application/json', 'Authorization': server['headers']['Authorization']})
            response = connection.getresponse()
            if response.status != 200:
                return False
            result = json.loads(response.read(65536))['result']['_meta']['io.modelcontextprotocol/serverInfo']
            return result['name'] == 'project-workbench'
        finally:
            connection.close()
    except (OSError, ValueError, TypeError, KeyError, HTTPException):
        return False


def recover_workbench_mcp(control, session, generation):
    def idle_session():
        state = json.loads((control / 'session.json').read_text())
        return (state.get('session_id'), state.get('generation'), state.get('phase')) == (session, generation, 'idle')

    if not session or not generation or not idle_session() or not workbench_forward_ready(control):
        return {}

    identity = {'session_id': session, 'expected_generation': generation}
    status = control_roundtrip(control, {'subtype': 'mcp_status'}, timeout=4, **identity)
    if not failed_workbench(status.get('mcpServers', [])) or not idle_session():
        return status
    control_roundtrip(control, {'subtype': 'mcp_reconnect', 'serverName': 'workbench'}, timeout=8, **identity)
    return control_roundtrip(control, {'subtype': 'mcp_status'}, timeout=4, **identity)


def node_mcp_revision(control, port):
    """Probe only the configured, authenticated node session endpoint."""
    import wevia_loopback
    try:
        if type(port) is not int or not 1 <= port <= 65535:
            return None
        server = json.loads((control / 'mcp.json').read_text())['mcpServers']['wevia']
        match = re.fullmatch(r'http://127\.0\.0\.1:' + str(port) + r'(/mcp/[a-z0-9][a-z0-9_-]{0,63})', server['url'])
        auth = server['headers']['Authorization']
        if not match or not isinstance(auth,str) or not auth.startswith('Bearer ') or len(auth)<=7:
            return None
        connection = HTTPConnection('127.0.0.1',port,timeout=2)
        try:
            wevia_loopback.connect_owned(connection)
            connection.request('POST',match[1],json.dumps({'jsonrpc':'2.0','id':1,'method':'server/discover'}),
                               {'Content-Type':'application/json','Authorization':auth})
            response = connection.getresponse()
            if response.status != 200:
                return None
            result = json.loads(response.read(65536))['result']
            meta = result['_meta']
            revision = meta.get('wevia/toolsetRevision')
            if (meta['io.modelcontextprotocol/serverInfo']['name'] == 'wevia'
                    and isinstance(result['capabilities']['tools'],dict)
                    and isinstance(revision,str) and re.fullmatch(r'[0-9a-f]{64}',revision)):
                return revision
            return None
        finally:
            connection.close()
    except (OSError,ValueError,TypeError,KeyError,HTTPException):
        return None


def recover_node_mcp(control, session, generation, port, known_revision=None):
    """Reconnect only the node-owned wevia MCP in the original idle worker."""
    def idle_session():
        state = json.loads((control/'session.json').read_text())
        return (state.get('session_id'),state.get('generation'),state.get('phase')) == (session,generation,'idle')

    if not session or not generation or not idle_session():
        return {}
    revision = node_mcp_revision(control,port)
    if not revision or not idle_session():
        return {}
    identity = {'session_id':session,'expected_generation':generation}
    status = control_roundtrip(control,{'subtype':'mcp_status'},timeout=4,**identity)
    server = next((row for row in status.get('mcpServers',[]) if row.get('name')=='wevia'),None)
    connected = server is not None and server.get('status')=='connected'
    needs_reconnect = (server is None or server.get('status') in ('failed','disconnected')
                       or (connected and known_revision!=revision))
    if not idle_session():
        return {}
    if not needs_reconnect:
        return {**status,'wevia_toolset_revision':revision if connected else None}
    control_roundtrip(control,{'subtype':'mcp_reconnect','serverName':'wevia'},timeout=8,**identity)
    status = control_roundtrip(control,{'subtype':'mcp_status'},timeout=4,**identity)
    if not idle_session():
        return {}
    connected = any(row.get('name')=='wevia' and row.get('status')=='connected' for row in status.get('mcpServers',[]))
    # Do not acknowledge a revision that changed again while reconnecting.
    if connected and node_mcp_revision(control,port)==revision:
        return {**status,'wevia_toolset_revision':revision,'wevia_reconnected':True}
    return {**status,'wevia_toolset_revision':None}


def task_output(project, session_id, task_id, offset=0, max_bytes=16000):
    str(uuid.UUID(session_id))
    if not isinstance(task_id, str) or not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]{0,63}', task_id):
        raise ValueError('无效的原生任务 ID')
    if type(offset) is not int or offset < 0 or type(max_bytes) is not int or not 4 <= max_bytes <= 65536:
        raise ValueError('日志分页参数无效')
    # Native task paths use a single encoded workspace directory, including on Windows.
    names = [re.sub(r'[^A-Za-z0-9]', '-', str(project))]
    original = str(project).replace('/', '-')
    if original not in names and Path(original).name == original:
        names.append(original)
    temp_roots = [Path(tempfile.gettempdir())]
    if sys.platform != 'win32' and temp_roots[0] != Path('/tmp'):
        temp_roots.append(Path('/tmp'))
    bases = [base for temp in temp_roots for base in temp.glob('claude-*') if not base.is_symlink()]
    paths = (base / name / subdir / 'tasks' / (task_id + '.output')
             for subdir in (session_id, '') for base in bases for name in names)
    file = next((path for path in paths if path.is_file() and not path.is_symlink()), None)
    if file is None:
        return {'text': '', 'offset': offset, 'next_offset': offset, 'eof': True, 'available': False}
    with file.open('rb') as stream:
        stream.seek(offset)
        raw = stream.read(max_bytes)
        end = stream.tell()
        size = stream.seek(0, 2)
    decoder = codecs.getincrementaldecoder('utf-8')(errors='replace')
    value = decoder.decode(raw, final=end >= size)
    next_offset = end - len(decoder.getstate()[0])
    return {'text': value, 'offset': offset, 'next_offset': next_offset,
            'eof': next_offset >= size, 'available': True}
