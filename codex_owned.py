"""Session ticket adapter for execution-account-owned Codex tasks.

Only the original Claude route's reference and handoff receipts live here.
The execution device owns status, native responses and output. Old local
task directories remain readable by codex_tasks' original implementation.
"""
import base64
import codecs
import copy
from collections import OrderedDict
from http.client import HTTPConnection, HTTPException
import threading
import json
import os
import re
import time
import uuid

import bridge
import codex_questions
import workbench as wb


def enabled():
    return bool(wb.NODE_STATE and os.environ.get('WEVIA_CODEX_OWNER') == '1')


def owner_port():
    return int(os.environ.get('WEVIA_LOOPBACK_PORT', '18769')) if enabled() else None


def tool_schema(tool):
    if not enabled():
        return tool
    tool = copy.deepcopy(tool)
    tool['inputSchema']['properties']['request_id'] = {
        'type': 'string', 'description': '可选24位小写十六进制提交ID；重试同一派单须复用。'}
    tool['description'] += ' 新派单由实际执行节点持有，断开控制节点不会停止已接收的轮次。'
    return tool


def mcp(name, arguments, *, timeout=75):
    from wevia_loopback import connect_owned
    port = int(os.environ.get('WEVIA_LOOPBACK_PORT', '18769'))
    request = {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
               'params': {'name': name, 'arguments': arguments}}
    conn = HTTPConnection('127.0.0.1', port, timeout=timeout)
    try:
        connect_owned(conn)
        conn.request('POST', '/mcp', json.dumps(request, ensure_ascii=False).encode('utf-8'),
                     {'Content-Type': 'application/json'})
        response = conn.getresponse()
        if response.status != 200:
            raise ValueError(f'节点请求失败：HTTP {response.status}')
        result = json.load(response)
    except HTTPException as error:
        raise OSError(f'未收到完整节点响应：{error}') from error
    finally:
        conn.close()
    if 'error' in result:
        raise ValueError(result['error'].get('message', '节点请求失败'))
    data = result['result']
    if data.get('isError'):
        raise ValueError(data.get('structuredContent', {}).get('error', '节点能力请求失败'))
    return data['structuredContent']


def capability(id, arguments):
    return mcp('call_capability', {'id': id, 'arguments': arguments})


def pointer(target):
    record = wb.read(target / 'status.json', {})
    ref = record.get('owner_ref')
    if isinstance(ref, dict):
        return record
    return None


def binding(ref):
    row = mcp('get_device_status', {'device': ref['owner_device']})
    if row.get('ssh_account') != ref['owner_account']:
        raise ValueError('实际配对账户已变化，请选择原执行账户')
    return {} if row.get('local') else {'connection': row['connection']}


def submit(route, options, task_id):
    # Resolve the original selected account via the new node API. Do not
    # silently switch back to the caller-owned relay if a node is unavailable.
    device = options.get('execution_device')
    row = mcp('get_device_status', {'device': device['id'] if device else 'local'})
    if device and (row.get('ssh_account') != device['account'] or not row.get('paired')):
        raise ValueError('接单设备配对账户已变化')
    if 'agent.codex.owned.v1' not in row.get('capabilities', []):
        raise ValueError('接单节点尚不支持执行节点持有任务，请更新节点')
    if not row.get('ssh_account'):
        raise ValueError('无法确认执行账户')
    ref = {'kind': 'codex', 'owner_device': row['id'], 'owner_account': row['ssh_account']}
    allowed = ('task', 'workspace', 'worktree', 'cwd', 'write', 'model', 'reasoning_effort',
               'review', 'images', 'output_schema', 'ephemeral', 'web_search',
               'skip_git_repo_check', 'expect_head')
    params = {k: options[k] for k in allowed if options.get(k) is not None}
    params.update(device=row['id'], project=wb.sessions.project_id(route))
    if not device:
        # request_options has already resolved a local worktree to its root.
        params.pop('worktree', None)
    if not row.get('local'):
        params['connection'] = row['connection']
    if options.get('source_thread'):
        import codex_tasks
        source = options['session']
        prior = pointer(codex_tasks.path(route, source['task_id']))
        if prior:
            if any(prior['owner_ref'][k] != ref[k] for k in ('owner_device', 'owner_account')):
                raise ValueError('续接与分叉必须使用原任务执行账户')
            params['session'] = {'action': source['action'], 'task_id': prior['owner_ref']['id']}
            for k in ('workspace', 'worktree', 'cwd'):
                params.pop(k, None)
        else:
            params['session'] = {'action': source['action'], 'thread_id': options['source_thread']}
            if options.get('previous_checkout'):
                params['workspace'] = options['previous_checkout']
                params.pop('worktree', None)
            if options.get('previous_cwd'):
                params['cwd'] = options['previous_cwd']
    target = wb.runtime_folder(route) / 'codex-tasks' / task_id
    target.mkdir(mode=0o700, parents=True, exist_ok=True)
    if target.is_symlink():
        raise ValueError('无效的 Codex 任务目录')
    with wb.job_lock(target):
        previous = wb.read(target / 'status.json', {})
        session = wb.state(route)['session_id']
        if previous:
            original = previous.get('owner_ref') or {}
            if (previous.get('caller_session_id') != session or
                    any(original.get(k) != v for k, v in ref.items())):
                raise ValueError('同一派单ID已用于不同请求')
            ref['id'] = original['id']
        else:
            # The caller's retry key is local to its authenticated ticket
            # namespace. Reserve an independent key at the execution account.
            ref['id'] = 'codex_' + uuid.uuid4().hex[:24]
        params['request_id'] = ref['id'][6:]
        saved = wb.read(target / 'owner-submission.json', {}) if previous else {}
        if not device and 'worktree' in saved and saved['worktree'] == options.get('worktree'):
            # A pre-upgrade receipt includes the original local hint.
            params['worktree'] = saved['worktree']
        immutable = {k: v for k, v in params.items() if k != 'connection'}
        if previous:
            if saved != immutable:
                raise ValueError('同一派单ID已用于不同请求')
        else:
            bridge.save(target / 'request.json', {**options, 'project': params['project']})
            bridge.save(target / 'owner-submission.json', immutable)
            bridge.save(target / 'status.json', {'id': task_id, 'name': row['name'] + ' · Codex',
                         'status': 'working', 'stage': '等待执行节点确认', 'created_at': wb.now(),
                         'updated_at': wb.now(), 'caller_session_id': session,
                         'owner_ref': ref, **({'execution_device': device} if device else {})})
    try:
        result = capability('agent.codex.submit', params)
        if result['task'] != ref:
            raise ValueError('执行节点返回的任务身份不匹配')
    except (OSError, ValueError, KeyError, RuntimeError) as error:
        # A request may already have reached the owning account. Keep the
        # reference and make the uncertainty explicit; do not replay it here.
        raise ValueError(f'派单结果未确认：{error}；保留原任务 {task_id}，使用原 ID 查询，不要重新派单') from error
    return response(target, result['record'], creation=True)


def read_record(target, *, timeout=75):
    local = pointer(target)
    if local is None:
        raise ValueError('当前会话中没有此执行节点任务')
    try:
        result = mcp('get_task', {'task': local['owner_ref']}, timeout=timeout)
        if result['task'] != local['owner_ref']:
            raise ValueError('执行节点返回的任务身份不匹配')
        record = {**result['record'], 'execution_device': local.get('execution_device'),
                  'caller_session_id': local['caller_session_id'], 'owner_ref': local['owner_ref']}
        if record['status'] in ('completed', 'cancelled', 'failed'):
            # This is only a monotone observation for avoiding idle UI polls.
            # Never copy task status/result/output files back to the caller.
            (target / 'owner-terminal-observed').touch()
        return record
    except (OSError, ValueError, KeyError, RuntimeError) as error:
        return {**local, 'status': 'working', 'phase': 'unknown', 'pending': [],
                'stage': f'执行节点状态待确认：{error}'}


def response(target, record, creation=False):
    value = wb.task_response(record, creation=creation)
    value['taskId'] = target.name
    # The first content item in a completed worker result identifies the
    # task to use for resume, output and questions in this Claude session.
    if record['id'] != target.name and record.get('status') == 'completed':
        content = value.get('result', {}).get('content', [])
        if content and content[0].get('type') == 'text':
            try:
                summary = json.loads(content[0]['text'])
            except ValueError:
                summary = None
            if isinstance(summary, dict) and summary.get('task_id') == record['id']:
                summary['task_id'] = target.name
                value['result'] = {**value['result'], 'content': [
                    {**content[0], 'text': json.dumps(summary, ensure_ascii=False)}, *content[1:]]}
    value['owner_ref'] = pointer(target)['owner_ref']
    if record.get('phase') == 'unknown':
        value['statusMessage'] = record.get('message') or record.get('stage') or '执行状态未知，请查询原任务'
    return value


def status(target):
    return response(target, read_record(target))


def ticket(target, stage, identifier, creation=False):
    record = read_record(target)
    result = response(target, record, creation)
    result.update(taskId=identifier)
    with codex_questions.locked(target):
        handoff = target / ('handoff-' + stage + '.json')
        question = wb.read(handoff)
        if question is None and record['status'] == 'working' and not creation:
            pending = record.get('pending', [])
            question = next((q for q in pending if not codex_questions.dashboard_only(q)), None)
            if question:
                issued = target / ('issued-' + question['id'] + '.json')
                if not issued.is_file():
                    bridge.save(issued, {'id': question['id']})
                bridge.save(handoff, question)
            elif pending:
                result['statusMessage'] = 'Codex 有待审批或私密问题，请在协作台处理，或使用明确授权的 respond_to_task'
        if question:
            payload = {'state': 'question', 'task_id': target.name, 'request_id': question['id'],
                       'questions': question['questions']}
            result.pop('error', None)
            result.update(status='completed', statusMessage='Codex 已提出问题',
                          result={'resultType':'complete','isError':False,
                                  'content':[{'type':'text','text':json.dumps(payload,ensure_ascii=False)}]})
    return result


def respond(target, identifier, answers, *, mcp_ticket=False):
    if not isinstance(identifier, str) or not re.fullmatch(r'[0-9a-f]{32}', identifier):
        raise ValueError('无效的 Codex 问题 ID')
    if mcp_ticket:
        with codex_questions.locked(target):
            issued = target / ('issued-' + identifier + '.json')
            if not issued.is_file():
                raise ValueError('当前会话中没有已发出的 Codex 提问')
            receipt = wb.read(issued, {})
            key = codex_questions.answer_key(answers)
            if receipt.get('answer_key') not in (None, key):
                raise ValueError('该提问已有其他回答')
    ref = pointer(target)['owner_ref']
    mcp('respond_to_task', {'task': ref, 'request_id': identifier, 'answers': answers, **binding(ref)})
    if mcp_ticket:
        # Only a confirmed valid answer consumes the local handoff. The owner
        # also persists its idempotent receipt when a response is lost.
        with codex_questions.locked(target):
            bridge.save(issued, {'id': identifier, 'answer_key': key})
    with _QUESTION_LOCK:
        _QUESTION_CACHE.pop(target, None)


def cancel(target):
    ref = pointer(target)['owner_ref']
    mcp('cancel_task', {'task': ref, **binding(ref)})
    with _QUESTION_LOCK:
        _QUESTION_CACHE.pop(target, None)


def output(target, arguments):
    ref = pointer(target)['owner_ref']
    offset = arguments.get('offset', 0)
    limit = arguments.get('max_bytes', 16000)
    stream = arguments.get('stream', 'result')
    if type(offset) is not int or offset < 0 or type(limit) is not int or not 4 <= limit <= 65536:
        raise ValueError('日志 offset 必须非负，max_bytes 必须在 4 到 65536 之间')
    params = {'task': ref, 'stream': stream, 'offset': offset, 'limit': limit, 'format': 'base64'}
    try:
        value = mcp('get_task_output', params)
    except ValueError as problem:
        if not offset or '输出位置超出已有内容' not in str(problem):
            raise
        # Legacy get_codex_output clamps a cursor past EOF, including for a
        # stream not created yet. The ordinary owner API rejects this cursor.
        first = mcp('get_task_output', {**params, 'offset': 0, 'limit': 1})
        if offset <= first['size']:
            value = mcp('get_task_output', params)
        else:
            return {'task_id': target.name, 'stream': stream, 'status': first['status'],
                    'text': '', 'offset': first['size'], 'next_offset': first['size'],
                    'total_bytes': first['size'], 'eof': True}
    raw = base64.b64decode(value['data'])
    start = 0
    while start < len(raw) and raw[start] & 0xc0 == 0x80:
        start += 1
    decoder = codecs.getincrementaldecoder('utf-8')(errors='replace')
    text = decoder.decode(raw[start:], final=not value['more'])
    next_offset = value['next_offset'] - len(decoder.getstate()[0])
    return {'task_id':target.name,'stream':stream,'status':value['status'],
            'text':text,'offset':value['offset']+start,'next_offset':next_offset,
            'total_bytes':value['size'],'eof':next_offset>=value['size']}


# Session views are frequent. An offline execution device must not stall the
# entire Claude conversation snapshot. At most four short polls run in parallel,
# and only active references are refreshed on demand by an existing view.
_QUESTION_LOCK = threading.Lock()
_QUESTION_CACHE = OrderedDict()
_QUESTION_ACTIVE = set()
_QUESTION_CURSOR = OrderedDict()


def poll_questions(route, target):
    try:
        row = read_record(target, timeout=8)
        pending = row.get('pending', [])
        with _QUESTION_LOCK:
            old = _QUESTION_CACHE.get(target, (0, []))[1]
            _QUESTION_CACHE[target] = (time.monotonic(), pending)
            _QUESTION_CACHE.move_to_end(target)
            while len(_QUESTION_CACHE) > 128:
                _QUESTION_CACHE.popitem(last=False)
        if pending != old:
            wb.live.notify(route)
    finally:
        with _QUESTION_LOCK:
            _QUESTION_ACTIVE.discard(target)


def questions_for(route):
    session = wb.state(route).get('session_id')
    base = wb.runtime_folder(route) / 'codex-tasks'
    result = []
    targets = {}
    for target in base.glob('codex_*'):
        if not target.is_dir() or target.is_symlink() or (target / 'owner-terminal-observed').exists():
            continue
        local = pointer(target)
        if not local or local.get('caller_session_id') != session:
            continue
        targets[target] = local
    with _QUESTION_LOCK:
        now = time.monotonic()
        due = [target for target in targets if target not in _QUESTION_ACTIVE and
               now - _QUESTION_CACHE.get(target, (0, []))[0] >= 3]
        # Slow or disconnected early entries must not starve later questions.
        after = _QUESTION_CURSOR.get(base, '')
        due.sort(key=lambda target: (target.name <= after, target.name))
        polls = due[:4-len(_QUESTION_ACTIVE)]
        _QUESTION_ACTIVE.update(polls)
        if polls:
            _QUESTION_CURSOR[base] = polls[-1].name
            _QUESTION_CURSOR.move_to_end(base)
            if len(_QUESTION_CURSOR) > 128:
                _QUESTION_CURSOR.popitem(last=False)
        cached = [(target, _QUESTION_CACHE.get(target, (0, []))[1]) for target in targets]
    for target in polls:
        threading.Thread(target=poll_questions, args=(route,target), daemon=True,
                         name='codex-owner-questions').start()
    for target, pending in cached:
        local = targets[target]
        for q in pending:
            result.append({'id':q['id'],'task_id':target.name,'questions':q['questions'],
                           'blocking':q['blocking'],'device':(local.get('execution_device') or {}).get('name'),
                           **({'approval_details':q['details']} if 'approval' in q else {})})
    return result
