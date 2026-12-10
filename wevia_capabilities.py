"""Wevia adapters for node-local components. Transports belong to the node service."""
import hashlib
import io
import json
import re
from http.client import HTTPConnection
from pathlib import Path
import wevia_native_capabilities
import wevia_native_system
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


ROOT = Path(__file__).resolve().parent
CAPABILITIES = json.loads((ROOT / 'wevia-capabilities.json').read_text(encoding='utf-8'))
TOOLS = json.loads((ROOT / 'wevia-mcp-tools.json').read_text(encoding='utf-8'))
CLAUDE = 'agent.claude-code.console'
VERSION = json.loads((ROOT / 'wevia-release.json').read_text(encoding='utf-8'))['version']
PROTOCOL = '2025-11-25'
STATELESS_PROTOCOL = '2026-07-28'


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


NO_PROXY = build_opener(ProxyHandler({}), NoRedirect())


def component_json(base, path, payload=None, csrf=None, timeout=15):
    headers = {}
    if payload is not None:
        headers.update({'Origin': base, 'X-Workspace-Token': csrf,
                        'Content-Type': 'application/json'})
    try:
        if payload is not None:
            return owner_post(base, path, headers, payload, timeout)
        return owner_get(base,path,timeout)
    except HTTPError as error:
        with error:
            raw = error.read(8192)
        try:
            body = json.loads(raw)
        except ValueError:
            body = None
        detail = body.get('error') if isinstance(body, dict) else None
        if isinstance(detail, str) and detail.strip():
            raise ValueError(detail.strip()) from error
        raise


def component_ready(base, capability, account=None):
    try:
        health = component_json(base, '/health', timeout=.5)
        definition = CAPABILITIES[capability]
        if not isinstance(health, dict) or health.get('app') != definition['application']:
            return False
        if base == f'http://127.0.0.1:{definition["port"]}':
            from wevia_update import VERSION
            if health.get('version') != VERSION or health.get('root') != str(ROOT):
                return False
        return account is None or health.get('owner') == account
    except (OSError, ValueError):
        return False


def invoke(node, device, identifier, operation, arguments):
    capability = CAPABILITIES.get(identifier)
    action = capability['actions'].get(operation) if capability else None
    if action is None or not isinstance(arguments, dict):
        raise ValueError('未知的 Wevia 能力操作')
    required = set(action.get('required', []))
    allowed = required | set(action.get('optional', []))
    if not required.issubset(arguments) or set(arguments) - allowed:
        raise ValueError('能力参数不匹配，请先查询能力说明')
    for key, value in arguments.items():
        field = capability['parameters'][key]
        kind = {'integer': int, 'string': str, 'object': dict, 'boolean': bool}[field['type']]
        if (type(value) is not kind or ('enum' in field and value not in field['enum'])
                or ('minimum' in field and value < field['minimum'])):
            raise ValueError(f'能力参数 {key} 无效')
    base = node.component_url(device, identifier)
    path = action['path']
    if action['method'] == 'GET':
        # Keep the wire format understood by components that only recognize 1/0.
        query = {key: ('1' if value else '0') if type(value) is bool else value
                 for key, value in arguments.items()}
        url_path=path + ('?' + urlencode(query) if query else '')
        if action.get('binary'):return owner_get(base,url_path,binary=True)
        value = component_json(base,url_path)
        if path == '/api/projects':
            value.pop('csrf', None)
        return value
    csrf = component_json(base, '/api/projects')['csrf']
    return component_json(base, path, {**action.get('defaults', {}), **arguments}, csrf)


CODEX_TOOLS = {'delegate_to_codex', 'list_codex_devices', 'list_codex_models', 'get_codex_output',
               'answer_codex_question'}
SESSION_TOOLS = CODEX_TOOLS | {'wait_for_github_event'}
PUBLIC_REVISION = hashlib.sha256(json.dumps(
    [VERSION, TOOLS, CAPABILITIES], sort_keys=True, separators=(',', ':')).encode()).hexdigest()
TASKS_EXTENSION = 'io.modelcontextprotocol/tasks'


def owner_post(base, path, headers, message, timeout):
    import wevia_loopback
    match = re.fullmatch(r'http://127\.0\.0\.1:([0-9]{1,5})', base)
    if not match or not 0 < int(match[1]) <= 65535:
        raise ValueError('本机组件地址无效')
    conn = HTTPConnection('127.0.0.1', int(match[1]), timeout=timeout)
    try:
        wevia_loopback.connect_owned(conn)
        conn.request('POST', path, json.dumps(message).encode(), headers)
        response = conn.getresponse()
        if not 200 <= response.status < 300:
            raise HTTPError(base + path, response.status, response.reason, response.headers, io.BytesIO(response.read(8192)))
        return json.load(response)
    finally:
        conn.close()



def owner_get(base,path,timeout=15,*,binary=False):
    import wevia_loopback
    match=re.fullmatch(r'http://127\.0\.0\.1:([0-9]{1,5})',base)
    if not match or not 0<int(match[1])<=65535:raise ValueError('本机组件地址无效')
    conn=HTTPConnection('127.0.0.1',int(match[1]),timeout=timeout)
    try:
        wevia_loopback.connect_owned(conn)
        conn.request('GET',path)
        response=conn.getresponse()
        if not 200<=response.status<300:
            raise HTTPError(base+path,response.status,response.reason,response.headers,io.BytesIO(response.read(8192)))
        if binary:
            import base64
            data=response.read(2*1024*1024+1)
            if len(data)>2*1024*1024:raise ValueError('图片超过 2 MiB 内联上限，请分片读取')
            return {'data':base64.b64encode(data).decode(),'encoding':'base64','media_type':response.getheader('Content-Type','application/octet-stream'),'size':len(data)}
        return json.load(response)
    finally:conn.close()

def session_rpc(node, route, bearer, request):
    """Expose session-owned tasks only through the credential originally issued by its dashboard."""
    lib = wevia_native_system.library()
    if lib is not None:
        return wevia_native_capabilities.dispatch(lib, node, request, VERSION, route, bearer)
    if not re.fullmatch(r'[a-z0-9][a-z0-9_-]{0,63}', route) or not bearer.startswith('Bearer '):
        raise PermissionError('原生会话凭证无效')
    method = request.get('method')
    params = request.get('params', {})
    meta = params.get('_meta', {}) if isinstance(params, dict) else {}
    version = meta.get('io.modelcontextprotocol/protocolVersion') if isinstance(meta, dict) else None
    discover = method == 'server/discover'
    listing = method == 'tools/list' and version == STATELESS_PROTOCOL
    call = method == 'tools/call' and isinstance(params, dict) and params.get('name') in SESSION_TOOLS
    task = method in ('tasks/get', 'tasks/update', 'tasks/cancel') and isinstance(params, dict) and str(params.get('taskId', '')).startswith(('codex_','github_'))
    binding = node.component_url('local', CLAUDE, binding=True)
    base = binding.get('owner_url') if isinstance(binding,dict) else binding
    if not base:raise ValueError('组件没有独立的会话控制入口，请升级')
    path = '/mcp/' + route
    headers = {'Content-Type': 'application/json', 'Authorization': bearer}
    if 'id' not in request or not (discover or listing or call or task):
        proof = owner_post(base, path, headers, {'jsonrpc': '2.0', 'id': 0, 'method': 'server/discover'}, 15)
        if not isinstance(proof.get('result'), dict):
            raise PermissionError('原生会话凭证无效')
        return rpc(node, request)
    delegated = owner_post(base, path, headers, request, 90)
    if 'result' not in delegated or not (listing or discover):
        return delegated
    public = rpc(node, request)
    if listing:
        public['result']['tools'] = [*public['result']['tools'], *(tool for tool in delegated['result']['tools']
                                     if tool['name'] in SESSION_TOOLS)]
    elif discover:
        component_revision = delegated['result'].get('_meta', {}).get('wevia/toolsetRevision', '')
        public['result']['_meta']['wevia/toolsetRevision'] = hashlib.sha256(
            (PUBLIC_REVISION + '\0' + component_revision).encode()).hexdigest()
        public['result']['capabilities']['extensions'] = {TASKS_EXTENSION: {}}
        public['result']['instructions'] = '本原生会话可使用 delegate_to_codex 派单、wait_for_github_event 监听，并经 tasks/get 跟进。'
    return public


def rpc(node, request):
    lib = wevia_native_system.library()
    if lib is not None:
        return wevia_native_capabilities.dispatch(lib, node, request, VERSION)
    method, params = request.get('method'), request.get('params', {})
    if 'id' not in request:
        return None
    response = {'jsonrpc': '2.0', 'id': request['id']}
    if not isinstance(params, dict):
        return {**response, 'error': {'code': -32602, 'message': 'Invalid params'}}
    meta = params.get('_meta')
    stateless = isinstance(meta, dict) and meta.get('io.modelcontextprotocol/protocolVersion') == STATELESS_PROTOCOL
    shape = {'resultType': 'complete'} if stateless else {}
    if method == 'server/discover':
        return {**response, 'result': {'resultType': 'complete', 'supportedVersions': [STATELESS_PROTOCOL],
            'capabilities': {'tools': {}}, '_meta': {'io.modelcontextprotocol/serverInfo': {'name': 'wevia', 'version': VERSION},
                                                 'wevia/toolsetRevision': PUBLIC_REVISION},
            'ttlMs': 60000, 'cacheScope': 'private'}}
    if method == 'initialize':
        requested = params.get('protocolVersion')
        return {**response, 'result': {'protocolVersion': requested if requested in ('2025-06-18', PROTOCOL) else PROTOCOL,
            'capabilities': {'tools': {}}, 'serverInfo': {'name': 'wevia', 'version': VERSION}}}
    if method == 'tools/list':
        return {**response, 'result': {**shape, 'tools': TOOLS}}
    if method == 'ping':
        return {**response, 'result': {}}
    if method != 'tools/call':
        return {**response, 'error': {'code': -32601, 'message': 'Method not found'}}
    error = False
    try:
        name, args = params.get('name'), params.get('arguments', {})
        if not isinstance(args, dict):
            raise ValueError('工具参数应为对象')
        if name == 'list_capabilities' and not args:
            value = {'devices': node.device_capabilities(), 'mcp_capabilities': sorted(CAPABILITIES)}
        elif name == 'describe_capability' and set(args) == {'capability'}:
            capability = CAPABILITIES.get(args['capability'])
            if capability is None:
                raise ValueError('此能力暂未开放为 Wevia MCP 操作')
            value = {'title': capability['title'], 'operations': {key: {
                'description': action['description'], 'required': action.get('required', []),
                'optional': action.get('optional', []),
                'inputSchema': {'type': 'object', 'additionalProperties': False,
                    'properties': {arg: capability['parameters'][arg] for arg in
                                   [*action.get('required', []), *action.get('optional', [])]},
                    'required': action.get('required', [])},
            } for key, action in capability['actions'].items()}}
        elif (name == 'call_capability' and {'device', 'capability', 'operation'} <= args.keys()
              and args.keys() <= {'device', 'capability', 'operation', 'arguments'}):
            value = invoke(node, args['device'], args['capability'], args['operation'], args.get('arguments', {}))
        else:
            raise ValueError('工具名称或参数无效')
    except (ValueError, OSError, RuntimeError, KeyError, TypeError) as problem:
        value, error = {'error': str(problem)}, True
    return {**response, 'result': {**shape, 'content': [{'type': 'text', 'text': json.dumps(value, ensure_ascii=False)}],
                                  'structuredContent': value, 'isError': error}}
