"""Discover and start the node-local Claude Code capability."""
import argparse
from functools import lru_cache
import getpass
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

import wevia_capabilities as capabilities
from wevia_platform import BACKGROUND, WINDOWS


ROOT = Path(__file__).resolve().parent
PORT = capabilities.CAPABILITIES[capabilities.CLAUDE]['port']


def report(label, message='', ready=False):
    return {'label': label, 'message': message, 'ready': ready}


def cli_path():
    override = os.environ.get('WEVIA_CLAUDE_CLI')
    if override:
        return shutil.which(os.path.expanduser(override))
    home = Path.home()
    names = [home / '.local/bin/claude.exe', Path(os.environ.get('APPDATA', home)) / 'npm/claude.cmd'] if os.name == 'nt' else [
        home / '.local/bin/claude', Path('/opt/homebrew/bin/claude'), Path('/usr/local/bin/claude')]
    return shutil.which('claude') or next((path for path in map(str, names) if shutil.which(path)), None)


def fingerprint(path):
    try:
        stamp = Path(path).stat()
        return stamp.st_mtime_ns, stamp.st_size, stamp.st_ino
    except OSError:
        return None


def cli_query(cli, command):
    return subprocess.run([cli, *command], stdin=subprocess.DEVNULL, capture_output=True, encoding='utf-8',
                          errors='replace', timeout=8, **BACKGROUND)


@lru_cache(maxsize=8)
def read_version(cli, identity):
    return cli_query(cli, ('--version',))


@lru_cache(maxsize=8)
def read_auth(cli, identity, config, credentials, bucket):
    return cli_query(cli, ('auth', 'status'))


def refresh():
    read_version.cache_clear()
    read_auth.cache_clear()


def discover(state, program, *, node_state=None, cached=False):
    stage = '查找 Claude CLI'
    try:
        cli = cli_path()
        if not cli:
            return report('未找到 Claude Code', '请在节点服务使用的用户账户中安装 CLI，或配置 WEVIA_CLAUDE_CLI。')
        identity = fingerprint(cli)
        stage = '读取 Claude CLI 版本'
        version = read_version(cli, identity) if cached else cli_query(cli, ('--version',))
        if version.returncode or not version.stdout.strip():
            return report('Claude Code 无法启动', '请检查该账户的 Claude Code 安装。')
        stage = '读取 Claude CLI 登录状态'
        config = Path(os.environ.get('CLAUDE_CONFIG_DIR') or Path.home() / '.claude')
        auth = (read_auth(cli, identity, config, fingerprint(config / '.credentials.json'), int(time.monotonic() // 300))
                if cached else cli_query(cli, ('auth', 'status')))
        try:
            status = json.loads(auth.stdout)
        except ValueError:
            return report('无法确认登录状态', 'Claude Code 没有返回可识别的登录状态。')
        if (not isinstance(status, dict) or type(status.get('loggedIn')) is not bool
                or auth.returncode not in (0, 1) or (auth.returncode and status['loggedIn'])):
            return report('无法确认登录状态', '请在该设备上运行 claude auth status 核对。')
        if auth.returncode == 1 or status.get('loggedIn') is False:
            return report('Claude Code 待登录', '请在节点服务使用的用户账户中完成登录。')
        version_text = version.stdout.strip().splitlines()[0][:100]
        base = f'http://127.0.0.1:{PORT}'
        stage = '检查已运行的控制台'
        account = getpass.getuser()
        state = Path(os.environ.get('WEVIA_CLAUDE_STATE') or state).resolve()
        try:
            current = capabilities.component_json(base, '/health', timeout=.5)
        except (OSError, ValueError):
            current = None
        if current is not None and (not isinstance(current, dict) or current.get('app') != capabilities.CAPABILITIES[capabilities.CLAUDE]['application'] or
                        current.get('owner') != account or current.get('state', str(state)) != str(state)):
            return report('Claude Code 控制台端口已占用', '该端口由其他账户、状态目录或程序使用。')
        if not current or not capabilities.component_ready(base, capabilities.CLAUDE, account):
            if not program.is_file():
                return report('缺少织域会话服务', '此平台的节点包需要包含 workbench-terminal。')
            state.mkdir(parents=True, exist_ok=True, mode=0o700)
            env = {**os.environ, 'WEVIA_CLAUDE_STATE': str(state), 'WEVIA_CLAUDE_CLI': str(cli),
                   'WEVIA_SESSION_PROGRAM': str(program.resolve()), 'PYTHONUTF8': '1'}
            if node_state is not None:
                env['WEVIA_NODE_STATE_DIR'] = str(node_state.resolve())
            python = shutil.which('python.exe') if WINDOWS else None
            if not python or 'windowsapps' in Path(python).parts[-2].lower():
                python = sys.executable
            command = [python, '-B', '-X', 'utf8', str(ROOT / 'dashboard.py')]
            if current:
                stage = '停止旧控制台'
                # Only the managed dashboard for our state key is stopped. CLI session workers have separate keys.
                stopped = subprocess.run([*command, 'stop'], env=env, timeout=12, capture_output=True, **BACKGROUND)
                if stopped.returncode:
                    return report('旧版 Claude Code 控制台仍在运行', '请查看本状态目录中的 dashboard.log。')
            stage = '启动控制台'
            with (state / 'dashboard-start.log').open('ab') as output:
                try:
                    result = subprocess.run([*command, 'start'], env=env, timeout=20, stdin=subprocess.DEVNULL,
                                            stdout=output, stderr=output, **BACKGROUND)
                except subprocess.TimeoutExpired:
                    # The component has its own managed process and may already serve requests.
                    if not capabilities.component_ready(base, capabilities.CLAUDE, account):
                        raise
                else:
                    if result.returncode:
                        return report('Claude Code 控制台启动失败', '请查看此节点的 dashboard-start.log。')
            stage = '读取新控制台状态'
            current = capabilities.component_json(base, '/health', timeout=1)
            from wevia_update import VERSION
            expected = {'app': capabilities.CAPABILITIES[capabilities.CLAUDE]['application'], 'owner': account,
                        'root': str(ROOT), 'state': str(state), 'version': VERSION}
            if not isinstance(current, dict) or any(current.get(key) != value for key, value in expected.items()):
                return report('Claude Code 控制台身份不匹配', '请检查控制台版本、安装位置、账户和状态目录。')
        if current.get('native_history') is not True:
            return {**report('Claude Code 可用 · 原生历史受限', version_text +
                             '。可新建和继续织域已管理的会话，读取外部历史需要在控制台 Python 中安装 claude-agent-sdk。', True),
                    'native_history': False}
        return {**report('Claude Code 可用', version_text, True), 'native_history': True}
    except subprocess.TimeoutExpired as error:
        return report('Claude Code 检测超时', f'{stage}超过 {error.timeout} 秒。')
    except (OSError, subprocess.SubprocessError) as error:
        return report('Claude Code 检测失败', f'{stage}失败：{error}')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('state', type=Path)
    parser.add_argument('program', type=Path)
    parser.add_argument('--node-state', type=Path)
    args = parser.parse_args()
    print(json.dumps(discover(args.state, args.program, node_state=args.node_state), ensure_ascii=True))
