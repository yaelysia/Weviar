"""Run Codex delegations as durable Workbench MCP tasks."""
from contextlib import nullcontext
from functools import lru_cache
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import time
import uuid

import bridge
import codex_app_server
import codex_delegate
import codex_questions
import codex_owned
import codex_remote
import wevia_native_codex_tasks as native_tasks
import wevia_codex_probe
import workbench as wb


TOOL = {
    'name': 'delegate_to_codex',
    'title': '委派给 Codex',
    'description': '将任务交给 Workbench 节点上的 Codex CLI，结果自动返回此会话。'
                   '指定 device 和 workspace 可选择已配对设备及其项目路径；用 list_codex_devices 查看接单设备。'
                   '新任务省略 device 时在协作台所在节点的已登记项目中执行。各节点使用自己的文件、登录和配置。'
                   '默认只读。用户授权修改时设 write=true。模型和思考强度省略时沿用执行节点的 Codex 配置。'
                   '支持 Git 工作树、原生审查以及恢复或分叉此前的 Codex 任务。'
                   '如果结果返回 state=question，Codex 正在等待回答。可根据上下文调用 answer_codex_question 继续同一轮。'
                   '实际执行使用接单设备上登录账户的 Codex 额度。',
    'inputSchema': {'type': 'object', 'properties': {
        'task': {'type': 'string', 'description': '给 Codex 的完整任务说明，包括目标、范围和验收要求'},
        'write': {'type': 'boolean', 'default': False, 'description': '使用 Codex 的 workspace-write 模式'},
        'device': {'type': 'string', 'description': '已配对的接单设备名或设备 ID；续接时可省略并沿用原设备'},
        'workspace': {'type': 'string', 'description': '指定 device 的新任务需填写该设备上的现有项目绝对路径'},
        'model': {'type': 'string', 'description': '本次运行使用的模型 ID。可用 list_codex_models 查询接单设备的模型目录'},
        'reasoning_effort': {'type': 'string', 'description': '本次运行的思考强度，例如 medium 或 high。支持的档位由模型决定'},
        'worktree': {'type': 'string', 'description': '执行节点上属于所选项目的 Git 工作树根目录，可用相对或绝对路径'},
        'cwd': {'type': 'string', 'description': '所选工作树内的子目录。省略时，在工作树根目录运行'},
        'session': {'type': 'object', 'properties': {
            'action': {'type': 'string', 'enum': ['resume', 'fork']},
            'task_id': {'type': 'string', 'description': '此 Claude 会话此前完成的 Codex 派单 ID（codex_ 开头）'}},
            'required': ['action', 'task_id'], 'additionalProperties': False,
            'description': '沿用此前派单的设备、工作树及目录，恢复会话或分叉后发送 task'},
        'review': {'type': 'object', 'properties': {
            'target': {'type': 'string', 'enum': ['uncommitted', 'base', 'commit', 'custom']},
            'ref': {'type': 'string', 'description': '基准分支或提交哈希，只用于 base 或 commit'}},
            'required': ['target'], 'additionalProperties': False,
            'description': '原生只读代码审查。custom 读取 task，其余审查目标只填 review'},
        'images': {'type': 'array', 'items': {'type': 'string'}, 'description': '接单设备上所选工作树中的图片路径，供普通派单使用'},
        'output_schema': {'type': 'object', 'description': '可选的 JSON Schema，用于约束最终回答的结构'},
        'ephemeral': {'type': 'boolean', 'default': False, 'description': '不保存原生 Codex 会话文件，协作台仍保存任务结果与日志'},
        'web_search': {'type': 'string', 'enum': ['disabled', 'cached', 'live'], 'description': '本次任务的 Codex 原生搜索模式'},
        'skip_git_repo_check': {'type': 'boolean', 'default': False, 'description': '允许在非 Git 项目中运行'},
        'expect_head': {'type': 'string', 'pattern': '^[0-9a-fA-F]{7,64}$',
                        'description': '启动前核对执行节点工作树的 Git HEAD，支持至少 7 位的提交哈希前缀'}},
        'anyOf': [{'required': ['task']}, {'required': ['review']}], 'additionalProperties': False},
    'annotations': {'readOnlyHint': False, 'destructiveHint': True, 'idempotentHint': False},
}
MODELS_TOOL = {'name': 'list_codex_models', 'title': '查询 Codex 模型',
    'description': '读取指定设备的 Codex 模型目录及其模型 ID、思考档位和输入类型。不提交推理任务。',
    'inputSchema': {'type': 'object', 'properties': {'device': {'type': 'string',
        'description': '已配对的设备名或设备 ID；省略时查询协作台所在节点'}}, 'additionalProperties': False},
    'annotations': {'readOnlyHint': True}}
DEVICES_TOOL = {'name': 'list_codex_devices', 'title': '查看 Codex 接单设备',
    'description': '列出已配对且已公布 Codex 派单能力的设备。device 可使用设备 ID 或名称。',
    'inputSchema': {'type': 'object', 'additionalProperties': False},
    'annotations': {'readOnlyHint': True}}
OUTPUT_TOOL = {'name': 'get_codex_output', 'title': '读取 Codex 任务输出',
    'description': '分页读取此会话的派单最终答复、原生 JSONL 事件或错误日志。使用返回的 next_offset 继续读取。',
    'inputSchema': {'type': 'object', 'properties': {
        'task_id': {'type': 'string'}, 'stream': {'type': 'string', 'enum': ['result', 'events', 'stderr'], 'default': 'result'},
        'offset': {'type': 'integer', 'minimum': 0, 'default': 0},
        'max_bytes': {'type': 'integer', 'minimum': 4, 'maximum': 65536, 'default': 16000}},
        'required': ['task_id'], 'additionalProperties': False},
    'annotations': {'readOnlyHint': True}}
ANSWER_TOOL = {'name': 'answer_codex_question', 'title': '回答 Codex 提问',
    'description': '将回答送回仍在运行的那一轮 Codex。用派单结果里的 task_id 和 request_id，按 questions 中的 id 回答。'
                   '能从项目上下文确定时直接回答；需要用户决定时，问清楚后再提交。完成或再次提问时自动回传。',
    'inputSchema': {'type': 'object', 'properties': {
        'task_id': {'type': 'string'}, 'request_id': {'type': 'string'},
        'answers': {'type': ['object', 'null'], 'additionalProperties': {'type': 'string'},
                    'description': '按问题 ID 填写回答，选择题使用选项原文。明确跳过时传 null'}},
        'required': ['task_id', 'request_id', 'answers'], 'additionalProperties': False},
    'annotations': {'readOnlyHint': False, 'destructiveHint': False, 'idempotentHint': True}}
PREFIX = 'codex_'
NATIVE_OPTIONS = ('model', 'reasoning_effort', 'web_search', 'ephemeral', 'skip_git_repo_check')


def path(route, task_id):
    if (lib := native_tasks.library()) is not None:
        return Path(native_tasks.run(lib, route, 'path', task_id)[0])
    if not isinstance(task_id, str) or not re.fullmatch(PREFIX + r'[0-9a-f]{24}', task_id):
        raise ValueError('无效的 Codex 任务 ID')
    target = wb.runtime_folder(route) / 'codex-tasks' / task_id
    record = None if target.is_symlink() else wb.read(target / 'status.json')
    if not isinstance(record, dict):
        raise ValueError('当前会话中没有该 Codex 任务')
    owner = record.get('caller_session_id')
    if owner and owner != wb.state(route).get('session_id'):
        raise ValueError('当前会话中没有该 Codex 任务')
    return target


def request_options(route, workspace, arguments):
    if not isinstance(arguments, dict) or set(arguments) - TOOL['inputSchema']['properties'].keys():
        raise ValueError('delegate_to_codex 参数无效')
    for field, value in arguments.items():
        kind = TOOL['inputSchema']['properties'][field]['type']
        if not isinstance(value, {'string': str, 'boolean': bool, 'array': list, 'object': dict}[kind]):
            raise ValueError(field + ' 的类型无效')
        if kind == 'string' and (not value.strip() or '\0' in value):
            raise ValueError(field + ' 必须是非空字符串')
    if 'expect_head' in arguments and not re.fullmatch(r'[0-9a-fA-F]{7,64}', arguments['expect_head']):
        raise ValueError('expect_head 必须是至少 7 位的十六进制提交哈希')
    if 'web_search' in arguments and arguments['web_search'] not in ('disabled', 'cached', 'live'):
        raise ValueError('web_search 必须为 disabled、cached 或 live')
    task = arguments.get('task')
    subcommand = []
    thread = None
    previous = {}
    previous_status = {}
    if 'session' in arguments:
        session = arguments['session']
        if set(session) != {'action', 'task_id'} or session['action'] not in ('resume', 'fork'):
            raise ValueError('session 需要 resume 或 fork 操作和此前的派单 ID')
        if session['action'] == 'resume' and arguments.get('ephemeral'):
            raise ValueError('原生续接会保存结果；需要临时会话时可使用 fork 和 ephemeral')
        previous_path = path(route, session['task_id'])
        previous_status = (codex_owned.read_record(previous_path) if codex_owned.pointer(previous_path)
                           else wb.read(previous_path / 'status.json', {}))
        thread = previous_status.get('codex_session_id')
        if previous_status.get('status') != 'completed' or not thread:
            raise ValueError('该任务未完成，或没有可继续的原生 Codex 会话')
        previous = wb.read(previous_path / 'request.json', {})
        subcommand = [session['action'], thread]
        if previous.get('skip_git_repo_check') and 'skip_git_repo_check' not in arguments:
            arguments = {**arguments, 'skip_git_repo_check': True}
    device = codex_remote.target(arguments['device']) if 'device' in arguments else previous.get('execution_device')
    if thread and any((device or {}).get(key) != (previous.get('execution_device') or {}).get(key)
                      for key in ('id', 'account')):
        raise ValueError('续接与分叉必须使用原任务的接单设备')
    images = arguments.get('images', [])
    if any(not isinstance(value, str) or not value.strip() or '\0' in value for value in images):
        raise ValueError('images 必须是非空的图片路径')
    if device:
        if thread:
            for field in ('workspace', 'worktree', 'cwd'):
                if field in arguments and arguments[field] != previous.get(field):
                    raise ValueError('续接与分叉使用原任务的项目、工作树和目录')
            checkout, worktree, cwd = (previous['workspace'], previous.get('worktree'), previous['cwd'])
        else:
            checkout, worktree, cwd = arguments.get('workspace'), arguments.get('worktree'), arguments.get('cwd', '.')
            if not checkout:
                raise ValueError('请填写接单设备上的项目绝对路径 workspace')
    else:
        if 'workspace' in arguments:
            raise ValueError('指定 workspace 时请同时填写接单设备 device')
        if workspace is None:
            workspace = codex_delegate.project_path(wb.sessions.project_id(route), wb.STATE / 'projects.json')
        worktree = None
        checkout = codex_delegate.worktree_path(workspace, arguments.get('worktree'))
        if thread:
            previous_tree = codex_delegate.worktree_path(workspace, previous.get('workspace'))
            previous_cwd = codex_delegate.workspace_path(previous_tree, previous.get('cwd', '.'))
            if ('worktree' in arguments and checkout != previous_tree or 'cwd' in arguments
                    and codex_delegate.workspace_path(previous_tree, arguments['cwd']) != previous_cwd):
                raise ValueError('续接与分叉使用原任务的工作树和目录')
            checkout, cwd = previous_tree, previous_cwd
        else:
            cwd = codex_delegate.workspace_path(checkout, arguments.get('cwd', '.'))
        images = [str(codex_delegate.workspace_path(checkout, value, file=True)) for value in images]
    if 'review' in arguments:
        review = arguments['review']
        mode = review.get('target')
        if (set(review) - {'target', 'ref'} or mode not in ('uncommitted', 'base', 'commit', 'custom')
                or subcommand or arguments.get('write') or images):
            raise ValueError('review 需要单独调用，并使用原生只读审查')
        if 'output_schema' in arguments:
            raise ValueError('原生审查返回自己的审查结构；output_schema 用于普通派单')
        ref = review.get('ref')
        if mode in ('base', 'commit') and (not isinstance(ref, str) or not ref.strip() or '\0' in ref):
            raise ValueError('base 或 commit 审查需要填写 ref')
        if mode in ('uncommitted', 'custom') and 'ref' in review:
            raise ValueError('只有 base 或 commit 审查接收 ref')
        if mode != 'custom' and task is not None:
            raise ValueError('固定目标的原生审查只接收 review；自定义审查可使用 custom 和 task')
        subcommand = ['review']
        if mode != 'custom':
            subcommand.append('--uncommitted' if mode == 'uncommitted' else '--' + mode + '=' + ref)
    if task is None and ('review' not in arguments or arguments['review']['target'] == 'custom'):
        raise ValueError('请填写 task')
    return {**arguments, 'task': task, 'workspace': str(checkout), 'cwd': str(cwd), 'images': images,
            'subcommand': subcommand, 'source_thread': thread,
            **({'previous_checkout': previous_status.get('worktree'), 'previous_cwd': previous_status.get('cwd')}
               if device and thread else {}),
            **({'execution_device': device, 'worktree': worktree} if device else {})}


def worker_command(target, device, managed):
    from wevia_platform import ARCH, SUFFIX
    binary = Path(__file__).resolve().parent / 'terminal-bin' / ARCH / ('workbench' + SUFFIX)
    if binary.is_file():
        command = [str(binary), 'codex-task', str(target), 'managed' if managed else 'inherited']
        if device:
            command.append(codex_remote.local_cli())
        return command
    # A source checkout can still run without a compiled worker.
    return [sys.executable, '-B', str(Path(__file__).resolve()), str(target), *(['--managed'] if managed else [])]


def submit(route, arguments):
    wb.folder(route)
    project = wb.sessions.project_id(route)
    arguments = dict(arguments) if isinstance(arguments, dict) else arguments
    requested = arguments.pop('request_id', None) if isinstance(arguments, dict) and codex_owned.enabled() else None
    if requested is not None and (not isinstance(requested, str) or not re.fullmatch(r'[0-9a-f]{24}', requested)):
        raise ValueError('request_id 必须为 24 位小写十六进制')
    options = request_options(route, None, arguments)
    task_id = PREFIX + (requested or uuid.uuid4().hex[:24])
    if codex_owned.enabled():
        return codex_owned.submit(route, options, task_id)
    target = wb.runtime_folder(route) / 'codex-tasks' / task_id
    target.mkdir(mode=0o700, parents=True)
    device = options.get('execution_device')
    status = {'id': task_id, 'name': f'{device["name"]} · Codex' if device else '本机 Codex',
              'status': 'working', 'stage': '已排队', 'created_at': wb.now(),
              **({'execution_device': device} if device else {}),
              'caller_session_id': wb.state(route).get('session_id')}
    managed = bool(wb.NODE_STATE and os.environ.get('WEVIA_SESSION_PROGRAM'))
    if managed:
        status['manager'] = 'wevia'
    with wb.job_lock(target) as lock:
        bridge.save(target / 'request.json', {**options, 'project': project, 'native_questions': True})
        bridge.save(target / 'status.json', status)
        start_requested = False
        try:
            command = worker_command(target, device, managed)
            if managed:
                import wevia_process
                wevia_process.ensure()
                start_requested = True
                wevia_process.start_command(wb.ROOT, target, target / 'worker.log', command[1:], program=command[0])
            else:
                with (target / 'worker.log').open('ab') as log:
                    worker = subprocess.Popen(command,
                        stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True,
                        pass_fds=(lock.fileno(),), env={**os.environ, 'WEVIA_CODEX_RUNNER_FD': str(lock.fileno())})
                threading.Thread(target=worker.wait, daemon=True).start()
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
            if start_requested:
                # The service may have accepted startup before the transport failed.
                status['stage'] = '启动结果待核验'
                bridge.save(target / 'status.json', status)
                return wb.task_response(status, creation=True)
            status.update(status='failed', stage='结束', error='无法启动 Codex 任务：' + str(error))
            bridge.save(target / 'status.json', status)
    return wb.task_response(status, creation=True)


def status(route, task_id):
    target = path(route, task_id)
    if codex_owned.pointer(target):
        return codex_owned.status(target)
    if (lib := native_tasks.library()) is not None:
        return native_tasks.run(lib, route, 'status', task_id)
    target = path(route, task_id)
    value = wb.read(target / 'status.json')
    if value['status'] == 'working':
        with wb.job_lock(target, blocking=False) as lock:
            if lock:
                if value.get('manager') == 'wevia':
                    import wevia_process
                    if wevia_process.call('process-status', target)['running']:
                        return wb.task_response(value)
                value = wb.read(target / 'status.json')
                if value['status'] == 'working':
                    value.update(status='failed', stage='结束', error='Codex 派单执行器已退出，未取得完整结果。')
                    bridge.save(target / 'status.json', value)
    return wb.task_response(value)


def answer(route, task_id, identifier, answers):
    target = path(route, task_id)
    if codex_owned.pointer(target):
        codex_owned.respond(target, identifier, answers)
        wb.live.notify(route)
        return
    if (lib := native_tasks.library()) is not None:
        native_tasks.run(lib, route, 'answer', task_id, request_id=identifier, answers=answers)
        wb.live.notify(route)
        return
    target = path(route, task_id)
    if status(route, task_id)['status'] != 'working' or not codex_questions.answer(target, identifier, answers):
        raise ValueError('该问题已回答、取消或结束，请查看最新状态')
    wb.live.notify(route)


def ticket_path(route, ticket):
    if (lib := native_tasks.library()) is not None:
        target, stage = native_tasks.run(lib, route, 'ticket_path', ticket)
        return Path(target), stage
    match = re.fullmatch(r'(codex_[0-9a-f]{24})(?:_([0-9a-f]{32}))?', ticket or '')
    if not match:
        raise ValueError('无效的 Codex 任务 ID')
    target = path(route, match[1])
    if match[2] and not (target / ('issued-' + match[2] + '.json')).is_file():
        raise ValueError('当前会话中没有该 Codex 任务')
    return target, match[2] or 'initial'


def ticket_status(route, ticket, *, creation=False):
    target, stage = ticket_path(route, ticket)
    if codex_owned.pointer(target):
        return codex_owned.ticket(target, stage, ticket, creation)
    if (lib := native_tasks.library()) is not None:
        return native_tasks.run(lib, route, 'ticket', ticket, creation=creation)
    target, stage = ticket_path(route, ticket)
    result = status(route, target.name)
    result.update(taskId=ticket, resultType='task' if creation else 'complete')
    with codex_questions.locked(target):
        marker = target / ('handoff-' + stage + '.json')
        question = wb.read(marker)
        if question is None and result['status'] == 'working' and not creation:
            pending = codex_questions.pending(target)
            question = next((item for item in pending if not codex_questions.dashboard_only(item)), None)
            if question:
                bridge.save(target / ('issued-' + question['id'] + '.json'), {'id': question['id']})
                bridge.save(marker, question)
            elif pending:
                result['statusMessage'] = 'Codex 有待回答的问题，请在协作台的当前会话查看'
        if question:
            payload = {'state': 'question', 'task_id': target.name, 'request_id': question['id'],
                       'questions': question['questions']}
            result.pop('error', None)
            result.update(status='completed', statusMessage='Codex 已提出问题',
                          result={'resultType': 'complete', 'isError': False, 'content': [
                              {'type': 'text', 'text': json.dumps(payload, ensure_ascii=False)}]})
    return result


def answer_tool(route, arguments):
    if not isinstance(arguments, dict) or set(arguments) != {'task_id', 'request_id', 'answers'}:
        raise ValueError('answer_codex_question 需要 task_id、request_id 和 answers')
    target = path(route, arguments['task_id'])
    if codex_owned.pointer(target):
        identifier = arguments['request_id']
        codex_owned.respond(target, identifier, arguments['answers'], mcp_ticket=True)
        wb.live.notify(route)
        return ticket_status(route, target.name + '_' + identifier, creation=True)
    if (lib := native_tasks.library()) is not None:
        response = native_tasks.run(lib, route, 'answer_tool', arguments['task_id'],
                                    request_id=arguments['request_id'], answers=arguments['answers'])
        wb.live.notify(route)
        return response
    target = path(route, arguments['task_id'])
    identifier = arguments['request_id']
    ticket = target.name + '_' + str(identifier)
    ticket_path(route, ticket)
    answers = arguments['answers']
    if not codex_questions.answer(target, identifier, answers, mcp=True):
        issued = wb.read(target / ('issued-' + identifier + '.json'), {})
        if issued.get('answer_key') != codex_questions.answer_key(answers):
            raise ValueError('该提问已过期或已有其他回答，请查看最新状态')
    wb.live.notify(route)
    return ticket_status(route, ticket, creation=True)


def questions_for(route):
    owned = codex_owned.questions_for(route)
    if (lib := native_tasks.library()) is not None:
        return native_tasks.run(lib, route, 'list') + owned
    session_id = wb.state(route).get('session_id')
    base = wb.runtime_folder(route) / 'codex-tasks'
    questions = []
    for marker in base.glob('codex_*/questions.json'):
        target = marker.parent
        items = codex_questions.pending(target)
        value = wb.read(target / 'status.json', {})
        if not items or value.get('caller_session_id') != session_id:
            continue
        if status(route, target.name)['status'] == 'working':
            questions.extend({'id': item['id'], 'task_id': target.name, 'questions': item['questions'],
                              'blocking': item['blocking'], **({'approval_details': item['details']} if 'approval' in item else {}),
                              'device': (value.get('execution_device') or {}).get('name')}
                             for item in items)
    return questions + owned


def cancel(route, task_id):
    target, _ = ticket_path(route, task_id)
    if codex_owned.pointer(target):
        return codex_owned.cancel(target)
    if (lib := native_tasks.library()) is not None:
        return native_tasks.run(lib, route, 'cancel', task_id)
    target, _ = ticket_path(route, task_id)
    if wb.read(target / 'status.json')['status'] == 'working':
        (target / 'cancel').touch()


def list_models(route, arguments):
    if not isinstance(arguments, dict) or set(arguments) - {'device'} or (
            'device' in arguments and (not isinstance(arguments['device'], str) or not arguments['device'].strip()
                                       or '\0' in arguments['device'])):
        raise ValueError('list_codex_models 参数无效')
    if codex_owned.enabled():
        if 'device' in arguments:
            target = codex_remote.target(arguments['device'])
            return codex_owned.capability('agent.codex.models', {'device': target['id']})
        workspace = codex_delegate.project_path(wb.sessions.project_id(route), wb.STATE / 'projects.json')
        return codex_owned.capability('agent.codex.models', {'device': 'local', 'workspace': str(workspace)})
    if 'device' in arguments:
        source, catalog = codex_remote.models(codex_remote.target(arguments['device']))
    else:
        project = wb.sessions.project_id(route)
        workspace = codex_delegate.project_path(project, wb.STATE / 'projects.json')
        cli, _, env = codex_delegate.codex_launch(workspace)
        home = Path(env.get('CODEX_HOME') or Path.home() / '.codex')
        fingerprint = (wevia_codex_probe.stamp(cli), wevia_codex_probe.stamp(home/'auth.json'),
                       wevia_codex_probe.stamp(home/'config.toml'), wevia_codex_probe.stamp(workspace/'.codex/config.toml'))
        source, catalog = read_local_models(cli, workspace, tuple(sorted(env.items())), fingerprint,
                                            int(time.monotonic() // 120))
    return {'source': source, 'models': json.loads(catalog)}


@lru_cache(maxsize=12)
def read_local_models(cli, workspace, env, fingerprint, bucket):
    command = [cli, 'debug', 'models']
    try:
        result = subprocess.run(command, cwd=workspace, env=dict(env), capture_output=True, check=True, timeout=12)
        return 'cli_catalog', native_tasks.project_catalog(result.stdout)
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
        result = subprocess.run([*command, '--bundled'], cwd=workspace, env=dict(env),
                                capture_output=True, check=True, timeout=8)
        return 'bundled_catalog', native_tasks.project_catalog(result.stdout)


def list_devices(_route, arguments):
    if arguments != {}:
        raise ValueError('list_codex_devices 不接收参数')
    if codex_owned.enabled():
        result = codex_owned.capability('agent.codex.devices', {})
        return {'devices': [row for row in result['devices'] if not row['local']]}
    return {'devices': codex_remote.devices()}


def read_output(route, arguments):
    allowed = OUTPUT_TOOL['inputSchema']['properties']
    if not isinstance(arguments, dict) or 'task_id' not in arguments or set(arguments) - allowed.keys():
        raise ValueError('get_codex_output 参数无效')
    target = path(route, arguments['task_id'])
    if codex_owned.pointer(target):
        return codex_owned.output(target, arguments)
    stream = arguments.get('stream', 'result')
    files = {'result': 'result.txt', 'events': 'events.jsonl', 'stderr': 'stderr.log'}
    if not isinstance(stream, str) or stream not in files:
        raise ValueError('stream 必须是 result、events 或 stderr')
    log = target / files[stream]
    if stream == 'result' and not log.exists() and (target / 'output.log').is_file():
        log = target / 'output.log'  # Plain-text tasks created before native JSON events.
    page = bridge.read_text_chunk(log, arguments.get('offset', 0), arguments.get('max_bytes', 16000))
    return {'task_id': target.name, 'stream': stream, 'status': wb.read(target / 'status.json')['status'], **page}


def excerpt(file, limit):
    if not file.is_file():
        return ''
    page = bridge.read_text_chunk(file, max(0, file.stat().st_size - limit), limit)
    return ('[仅显示末尾。完整日志保存在本机 ' + str(file) + ']\n' if page['offset'] else '') + page['text']


def event_summary(path):
    summary = {}
    with path.open(encoding='utf-8', errors='replace') as source:
        for line in source:
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if not isinstance(event, dict):
                continue
            kind = event.get('type')
            if kind == 'thread.started' and isinstance(event.get('thread_id'), str):
                try:
                    summary['codex_session_id'] = str(uuid.UUID(event['thread_id']))
                except ValueError:
                    pass
            elif kind == 'turn.completed' and isinstance(event.get('usage'), dict):
                summary['usage'] = event['usage']
            elif kind == 'error' and isinstance(event.get('message'), str):
                summary['error'] = event['message']
            elif kind == 'turn.failed' and isinstance(event.get('error'), dict):
                summary['error'] = event['error'].get('message') or summary.get('error')
    return summary


def run_exec(target, request, cwd, images, output, events, errors):
    schema_path = None
    if 'output_schema' in request:
        schema_path = target / 'output-schema.json'
        bridge.save(schema_path, request['output_schema'])
    prompt_text = request.get('task')
    command, env = codex_delegate.task_command(cwd, write=request.get('write', False), images=images,
        response_schema=schema_path, last_message=output, subcommand=request.get('subcommand', ()),
        use_prompt=prompt_text is not None, json_events=True, **{key: request[key] for key in NATIVE_OPTIONS if key in request})
    with tempfile.TemporaryFile() as prompt, events.open('wb') as out:
        if prompt_text is not None:
            prompt.write(prompt_text.encode('utf-8'))
            prompt.seek(0)
        child = subprocess.Popen(command, cwd=wb.ROOT, env=env,
                                 stdin=prompt if prompt_text is not None else subprocess.DEVNULL, stdout=out, stderr=errors,
                                 start_new_session=True)
        while True:
            try:
                exit_code = child.wait(timeout=.25)
                break
            except subprocess.TimeoutExpired:
                if (target / 'cancel').exists():
                    bridge.stop_process_group(child)
                    raise InterruptedError() from None
    return exit_code, event_summary(events)


def run(target):
    request = wb.read(target / 'request.json')
    status = wb.read(target / 'status.json')
    cancelled = target / 'cancel'
    events, output, errors = target / 'events.jsonl', target / 'result.txt', target / 'stderr.log'
    try:
        device = request.get('execution_device')
        if device:
            workspace, cwd, images = request['workspace'], request['cwd'], request['images']
        else:
            workspace = Path(request['workspace'])
            cwd = codex_delegate.workspace_path(workspace, request.get('cwd', '.'))
            if request.get('expect_head'):
                codex_delegate.verify_head(workspace, request['expect_head'])
            images = [codex_delegate.workspace_path(workspace, value, file=True) for value in request.get('images', [])]
        status['stage'] = '执行中'
        bridge.save(target / 'status.json', status)
        source_thread = request.get('source_thread')
        lock_path = target.parent / 'threads' / source_thread if source_thread else None
        if lock_path is not None:
            lock_path.mkdir(parents=True, exist_ok=True)
        with (wb.job_lock(lock_path, blocking=False) if lock_path else nullcontext(True)) as lock, errors.open('wb') as err:
            if not lock:
                raise ValueError('已有派单在使用这段 Codex 会话')
            # Do not start Codex if cancellation arrived while resolving the CLI or HEAD.
            if cancelled.exists():
                raise InterruptedError()
            if request.get('native_questions'):
                with events.open('w', encoding='utf-8') as log:
                    exit_code, native = codex_app_server.run(target, request, cwd, images, output, log, err)
            else:
                exit_code, native = run_exec(target, request, cwd, images, output, events, err)
        if native.get('codex_session_id') and not request.get('ephemeral'):
            status['codex_session_id'] = native['codex_session_id']
        if device:
            status.update(worktree=native['worktree'], cwd=native['cwd'])
        summary = {'task_id': target.name, 'project': request['project'], 'exit_code': exit_code,
                   'worktree': native.get('worktree', str(workspace)), 'cwd': native.get('cwd', str(cwd)),
                   'resumable': 'codex_session_id' in status,
                   **({'execution_device': device} if device else {}),
                   **{key: request[key] for key in NATIVE_OPTIONS if key in request},
                   **{key: native[key] for key in ('codex_session_id', 'usage', 'thread_usage', 'archive_warnings') if key in native}}
        content = [{'type': 'text', 'text': json.dumps(summary, ensure_ascii=False)}]
        messages = [excerpt(output, 65536)]
        if exit_code:
            messages.extend([native.get('error') or '', excerpt(errors, 8192)])
        for message in messages:
            message = message.strip()
            if message:
                content.append({'type': 'text', 'text': message})
        status.update(status='completed', result={'resultType': 'complete', 'isError': exit_code != 0, 'content': content})
    except InterruptedError:
        status.update(status='cancelled')
    except Exception as error:
        status.update(status='failed', error='Codex 执行失败：' + str(error))
    finally:
        status['stage'] = '结束'
        bridge.save(target / 'status.json', status)


if __name__ == '__main__':
    target = Path(sys.argv[1])
    if '--managed' in sys.argv[2:]:
        with wb.job_lock(target):
            run(target)
    else:
        run(target)
