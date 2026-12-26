#!/usr/bin/env python3
"""Project workbench UI and a private MCP Tasks endpoint. Standard library only."""
import argparse
import errno
from datetime import datetime, timezone
import hmac
import html
import hashlib
import getpass
import json
import os
import re
from pathlib import Path
import secrets
import shlex
import signal
import socket
import subprocess
import sys
import time
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse
from urllib.parse import quote
from socketserver import TCPServer

import wevia_capabilities as capabilities

import bridge
import subscription
import native_features
import workbench as wb
import live_updates as live
import sessions
import session_service
import native_runtime
import attachments
import updater
import model_catalog
import remote_browser
import pigeons_devices
import codex_tasks
import github_events
import usage_ledger
import local_rpc
import ssh_exec
import wevia_console

ROOT = Path(__file__).resolve().parent
if not wb.NODE_STATE and (ROOT/'sync_tasks.py').is_file():
    import sync_tasks
    import cache_manager
WEB = ROOT / 'web' if (ROOT / 'web').is_dir() else ROOT
STATE = wb.STATE
PORT = wb.WEB_PORT
CSRF = secrets.token_urlsafe(32)
CSP_NONCE = secrets.token_urlsafe(32)
PROTOCOL = '2026-07-28'
TASKS = 'io.modelcontextprotocol/tasks'
GITHUB_RECEIVER = None
GITHUB_OWNER_TOKEN = secrets.token_hex(32)
GITHUB_RECEIVER_LOCK = threading.RLock()
GITHUB_RECEIVER_ERROR = None


def tail(path, limit=180000):
    if not path.is_file() or path.is_symlink():
        return ''
    with path.open('rb') as source:
        size = source.seek(0, 2)
        source.seek(max(0, size - limit))
        return ('[显示末尾内容]\n' if size > limit else '') + source.read().decode(errors='replace')


USAGE_QUERY = subscription.USAGE_QUERY


def execution_device_name():
    # The launcher passes the actual node state, not a guessed sibling path.
    state = os.environ.get('WEVIA_NODE_STATE_DIR')
    if state:
        try:
            value = json.loads((Path(state) / 'device.json').read_text(encoding='utf-8-sig'))
            name = value.get('name') if isinstance(value, dict) else None
            if isinstance(name, str) and name.strip():
                return name
        except (OSError, ValueError):
            pass
    return socket.gethostname()


def project_folders(path=None):
    """Browse the same filesystem and account used to start the local Claude CLI."""
    from wevia_platform import mount_points
    directory = Path(wb.resolve_workspace(path if path is not None else str(Path.home())))
    children = []
    try:
        with os.scandir(directory) as entries:
            for entry in entries:
                try:
                    if entry.is_dir():
                        children.append({'name': entry.name, 'path': entry.path})
                except OSError:
                    continue
    except OSError as error:
        raise ValueError('无法读取所选目录：' + str(directory)) from error
    return {'path': str(directory), 'parent': str(directory.parent) if directory.parent != directory else None,
            'roots': mount_points(), 'folders': sorted(children, key=lambda row: (row['name'].casefold(), row['name']))}


def quota():
    return subscription.query(STATE, fresh_after=time.time()) if wb.NODE_STATE else subscription.query(STATE)


def github_receiver_status():
    store=github_events.Store(wb.STATE)
    info={'running':github_receiver_running(),'host':'127.0.0.1','port':github_events.PORT,
          'config_path':str(store.state/github_events.CONFIG),'repositories':[],'invalid_entries':0}
    try:
        info.update(store.public_configuration())
    except ValueError as error:
        info['configuration_error']=str(error)
    if GITHUB_RECEIVER_ERROR:
        info['receiver_error']=GITHUB_RECEIVER_ERROR
    return info


def github_receiver_running():
    if GITHUB_RECEIVER is not None:
        return True
    if not wb.NODE_STATE or not os.environ.get('WEVIA_SESSION_PROGRAM'):
        return False
    control=wb.STATE/'github-receiver'
    marker=wb.read(control/'ready.json',{})
    if marker.get('port')!=github_events.PORT or not marker.get('pid'):
        return False
    import wevia_process
    try:
        status=wevia_process.call('process-status',control)
        return status.get('running') is True and status.get('pid')==marker['pid']
    except (OSError, RuntimeError, subprocess.SubprocessError):
        return False


def start_managed_github_receiver():
    import wevia_process
    control=wb.STATE/'github-receiver'
    control.mkdir(exist_ok=True,mode=0o700)
    marker=control/'ready.json'
    launch=wevia_process.start_command(control,control,control/'receiver.log',
        [str(ROOT/'github_events.py'),'receive',str(wb.STATE),str(marker),str(github_events.PORT)])
    deadline=time.monotonic()+3
    while time.monotonic()<deadline:
        if github_receiver_running():
            return
        status=wevia_process.call('process-status',control)
        if not status.get('running') or status.get('pid')!=launch.get('pid'):
            break
        time.sleep(.05)
    raise OSError('Webhook 接收进程未就绪，请查看 github-receiver/receiver.log')


def ensure_github_receiver():
    global GITHUB_RECEIVER,GITHUB_RECEIVER_ERROR
    with GITHUB_RECEIVER_LOCK:
        if not github_receiver_running():
            status=github_receiver_status()
            if not status['repositories']:
                GITHUB_RECEIVER_ERROR='没有可用的 GitHub Webhook 仓库配置'
            else:
                try:
                    if wb.NODE_STATE and os.environ.get('WEVIA_SESSION_PROGRAM'):
                        start_managed_github_receiver()
                    else:
                        server=github_events.receiver(wb.STATE)
                        thread=threading.Thread(target=server.serve_forever,name='github-webhook-http',daemon=True)
                        try:
                            thread.start()
                        except BaseException:
                            server.server_close()
                            raise
                        GITHUB_RECEIVER=server
                    GITHUB_RECEIVER_ERROR=None
                except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                    GITHUB_RECEIVER_ERROR='GitHub Webhook 接收器未启动：'+str(error)
        return github_receiver_status()


def submit_github_watch(route, arguments, *, expected_session=None):
    session = expected_session if expected_session is not None else wb.state(route).get('session_id')

    def check_new_watch():
        state = wb.state(route)
        if state.get('session_id') != session:
            raise ValueError('原生会话已变化')
        # The node owns the durable queue. PTY availability matters only
        # when delivering a continuous notification, not when subscribing.
        if not wb.NODE_STATE and not (state.get('native') or {}).get('github_event_watch'):
            raise ValueError('当前受管会话不支持 GitHub 事件监听')
        if not github_receiver_running() and wb.NODE_STATE:
            ensure_github_receiver()
        if not github_receiver_running():
            raise ValueError('GitHub Webhook 接收器未启动，请检查当前执行节点的 Webhook 配置')

    return github_events.Store(wb.STATE).submit(route, session, arguments, before_create=check_new_watch)


def session_route(project, session):
    session = sessions.validate_id(session)
    route = sessions.resolve(project, session)
    if not route:
        # A terminal-only session may never have had a dashboard route.
        # Verify the native log in this account and project before indexing it.
        if (not wb.NODE_STATE or sessions.project_id(project)!=project
                or not native_features.project_transcript(Path(wb.config(project)['workspace']),session)):
            raise ValueError('当前项目找不到该原生会话，请核对项目和会话 ID')
        route = sessions.create(project,session,fresh=False)
    return route


def notice_route(session):
    """A session knows its own ID but not which project it is listed under."""
    session = sessions.validate_id(session)
    for rescan in (False, True):
        if rescan:
            wb.NATIVE_PROJECT_SCAN_AT = float('-inf')
        projects = [row['id'] for row in wb.projects()]
        for project in projects:
            if route := sessions.runtime(project, session):
                return route
        for project in projects:
            try:
                return session_route(project, session)
            except ValueError:
                continue
    raise ValueError(f'接入节点的当前账户中找不到会话 {session}。notify_session 须为此节点上 Claude 会话的 CLAUDE_CODE_SESSION_ID')


def github_owner_operation(operation, arguments):
    store = github_events.Store(wb.STATE)
    if not isinstance(arguments, dict):
        raise ValueError('监听操作参数无效')
    if operation == 'receiver_status':
        return github_receiver_status()
    if operation == 'receiver_start':
        return ensure_github_receiver()
    if operation == 'list':
        return store.owner_list(arguments.get('cursor', 0), arguments.get('limit', 50))
    if operation == 'get':
        return store.owner_status(arguments.get('task_id'))
    if operation == 'events':
        return store.owner_events(arguments.get('task_id'), arguments.get('offset', 0), arguments.get('limit', 50))
    if operation == 'cancel':
        return {'accepted': True, 'record': store.owner_cancel(arguments.get('task_id'))}
    if operation == 'watch':
        session = arguments.get('session')
        request_id = arguments.get('request_id')
        if not isinstance(session,str) or not isinstance(request_id,str) or not re.fullmatch('[a-f0-9]{32}',request_id):
            raise ValueError('请选择原生会话并提供监听提交 ID')
        route = session_route(arguments.get('id'), session)
        params = {k: v for k, v in arguments.items() if k not in ('id', 'session')}
        task = submit_github_watch(route, params, expected_session=session)
        return store.owner_status(task['taskId'])
    if operation in ('task_session', 'task_notice'):
        session = arguments.get('session')
        route = notice_route(session)
        if operation == 'task_notice':
            event = arguments.get('event')
            task = event.get('task') if isinstance(event, dict) else None
            store.notify(route, session, task.get('id') if isinstance(task, dict) else None, arguments.get('note'), event)
        return {'session': session}
    raise ValueError('未知监听操作')


def session_tools():
    return [codex_tasks.codex_owned.tool_schema(codex_tasks.TOOL), codex_tasks.DEVICES_TOOL,
            codex_tasks.MODELS_TOOL, codex_tasks.OUTPUT_TOOL, codex_tasks.ANSWER_TOOL, github_events.TOOL]


def session_toolset_revision():
    return hashlib.sha256(json.dumps(session_tools(), sort_keys=True, separators=(',',':'),
                                      ensure_ascii=True).encode('ascii')).hexdigest()


def rpc_response(project_id, request):
    if 'id' not in request:
        return None
    identifier = request['id']
    method = request.get('method')
    params = request.get('params', {})
    def answer(value):
        return {'jsonrpc': '2.0', 'id': identifier, 'result': value}
    def error(code, message, data=None):
        value = {'code': code, 'message': message}
        if data is not None:
            value['data'] = data
        return {'jsonrpc': '2.0', 'id': identifier, 'error': value}
    if not isinstance(method, str):
        return error(-32600, 'Invalid request')
    if not isinstance(params, dict):
        return error(-32602, 'Invalid params')
    meta = params.get('_meta', {})
    if not isinstance(meta, dict):
        return error(-32602, 'Invalid metadata')
    client = meta.get('io.modelcontextprotocol/clientCapabilities', {})
    capabilities = client.get('extensions', {}) if isinstance(client, dict) else None
    if not isinstance(capabilities, dict):
        return error(-32602, 'Invalid client capabilities')
    if method == 'server/discover':
        return answer({'resultType': 'complete', 'supportedVersions': [PROTOCOL],
            'capabilities': {'tools': {}, 'extensions': {TASKS: {}}},
            '_meta': {'io.modelcontextprotocol/serverInfo': {'name': 'project-workbench', 'version': '1.2'},
                      'wevia/toolsetRevision':session_toolset_revision()},
            'instructions': 'delegate_to_codex 可派单给 Codex。传入 device 和目标项目的绝对路径 workspace 可选择已配对设备。'
                '遇到 state=question 时，用 answer_codex_question 回答并继续；'
                'list_codex_devices 查看接单设备，list_codex_models 查询模型和思考档位，get_codex_output 查看日志。'
                + github_events.INSTRUCTIONS,
            'ttlMs': 60000, 'cacheScope': 'private'})
    if meta.get('io.modelcontextprotocol/protocolVersion') != PROTOCOL:
        return error(-32022, 'Unsupported protocol version', {'supportedVersions': [PROTOCOL]})
    if method == 'tools/list':
        return answer({'resultType': 'complete', 'tools': session_tools()})
    if method == 'notifications/initialized':
        return None
    if (method == 'tools/call' and params.get('name') in (
            codex_tasks.TOOL['name'], codex_tasks.ANSWER_TOOL['name'], github_events.TOOL['name'])) or method.startswith('tasks/'):
        if TASKS not in capabilities:
            return error(-32021, 'MCP Tasks capability is required', {'requiredCapabilities': {'extensions': {TASKS: {}}}})
    task_id = params.get('taskId')
    codex_task = isinstance(task_id, str) and task_id.startswith(codex_tasks.PREFIX)
    github_task = isinstance(task_id, str) and task_id.startswith(github_events.PREFIX)
    try:
        if method == 'tools/call':
            arguments = params.get('arguments', {})
            if params.get('name') == codex_tasks.TOOL['name']:
                return answer(codex_tasks.submit(project_id, arguments))
            if params.get('name') == codex_tasks.ANSWER_TOOL['name']:
                return answer(codex_tasks.answer_tool(project_id, arguments))
            if params.get('name') == github_events.TOOL['name']:
                return answer(submit_github_watch(project_id,arguments))
            read = {codex_tasks.DEVICES_TOOL['name']: codex_tasks.list_devices,
                    codex_tasks.MODELS_TOOL['name']: codex_tasks.list_models,
                    codex_tasks.OUTPUT_TOOL['name']: codex_tasks.read_output}.get(params.get('name'))
            if read:
                return answer({'resultType':'complete','content':[{'type':'text','text':json.dumps(read(project_id, arguments),ensure_ascii=False)}]})
            if params.get('name') == 'run_tests':
                return error(-32602, 'run_tests 已退役。请通过原生终端或 Workbench SSH 在目标设备上执行测试。')
            if params.get('name') == 'get_test_output':
                return error(-32602, 'get_test_output 已退役。已有日志可在协作台的验证记录中查看。')
            return error(-32602,'Unknown tool')
        if github_task and method in ('tasks/get', 'tasks/cancel', 'tasks/update'):
            store = github_events.Store(wb.STATE)
            session = wb.state(project_id).get('session_id')
            if method == 'tasks/cancel':
                store.cancel(project_id, session, task_id)
                return answer({'resultType': 'complete'})
            status = store.status(project_id, session, task_id)
            if method == 'tasks/get':
                return answer(status)
            return error(-32602, 'This task does not request client input')
        if method == 'tasks/get':
            return answer(codex_tasks.ticket_status(project_id, task_id) if codex_task else wb.task(project_id, task_id))
        if method == 'tasks/cancel':
            if codex_task:
                codex_tasks.cancel(project_id, task_id)
            else:
                (wb.job_path(project_id, task_id) / 'cancel').touch()
            return answer({'resultType': 'complete'})
        if method == 'tasks/update':
            if codex_task:
                codex_tasks.ticket_path(project_id, task_id)
            else:
                wb.job_path(project_id, task_id)
            return error(-32602, 'This task does not request client input')
        if method in ('resources/list', 'prompts/list'):
            return answer({'resultType': 'complete', 'resources' if method.startswith('resources') else 'prompts': []})
        return error(-32601, 'Method not found')
    except ValueError as exc:
        return error(-32602, str(exc))
    except Exception as exc:
        return answer({'resultType': 'complete', 'content': [{'type': 'text', 'text': str(exc)}], 'isError': True})


class HTTPHandler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *args):
        pass

    def begin_get(self):
        lengths = self.headers.get_all('Content-Length', [])
        if self.headers.get('Transfer-Encoding') or (lengths and lengths != ['0']):
            self.close_connection = True
            self.send_value(400, {'error': 'GET 请求不能携带正文'})
            return False
        return True

    def send_value(self, code, value=None, kind='application/json; charset=utf-8', conditional=False, filename=None):
        data = b'' if value is None else value if isinstance(value, bytes) else (json.dumps(value, ensure_ascii=False).encode() if not isinstance(value, str) else value.encode())
        tag = None
        heartbeat = {}
        if conditional and code == 200:
            comparable = data
            if isinstance(value,dict) and isinstance(value.get('state'),dict) and 'now' in value:
                heartbeat = {'X-Workbench-Now':value['now'],
                             'X-Workbench-Updated-At':value['state'].get('updated_at',''),
                             'X-Workbench-Poll-At':value['state'].get('last_poll_at','')}
                comparable = json.dumps({**value,'now':None,'state':{
                    k:v for k,v in value['state'].items() if k not in ('updated_at','last_poll_at')}},ensure_ascii=False).encode()
            tag = 'W/"' + hashlib.sha256(comparable).hexdigest() + '"'
            if self.headers.get('If-None-Match') == tag:
                code = 304
        self.send_response(code)
        self.send_header('Content-Type', kind)
        if filename:
            self.send_header('Content-Disposition', "attachment; filename*=UTF-8''" + quote(filename))
        if code != 304:
            self.send_header('Content-Length', str(len(data)))
        if tag:
            self.send_header('ETag',tag)
        for key,item in heartbeat.items():
            self.send_header(key,item)
        self.send_header('Cache-Control', 'no-store')
        self.send_header('X-Content-Type-Options', 'nosniff')
        if self.close_connection:
            self.send_header('Connection', 'close')
        if isinstance(self, Handler):
            self.send_header('Content-Security-Policy', "default-src 'self'; script-src 'nonce-" + CSP_NONCE +
                             "'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'")
        self.end_headers()
        if code != 304:
            self.wfile.write(data)

    def reject_post(self, code, reason):
        # Respond before reading an unauthenticated body. Drain a small pending
        # write so a TCP reset cannot truncate the JSON response on close.
        self.close_connection = True
        self.send_value(code, {'error':reason})
        self.wfile.flush()
        try:
            size=int(self.headers.get('Content-Length',0))
            if size>0:
                self.connection.settimeout(1)
                self.rfile.read1(min(size,65536))
        except (OSError,ValueError):
            pass

    def body_length(self, allow_empty=False):
        lengths = self.headers.get_all('Content-Length', [])
        if self.headers.get('Transfer-Encoding') or len(lengths) != 1 or not re.fullmatch(r'[0-9]+', lengths[0]):
            self.close_connection = True
            raise ValueError('请求长度无效')
        try:
            length = int(lengths[0])
        except ValueError:
            self.close_connection = True
            raise ValueError('请求长度无效') from None
        if not int(not allow_empty) <= length <= sys.maxsize:
            self.close_connection = True
            raise ValueError('请求长度无效')
        return length

    def body(self):
        length = self.body_length()
        data = self.rfile.read(length)
        if len(data) != length:
            self.close_connection = True
            raise ValueError('请求正文尚未完整接收')
        value = json.loads(data)
        if not isinstance(value, dict):
            raise ValueError('请求必须是 JSON 对象')
        return value


class MCPHandler(HTTPHandler):
    def do_GET(self):
        if not self.begin_get():return
        self.send_value(405, {'error': 'Use JSON-RPC POST'})

    def do_POST(self):
        url = urlparse(self.path)
        if not url.path.startswith('/mcp/'):
            self.reject_post(404,'未知的 MCP 端点')
            return
        self.mcp(url)

    def mcp(self, url):
        project_id = url.path.removeprefix('/mcp/')
        try:
            expected = 'Bearer ' + wb.token(project_id)
            if not hmac.compare_digest(self.headers.get('Authorization', ''), expected):
                self.reject_post(401,'Unauthorized'); return
            ports = (self.server.server_address[1], wb.FORWARD_PORT)
            hosts = {f'{host}:{port}' for host in ('127.0.0.1', 'localhost') for port in ports}
            origins = {'http://' + host for host in hosts}
            if self.headers.get('Host') not in hosts or (self.headers.get('Origin') and self.headers['Origin'] not in origins):
                self.reject_post(403,'Invalid origin'); return
            request = self.body()
            response = rpc_response(project_id, request)
            self.send_value(202 if response is None else 200, response)
        except ValueError as exc:
            self.send_value(400, {'error': str(exc)})


class OwnerHandler(HTTPHandler):
    """The original HTTP port contains only independently authorized control routes."""
    def local_host(self):
        host = re.fullmatch(r'(?:127\.0\.0\.1|localhost):([0-9]{1,5})', self.headers.get('Host', ''))
        return bool(host and 0 < int(host[1]) <= 65535)

    def do_GET(self):
        if not self.begin_get():return
        self.send_value(403, {'error': '请从织域面板打开当前账户的控制台。'})

    def do_POST(self):
        url = urlparse(self.path)
        if url.path.startswith('/mcp/'):
            MCPHandler.mcp(self, url)
            return
        if url.path not in ('/api/github-owner', '/api/project-owner'):
            self.reject_post(404, '页面不存在')
            return
        import wevia_loopback
        token = self.headers.get('X-Wevia-Github-Owner', '')
        if (not self.local_host() or self.headers.get('Origin') is not None
                or not token.isascii() or not hmac.compare_digest(token, GITHUB_OWNER_TOKEN)
                or not wevia_loopback.owned_by_node_account(self.connection)):
            self.reject_post(403, '需要执行账户凭证')
            return
        try:
            request = self.body()
            if url.path == '/api/project-owner':
                import weviar_project_session
                result = weviar_project_session.owner_operation(request.get('operation'), request.get('arguments'))
            else:
                result = github_owner_operation(request.get('operation'), request.get('arguments'))
            self.send_value(200, result)
        except (ValueError, KeyError, TypeError) as error:
            self.send_value(400, {'error': str(error)})
        except Exception as error:
            self.send_value(500, {'error': str(error)})


STANDALONE_PATHS = {
    '/api/context', '/api/changes', '/api/apply', '/api/project-sync', '/api/caches',
    '/api/test-output', '/api/cancel-test', '/api/pigeons',
    *(f'/assets/{name}.{ext}' for name in ('sync-editor','project-sync','cache-ui') for ext in ('js','css')),
}


def standalone_path(path):
    return path.startswith('/api/sync-') or path in STANDALONE_PATHS


NODE_CC_ASSETS = frozenset(('/assets/cc.js','/assets/cc-chat.js','/assets/cc.css','/assets/desktop-ui.css','/assets/xterm.js','/assets/xterm.css','/assets/markdown-it.min.js',
                            '/assets/usage-ui.css','/assets/usage-ui.js','/assets/reset-cards.js','/assets/native-commands.zh-CN.js'))


class Handler(HTTPHandler):
    def authorized(self):
        port = self.server.server_address[1]
        expected = getattr(self.server, 'console_credential', None)
        supplied = self.headers.get('X-Wevia-Console', '')
        return (self.headers.get('Host') in (f'127.0.0.1:{port}', f'localhost:{port}')
                and isinstance(expected, str) and bool(expected) and supplied.isascii()
                and hmac.compare_digest(supplied, expected))

    def events(self, project_id, session_id=None, message_deltas=False):
        route = sessions.resolve(project_id, session_id)
        view = live.ProjectView(route, message_deltas=message_deltas) if route else None
        initial = True
        self.send_response(200)
        self.send_header('Content-Type','text/event-stream; charset=utf-8')
        self.send_header('Cache-Control','no-store')
        self.send_header('X-Accel-Buffering','no')
        self.send_header('X-Content-Type-Options','nosniff')
        self.send_header('Connection', 'close')
        self.close_connection = True
        self.end_headers()
        self.connection.settimeout(15)
        version = live.revision(route or project_id)
        heartbeat = 0
        try:
            while True:
                if view:
                    kind,value = view.refresh()
                elif initial:
                    kind,value = 'snapshot',session_service.view(project_id, session_id)
                else:
                    kind,value = None,None
                initial = False
                if kind:
                    if kind == 'snapshot':
                        value = {**value,'id':project_id,'route_id':route,'historical':route is None,'csrf':CSRF}
                    self.wfile.write(('event: '+kind+'\ndata: '+json.dumps(value,ensure_ascii=False)+'\n\n').encode())
                    self.wfile.flush()
                    heartbeat = time.monotonic()+5
                elif time.monotonic() >= heartbeat:
                    self.wfile.write(('event: heartbeat\ndata: '+json.dumps({'now':wb.now()})+'\n\n').encode())
                    self.wfile.flush()
                    heartbeat = time.monotonic()+5
                version = live.wait(route or project_id,version,timeout=1)
                # Coalesce adjacent token and state writes into one view update.
                time.sleep(.05)
        except (OSError,ValueError,KeyError):
            return

    def do_GET(self):
        if not self.begin_get():return
        url = urlparse(self.path)
        if not self.authorized():
            self.send_value(403, {'error': '请从织域面板打开当前账户的控制台。'}); return
        query = parse_qs(url.query)
        if wb.NODE_STATE and (standalone_path(url.path)
                or url.path.startswith('/assets/') and url.path not in NODE_CC_ASSETS
                or url.path == '/api/artifact' and ('job' in query or query.get('kind',[''])[0] not in ('stderr','stream'))):
            self.send_value(404, {'error':'页面不存在'})
            return
        try:
            if url.path == '/':
                template = 'cc.html' if wb.NODE_STATE and WEB == ROOT else 'dashboard.html'
                page = (WEB / template).read_text(encoding='utf-8')
                page = page.replace('nonce="__CSRF__"', 'nonce="'+CSP_NONCE+'"').replace('__CSRF__', CSRF)
                if wb.NODE_STATE:
                    page = re.sub(r'<!-- standalone -->.*?<!-- /standalone -->','',page,flags=re.S)
                    flags = native_features.session_capabilities()
                    attributes = ' '.join(f'data-{key.replace("_", "-")}="{"available" if enabled else "unavailable"}"'
                                          for key, enabled in flags.items())
                    device = html.escape(execution_device_name(), quote=True)
                    try:
                        viewers = ' '.join(remote_browser.node_viewers(STATE))
                    except (ValueError, OSError):
                        viewers = ''
                    attributes += f' data-browser-routes="{viewers}" data-cc-stream="1"'
                    page = page.replace('<body>', f'<body class="wevia-node-claude" {attributes} data-execution-device="{device}">', 1)
                    page = page.replace('Claude 项目协作台</title>',
                                        'Claude Code · ' + device + '</title>', 1)
                self.send_value(200, page, 'text/html; charset=utf-8')
            elif url.path == '/assets/reset-cards.js':
                self.send_value(200,(WEB/'reset-cards.js').read_bytes(),'application/javascript')
            elif wb.NODE_STATE and url.path in ('/assets/cc.js','/assets/cc-chat.js','/assets/cc.css','/assets/xterm.js','/assets/xterm.css'):
                name = url.path.rsplit('/',1)[1]
                source = (WEB / 'vendor' if name.startswith('xterm.') else WEB) / name
                self.send_value(200, source.read_bytes(), 'text/css' if name.endswith('.css') else 'application/javascript')
            elif url.path == '/assets/markdown-it.min.js':
                self.send_value(200, (WEB / 'vendor/markdown-it.min.js').read_text(), 'application/javascript; charset=utf-8')
            elif url.path in ('/assets/wevia-ui.css', '/assets/project-sync.js', '/assets/project-sync.css', '/assets/streaming-markdown.js', '/assets/sync-editor.js', '/assets/sync-editor.css', '/assets/slash-commands.js', '/assets/slash-commands.css', '/assets/native-commands.zh-CN.js', '/assets/session-ui.js', '/assets/session-ui.css', '/assets/runtime-ui.js', '/assets/runtime-ui.css', '/assets/input-files.js', '/assets/update-ui.js', '/assets/desktop-ui.js', '/assets/desktop-ui.css', '/assets/usage-ui.js', '/assets/usage-ui.css', '/assets/cache-ui.js', '/assets/cache-ui.css'):
                filename = url.path.rsplit('/', 1)[1]
                self.send_value(200, (WEB / filename).read_text(), 'application/javascript; charset=utf-8' if filename.endswith('.js') else 'text/css; charset=utf-8')
            elif url.path == '/health':
                self.send_value(200, {'app': 'wevia-claude' if wb.NODE_STATE else 'wevia-workbench',
                                      'root': str(ROOT), **({'owner': getpass.getuser(), 'state': str(STATE),
                                         'version': __import__('wevia_update').VERSION, 'extended_operations': True, 'github_watch_operations':True,
                                         'agent_panel':True, 'owner_port':getattr(self.server,'owner_port',None),
                                         'codex_owner_port': codex_tasks.codex_owned.owner_port(),
                                         **native_features.session_capabilities(),
                                         'interactive_terminal':True} if wb.NODE_STATE else {})})
            elif url.path == '/api/pigeons':
                self.send_value(200, pigeons_devices.status())
            elif url.path == '/api/projects':
                rows = wb.projects()
                self.send_value(200, {'projects': rows, 'selected': wb.read(STATE / 'projects.json', {}).get('selected'),
                                     'quota': wb.read(subscription.cache_path(STATE)),
                                     **({'csrf': CSRF} if wb.NODE_STATE else {})},conditional=True)
            elif wb.NODE_STATE and url.path == '/api/project-folders':
                self.send_value(200, project_folders(query.get('path', [None])[0]))
            elif url.path == '/api/project':
                self.send_value(200, session_service.view(query.get('id', [''])[0],query.get('session',[''])[0]),conditional=True)
            elif url.path == '/api/events':
                self.events(query.get('id',[''])[0],query.get('session',[''])[0], query.get('message_deltas') == ['1'])
            elif url.path == '/api/sessions':
                project = query.get('id',[''])[0]
                if wb.NODE_STATE:
                    import cc_terminal
                    refresh = query.get('refresh', ['1'])[0].lower() in ('1','true')
                    self.send_value(200,cc_terminal.catalog(project, refresh=refresh))
                else:
                    self.send_value(200, sessions.catalog(project,refresh=query.get('refresh',['0'])[0].lower() in ('1','true')))
            elif wb.NODE_STATE and url.path == '/api/cc-running':
                import cc_terminal
                self.send_value(200,{'sessions':cc_terminal.running_sessions()})
            elif wb.NODE_STATE and url.path == '/api/cc-notifications':
                import cc_terminal
                sid = sessions.validate_id(query.get('session',[''])[0])
                route = sessions.resolve(query.get('id',[''])[0],sid,require=True)
                self.send_value(200,cc_terminal.notification_status(route,sid))
            elif wb.NODE_STATE and url.path == '/api/agent-live':
                import agent_panel
                offsets = {key:int(query[key][0]) for key in ('after','revision') if key in query}
                self.send_value(200,agent_panel.live(query['id'][0],query['session'][0],
                                                     source=query.get('source',[None])[0],**offsets))
            elif wb.NODE_STATE and url.path == '/api/agent-tool':
                import agent_panel
                self.send_value(200,agent_panel.tool(query['id'][0],query['session'][0],query['tool'][0]))
            elif wb.NODE_STATE and url.path == '/api/cc-messages':
                import cc_terminal
                offsets = {key:int(query[key][0]) for key in ('before','after') if key in query}
                self.send_value(200,cc_terminal.chat_page(query.get('id',[''])[0],query.get('session',[''])[0],
                                                          source=query.get('source',[None])[0],**offsets))
            elif wb.NODE_STATE and url.path == '/api/cc-files':
                import cc_terminal
                self.send_value(200,cc_terminal.session_files(query.get('id',[''])[0],query.get('session',[''])[0]))
            elif url.path == '/api/session-history':
                self.send_value(200, sessions.history(query.get('id',[''])[0],query.get('session',[''])[0],int(query.get('offset',['0'])[0])))
            elif url.path == '/api/models':
                self.send_value(200, {'model_catalog': model_catalog.status(query.get('id',[''])[0])})
            elif url.path == '/api/tool-detail':
                self.send_value(200, session_service.tool(query.get('id',[''])[0],query.get('session',[''])[0],query.get('tool',[''])[0],int(query.get('offset',['0'])[0])))
            elif url.path == '/api/tool-image':
                data,kind = session_service.tool_image(query.get('id',[''])[0],query.get('session',[''])[0],
                    query.get('tool',[''])[0],int(query.get('index',['0'])[0]),
                    (2 << 20) if query.get('inline',['0'])[0].lower() in ('1','true') else None)
                self.send_value(200,data,kind)
            elif url.path == '/api/tool-image-chunk':
                self.send_value(200, session_service.tool_image_chunk(query.get('id',[''])[0],query.get('session',[''])[0],
                    query.get('tool',[''])[0],int(query.get('index',['0'])[0]),int(query.get('offset',['0'])[0]),
                    int(query.get('limit',['65536'])[0]),query.get('revision',[None])[0]))
            elif url.path == '/api/native-task-output':
                project=query.get('id',[''])[0]
                route=sessions.resolve(project,query.get('session',[''])[0]) or project
                self.send_value(200, wb.rpc(route,'task_output',session_id=query.get('session',[''])[0],task_id=query.get('task',[''])[0],offset=int(query.get('offset',['0'])[0])))
            elif url.path == '/api/attachment-chunk':
                import base64
                meta, file = attachments.find(query.get('id',[''])[0], query.get('session',[''])[0],
                                              query.get('attachment',[''])[0])
                size = file.stat().st_size
                offset = int(query.get('offset',['0'])[0])
                limit = int(query.get('limit',['65536'])[0])
                if not 0 <= offset <= size or not 1 <= limit <= 65536:
                    raise ValueError('附件读取位置或长度无效')
                with file.open('rb') as stream:
                    stream.seek(offset)
                    raw = stream.read(limit)
                next_offset = offset + len(raw)
                self.send_value(200, {'attachment': meta, 'data': base64.b64encode(raw).decode('ascii'),
                    'encoding': 'base64', 'offset': offset, 'next_offset': next_offset, 'size': size, 'more': next_offset < size})
            elif url.path == '/api/attachment-image':
                meta, file = attachments.find(query.get('id',[''])[0],query.get('session',[None])[0],query.get('attachment',[''])[0])
                if file.stat().st_size > 2 << 20:
                    raise ValueError('图片超过 2 MiB 内联上限，请使用 agent.claude.attachment_read 分片读取')
                with file.open('rb') as stream:
                    raw = stream.read((2 << 20) + 1)
                kind = attachments.image_type(raw)
                if len(raw) > 2 << 20 or not kind or kind != meta['media_type']:
                    raise ValueError('附件不是可内联的完整图片')
                self.send_value(200,raw,kind)
            elif url.path in ('/api/attachment', '/api/attachment-preview'):
                meta, file = attachments.find(query.get('id', [''])[0], query.get('session', [None])[0], query.get('attachment', [''])[0])
                if url.path == '/api/attachment-preview':
                    with file.open('rb') as stream:
                        raw = stream.read(65536)
                    try:
                        text = raw.decode('utf-8')
                    except UnicodeDecodeError as error:
                        text = raw[:error.start].decode('utf-8') if error.reason == 'unexpected end of data' else None
                    if text is not None and '\0' in text:
                        text = None
                    self.send_value(200, {'text': text, 'truncated': file.stat().st_size > len(raw)})
                else:
                    with file.open('rb') as stream:
                        self.send_response(200)
                        self.send_header('Content-Type',meta['media_type'])
                        if meta['kind'] != 'image':
                            self.send_header('Content-Disposition',"attachment; filename*=UTF-8''"+quote(meta['name']))
                        self.send_header('Content-Length',str(os.fstat(stream.fileno()).st_size))
                        self.send_header('Cache-Control','no-store')
                        self.send_header('X-Content-Type-Options','nosniff')
                        self.end_headers()
                        while block := stream.read(256*1024):
                            self.wfile.write(block)
            elif url.path == '/api/file-suggestions':
                route = sessions.resolve(query.get('id', [''])[0], query.get('session', [None])[0], require=True)
                self.send_value(200, native_runtime.file_suggestions(route, query.get('query', [''])[0]))
            elif url.path == '/api/settings':
                identifier = query.get('id', [''])[0]
                self.send_value(200, wb.settings_snapshot(identifier))
            elif url.path == '/api/sync-plan':
                self.send_value(200, {'plan': wb.sync_merge.current(query.get('id', [''])[0])})
            elif url.path == '/api/project-sync':
                import project_sync
                self.send_value(200,project_sync.status(query.get('id',[''])[0]))
            elif url.path == '/api/sync-tasks':
                project=query.get('id',[''])[0];identifier=query.get('task',[''])[0]
                self.send_value(200,{'task':sync_tasks.status(project,identifier) if identifier else sync_tasks.latest(project)})
            elif url.path == '/api/token-usage':
                self.send_value(200, usage_ledger.cached(), conditional=True)
            elif url.path == '/api/caches':
                self.send_value(200,cache_manager.status(query.get('id',[''])[0]),conditional=True)
            elif url.path == '/api/sync-file':
                self.send_value(200, wb.sync_merge.detail(query.get('id', [''])[0], query.get('plan', [''])[0], query.get('path', [''])[0], include_diffs=query.get('diff') == ['1']))
            elif url.path == '/api/test-output':
                route=session_service.job_route(query.get('id',[''])[0],query.get('session',[''])[0],query.get('job',[''])[0])
                self.send_value(200,wb.test_output(route,query.get('job',[''])[0],
                    int(query.get('offset',['0'])[0]),int(query.get('max_bytes',['16000'])[0]),query.get('stream',['test'])[0]))
            elif url.path == '/api/artifact':
                identifier = query.get('id', [''])[0]
                if query.get('job'):
                    identifier = session_service.job_route(identifier,query.get('session',[''])[0],query['job'][0])
                elif query.get('kind',[''])[0]!='patch':
                    route = sessions.resolve(identifier,query.get('session',[''])[0])
                    if route is None:
                        self.send_value(200,{'text':'历史会话请在项目对话中查看原生记录。'}); return
                    identifier = route
                base = wb.folder(identifier)
                kind = query.get('kind', [''])[0]
                if kind == 'patch':
                    target = base / 'changes.patch'
                elif kind == 'stderr':
                    target = base / 'cli.stderr'
                elif kind == 'stream':
                    target = base / 'stream.jsonl'
                elif kind == 'request':
                    detail=wb.test_details(identifier,query.get('job',[''])[0])
                    self.send_value(200,{'text':json.dumps(detail,ensure_ascii=False,indent=2)});return
                elif kind in ('test', 'worker'):
                    job = wb.job_path(identifier, query.get('job', [''])[0])
                    target = job / ('round-1-check-1.log' if kind == 'test' else 'worker.log')
                else:
                    raise ValueError('无效的日志类型')
                self.send_value(200, {'text': tail(target)},conditional=True)
            elif url.path == '/api/rules':
                identifier = query.get('id', [''])[0]
                route = sessions.resolve(identifier, query.get('session', [None])[0])
                files=wb.rpc(identifier,'rules')['files'] if wb.state(identifier).get('prepared') else []
                self.send_value(200, {'project_prompt': wb.config(identifier)['system_prompt'],
                    'active_prompt': wb.state(route).get('active_prompt') if route else None,
                    'rules': '\n\n'.join(item['path']+'\n\n'+item['text'] for item in files) or '项目尚未提供指令文件；加载方式由 Claude Code 原生设置决定。'})
            else:
                self.send_value(404, {'error': '页面不存在'})
        except ValueError as exc:
            self.send_value(400, {'error': str(exc)})
        except Exception as exc:
            self.send_value(500, {'error': str(exc)})

    def do_POST(self):
        url = urlparse(self.path)
        if not self.authorized():
            self.reject_post(403, '需要当前控制台实例凭据'); return
        if (url.path.startswith('/mcp/') or url.path in ('/api/github-owner', '/api/project-owner')
                or wb.NODE_STATE and (standalone_path(url.path) or url.path in ('/api/codex-answer','/api/github-watch-cancel'))):
            self.reject_post(404, '页面不存在'); return
        if (self.headers.get('X-Workspace-Token') != CSRF
                or self.headers.get('Origin') != 'https://' + self.headers.get('Host', '')):
            self.reject_post(403,'请求来源校验失败'); return
        try:
            if wb.NODE_STATE and url.path == '/api/cc-attachment' and self.headers.get_content_type() == 'application/octet-stream':
                import cc_terminal
                self.close_connection = True
                params = {k:v[0] for k,v in parse_qs(url.query).items()}
                result = cc_terminal.operate(params.get('id'),{**params,'action':'attachment'},
                    upload=(self.rfile,self.body_length(allow_empty=True)))
                self.send_value(200,result)
                return
            value = self.body()
            identifier = value.get('id', '')
            project = identifier
            if url.path in ('/api/message','/api/connect','/api/stop','/api/native-control','/api/native-response','/api/quota-cancel','/api/context-usage','/api/native-task','/api/github-watch-cancel',
                    '/api/runtime-settings','/api/runtime-apply','/api/extensions','/api/extension-action','/api/attachment','/api/attachment-discard','/api/codex-answer'):
                identifier=sessions.resolve(project,value.get('session'),require=True)
            if wb.NODE_STATE and url.path == '/api/cc-open':
                import cc_terminal
                result = cc_terminal.open_session(project,value['session'],value.get('new') is True,
                                                  value.get('rows',32),value.get('cols',100),terminal=value.get('terminal'),
                                                  reviewed_inputs=value.get('reviewed_inputs'))
                if 'input_review' not in result and 'more_inputs' not in result:
                    result = {k:result[k] for k in ('terminal','session','route')}
                    result['project'] = sessions.project_id(result['route'])
            elif wb.NODE_STATE and url.path == '/api/cc-stream':
                import cc_terminal
                if self.headers.get('Upgrade') != 'weviar-cc-v1':
                    self.reject_post(400, '需要终端连接升级')
                    return
                initial = cc_terminal.stream_start(project, value)
                self.close_connection = True
                self.send_response(101)
                self.send_header('Connection', 'Upgrade')
                self.send_header('Upgrade', 'weviar-cc-v1')
                self.end_headers()
                try:
                    cc_terminal.stream_terminal(self.connection,project,value,initial)
                except Exception:
                    # After the upgrade an HTTP error would corrupt the stream.
                    # Close without acknowledging or retrying an uncertain write.
                    pass
                return
            elif wb.NODE_STATE and url.path == '/api/cc-terminal':
                import cc_terminal
                result = cc_terminal.operate(project,value)
            elif wb.NODE_STATE and url.path == '/api/cc-attachment':
                import cc_terminal
                result = cc_terminal.operate(project,{**value,'action':'attachment'})
            elif wb.NODE_STATE and url.path == '/api/cc-quota-settings':
                with wb.LOCK:
                    snapshot = wb.settings_snapshot(project)
                    if value.get('revision') != snapshot['revision']:
                        raise ValueError('项目设置已变化，请重新打开后核对')
                    settings = snapshot['config']
                    for key in ('auto_resume_on_limit','quota_resume_prompt'):
                        settings[key] = value[key]
                    wb.save_config(project,settings)
                    result = {'auto_resume_on_limit':settings['auto_resume_on_limit']}
            elif url.path == '/api/projects':
                result = wb.register(value.get('workspace', ''), select=not wb.NODE_STATE or value.get('select') is not False)
            elif url.path == '/api/settings':
                with wb.LOCK:
                    if value.get('revision') != wb.settings_snapshot(identifier)['revision']:
                        self.send_value(409, {'error': '配置已变化，请重新载入后保存'}); return
                    wb.save_config(identifier, value['config'])
                    result = {**wb.settings_snapshot(identifier), 'message': '已保存，会话参数在下次启动生效'}
            elif url.path == '/api/message':
                if wb.NODE_STATE and value.get('sync_before'):
                    raise ValueError('节点会话直接使用执行设备上的目录')
                if type(value.get('sync_before',False)) is not bool:raise ValueError('同步后发送必须为开关值')
                result = wb.send(identifier, value.get('text', ''), value.get('message_mode'), value.get('attachments'),value.get('sync_before',False))
            elif url.path == '/api/github-watch-cancel':
                store = github_events.Store(wb.STATE)
                session = wb.state(identifier).get('session_id')
                store.cancel(identifier, session, value.get('task_id'))
                result = {'github_watches': store.list(identifier, session)}
            elif url.path == '/api/attachment':
                result = {'attachment': attachments.upload(identifier, value.get('name'), value.get('data'))}
            elif url.path == '/api/attachment-discard':
                attachments.discard(identifier, value.get('attachment'))
                result = {'ok': True}
            elif url.path == '/api/codex-answer':
                if 'answers' not in value:
                    raise ValueError('请提交回答或明确跳过')
                codex_tasks.answer(identifier, value.get('task_id'), value.get('request_id'), value['answers'])
                result = {'ok': True}
            elif url.path == '/api/cli-update-check':
                result = {'updates':updater.queue(identifier)}
            elif url.path == '/api/models-refresh':
                result = {'model_catalog':model_catalog.refresh(identifier,force=value.get('force') is True)}
            elif url.path == '/api/cli-update-install':
                result = {'updates':updater.queue(identifier,'install')}
            elif url.path == '/api/cli-update-settings':
                result = {'updates':updater.save_settings(identifier,value.get('settings'))}
            elif wb.NODE_STATE and url.path == '/api/agent-options':
                import agent_panel
                result=agent_panel.options(value)
            elif wb.NODE_STATE and url.path == '/api/agent-attach':
                import agent_panel
                result=agent_panel.attach(sessions.resolve(project,value['session'],require=True),value)
            elif wb.NODE_STATE and url.path == '/api/agent-configure':
                import agent_panel
                result=agent_panel.configure(sessions.resolve(project,value['session'],require=True),value)
            elif url.path == '/api/runtime-settings':
                result = {'runtime': native_runtime.settings(identifier)}
            elif url.path == '/api/runtime-apply':
                result = native_runtime.apply(identifier, value.get('settings'))
            elif url.path == '/api/extensions':
                result = {'runtime': native_runtime.extensions(identifier)}
            elif url.path == '/api/extension-action':
                result = native_runtime.extension_action(identifier, value.get('action'), value.get('server'))
            elif url.path == '/api/session-new':
                route=sessions.new_draft(project)
                result={'session_id':wb.state(route)['session_id'],'route_id':route,'message':'已打开新会话草稿；发送首条消息后保存'}
            elif url.path == '/api/session-resume':
                result=sessions.activate(project,value.get('session'))
            elif url.path == '/api/session-rename':
                result=sessions.rename(project,value.get('session'),value.get('title'))
            elif url.path == '/api/session-fork':
                result=sessions.fork(project,value.get('session'),value.get('message_id'),value.get('title'))
            elif url.path == '/api/context-usage':
                result={'context':session_service.context_usage(identifier)}
            elif url.path == '/api/native-task':
                result=session_service.task_action(identifier,value.get('action'),value.get('task_id'),value.get('tool_id'))
            elif url.path == '/api/connect':
                wb.ensure_watch(identifier)
                result = {'message': '正在连接已有会话；不会发送新指令'}
            elif url.path == '/api/stop':
                wb.stop(identifier)
                result = {'message': '已请求停止会话'}
            elif url.path == '/api/native-control':
                result = wb.native_control(identifier,value.get('request'))
            elif url.path == '/api/native-response':
                result = wb.native_response(identifier,value.get('request_id'),value.get('response'))
            elif url.path == '/api/context':
                result = {'context':wb.sync_context(identifier),'message':'项目上下文已更新，现有云端文件保留'}
            elif url.path == '/api/quota-cancel':
                wb.cancel_quota_resume(identifier)
                result = {'message': '已取消本次自动续接，任务保留'}
            elif url.path == '/api/changes':
                result = {'files': wb.refresh_changes(identifier)}
            elif url.path == '/api/apply':
                result = {'plan': wb.sync_merge.apply(identifier, value.get('plan'), value.get('revision'),value.get('include_git')),
                          'message': '合并结果已同步到项目目录，双端同步基线已更新'}
            elif url.path == '/api/sync-prepare':
                result = {'plan': wb.sync_merge.prepare(identifier)}
            elif url.path == '/api/sync-tasks':
                self.send_value(202,{'task':sync_tasks.start(identifier,value.get('kind'),value.get('values'))});return
            elif url.path == '/api/sync-task-cancel':
                result={'task':sync_tasks.cancel(identifier,value.get('task'))}
            elif url.path == '/api/sync-git':
                result = wb.sync_merge.git_action(identifier,value.get('plan'),value.get('revision'),value.get('side'),value.get('action'),value.get('allow_unrelated',False))
            elif url.path == '/api/sync-resolve':
                result = {'plan': wb.sync_merge.resolve(identifier, value.get('plan'), value.get('revision'),
                    value.get('path'), value.get('choice'), value.get('text'), value.get('executable', False))}
            elif url.path == '/api/project-sync':
                import project_sync
                if value.get('action')=='confirm':
                    result={'plan':project_sync.confirm(project,value.get('plan'),value.get('revision'),value.get('path'),
                        value.get('choice'),value.get('text'),value.get('executable',False))}
                elif value.get('action')=='settings':
                    with wb.LOCK:
                        snapshot=wb.settings_snapshot(project)
                        c=snapshot['config']
                        for key in ('automatic_sync','auto_git'):
                            if key in value:
                                if type(value[key]) is not bool:raise ValueError('同步设置必须为开关值')
                                c[key]=value[key]
                        wb.save_config(project,c)
                        result={'ok':True,'previous_revision':snapshot['revision'],**wb.settings_snapshot(project)}
                    project_sync.wake(project)
                else:project_sync.wake(project);result={'ok':True}
            elif url.path == '/api/cancel-test':
                identifier = session_service.job_route(project,value.get('session'),value.get('job'))
                (wb.job_path(identifier, value.get('job')) / 'cancel').touch()
                result = {'message': '已请求取消验证'}
            elif url.path == '/api/quota':
                result = quota()
            elif url.path == '/api/token-usage':
                self.send_value(202, usage_ledger.refresh());return
            elif url.path == '/api/caches':
                self.send_value(202,cache_manager.start(identifier,value.get('action','scan'),value.get('revision'),value.get('items')));return
            elif url.path == '/api/reset-cards-browser':
                route = value.get('route','direct')
                if route not in remote_browser.PORTS:
                    raise ValueError('远程浏览器连接方式无效')
                result = remote_browser.node_browser(STATE, route) if wb.NODE_STATE else remote_browser.open_browser(route)
            elif url.path == '/api/reset-cards-browser-close':
                result = remote_browser.node_browser(STATE) if wb.NODE_STATE else remote_browser.close_browser()
            elif url.path == '/api/pigeons':
                result = pigeons_devices.control(value)
            else:
                self.send_value(404, {'error': '操作不存在'}); return
            self.send_value(200, result)
        except (ValueError, KeyError) as exc:
            self.send_value(400, {'error': str(exc)})
        except Exception as exc:
            self.send_value(500, {'error': str(exc)})


class LoopbackServer(ThreadingHTTPServer):
    def server_bind(self):
        TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


class OwnerServer(LoopbackServer):
    # HTTPServer's SO_REUSEADDR can share an occupied socket on Windows.
    allow_reuse_address = os.name != 'nt'

    def server_bind(self):
        if os.name == 'nt':
            self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        super().server_bind()


def bind_owner(port):
    try:
        return OwnerServer(('127.0.0.1', port), OwnerHandler)
    except OSError as error:
        if not port or (error.errno not in (errno.EADDRINUSE, errno.EACCES)
                        and getattr(error, 'winerror', None) not in (10013, 10048)):
            raise
    # Keep the socket open from allocation through publication.
    return OwnerServer(('127.0.0.1', 0), OwnerHandler)


class TLSConsoleServer(LoopbackServer):
    """Bound TLS handshakes to workers; one stalled peer cannot block accept()."""
    def __init__(self, address, identity):
        self.context = identity.context
        self.console_credential = identity.value['credential']
        self.slots = threading.BoundedSemaphore(32)
        super().__init__(address, Handler)

    def process_request(self, request, client_address):
        if not self.slots.acquire(blocking=False):
            self.shutdown_request(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            self.slots.release()
            raise

    def process_request_thread(self, request, client_address):
        stream = request
        try:
            request.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            request.settimeout(10)
            stream = self.context.wrap_socket(request, server_side=True)
            stream.settimeout(75)
            self.finish_request(stream, client_address)
        except (OSError, ValueError):
            # TLS failures contain no application request to dispatch.
            pass
        except Exception:
            self.handle_error(request, client_address)
        finally:
            self.shutdown_request(stream)
            self.slots.release()


def dashboard_health(timeout):
    legacy = {'legacy_wsl': True} if not wb.NODE_STATE and wevia_console.is_wsl() else {}
    health = wevia_console.health(STATE, timeout=timeout, **legacy)
    expected = {'root': str(ROOT), 'app': 'wevia-workbench'}
    if wb.NODE_STATE:
        from wevia_update import VERSION
        expected.update(app='wevia-claude', state=str(STATE), owner=getpass.getuser(), version=VERSION,
                        codex_owner_port=codex_tasks.codex_owned.owner_port())
    if not isinstance(health, dict) or any(health.get(key) != value for key, value in expected.items()):
        raise RuntimeError('端口已被其他控制台或程序占用')


def launch_server():
    if wb.NODE_STATE and os.environ.get('WEVIA_SESSION_PROGRAM'):
        import wevia_process
        wevia_process.ensure()
        wevia_process.start_command(ROOT, STATE, STATE / 'dashboard.log',
                                   ['-B', str(ROOT / 'dashboard.py'), 'serve'])
        return
    powershell = Path('/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe')
    if not wb.NODE_STATE and os.environ.get('WSL_DISTRO_NAME') and powershell.is_file():
        # Keep the Windows WSL launcher alive with the server, so its interop relay
        # remains attached to a SessionLeader instead of becoming an orphan.
        win_root = subprocess.run(['wslpath', '-w', str(ROOT)], check=True, capture_output=True, text=True).stdout.strip()
        # The Windows broker owns the supervisor, outside Codex's process tree.
        # It keeps WSL's interop relay alive for Windows SSH processes.
        service = win_root + '\\workbench-service.ps1'
        command = "& '" + service.replace("'", "''") + "' -Action Start -Distribution '" + os.environ['WSL_DISTRO_NAME'].replace("'", "''") + "' -LinuxUser '" + getpass.getuser().replace("'", "''") + "'"
        subprocess.run([str(powershell), '-NoLogo', '-NoProfile', '-NonInteractive', '-Command', command],
                       check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=25)
    else:
        with (STATE / 'dashboard.log').open('ab') as log:
            subprocess.Popen([sys.executable, '-B', str(ROOT / 'dashboard.py'), 'serve'], cwd=ROOT,
                             stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)


def legacy_dashboard_running():
    """Recognize the pre-TLS WSL service without contacting its public port."""
    try:
        pid = int((STATE/'dashboard.pid').read_text(encoding='utf-8').strip())
        process = Path('/proc')/str(pid)
        if pid <= 1 or process.stat().st_uid != os.geteuid():return False
        argv = process.joinpath('cmdline').read_bytes().split(b'\0')
        script = str(ROOT/'dashboard.py').encode()
        return b'serve' in argv and (script in argv or (b'dashboard.py' in argv and (process/'cwd').resolve() == ROOT))
    except (OSError, ValueError, AttributeError):
        return False


def main():
    global GITHUB_RECEIVER
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('start', 'serve', 'stop', 'stop-backend', 'console-descriptor', 'console-stdio'))
    args = parser.parse_args()
    if not wb.NODE_STATE and args.action in ('start','serve') and (STATE/'weviar-cc-migrated.json').is_file():
        parser.exit(1,'旧协作台已迁移，请从织域设备页打开 Claude Code。\n')
    if args.action == 'console-descriptor':
        # No HTTP bootstrap: the legacy Windows launcher crosses WSL only via
        # this fixed helper and the account-authenticated Unix broker.
        descriptor = local_rpc.console_descriptor() if not wb.NODE_STATE and wevia_console.is_wsl() else wevia_console.read_descriptor(STATE)
        print(json.dumps(descriptor, ensure_ascii=False), flush=True)
        return
    if args.action == 'console-stdio':
        wevia_console.stdio(STATE, legacy_wsl=not wb.NODE_STATE and wevia_console.is_wsl())
        return
    STATE.mkdir(exist_ok=True)
    wb.initialize()
    pid_file = STATE / 'dashboard.pid'
    if args.action in ('stop', 'stop-backend'):
        if wb.NODE_STATE and os.environ.get('WEVIA_SESSION_PROGRAM'):
            import wevia_process
            wevia_process.call('process-stop', STATE)
            print('Claude Code 控制台已停止。')
            return
        powershell = Path('/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe')
        if args.action == 'stop' and not wb.NODE_STATE and os.environ.get('WSL_DISTRO_NAME') and powershell.is_file():
            win_service = subprocess.run(['wslpath','-w',str(ROOT/'workbench-service.ps1')],check=True,capture_output=True,text=True).stdout.strip()
            subprocess.run([str(powershell),'-NoLogo','-NoProfile','-NonInteractive','-File',win_service,'-Action','Stop',
                            '-Distribution',os.environ['WSL_DISTRO_NAME'],'-LinuxUser',getpass.getuser()],check=True,timeout=25,capture_output=True)
        if pid_file.exists():
            pid = int(pid_file.read_text())
            try:
                command = Path('/proc', str(pid), 'cmdline').read_bytes()
                relative_server = b'dashboard.py\0' in command and Path('/proc',str(pid),'cwd').resolve() == ROOT
                if (str(ROOT / 'dashboard.py').encode() in command or relative_server) and b'serve' in command:
                    children = set()
                    for task in Path('/proc', str(pid), 'task').iterdir():
                        try:
                            children.update((task / 'children').read_text().split())
                        except OSError:
                            pass
                    os.kill(pid, signal.SIGTERM)
                    for _ in range(50):
                        try:
                            if not Path('/proc',str(pid),'cmdline').read_bytes():break
                        except OSError:break
                        time.sleep(.1)
                    for child in children:
                        try:
                            command = Path('/proc', child, 'cmdline').read_bytes()
                            if b'ssh.exe' in command and b'python3 -c' in command:
                                os.kill(int(child), signal.SIGTERM)
                        except OSError:
                            pass
            except OSError:
                pass
        tunnel_pid = STATE / 'reverse-tunnel.pid'
        try:
            pid = int(tunnel_pid.read_text())
            command = Path('/proc', str(pid), 'cmdline').read_bytes()
            forward = ('127.0.0.1:%s:127.0.0.1:%s' % (wb.FORWARD_PORT, wb.MCP_PORT)).encode()
            if b'ssh.exe' in command and forward in command:
                os.kill(pid, signal.SIGTERM)
            tunnel_pid.unlink(missing_ok=True)
        except (OSError, ValueError):
            pass
        print('协作服务已停止；云端 tmux 保留，验证结果在服务重启后恢复连接。'); return
    if args.action == 'start':
        try:
            dashboard_health(.5)
        except OSError as error:
            if not wb.NODE_STATE and isinstance(error, FileNotFoundError) and legacy_dashboard_running():
                # An older WSL supervisor may still own 18765 but cannot publish
                # a descriptor. Retire only the matching account/script process.
                subprocess.run([sys.executable, '-B', str(ROOT/'dashboard.py'), 'stop'],
                               check=True, timeout=30, stdin=subprocess.DEVNULL, capture_output=True)
            launch_server()
            deadline = time.monotonic() + 10
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise RuntimeError(f'协作服务启动超时，请查看 {STATE / "dashboard.log"}')
                try:
                    dashboard_health(min(remaining, .5))
                    break
                except OSError:
                    time.sleep(min(remaining, .2))
        print('请从织域面板打开 Claude Code 控制台。' if wb.NODE_STATE else f'http://127.0.0.1:{PORT}')
        return
    with (STATE / 'dashboard.log').open('ab', buffering=0) as log:
        os.dup2(log.fileno(), sys.stdout.fileno())
        os.dup2(log.fileno(), sys.stderr.fileno())
    signal.signal(signal.SIGTERM,lambda *_:sys.exit(0))
    server = owner_server = mcp_server = identity = proxy = None
    try:
        legacy_wsl = not wb.NODE_STATE and wevia_console.is_wsl()
        identity = wevia_console.Identity(STATE, app='wevia-claude' if wb.NODE_STATE else 'wevia-workbench',
                                          root=str(ROOT), version=__import__('wevia_update').VERSION,
                                          codex_owner_port=codex_tasks.codex_owned.owner_port() if wb.NODE_STATE else None,
                                          legacy_wsl=legacy_wsl)
        server = TLSConsoleServer(('127.0.0.1', 0), identity)
        if wb.NODE_STATE:
            try:
                listener = bind_owner(PORT)
            except OSError as error:
                code = getattr(error, 'winerror', None) or error.errno
                print(f'owner-bind-failed {PORT} {code}', file=sys.stderr, flush=True)
                raise
            try:
                server.owner_port = identity.value['owner_port'] = listener.server_port
                bridge.save(wb.STATE / 'github-owner.json', GITHUB_OWNER_TOKEN)
                threading.Thread(target=listener.serve_forever, name='owner-http', daemon=True).start()
                owner_server = listener
            except BaseException:
                listener.server_close()
                raise
        descriptor = identity.publish(server.server_port)
        if not wb.NODE_STATE:
            wb.retire_legacy_tunnel()
            mcp_server = LoopbackServer(('127.0.0.1', wb.MCP_PORT), MCPHandler)
            threading.Thread(target=mcp_server.serve_forever, name='mcp-http', daemon=True).start()
            local_rpc.start(console_descriptor=descriptor)
            proxy = wevia_console.Proxy(descriptor, wevia_console.wsl_transport() if legacy_wsl else None,
                                         listen=PORT, windows=legacy_wsl)
            if proxy.child is not None:
                child = proxy.child
                def proxy_exited():
                    child.wait()
                    server.shutdown()
                threading.Thread(target=proxy_exited, name='console-proxy-lifetime', daemon=True).start()
        if (wb.STATE / github_events.CONFIG).is_file():
            status=ensure_github_receiver()
            if not status['running']:
                print(status.get('receiver_error') or 'GitHub Webhook 接收器未启动',flush=True)
        wb.restore_watchers()
        wb.start_connection_monitor()
        if not wb.NODE_STATE:
            wb.start_validation_monitor()
            sync_tasks.start_monitor()
            import project_sync
            project_sync.start_monitor()
            ssh_exec.start_monitor()
        if wb.NODE_STATE:
            import cc_terminal
            cc_terminal.monitor()
        else:
            updater.start_automatic_checks()
        pid_file.write_text(str(os.getpid()))
        server.serve_forever()
        if proxy is not None and proxy.child is not None and proxy.child.poll() is not None:
            raise RuntimeError('当前账户的控制台代理已退出，协作服务需要重新启动。')
    finally:
        if proxy is not None:proxy.close()
        if identity is not None:identity.close()
        if GITHUB_RECEIVER is not None:
            GITHUB_RECEIVER.shutdown()
            GITHUB_RECEIVER.server_close()
            GITHUB_RECEIVER = None
        local_rpc.stop()
        live.close_channels()
        ssh_exec.close()
        if server is not None:server.server_close()
        if mcp_server is not None:
            mcp_server.shutdown()
            mcp_server.server_close()
        if owner_server is not None:
            owner_server.shutdown()
            owner_server.server_close()


if __name__ == '__main__':
    main()
