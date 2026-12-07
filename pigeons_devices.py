"""Manage the Windows Pigeons/OpenSSH transport from the local dashboard."""
import json
import re
import subprocess
import threading
from pathlib import Path

import bridge

SCRIPT = Path(__file__).with_name('pigeons-peer.ps1')
POWERSHELL = '/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe'
LOCK = threading.Lock()


def call(action, options=(), timeout=12, program=SCRIPT):
    if not Path(POWERSHELL).is_file():
        raise ValueError('设备连接目前使用 Windows 上的 Pigeons 和 OpenSSH。')
    script = bridge.command(['wslpath', '-w', str(program)], timeout=5).stdout.decode().strip()
    try:
        with LOCK:
            result = bridge.command([
                POWERSHELL, '-NoLogo', '-NoProfile', '-NonInteractive', '-File', script,
                '-Action', action, *options,
            ], timeout=timeout)
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or b'').decode('utf-8', errors='replace').strip()
        raise RuntimeError(detail or '设备连接组件未能完成操作。') from None
    except subprocess.TimeoutExpired:
        raise RuntimeError('设备连接操作超时，请稍后查看状态。') from None
    return json.loads(result.stdout.decode('utf-8-sig'))


def status():
    return call('Status')


def control(value):
    action = value.get('action')
    if action == 'open_nodes':
        return call('Start', ('-Workbench',), timeout=30, program=SCRIPT.with_name('workbench-node.ps1'))
    if action == 'start':
        port = value.get('ssh_port', 22)
        if type(port) is not int or not 1 <= port <= 65535:
            raise ValueError('SSH 端口必须在 1 到 65535 之间。')
        return call('Start', ('-SshPort', str(port)), timeout=68)
    if action == 'stop':
        return call('Stop')
    if action == 'test':
        peer, user = value.get('peer'), value.get('ssh_user')
        if not isinstance(peer, str) or not re.fullmatch(r'[0-9a-fA-F]{64}', peer):
            raise ValueError('请输入对端 Pigeons 设备 ID。')
        if not isinstance(user, str) or not re.fullmatch(r'[A-Za-z0-9_][A-Za-z0-9_.-]{0,63}', user):
            raise ValueError('请输入对端 SSH 用户名。')
        return call('Test', ('-Peer', peer.lower(), '-SshUser', user), timeout=80)
    raise ValueError('未知的设备连接操作。')
