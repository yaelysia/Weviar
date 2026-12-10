"""Run one delegated turn through Codex App Server over local stdio."""
from contextlib import suppress
import errno
import json
import os
from pathlib import Path
import queue
import select
import signal
import subprocess
import sys
import threading
import time
import uuid

import bridge
import codex_delegate
import codex_questions
import codex_remote
import workbench as wb
import wevia_process


def wait_unreaped(child, timeout):
    if child.returncode is not None:
        raise ChildProcessError(errno.ECHILD, 'child was already reaped')
    if sys.platform == 'darwin':
        # CPython does not expose waitid on macOS. EVFILT_PROC observes exit
        # without consuming wait status; this Client exclusively owns Popen.
        queue = select.kqueue()
        try:
            change = select.kevent(child.pid, filter=select.KQ_FILTER_PROC,
                                   flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT,
                                   fflags=select.KQ_NOTE_EXIT)
            try:
                events = queue.control([change], 1, timeout)
            except ProcessLookupError:
                # A zombie can leave the kqueue process table before its
                # parent reaps it. Popen still retains that leader identity.
                return True
            if events and events[0].flags & select.KQ_EV_ERROR:
                if events[0].data != errno.ESRCH:
                    raise OSError(events[0].data, 'cannot observe Codex process')
            return bool(events)
        finally:
            queue.close()
    deadline = time.monotonic() + timeout
    while True:
        try:
            observed = os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except InterruptedError:
            continue
        # ECHILD must propagate: its PID no longer belongs to this waiter.
        if observed is not None or time.monotonic() >= deadline:
            return observed is not None
        time.sleep(.02)


def close_process_group(child, timeout=2):
    """Keep the Unix leader waitable until all same-group children are stopped."""
    if hasattr(child, 'close_job'):
        child.close_job()
        child.wait()
        return
    observed = wait_unreaped(child, timeout)
    if child.returncode is not None:
        raise ChildProcessError(errno.ECHILD, 'child was already reaped')
    try:
        os.killpg(child.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except PermissionError:
        # Darwin can report EPERM for a group containing only the zombie
        # leader. It is still ours to reap; never signal after that wait.
        if not observed:
            if sys.platform != 'darwin':
                raise
            # It may exit between the kqueue timeout and killpg. Reap only if
            # already stopped; no signal is issued after this check.
            child.wait(timeout=0)
            return
    child.wait()


class Client:
    def __init__(self, child, target, log, *, writable):
        self.child, self.target, self.log = child, target, log
        self.questions = {}
        self.writable = writable
        self.active_items = {}
        self.thread_id = None
        self.messages = {}
        self.completed = {}
        self.thread_usage = {}
        self.usage_base = None
        self.usage = None
        self.unsent = set()
        self.sequence = 0
        self.stream = queue.Queue(maxsize=256)
        self.closed = threading.Event()
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        for line in self.child.stdout:
            while not self.closed.is_set():
                try:
                    self.stream.put(line, timeout=.2)
                    break
                except queue.Full:
                    continue
            if self.closed.is_set():
                return

    def send(self, message):
        self.child.stdin.write(json.dumps(message, ensure_ascii=False) + '\n')
        self.child.stdin.flush()

    def publish(self):
        marker = self.target / 'questions.json'
        if self.questions:
            bridge.save(marker, list(self.questions.values()))
        else:
            marker.unlink(missing_ok=True)

    def resolve(self, item, answer):
        if answer is not None:
            try:
                self.send({'id': item['native_id'], 'result': answer})
            except (OSError, ValueError):
                # Retain the response and request for inspection after transport failure.
                self.unsent.add(item['native_id'])
                raise
        with codex_questions.locked(self.target):
            self.questions.pop(item['native_id'], None)
            self.publish()
            codex_questions.response_path(self.target, item['id']).unlink(missing_ok=True)

    def pump(self):
        if (self.target / 'cancel').exists():
            raise InterruptedError()
        for item in list(self.questions.values()):
            answer = wb.read(codex_questions.response_path(self.target, item['id']))
            if answer is not None:
                self.resolve(item, answer)
        try:
            line = self.stream.get(timeout=.2)
        except queue.Empty:
            if not self.reader.is_alive() and self.stream.empty():
                raise RuntimeError('Codex App Server 提前关闭输出')
            return None
        self.log.write(line)
        self.log.flush()
        message = json.loads(line)
        method = message.get('method')
        params = message.get('params', {})
        if method and 'id' in message:
            self.input_request(message['id'], method, params)
        elif (method == 'serverRequest/resolved' and params.get('threadId') == self.thread_id
              and params.get('requestId') in self.questions):
            self.resolve(self.questions[params['requestId']], None)
        elif params.get('threadId') == self.thread_id and self.thread_id is not None:
            self.observe(method, params)
        return message

    def input_request(self, identifier, method, params):
        matches = self.thread_id is not None and params.get('threadId') == self.thread_id
        if matches and method == 'item/tool/requestUserInput' and params.get('questions'):
            self.ask(identifier, params['questions'], blocking=params.get('isBlocking', True))
            return
        if method in ('item/commandExecution/requestApproval', 'item/fileChange/requestApproval'):
            offered = params.get('availableDecisions')
            skip = {'decision': 'decline'}
            decisions = ['accept', 'decline'] if offered is None else offered
            labels = {'accept': '允许本次', 'decline': '拒绝', 'cancel': '取消本轮'}
            choices = {labels[v]: {'decision': v} for v in decisions if isinstance(v, str) and v in labels}
            if '取消本轮' in choices and '拒绝' not in choices:
                skip = choices['取消本轮']
            title = '执行命令' if 'commandExecution' in method else '更改文件'
            if self.writable and matches and choices:
                self.ask_approval(identifier, title, params, choices, skip)
                return
            result = skip
        elif method == 'item/permissions/requestApproval':
            result = {'permissions': {}, 'scope': 'turn'}
            if self.writable and matches and isinstance(params.get('permissions'), dict):
                granted = {key: value for key, value in params['permissions'].items() if value is not None}
                choices = {'允许本轮使用所列权限': {'permissions': granted, 'scope': 'turn'},
                           '拒绝': result}
                self.ask_approval(identifier, '授予权限', params, choices, result)
                return
        elif method == 'mcpServer/elicitation/request':
            result = {'action': 'cancel', 'content': None}
        else:
            self.send({'id': identifier, 'error': {'code': -32601, 'message': 'Unsupported app-server request'}})
            return
        self.send({'id': identifier, 'result': result})

    def ask(self, identifier, questions, *, blocking=True, **extra):
        with codex_questions.locked(self.target):
            if identifier not in self.questions:
                self.questions[identifier] = {'id': uuid.uuid4().hex, 'native_id': identifier,
                    'questions': questions, 'blocking': blocking, **extra}
                self.publish()

    def ask_approval(self, identifier, action, params, choices, skip):
        options = [{'label': label} for label in choices]
        question = {'id': 'decision', 'question': 'Codex 请求' + action, 'options': options}
        details = dict(params)
        item = self.active_items.get(params.get('itemId'))
        if item:
            details['item'] = item
        self.ask(identifier, [question], approval={'responses': choices, 'skip': skip}, details=details)

    def observe(self, method, params):
        turn = params.get('turnId')
        if method == 'item/started':
            item = params['item']
            if item.get('type') in ('fileChange', 'commandExecution'):
                self.active_items[item['id']] = item
        elif method == 'item/fileChange/patchUpdated':
            if params.get('itemId') in self.active_items:
                self.active_items[params['itemId']]['changes'] = params['changes']
        elif method == 'item/completed':
            item = params['item']
            self.active_items.pop(item.get('id'), None)
            if item.get('type') in ('agentMessage', 'exitedReviewMode'):
                message = item.get('text') if item['type'] == 'agentMessage' else item.get('review')
                if isinstance(message, str) and message:
                    self.messages[turn] = message
        elif method == 'thread/tokenUsage/updated':
            statistics = params['tokenUsage']
            self.thread_usage = statistics['total']
            if self.usage_base is None and statistics.get('last') is not None:
                self.usage_base = {key: value - statistics['last'][key] for key, value in self.thread_usage.items()
                                   if key in statistics['last']}
            if self.usage_base is not None:
                self.usage = {key: value - self.usage_base.get(key, 0) for key, value in self.thread_usage.items()}
        elif method == 'turn/completed':
            result = params['turn']
            self.completed[result['id']] = result

    def call(self, method, params):
        self.sequence += 1
        identifier = self.sequence
        self.send({'id': identifier, 'method': method, 'params': params})
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            message = self.pump()
            if not message or message.get('method') or message.get('id') != identifier:
                continue
            if 'error' in message:
                raise RuntimeError(message['error'].get('message') or method + ' 失败')
            return message['result']
        raise TimeoutError('Codex App Server 响应超时：' + method)

    def wait_turn(self, turn_id):
        deadline = time.monotonic() + 90
        while turn_id not in self.completed:
            message = self.pump()
            if message and message.get('params', {}).get('threadId') == self.thread_id:
                deadline = time.monotonic() + 90
            elif time.monotonic() >= deadline:
                # Quiet model work and human approvals have no overall time limit.
                # A fresh RPC exercises both directions of the existing native channel.
                params = {'threadId': self.thread_id, 'includeTurns': False}
                thread = self.call('thread/read', params)['thread']
                if (turn_id not in self.completed
                        and (thread.get('status') or {}).get('type') in ('idle', 'systemError', 'notLoaded')):
                    saved = self.call('thread/read', {**params, 'includeTurns': True})['thread']
                    for turn in saved.get('turns', []):
                        if turn['id'] == turn_id and turn.get('status') in ('completed', 'interrupted', 'failed'):
                            return turn
                    if turn_id not in self.completed:
                        raise RuntimeError('Codex 原生会话已停止工作，未获得本轮的完成记录')
                deadline = time.monotonic() + 90
        return self.completed[turn_id]

    def close(self):
        self.closed.set()
        try:
            with codex_questions.locked(self.target):
                self.questions = {key: item for key, item in self.questions.items() if key in self.unsent}
                self.publish()
                kept = {codex_questions.response_path(self.target, item['id']) for item in self.questions.values()}
                for response in self.target.glob('answer-*.json'):
                    if response not in kept:
                        response.unlink(missing_ok=True)
        finally:
            with suppress(OSError):
                self.child.stdin.close()
            close_process_group(self.child)
            self.reader.join(timeout=1)
            self.child.stdout.close()


def archive_sessions(cli, env, thread_ids, errors, device=None):
    warnings = []
    for thread_id in sorted(thread_ids):
        try:
            result = (codex_remote.archive(device, thread_id) if device else
                      subprocess.run([cli, 'archive', thread_id], cwd=wb.ROOT, env=env,
                                     stdin=subprocess.DEVNULL, capture_output=True, timeout=12))
            if result.returncode:
                detail = (result.stderr or result.stdout).decode('utf-8', 'replace').strip().splitlines()
                raise RuntimeError(detail[-1] if detail else 'Codex 归档失败')
        except (OSError, RuntimeError, subprocess.SubprocessError) as error:
            warning = f'委派会话 {thread_id} 未归档：{error}'
            errors.write((warning + '\n').encode('utf-8'))
            warnings.append(warning)
    return warnings


def run(target, request, cwd, images, output, log, errors):
    device = request.get('execution_device')
    native = {}
    if device:
        child, checkout, cli_cwd, images = codex_remote.launch(target, request, errors)
        native.update(worktree=checkout, cwd=cli_cwd)
        cli, env = None, None
    else:
        if not request.get('skip_git_repo_check'):
            check = subprocess.run(['git', '-C', str(cwd), 'rev-parse', '--is-inside-work-tree'],
                                   capture_output=True, timeout=8)
            if check.returncode or check.stdout.strip() != b'true':
                raise ValueError('当前目录不在 Git 工作树内；已登记的非 Git 项目可使用 skip_git_repo_check')
        cli, cli_cwd, env = codex_delegate.codex_launch(cwd)
        command = [cli, 'app-server', '--stdio', '--enable', 'default_mode_request_user_input']
        child = wevia_process.start_agent(command, cwd=wb.ROOT, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                          stderr=errors, encoding='utf-8', bufsize=1)
    writable = request.get('write', False)
    client = Client(child, target, log, writable=writable)
    archive_after = set()
    try:
        client.call('initialize', {'clientInfo': {'name': 'claude-workbench', 'version': '1'},
                                   'capabilities': {'experimentalApi': True}})
        client.send({'method': 'initialized'})
        settings = {'cwd': cli_cwd, 'sandbox': 'workspace-write' if writable else 'read-only',
                    'runtimeWorkspaceRoots': [cli_cwd]}
        # Write-enabled dispatch inherits the host's approval policy and reviewer.
        # Git metadata is protected by the workspace sandbox and needs that path.
        if not writable:
            settings['approvalPolicy'] = 'never'
        if 'model' in request:
            settings['model'] = request['model']
        config = {key: request[field] for field, key in (
            ('web_search', 'web_search'), ('reasoning_effort', 'model_reasoning_effort')) if field in request}
        if config:
            settings['config'] = config
        session_type = (request.get('session') or {}).get('action', 'start')
        source = None
        if session_type != 'start':
            source = str(uuid.UUID(request['source_thread']))
            settings.update(threadId=source, excludeTurns=True)
        if request.get('ephemeral') and session_type != 'resume':
            settings['ephemeral'] = True
        operation = 'thread/' + session_type
        try:
            thread = client.call(operation, settings)
        except RuntimeError as error:
            if not source or not str(error).startswith(f'session {source} is archived.'):
                raise
            archive_after.add(source)
            client.call('thread/unarchive', {'threadId': source})
            thread = client.call(operation, settings)
        client.thread_id = str(uuid.UUID(thread['thread']['id']))
        if not request.get('ephemeral'):
            archive_after.add(client.thread_id)
        if session_type == 'start':
            client.usage_base = {}
        review = request.get('review')
        if review:
            mode = review['target']
            target_spec = {'type': {'uncommitted': 'uncommittedChanges', 'base': 'baseBranch',
                                    'commit': 'commit', 'custom': 'custom'}[mode]}
            if mode in ('base', 'commit'):
                target_spec['branch' if mode == 'base' else 'sha'] = review['ref']
            elif mode == 'custom':
                target_spec['instructions'] = request['task']
            result = client.call('review/start', {'threadId': client.thread_id, 'target': target_spec, 'delivery': 'inline'})
        else:
            content = [{'type': 'text', 'text': request['task']}]
            for path in images:
                if cli:
                    path = codex_delegate.cli_path(cli, path)
                content.append({'type': 'localImage', 'path': str(path)})
            turn = {'threadId': client.thread_id, 'input': content}
            if 'output_schema' in request:
                turn['outputSchema'] = request['output_schema']
            if 'reasoning_effort' in request:
                turn['effort'] = request['reasoning_effort']
            result = client.call('turn/start', turn)
        turn_id = result['turn']['id']
        complete = client.wait_turn(turn_id)
        reply = client.messages.get(turn_id)
        if reply is None:
            reply = next((item.get('text') or item.get('review') for item in reversed(complete.get('items', []))
                          if item.get('type') in ('agentMessage', 'exitedReviewMode')), None)
        if reply:
            output.write_text(reply, encoding='utf-8')
        usage_keys = {'inputTokens': 'input_tokens', 'cachedInputTokens': 'cached_input_tokens',
                      'outputTokens': 'output_tokens', 'reasoningOutputTokens': 'reasoning_output_tokens',
                      'cacheWriteInputTokens': 'cache_write_input_tokens', 'totalTokens': 'total_tokens'}
        if complete['status'] == 'interrupted':
            raise InterruptedError()
        native.update({
            'codex_session_id': client.thread_id,
            'usage': {usage_keys[key]: value for key, value in (client.usage or {}).items() if key in usage_keys},
            'thread_usage': {usage_keys[key]: value for key, value in client.thread_usage.items() if key in usage_keys},
            'error': (complete.get('error') or {}).get('message')})
        return (0 if complete['status'] == 'completed' else 1), native
    finally:
        client.close()
        # Closing App Server releases its native session writer before moving the rollout.
        warnings = archive_sessions(cli, env, archive_after, errors, device)
        if warnings:
            native['archive_warnings'] = warnings
