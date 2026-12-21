"""Connect a Codex task to the app server of a paired Workbench device."""
from functools import lru_cache
import json
import os
from pathlib import Path
import re
import subprocess
import time

import workbench as wb
from wevia_native_codex_tasks import project_catalog


def local_cli():
    configured = os.environ.get('WORKBENCH_NODE_CLI')
    if configured:
        return configured
    from wevia_platform import HOME
    binding = HOME / f'node-cli-{int(os.environ.get("WEVIA_LOOPBACK_PORT", "18769"))}.json'
    try:
        bound = Path(json.loads(binding.read_text(encoding='utf-8'))['command'])
    except FileNotFoundError:
        pass
    else:
        if bound.is_absolute() and bound.is_file():
            return str(bound)
        raise ValueError('当前节点绑定的 Workbench CLI 不可用，请检查实际节点状态目录。')
    candidates = [
        wb.STATE / 'pigeons/agent-bin/workbench',
        Path.home() / '.local/share/claude-workbench/pigeons/agent-bin/workbench',
    ]
    if os.name == 'nt' or os.environ.get('WSL_DISTRO_NAME'):
        candidates.insert(0, wb.STATE / 'pigeons/agent-bin/workbench.exe')
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)
    raise ValueError('未找到节点版 Workbench CLI，请启动设备面板并检查节点版本。')


def target(device):
    result = subprocess.run([local_cli(), 'codex-target', device], capture_output=True,
                            encoding='utf-8', errors='replace', timeout=8)
    if result.returncode:
        raise ValueError(result.stderr.strip() or '无法识别接单设备')
    parts = result.stdout.rstrip('\r\n').split('\t', 2)
    if len(parts) != 3:
        raise ValueError('设备身份无效')
    endpoint, account, name = parts
    if not re.fullmatch('[a-f0-9]{64}', endpoint) or not re.fullmatch(r'[A-Za-z0-9_.-]+', account) or not name:
        raise ValueError('设备身份无效')
    return {'id': endpoint, 'account': account, 'name': name}


def devices():
    result = subprocess.run([local_cli(), 'codex-devices'], capture_output=True,
                            encoding='utf-8', errors='replace', timeout=8)
    if result.returncode:
        raise ValueError(result.stderr.strip() or '无法读取接单设备')
    return [dict(zip(('id', 'name', 'platform'), line.split('\t')))
            for line in result.stdout.splitlines()]


def relay(device, operation):
    return [local_cli(), 'codex-relay', device['id'], device['account'], operation]


def models(device):
    return read_models(tuple(relay(device, 'models')), int(time.monotonic() // 120))


@lru_cache(maxsize=16)
def read_models(command, bucket):
    result = subprocess.run(command, stdin=subprocess.DEVNULL, capture_output=True,
                            timeout=30)
    if result.returncode:
        raise ValueError(result.stderr.decode('utf-8', 'replace').strip() or '读取接单设备的 Codex 模型失败')
    source, _, catalog = result.stdout.partition(b'\n')
    source = source.rstrip(b'\r').decode('ascii')
    if source not in ('cli_catalog', 'bundled_catalog'):
        raise ValueError('接单设备返回的模型目录格式无效')
    return source, project_catalog(catalog)
