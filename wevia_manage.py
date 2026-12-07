"""Typed node management over the already-authorized SSH/loopback path."""
import json
import os
import subprocess

import wevia_codex_probe
import wevia_loopback
import wevia_peer_control
import wevia_resources
import wevia_update
import wevia_manage_system as system
from wevia_platform import BACKGROUND

CAPABILITY = 'node.management.v1'
# Only these operations may cross the management boundary. In particular a
# caller cannot relay another management request or arbitrary shell command.
ACTIONS = {
    'status': (),
    'rename': ('name',),
    'update-check': (),
    'update-install': ('version',),
    'restart': (),
    'resources': (),
    'cloud-summary': (),
    'cloud-capacity': ('remote', 'refresh'),
    'cloud-policy': ('remote', 'policy'),
    'logs': ('kind',),
    'transfer-list': (), 'transfer-log': ('job',),
    'agent-info': (), 'agent-install': ('agent',), 'agent-refresh': (),
    'agent-cli': ('agent', 'mode'), 'environment': (), 'environment-refresh': (),
    'process-list': ('query',), 'process-refresh': ('query',), 'process-terminate': ('pid', 'identity'),
    'power-info': (), 'power-action': ('action',), 'power-wake': ('mac', 'broadcast'),
    'network': (), 'network-check': ('peer',),
    'config': (), 'pair-save': ('peer', 'ssh_user', 'name', 'connection'), 'pair-forget': ('peer', 'connection'),
    'receiver-port': ('port',),
    'terminal-list': (), 'terminal-new': (), 'terminal-close': ('session_id',),
}
LOGS = {'node': 'nodes.log', 'update': 'updates/update.log', 'receiver': 'roost.out',
        'connections': 'component-tunnels.log', 'agent-claude': 'management-jobs/claude-code/job.log',
        'agent-codex': 'management-jobs/codex/job.log', 'power': 'management-jobs/power/job.log'}


def arguments(action, params):
    if not isinstance(action, str) or action not in ACTIONS or not isinstance(params, dict):
        raise ValueError('未知节点管理操作。')
    if set(params) != set(ACTIONS[action]):
        raise ValueError('节点管理参数不匹配。')
    return params


def log_tail(path, limit=32768):
    try:
        with path.open('rb') as stream:
            size = stream.seek(0, 2)
            stream.seek(max(0, size-limit))
            value = stream.read(limit).decode('utf-8', errors='replace')
        return {'text': value, 'truncated': size > limit}
    except FileNotFoundError:
        return {'text': '', 'truncated': False}


def status(node):
    with node.lock:
        local = node.local()
        return {'name': local['name'], 'custom_name': node.device.get('name', ''),
                'version': local['version'], 'platform': local['platform'],
                'owner': wevia_loopback.account_name(), 'running': local['running'],
                'ssh_port': local['ssh_port'], 'capabilities': local['capabilities'],
                'update': wevia_update.status(node.state), 'updating': node.update_in_progress(), 'copying': node.storage.copying(),
                'busy': node.control is not None, 'resources': wevia_resources.sampler.snapshot()}


def execute(node, action, params):
    params = arguments(action, params)
    if action in ('terminal-list', 'terminal-new', 'terminal-close'):
        if 'terminal.sessions' not in node.local()['capabilities']:
            raise ValueError('此节点未公布终端会话服务。')
        return node.terminal_operation(None, action, params.get('session_id', ''))
    if action == 'status':
        return status(node)
    if action == 'resources':
        return {'resources': wevia_resources.sampler.snapshot(force=True), 'accepted': True}
    if action == 'logs':
        kind = params['kind']
        if not isinstance(kind, str) or kind not in LOGS:
            raise ValueError('未知日志类型。')
        return log_tail(node.state / LOGS[kind])
    if action == 'transfer-list':
        return {'jobs': node.storage.status().get('jobs', [])}
    if action == 'transfer-log':
        return log_tail(node.storage.job_folder(params['job']) / 'transfer.log')
    if action == 'agent-info':
        return system.agent_info(node)
    if action == 'agent-cli':
        if not isinstance(params['agent'], str) or params['agent'] not in system.AGENTS:
            raise ValueError('请选择支持的 Agent。')
        return system.start_job(node, params['agent'], params['mode'])
    if action == 'agent-refresh':
        with node.lock:
            wevia_codex_probe.refresh()
            node.codex_probe_until = 0
        return node.operate({'action': 'detect-claude'})
    if action in ('environment', 'environment-refresh'):
        return node.management_snapshot.environment(action == 'environment-refresh')
    if action in ('process-list', 'process-refresh'):
        return node.management_snapshot.processes(params['query'], action == 'process-refresh')
    if action == 'process-terminate':
        result = system.terminate(params['pid'], params['identity'])
        node.management_snapshot.processes('', force=True)
        return result
    if action == 'power-info':
        return {'supported': system.supported_power(), 'job': system.job_status(node.state, 'power')}
    if action == 'power-action':
        return system.start_job(node, 'power', params['action'])
    if action == 'power-wake':
        return system.wake(params['mac'], params['broadcast'])
    if action == 'network':
        return system.network(node)
    if action == 'network-check':
        return node.operate({'action': 'check', 'endpoint': params['peer']})
    if action == 'config':
        return {'peers': system.peer_rows(node), 'port': node.listen_port, 'running': node.receiver_status()[0],
                'message': node.message, 'busy': node.control is not None}
    if action in ('pair-save', 'pair-forget'):
        endpoint = params['peer']
        if not isinstance(endpoint, str):
            raise ValueError('配对设备 ID 无效。')
        with node.lock:
            peer = node.peers.get(endpoint)
            current = node.storage.peer_connection(endpoint, peer) if peer is not None else None
            if current != params['connection'] or (peer is None and action == 'pair-forget'):
                raise ValueError('目标节点的配对已变化，请刷新节点配置。')
            if action == 'pair-forget':
                return node.operate({'action': 'forget', 'endpoint': endpoint})
            return node.operate({'action': 'save', 'endpoint': endpoint, 'ssh_user': params['ssh_user'],
                                 'name': params['name']})
    if action == 'receiver-port':
        return system.switch_port(node, params['port'])
    native = {'rename': 'rename-node', 'restart': 'node-restart',
              'cloud-summary': 'storage-cloud-summary', 'cloud-capacity': 'storage-cloud-capacity',
              'cloud-policy': 'storage-cloud-policy'}.get(action, action)
    return node.operate({'action': native, **params})


def target_request(node, data):
    """Receiver validates its identity and executes only local operations."""
    if not isinstance(data, dict) or set(data) != {'recipient', 'account', 'operation', 'params'}:
        raise ValueError('节点管理请求无效。')
    with node.lock:
        _, endpoint = node.receiver_status()
        account = data['account']
        owner = wevia_loopback.account_name()
        # HTTP has verified the socket owner. Independently bind the operation
        # to the recipient and configured SSH login selected by the controller.
        if not endpoint or data['recipient'] != endpoint:
            raise ValueError('目标节点身份不匹配。')
        if not isinstance(account, str) or (account.casefold() != owner.casefold()
                if os.name == 'nt' else account != owner):
            raise ValueError('SSH 账户与目标节点运行账户不匹配。')
    return {'endpoint': endpoint, 'result': execute(node, data['operation'], data['params'])}


def invoke(node, endpoint, action, params, connection=None):
    arguments(action, params)
    if endpoint == 'local':
        return execute(node, action, params)
    if not isinstance(endpoint, str):
        raise ValueError('请选择目标设备。')
    with node.lock:
        peer = node.peers.get(endpoint)
        info = ((peer or {}).get('result') or {}).get('node') or (peer or {}).get('last_node') or {}
        if not peer or (CAPABILITY not in info.get('capabilities', []) and not (
                action.startswith('terminal-') and 'terminal.sessions' in info.get('capabilities', []))):
            raise ValueError('目标设备尚未配对或未公布远程管理能力，请探测或升级。')
        if connection != node.storage.peer_connection(endpoint, peer):
            raise ValueError('设备配对已变化，请重新选择目标。')
        account = peer['ssh_user']
    request = {'recipient': endpoint, 'account': account, 'operation': action, 'params': params}
    if info.get('control_version') == 1:
        try:
            status, value, _ = node.control_request(endpoint, account, '/api/node-manage', request,
                                                     timeout=70, pairing=connection)
        except (OSError, wevia_peer_control.ConnectionLost) as error:
            raise RuntimeError('未收到节点管理结果，请先读取实际状态。') from error
        if status != 403:
            return management_result(endpoint, value)
        # Some OpenSSH implementations forward under their service account.
        # The receiver rejected request ownership before executing the action.
        if action.startswith('terminal-'):
            return node.terminal_operation(peer, action, params.get('session_id', ''), legacy=True)
    native = node.ssh_command(endpoint, account)
    with node.lock:
        if node.peers.get(endpoint) is not peer or peer['ssh_user'] != account:
            raise ValueError('设备配对已变化。')
    # JSON only on stdin; never interpolate user data into a remote command.
    # The endpoint uses the same fixed loopback port as existing node probes.
    curl = 'curl.exe' if info.get('platform') == 'windows' else 'curl'
    command = [*native[:-2], '-T', '-o', 'StrictHostKeyChecking=yes', 'peer',
               curl + ' -q --silent --show-error --noproxy 127.0.0.1 --max-time 65 '
               '-H Content-Type:application/json -H X-Wevia-Management:1 '
               '--data-binary "@-" http://127.0.0.1:18769/api/node-manage']
    payload = json.dumps(request, ensure_ascii=False).encode('utf-8')
    try:
        result = subprocess.run(command, input=payload, capture_output=True, timeout=90, **BACKGROUND)
    except subprocess.TimeoutExpired as error:
        raise RuntimeError('目标节点管理请求超时，操作可能已受理；请读取实际状态。') from error
    if result.returncode:
        raise RuntimeError('目标节点管理请求未取得结果，请重新探测。操作可能已受理，勿盲目重复提交。')
    try:
        value = json.loads(result.stdout)
    except ValueError as error:
        raise RuntimeError('目标节点未返回有效管理响应。') from error
    return management_result(endpoint, value)


def management_result(endpoint, value):
    if not isinstance(value, dict):
        raise RuntimeError('目标节点未返回有效管理响应。')
    if isinstance(value.get('error'), str):
        raise ValueError(value['error'])
    if value.get('endpoint') != endpoint or 'result' not in value:
        raise ValueError('管理响应的节点身份不匹配。')
    return value['result']
