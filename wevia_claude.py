"""Discover and start the node-local Claude Code capability."""
import argparse
from functools import lru_cache
import getpass
import json
import os
import re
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


def desktop_cli(root):
    candidates = []
    for app in ('Claude-3p', 'Claude'):
        for exe in (root / app / 'claude-code').glob('*/*/claude.exe'):
            try:
                parts = exe.parent.parent.name.split('.')
                if not all(part.isascii() and part.isdigit() for part in parts):
                    continue
                version = tuple(map(int, parts))
                tag = exe.parent.name
                marker = exe.parent / '.verified'
                if marker.is_symlink() or not marker.is_file() or not 64 <= marker.stat().st_size <= 66:
                    continue
                mark = marker.read_text(encoding='ascii').strip()
                if (len(version) == 3 and len(tag) == 12 and len(mark) == 64 and mark.startswith(tag)
                        and all(c in '0123456789abcdefABCDEF' for c in mark) and exe.is_file()
                        and not any(p.is_symlink() for p in (exe, exe.parent, exe.parent.parent))):
                    stat = exe.stat()
                    if stat.st_size:
                        candidates.append((version, stat.st_mtime_ns, str(exe)))
            except (OSError, ValueError):
                continue
    return max(candidates)[2] if candidates else None


def cli_path():
    override = os.environ.get('WEVIA_CLAUDE_CLI')
    if override:
        return shutil.which(os.path.expanduser(override))
    home = Path.home()
    names = [home / '.local/bin/claude.exe', Path(os.environ.get('APPDATA', home)) / 'npm/claude.cmd'] if os.name == 'nt' else [
        home / '.local/bin/claude', Path('/opt/homebrew/bin/claude'), Path('/usr/local/bin/claude')]
    cli = shutil.which('claude') or next((path for path in map(str, names) if shutil.which(path)), None)
    local = Path(os.environ.get('LOCALAPPDATA') or '')
    return cli or (desktop_cli(local) if WINDOWS and local.is_absolute() else None)


def install_user_mcp():
    from wevia_update import PORT as node_port
    url = f'http://127.0.0.1:{node_port}/mcp'
    config = Path(os.environ.get('CLAUDE_CONFIG_DIR') or Path.home()) / '.claude.json'

    def registered():
        try:
            data = json.loads(config.read_text(encoding='utf-8-sig'))
        except FileNotFoundError:
            return False
        if not isinstance(data, dict) or not isinstance(data.get('mcpServers', {}), dict):
            raise ValueError('Claude Code 用户配置格式无效。')
        servers = data.get('mcpServers', {})
        if 'wevia' not in servers:
            return False
        if servers['wevia'] != {'type':'http','url':url}:
            raise ValueError('Claude Code 已有不同的 wevia MCP 配置，已保留原配置。')
        return True

    if registered():
        return {'message':'当前执行账户已注册织域 MCP。'}
    cli = cli_path()
    if not cli:
        raise ValueError('执行账户未找到 Claude Code CLI')
    cli_query(cli, ['mcp','add','--scope','user','--transport','http','wevia',url])
    if not registered():
        raise ValueError('未能确认 Claude Code 用户级织域 MCP 注册。')
    return {'message':'已安装到当前执行账户。新开的 Claude Code 命令行会话可使用织域 MCP。'}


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
        return ensure_dashboard(state, program, cli, version_text, node_state)
    except subprocess.TimeoutExpired as error:
        return report('Claude Code 检测超时', f'{stage}超过 {error.timeout} 秒。')
    except (OSError, subprocess.SubprocessError) as error:
        return report('Claude Code 检测失败', f'{stage}失败：{error}')


def startup_failure(log, start):
    # Only report known conditions from this attempt. Never send log lines to peers.
    try:
        with log.open('rb') as stream:
            stream.seek(max(start, stream.seek(0, 2) - 16384))
            tail = stream.read(16384)
    except OSError:
        tail = b''
    failure = re.search(rb'(?m)^owner-bind-failed (\d{1,5}) (\d{1,6})\r?$', tail)
    if failure:
        port, code = map(int, failure.groups())
        return f'无法建立本机会话监听（首选端口 {port}，系统错误 {code}）。'
    if b'ModuleNotFoundError:' in tail:
        return '控制台 Python 缺少运行模块，请检查 dashboard.log。'
    if b'PermissionError:' in tail:
        return '控制台启动时访问被拒绝，请检查 dashboard.log。'
    return '控制台未通过启动检查，请查看 dashboard-start.log 和 dashboard.log。'


def ensure_dashboard(state, program, cli, version_text, node_state=None):
    from wevia_update import VERSION
    stage = '检查已运行的控制台'
    try:
        import wevia_console
        account = getpass.getuser()
        state = Path(os.environ.get('WEVIA_CLAUDE_STATE') or state).resolve()
        try:
            current = wevia_console.health(state, timeout=.5)
        except (OSError, ValueError):
            current = None
        expected = {'app': capabilities.CAPABILITIES[capabilities.CLAUDE]['application'], 'owner': account,
                    'root': str(ROOT), 'state': str(state), 'version': VERSION,
                    'codex_owner_port': (int(os.environ.get('WEVIA_LOOPBACK_PORT', '18769'))
                                         if os.environ.get('WEVIA_CODEX_OWNER') == '1' else None)}
        def ready(health):
            return isinstance(health, dict) and all(health.get(k) == v for k, v in expected.items())
        if current is not None and (not isinstance(current, dict) or current.get('app') != capabilities.CAPABILITIES[capabilities.CLAUDE]['application'] or
                        current.get('owner') != account or (current.get('state') is not None and current['state'] != str(state))
                        or not isinstance(current.get('root'), str) or not Path(current['root']).is_absolute()):
            return report('Claude Code 控制台端口已占用', '该端口由其他账户、状态目录或程序使用。')
        if not ready(current):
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
            stop_current = bool(current)
            if current is None or current.get('state') is None:
                # Pre-TLS dashboards have no private descriptor. The exact state's
                # supervisor and pid record identify them without anonymous HTTP.
                import wevia_process
                try:
                    pid = int((state / 'dashboard.pid').read_text(encoding='utf-8').strip())
                    managed = wevia_process.call('process-status', state, env=env)
                except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
                    managed, pid = {}, 0
                identified = pid > 0 and managed.get('running') is True and managed.get('pid') == pid
                if (current is not None or managed.get('running') is True) and not identified:
                    return report('Claude Code 控制台端口已占用', '无法确认旧控制台的状态目录。')
                stop_current = identified
            if stop_current:
                stage = '停止旧控制台'
                # Only the managed dashboard for our state key is stopped. CLI session workers have separate keys.
                stopped = subprocess.run([*command, 'stop'], env=env, timeout=12, capture_output=True, **BACKGROUND)
                if stopped.returncode:
                    return report('旧版 Claude Code 控制台仍在运行', '请查看本状态目录中的 dashboard.log。')
            stage = '启动控制台'
            log = state / 'dashboard.log'
            offset = log.stat().st_size if log.is_file() else 0
            with (state / 'dashboard-start.log').open('ab') as output:
                try:
                    result = subprocess.run([*command, 'start'], env=env, timeout=20, stdin=subprocess.DEVNULL,
                                            stdout=output, stderr=output, **BACKGROUND)
                except subprocess.TimeoutExpired:
                    # The component has its own managed process and may already serve requests.
                    if not ready(wevia_console.health(state, timeout=1)):
                        raise
                else:
                    if result.returncode:
                        return report('Claude Code 控制台启动失败', startup_failure(log, offset))
            stage = '读取新控制台状态'
            current = wevia_console.health(state, timeout=1)
            if not ready(current):
                return report('Claude Code 控制台身份不匹配', '请检查控制台版本、安装位置、账户和状态目录。')
        flags = {key: current.get(key) is True for key in ('native_history','native_rename','native_fork','extended_operations','github_watch_operations','agent_panel')}
        if not flags['native_history']:
            return {**report('Claude Code 可用 · 原生历史受限', version_text +
                             '。可新建和继续织域已管理的会话，读取外部历史需要在控制台 Python 中安装 claude-agent-sdk。', True),
                    **flags}
        return {**report('Claude Code 可用', version_text, True), **flags}
    except subprocess.TimeoutExpired as error:
        return report('Claude Code 检测超时', f'{stage}超过 {error.timeout} 秒。')
    except (OSError, subprocess.SubprocessError) as error:
        return report('Claude Code 检测失败', f'{stage}失败：{error}')


def compatibility_console(profile, requests, replies):
    """Keep the native, account-bound proxy alive for the PowerShell panel."""
    import wevia_console
    proxy = instance = None
    state = Path(os.environ.get('WEVIA_CLAUDE_STATE') or profile).resolve()
    try:
        for line in requests:
            if line.strip() != 'open':
                break
            try:
                descriptor = wevia_console.read_descriptor(state)
                if not proxy or instance != descriptor['instance']:
                    if proxy:
                        proxy.close()
                        proxy = None
                    proxy = wevia_console.Proxy(descriptor)
                    instance = descriptor['instance']
                if not capabilities.component_ready(proxy.url, capabilities.CLAUDE, descriptor['owner']):
                    raise RuntimeError('控制台未就绪')
                result = {'url':proxy.url}
            except (OSError, RuntimeError, ValueError):
                if proxy:
                    proxy.close()
                    proxy = None
                result = {'error':'当前账户的 Claude Code 控制台不可用，请重新检测或升级织域节点。'}
            print(json.dumps(result,ensure_ascii=True),file=replies,flush=True)
    finally:
        if proxy:
            proxy.close()


if __name__ == '__main__':
    if len(sys.argv) == 3 and sys.argv[1] == '--console-proxy':
        compatibility_console(sys.argv[2],sys.stdin,sys.stdout)
        sys.exit(0)
    if sys.argv[1:] == ['--install-user-mcp']:
        print(json.dumps(install_user_mcp(), ensure_ascii=False))
        sys.exit(0)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('state', type=Path)
    parser.add_argument('program', type=Path)
    parser.add_argument('--node-state', type=Path)
    parser.add_argument('--verified-version', help=argparse.SUPPRESS)
    args = parser.parse_args()
    result = (ensure_dashboard(args.state, args.program, os.environ['WEVIA_CLAUDE_CLI'],
                               args.verified_version, args.node_state) if args.verified_version is not None
              else discover(args.state, args.program, node_state=args.node_state))
    print(json.dumps(result, ensure_ascii=True))
