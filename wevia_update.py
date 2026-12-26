"""Install a verified Wevia node release alongside the active installation."""
import argparse
try:
    import fcntl
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener, urlopen
import zipfile
from wevia_platform import ARCH, BACKGROUND, DETACHED, SUFFIX, WINDOWS, replace_file, stop_marker


ROOT = Path(__file__).resolve().parent
RELEASE = json.loads((ROOT / 'wevia-release.json').read_text(encoding='utf-8'))
VERSION = RELEASE['version']
REPO = RELEASE['repository']
API = f'repos/{REPO}/releases/latest'
PORT = int(os.environ.get('WEVIA_LOOPBACK_PORT', '18769'))
ORIGIN = f'http://127.0.0.1:{PORT}'
SEMV = re.compile(r'(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})(?:-alpha\.([1-9][0-9]{0,5}))?')
INSTALL = re.compile(rf'v{SEMV.pattern}-[0-9a-f]{{32}}')
ACTIVE = {'checking', 'downloading', 'switching'}


def read_json(file, default=None):
    try:
        value = json.loads(file.read_text(encoding='utf-8'))
        return value if isinstance(value, dict) else default
    except (OSError, ValueError):
        return default


def write_json(file, value):
    with tempfile.NamedTemporaryFile(dir=file.parent, delete=False, mode='w', encoding='utf-8') as stream:
        temp = Path(stream.name)
        json.dump(value, stream, ensure_ascii=False)
    try:
        replace_file(temp, file)
    finally:
        temp.unlink(missing_ok=True)


def version_key(value):
    match = SEMV.fullmatch(value) if isinstance(value, str) else None
    if not match:
        raise ValueError('发布版本号无效。')
    major, minor, patch, alpha = match.groups()
    return int(major), int(minor), int(patch), int(alpha) if alpha else 1_000_000


def node_entry(root):
    nested = root / 'app/workbench_node.py'
    return nested if nested.is_file() or (root / 'app/wevia-release.json').is_file() else root / 'workbench_node.py'


def node_command(root, state, workbench=False, *, action='serve'):
    entry = node_entry(root)
    # The checkout also carries the native release manifest. Only packaged
    # app/ trees have a sibling launcher. Never resolve above a source root.
    packaged = entry.parent == root / 'app' or (root.name == 'app' and not entry.is_file())
    if packaged and read_json(entry.parent / 'wevia-release.json', {}).get('node_runtime') == 'rust':
        launcher = entry.parent.parent / ('Wevia.exe' if WINDOWS else 'wevia')
        return [str(launcher), action, '--state', str(state)] + (['--workbench'] if workbench else [])
    runtime = entry.parent / 'runtime/python.exe'
    python = str(runtime) if WINDOWS and runtime.is_file() else sys.executable
    command = [python, '-B', '-X', 'utf8', str(entry), action, '--state', str(state)]
    return command + (['--workbench'] if workbench else [])


def active_root(state):
    folder = state / 'updates'
    selected = read_json(folder / 'current.json', {})
    slot = selected.get('slot')
    if isinstance(slot, str) and INSTALL.fullmatch(slot):
        candidate = folder / 'versions' / slot
        try:
            version = selected.get('version')
            entry = node_entry(candidate)
            manifest = read_json(entry.parent / 'wevia-release.json', {})
            executable = candidate / ('Wevia.exe' if WINDOWS else 'wevia') if manifest.get('node_runtime') == 'rust' else entry
            if (version_key(version) >= version_key(VERSION) and slot.rsplit('-', 1)[0] == f'v{version}' and
                    executable.is_file() and manifest.get('version') == version):
                return candidate
        except ValueError:
            pass
    return ROOT


def installed_slot(state, root):
    try:
        slot = root.resolve().relative_to((state / 'updates/versions').resolve()).parts[0]
    except (ValueError, IndexError):
        return None
    return slot if INSTALL.fullmatch(slot) else None


def prune_slots(versions, keep):
    command = (['powershell.exe', '-NoProfile', '-NonInteractive', '-Command',
                "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); (Get-CimInstance Win32_Process).CommandLine"]
               if WINDOWS else ['ps', '-axww', '-o', 'command='])
    try:
        candidates = list(versions.iterdir())
        if not any(INSTALL.fullmatch(item.name) and item.name not in keep for item in candidates):
            return
        processes = subprocess.run(command, capture_output=True, stdin=subprocess.DEVNULL, check=True, timeout=8,
                                   encoding='utf-8', errors='replace', **BACKGROUND).stdout
    except (OSError, subprocess.SubprocessError):
        return  # Retry cleanup on the next update if active components cannot be inspected.
    for candidate in candidates:
        if (candidate.name not in keep and candidate.name not in processes and INSTALL.fullmatch(candidate.name) and
                not candidate.is_symlink() and candidate.is_dir()):
            try:
                shutil.rmtree(candidate)
            except OSError as error:
                print(f'Could not remove older update slot {candidate.name}: {error}', file=sys.stderr)


def status(state):
    folder = state / 'updates'
    result = read_json(folder / 'status.json', {'phase': 'idle'})
    if result.get('phase') in ACTIVE:
        try:
            with (folder / 'operation.lock').open('a') as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                result = read_json(folder / 'status.json', {'phase': 'idle'})
                if result.get('phase') in ACTIVE:
                    result = {**result, 'phase': 'error', 'message': '上次更新已中断，可以重新检查。'}
        except BlockingIOError:
            pass
    return result


def start(state, operation, node_pid, expected='', workbench=False):
    if operation == 'install':
        version_key(expected)
    folder = state / 'updates'
    folder.mkdir(exist_ok=True, mode=0o700)
    with (folder / 'update.log').open('ab') as log:
        launcher = ROOT.parent / ('Wevia.exe' if WINDOWS else 'wevia')
        if ROOT.name == 'app' and launcher.is_file():
            command = [str(launcher), '__update', operation, str(state), str(node_pid), expected]
        else:
            command = [sys.executable, '-B', '-X', 'utf8', str(Path(__file__).resolve()), operation,
                       str(state), str(node_pid), expected]
        if workbench:
            command.append('--workbench')
        return subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=log, stderr=log, **DETACHED)


def gh(args, timeout=45):
    program = shutil.which('gh')
    if not program:
        return None
    return subprocess.run([program, *args], env={**os.environ, 'GH_PROMPT_DISABLED': '1'},
                          stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout, **BACKGROUND)


def latest():
    result = gh(['api', API])
    if result is not None and not result.returncode:
        return json.loads(result.stdout), True
    try:
        request = Request(f'https://api.github.com/{API}', headers={
            'Accept': 'application/vnd.github+json', 'User-Agent': 'Wevia'})
        with urlopen(request, timeout=12) as reply:
            return json.load(reply), False
    except HTTPError as error:
        if error.code in (401, 404):
            raise ValueError('请在这台设备的节点账户中使用有仓库读取权限的 GitHub CLI 登录（gh auth login）。') from None
        raise


def target():
    return ARCH


def select(release, installed, arch):
    if not isinstance(release, dict):
        raise ValueError('GitHub 返回的版本信息无效。')
    tag = release.get('tag_name', '')
    if (not isinstance(tag, str) or not tag.startswith('v') or
            release.get('draft') or release.get('prerelease')):
        raise ValueError('GitHub 未返回正式发行版。')
    version = tag[1:]
    if '-alpha.' in version:
        raise ValueError('GitHub 未返回正式发行版。')
    if version_key(version) <= version_key(installed):
        return version, None
    template = RELEASE['archives'].get(arch)
    name = template.format(version=version) if template else None
    assets = release.get('assets', [])
    if not isinstance(assets, list):
        raise ValueError('GitHub 返回的安装包列表无效。')
    asset = next((item for item in assets if isinstance(item, dict) and name and item.get('name') == name), None)
    if not asset:
        raise ValueError('最新版本暂无此平台的节点包。')
    if not isinstance(asset.get('digest'), str) or not re.fullmatch(r'sha256:[0-9a-f]{64}', asset['digest']):
        raise ValueError('GitHub 未提供此安装包的 SHA-256，无法安装。')
    return version, asset


def download(version, asset, path, authenticated):
    if type(asset.get('size')) is not int or not 0 < asset['size'] <= 100 * 1024 * 1024:
        raise ValueError('安装包大小无效。')
    if authenticated:
        result = gh(['release', 'download', f'v{version}', '--repo', REPO, '--pattern', asset['name'],
                     '--output', str(path)], timeout=180)
        if result is None or result.returncode:
            raise ValueError('GitHub 安装包下载失败，请检查网络和节点账户的仓库访问权限。')
    else:
        url = f'https://github.com/{REPO}/releases/download/v{version}/{asset["name"]}'
        with urlopen(url, timeout=20) as response, path.open('wb') as stream:
            remaining = asset['size'] + 1
            while remaining and (data := response.read(min(remaining, 1024 * 1024))):
                stream.write(data)
                remaining -= len(data)
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(block)
    if path.stat().st_size != asset['size'] or digest.hexdigest() != asset['digest'][7:]:
        raise ValueError('安装包与 GitHub 发布的 SHA-256 不一致。')


def extract(archive, destination, version, arch):
    with zipfile.ZipFile(archive) as package:
        entries = package.infolist()
        if len(entries) > 1000 or sum(info.file_size for info in entries) > 250 * 1024 * 1024:
            raise ValueError('安装包解压后过大。')
        for info in entries:
            path = PurePosixPath(info.filename)
            if (path.is_absolute() or '..' in path.parts or '\\' in info.filename or ':' in info.filename or
                    any(part.startswith('.') for part in path.parts) or stat.S_ISLNK(info.external_attr >> 16)):
                raise ValueError('安装包包含无效路径。')
        package.extractall(destination)
        if not WINDOWS:
            for info in entries:
                if (info.create_system == 3 and not info.is_dir() and
                        (info.external_attr >> 16) & stat.S_IXUSR):
                    installed_file = destination / info.filename
                    installed_file.chmod(stat.S_IMODE(installed_file.stat().st_mode) | stat.S_IXUSR)
    app = node_entry(destination).parent
    web = app / 'web' if (app / 'web').is_dir() else app
    native = read_json(app / 'wevia-release.json', {}).get('node_runtime') == 'rust'
    if native and not (destination / ('Wevia.exe' if WINDOWS else 'wevia')).is_file():
        raise ValueError('安装包缺少 Rust 节点入口。')
    required = [] if native else ['workbench_node.py', 'wevia_update.py']
    for name in [*required, f'terminal-bin/{arch}/workbench{SUFFIX}', f'terminal-bin/{arch}/workbench-terminal{SUFFIX}']:
        if not (app / name).is_file():
            raise ValueError('安装包缺少此平台的组件。')
    if not (web / 'nodes.html').is_file():
        raise ValueError('安装包缺少织域界面。')
    if WINDOWS and not native and not (app / 'runtime/python.exe').is_file():
        raise ValueError('安装包缺少 Windows 节点运行时。')
    if read_json(app / 'wevia-release.json', {}).get('version') != version:
        raise ValueError('安装包版本与发布标签不一致。')


def health(origin=ORIGIN):
    opener = build_opener(ProxyHandler({}))
    for path in ('/api/node-health', '/api/node-info'):
        try:
            with opener.open(origin + path, timeout=5) as reply:
                info = json.load(reply)
                return info if isinstance(info, dict) else {}
        except HTTPError as error:
            if error.code != 404 or path == '/api/node-info':
                break
        except (OSError, ValueError):
            break
    return {}


def launch_node(root, state, log, workbench=False):
    env = os.environ.copy()
    env.pop('WEVIA_COMPAT_PID', None)
    return subprocess.Popen(node_command(root, state, workbench), cwd=root, stdin=subprocess.DEVNULL,
                            stdout=log, stderr=log, env=env, **DETACHED)


def wait_until(predicate, seconds):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(.2)
    return False


def verify_started(child, state, version, endpoint, state_id=None):
    pid_file = state / 'node.pid'
    detail = '节点未报告启动进程。'

    def ready():
        nonlocal detail
        if child.poll() is not None:
            return True
        try:
            if pid_file.read_text().strip() != str(child.pid):
                return False
        except FileNotFoundError:
            return False
        current = health()
        if not current:
            detail = '节点健康检查未响应。'
        elif current.get('version') != version:
            detail = '节点报告的版本与安装包不一致。'
        elif endpoint and current.get('endpoint') != endpoint:
            detail = '节点尚未恢复原来的接入身份。'
        elif state_id and current.get('state_id') != state_id:
            detail = '节点报告的状态目录与更新前不一致。'
        else:
            return True
        return False

    if not wait_until(ready, 25):
        raise RuntimeError(detail)
    if child.poll() is not None:
        raise RuntimeError(f'节点进程已退出（退出码 {child.returncode}）。')


def stop_candidate(child):
    last_error = None
    for stop in (child.terminate, child.kill):
        if child.poll() is not None:
            return
        try:
            stop()
            child.wait(timeout=10)
            return
        except (OSError, subprocess.SubprocessError) as error:
            last_error = error
    if child.poll() is None:
        raise RuntimeError(f'候选节点 PID {child.pid} 仍未确认退出，已保留安装目录。') from last_error


def previous_online(current, pid, before, old_pid):
    same_state = before.get('state_id') and current.get('state_id') == before['state_id']
    return (pid.isdecimal() and (pid == str(old_pid) or same_state) and current.get('version') == VERSION
            and (not before.get('endpoint') or current.get('endpoint') == before['endpoint'])
            and (not before.get('state_id') or same_state))


def read_pid(pid_file):
    try:
        return pid_file.read_text().strip()
    except FileNotFoundError:
        return ''


def recovery_needed(pid_file, before, old_pid, candidate_pid):
    current = health()
    pid = read_pid(pid_file)
    if previous_online(current, pid, before, old_pid):
        return False
    if current or (pid and pid != str(candidate_pid)):
        raise RuntimeError(f'发现其他节点状态（PID {pid or "未知"}），未另启旧版。')
    # A listener can be starting up or serve a different HTTP protocol.
    # Probe the same bind as the node before launching a replacement.
    with socket.socket() as probe:
        if WINDOWS:
            probe.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        else:
            probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            probe.bind(('127.0.0.1', PORT))
        except OSError as error:
            raise RuntimeError(f'本机节点端口 {PORT} 不可用，未另启旧版。') from error
    return True


def switch(state, node_pid, candidate, version, slot, workbench=False):
    pid_file = state / 'node.pid'
    child = None
    remove_failed_slot = True
    try:
        before = health()
        if not before:
            raise ValueError('旧版节点健康检查未响应，请重新检查。')
        if before.get('version') != VERSION or pid_file.read_text().strip() != str(node_pid):
            raise ValueError('节点面板进程已经变化，请重新检查。')
        # Open the launch log before asking the serving process to exit.
        with (state / 'nodes.log').open('ab') as log:
            marker = stop_marker(state, node_pid)
            if WINDOWS:
                marker.touch()
            else:
                os.kill(node_pid, signal.SIGTERM)
            try:
                if not wait_until(lambda: not pid_file.exists() and not health(), 70):
                    reported_pid = read_pid(pid_file)
                    if previous_online(health(), reported_pid, before, node_pid):
                        raise RuntimeError('旧版节点仍在线，暂未切换。')
                    raise RuntimeError('尚未确认旧版节点和监听端口退出，暂未切换。')
            finally:
                marker.unlink(missing_ok=True)
            try:
                remove_failed_slot = False
                child = launch_node(candidate, state, log, workbench)
                verify_started(child, state, version, before.get('endpoint'), before.get('state_id'))
                write_json(state / 'updates/current.json', {'slot': slot, 'version': version})
            except Exception as error:
                try:
                    if child is not None:
                        stop_candidate(child)
                    needs_launch = recovery_needed(pid_file, before, node_pid, child.pid if child else None)
                except (OSError, RuntimeError) as recovery_error:
                    raise RuntimeError(f'新版节点启动失败：{error} {recovery_error}') from recovery_error
                remove_failed_slot = True
                if not needs_launch:
                    raise RuntimeError(f'新版节点启动失败：{error} 旧版节点已在线。') from error
                try:
                    restored = launch_node(ROOT, state, log, workbench)
                    verify_started(restored, state, VERSION, before.get('endpoint'), before.get('state_id'))
                except (OSError, RuntimeError) as restore_error:
                    raise RuntimeError(f'新版节点启动失败：{error} 旧版恢复未通过验证：{restore_error}') from restore_error
                raise RuntimeError(f'新版节点启动失败：{error} 已恢复旧版。') from error
    except Exception:
        if remove_failed_slot:
            try:
                shutil.rmtree(candidate)
            except OSError as cleanup_error:
                print(f'Could not remove failed update slot: {cleanup_error}', file=sys.stderr)
        raise


def restart(state, node_pid, workbench=False):
    """Restart the current installation, without changing the active slot."""
    before = health()
    pid_file = state / 'node.pid'
    if not before or before.get('version') != VERSION or read_pid(pid_file) != str(node_pid):
        raise ValueError('节点进程已经变化，请重新检查。')
    # Give the accepting HTTP/SSH request time to return before disconnecting.
    time.sleep(1)
    with (state / 'nodes.log').open('ab') as log:
        marker = stop_marker(state, node_pid)
        try:
            marker.touch()
            if not wait_until(lambda: not pid_file.exists() and not health(), 70):
                raise RuntimeError('旧节点尚未退出，未启动重复进程。')
        finally:
            marker.unlink(missing_ok=True)
        child = launch_node(ROOT, state, log, workbench)
        try:
            verify_started(child, state, VERSION, before.get('endpoint'), before.get('state_id'))
        except RuntimeError as error:
            # The receiver has its own retry loop. A transient SSH/Pigeons
            # outage must not take down the restarted panel along with it.
            current = health()
            if (child.poll() is None and read_pid(pid_file) == str(child.pid)
                    and current.get('version') == VERSION and current.get('state_id') == before.get('state_id')
                    and before.get('endpoint') and not current.get('endpoint')):
                raise RuntimeError('节点服务已重启，原接入身份尚未恢复，节点将继续重试。') from error
            stop_candidate(child)
            raise


def run(state, operation, node_pid, expected='', workbench=False):
    folder = state / 'updates'
    versions = folder / 'versions'
    folder.mkdir(exist_ok=True, parents=True, mode=0o700)
    with (folder / 'operation.lock').open('a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return
        def report(phase, **fields):
            write_json(folder / 'status.json', {'phase': phase, **fields})
        report('checking')
        try:
            if operation == 'restart':
                report('switching', message='正在重启节点服务。')
                restart(state, node_pid, workbench)
                report('complete', message='节点服务已重启。')
                return
            release, authenticated = latest()
            arch = target()
            version, asset = select(release, VERSION, arch)
            if not asset:
                report('up_to_date', latest=version)
                return
            if operation == 'check' or version != expected:
                report('available', latest=version)
                return
            report('downloading', latest=version)
            versions.mkdir(exist_ok=True, mode=0o700)
            with tempfile.TemporaryDirectory(prefix='download-', dir=folder) as temporary:
                root = Path(temporary)
                archive = root / 'node.zip'
                download(version, asset, archive, authenticated)
                candidate = root / 'node'
                extract(archive, candidate, version, arch)
                slot = f'v{version}-{os.urandom(16).hex()}'
                candidate.rename(versions / slot)
            report('switching', latest=version)
            previous = installed_slot(state, ROOT)
            switch(state, node_pid, versions / slot, version, slot, workbench)
            report('complete', latest=version)
            prune_slots(versions, {slot, previous})
        except (ValueError, OSError, RuntimeError, subprocess.SubprocessError, zipfile.BadZipFile) as error:
            report('error', message=str(error) if isinstance(error, (ValueError, RuntimeError)) else
                   '更新未完成。请检查 GitHub 网络和节点日志后重试。')
            print(f'{type(error).__name__}: {error}', file=sys.stderr)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('operation', choices=('check', 'install', 'restart'))
    parser.add_argument('state', type=Path)
    parser.add_argument('pid', type=int)
    parser.add_argument('version')
    parser.add_argument('--workbench', action='store_true')
    args = parser.parse_args()
    run(args.state, args.operation, args.pid, args.version, args.workbench)
