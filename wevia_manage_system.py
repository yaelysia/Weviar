"""Platform-local administrative operations. No arbitrary executable or command input."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import ctypes
from functools import lru_cache
import getpass
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import socket
import subprocess
import sys
import time
import uuid

import wevia_claude
import wevia_codex_probe
import wevia_process
import wevia_native_system
import wevia_update
import wevia_storage
from wevia_platform import BACKGROUND, DETACHED, WINDOWS, ssh_program

AGENTS = {'claude-code': '@anthropic-ai/claude-code', 'codex': '@openai/codex'}
JOB_KINDS = {*AGENTS, 'power'}
ACTIVE = {'queued', 'running'}


def output(command, timeout=8, env=None):
    try:
        value = subprocess.run(command, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout,
                               encoding='utf-8', errors='replace', env={**os.environ, 'LC_ALL': 'C', **(env or {})},
                               **BACKGROUND)
        return value.stdout.strip() if value.returncode == 0 else ''
    except (OSError, subprocess.SubprocessError):
        return ''


def codex_cli():
    # The native provider also finds Desktop and nvm installations, and honors
    # WORKBENCH_CODEX. Ask the same resolver that starts the App Server.
    if wevia_codex_probe.PROVIDER.is_file():
        path, marker, version = output([str(wevia_codex_probe.PROVIDER), 'codex-provider', 'cli-info']).partition('\0')
        return (path, version) if marker else (None, '')
    # Source checkouts can run without an installed native provider.
    override = os.environ.get('WORKBENCH_CODEX')
    path = (shutil.which(override) if override else
            shutil.which('codex') or shutil.which(str(Path.home() / '.local/bin' / 'codex')))
    return path, output([path, '--version']) if path else ''


def executable(name):
    if name == 'codex':
        return codex_cli()[0]
    if name == 'claude':
        return wevia_claude.cli_path()
    if name == 'rclone':
        return wevia_storage.program()
    found = shutil.which(name)
    if found:
        return found
    return shutil.which(str(Path.home() / '.local/bin' / (name + ('.exe' if WINDOWS else ''))))


def version(name):
    if name == 'codex':
        cli, result = codex_cli()
    else:
        cli = executable(name)
        result = output([cli, '--version'], env={'COREPACK_ENABLE_NETWORK': '0', 'COREPACK_ENABLE_AUTO_PIN': '0',
                                                  'RUSTUP_AUTO_INSTALL': '0'}) if cli else ''
    return {'installed': bool(cli), 'version': result.splitlines()[0][:256] if result else None}


def environment():
    names = ('python', 'python3', 'node', 'npm', 'pnpm', 'git', 'uv', 'cargo', 'rustc', 'docker', 'rclone')
    rows = [{'name': '节点 Python', 'installed': True, 'version': platform.python_version()}]
    with ThreadPoolExecutor(max_workers=4) as executor:
        rows.extend({'name': name, **info} for name, info in zip(names, executor.map(version, names)))
    return {'platform': platform.platform(), 'arch': platform.machine(), 'tools': rows}


def job_folder(state, kind):
    if kind not in JOB_KINDS:
        raise ValueError('未知管理任务。')
    return state / 'management-jobs' / kind


def job_status(state, kind):
    folder = job_folder(state, kind)
    row = wevia_update.read_json(folder / 'status.json', {'phase': 'idle'})
    if row.get('phase') not in ACTIVE:
        return row
    if row['phase'] == 'queued' and time.time() - row.get('created', 0) < 30:
        return row
    try:
        with (folder / 'operation.lock').open('a') as lock:
            wevia_update.fcntl.flock(lock, wevia_update.fcntl.LOCK_EX | wevia_update.fcntl.LOCK_NB)
            row = wevia_update.read_json(folder / 'status.json', {'phase': 'idle'})
            if row.get('phase') in ACTIVE and not (row['phase'] == 'queued' and time.time()-row.get('created',0)<30):
                return {**row, 'phase': 'error', 'message': '任务已中断或节点已重新启动，请核对实际状态。'}
    except BlockingIOError:
        pass
    return row


def agent_command(agent, mode):
    if not isinstance(agent, str) or agent not in AGENTS or mode not in ('install', 'update'):
        raise ValueError('未知 Agent 或安装操作。')
    cli = executable('claude' if agent == 'claude-code' else 'codex')
    if mode == 'update' and not cli:
        raise ValueError('尚未安装该 Agent。')
    if mode == 'install' and cli:
        raise ValueError('Agent 已安装，请使用更新。')
    if agent == 'claude-code' and mode == 'update':
        return [cli, 'update']
    npm = executable('npm')
    if not npm:
        raise ValueError('目标账户没有 npm，无法通过 npm 安装或更新。')
    if agent == 'codex' and mode == 'update':
        # A global npm install must update the CLI used by this node, even
        # when another Codex is available via Desktop, nvm or an override.
        root = output([npm, 'root', '--global'])
        package = Path(root) / '@openai/codex'
        manifest = wevia_update.read_json(package / 'package.json', {}) if root else {}
        bins = manifest.get('bin', {})
        entry = bins.get('codex') if isinstance(bins, dict) else bins
        same_cli = isinstance(entry, str) and bool(entry) and Path(cli).resolve() == (package / entry).resolve()
        if WINDOWS and isinstance(entry, str) and entry:
            same_cli = same_cli or Path(cli).resolve() == (Path(root).parent / 'codex.cmd').resolve()
        if not same_cli:
            raise ValueError('此节点使用的 Codex 不属于当前 npm 全局安装，请通过原安装渠道更新。')
    return [npm, 'install', '--global', AGENTS[agent] + '@latest']


def power_command(action):
    if action not in ('shutdown', 'reboot', 'sleep'):
        raise ValueError('未知电源操作。')
    system = platform.system()
    if system == 'Windows':
        if action == 'sleep':
            command = ['powershell.exe', '-NoProfile', '-NonInteractive', '-Command',
                       'Add-Type -AssemblyName System.Windows.Forms; '
                       'if (-not [System.Windows.Forms.Application]::SetSuspendState('
                       '[System.Windows.Forms.PowerState]::Suspend,$false,$false)) { exit 1 }']
        else:
            command = ['shutdown.exe', '/s' if action == 'shutdown' else '/r', '/t', '0']
    elif system == 'Linux':
        command = ['systemctl', '--no-ask-password',
                   {'shutdown': 'poweroff', 'reboot': 'reboot', 'sleep': 'suspend'}[action]]
    elif system == 'Darwin':
        command = ['/usr/bin/pmset', 'sleepnow'] if action == 'sleep' else [
            '/sbin/shutdown', '-h' if action == 'shutdown' else '-r', 'now']
    else:
        raise ValueError('当前平台未实现该电源操作。')
    if not shutil.which(command[0]):
        raise ValueError('目标系统缺少电源管理命令。')
    return command


def supported_power():
    result = []
    for action in ('shutdown', 'reboot', 'sleep'):
        try:
            power_command(action)
            result.append(action)
        except ValueError:
            pass
    return result


def start_job(node, kind, action):
    # Resolve the fixed command before accepting. The worker resolves it again
    # under the target account, so a changed PATH cannot change the operation.
    if kind == 'power':
        power_command(action)
    else:
        agent_command(kind, action)
    with node.lock:
        if job_status(node.state, kind).get('phase') in ACTIVE:
            raise ValueError('该管理任务正在执行。')
        if kind == 'power' and (node.exit_requested or node.control is not None
                               or node.update_in_progress() or node.storage.copying()):
            raise ValueError('节点正在更新、复制或变更接入，暂不能执行电源操作。')
        folder = job_folder(node.state, kind)
        folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        identifier = uuid.uuid4().hex
        row = {'id': identifier, 'phase': 'queued', 'action': action, 'created': time.time()}
        wevia_update.write_json(folder / 'status.json', row)
        try:
            with (folder / 'job.log').open('wb') as log:
                worker = subprocess.Popen([sys.executable, '-B', '-X', 'utf8', str(Path(__file__).resolve()),
                                           str(node.state), kind, identifier, action],
                                          stdin=subprocess.DEVNULL, stdout=log, stderr=log, **DETACHED)
        except OSError as error:
            wevia_update.write_json(folder / 'status.json', {**row, 'phase': 'error', 'message': str(error)})
            raise
        if kind == 'power':
            node.management_power = worker
    return {'accepted': True, 'job': identifier}


def run_job(state, kind, identifier, action):
    folder = job_folder(state, kind)
    with (folder / 'operation.lock').open('a') as lock:
        try:
            wevia_update.fcntl.flock(lock, wevia_update.fcntl.LOCK_EX | wevia_update.fcntl.LOCK_NB)
        except BlockingIOError:
            return
        row = wevia_update.read_json(folder / 'status.json', {})
        if row.get('id') != identifier or row.get('phase') != 'queued' or row.get('action') != action:
            return
        def report(phase, **fields):
            wevia_update.write_json(folder / 'status.json', {**row, 'phase': phase, **fields})
        report('running')
        try:
            if kind == 'power':
                # Acknowledge the management request before the machine disconnects.
                time.sleep(2)
                command = power_command(action)
                subprocess.run(command, stdin=subprocess.DEVNULL, timeout=45, check=True, **BACKGROUND)
                report('complete', message='系统命令已返回成功。')
            else:
                command = agent_command(kind, action)
                child = wevia_process.start_agent(command, stdin=subprocess.DEVNULL)
                try:
                    code = child.wait(timeout=600)
                except subprocess.TimeoutExpired:
                    wevia_process.stop_agent(child)
                    raise
                finally:
                    if WINDOWS:
                        child.close_job()
                if code:
                    raise subprocess.CalledProcessError(code, command)
                installed = version('claude' if kind == 'claude-code' else 'codex')
                if not installed['installed'] or not installed['version']:
                    raise RuntimeError('安装命令已结束，但节点未找到可运行的 CLI；请检查目标账户 PATH。')
                report('complete', version=installed['version'])
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
            report('error', message=str(error)[:500])
            print(str(error), file=sys.stderr)


@lru_cache(maxsize=16)
def agent_version(agent, signature, generation, bucket):
    return version(agent)


def agent_info(node):
    panel = node.panel()
    jobs = {agent: job_status(node.state, agent) for agent in AGENTS}
    return {'agents': [
        {'id': agent, **agent_version('claude' if agent == 'claude-code' else 'codex',
                                    (jobs[agent].get('id'), jobs[agent].get('phase')),
                                    wevia_codex_probe.generation(), int(time.monotonic() // 300)),
         **({'diagnostic':{k:node.claude_discovery.get(k) for k in ('label','message')}}
            if agent == 'claude-code' and not node.claude_discovery.get('ready') else {}),
         'ready': (node.claude_available and node.claude_discovery.get('ready', False)
                   if agent == 'claude-code' else node.codex_available),
         'skill': agent in panel.get('agent_skills', []), 'job': jobs[agent]}
        for agent in AGENTS], 'npm': bool(executable('npm'))}


def token(pid, created, name):
    return hashlib.sha256(f'{pid}:{created}:{name}'.encode('utf-8')).hexdigest()


class DarwinProcessId(ctypes.Structure):
    # XNU's proc_uniqidentifierinfo (PROC_PIDUNIQIDENTIFIERINFO).
    _fields_ = [('uuid', ctypes.c_ubyte * 16), ('unique_id', ctypes.c_uint64),
                ('parent_unique_id', ctypes.c_uint64), ('pidversion', ctypes.c_int32),
                ('reserved', ctypes.c_ubyte * 20)]


@lru_cache(maxsize=1)
def darwin_libproc():
    try:
        lib = ctypes.CDLL('/usr/lib/libproc.dylib')
        lib.proc_pidinfo.argtypes = (ctypes.c_int, ctypes.c_int, ctypes.c_uint64, ctypes.c_void_p, ctypes.c_int)
        lib.proc_signal_with_audittoken.argtypes = (ctypes.POINTER(ctypes.c_uint32), ctypes.c_int)
        return lib
    except (OSError, AttributeError):
        return None


def darwin_pidversion(pid):
    lib = darwin_libproc()
    info = DarwinProcessId()
    size = ctypes.sizeof(info)
    if lib and lib.proc_pidinfo(pid, 17, 0, ctypes.byref(info), size) == size:
        return info.pidversion
    return None


@lru_cache(maxsize=1)
def linux_pidfds():
    if not hasattr(os, 'pidfd_open') or not hasattr(signal, 'pidfd_send_signal'):
        return False
    try:
        os.close(os.pidfd_open(os.getpid()))
        return True
    except OSError:
        return False


def process_rows():
    native = wevia_native_system.process_rows()
    if native is not None:
        return native
    rows = []
    if WINDOWS:
        script = ("[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); "
                  "$cpu=@{}; try {Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -ErrorAction Stop | "
                  "ForEach-Object {$cpu[[int]$_.IDProcess]=$_.PercentProcessorTime}} catch {}; "
                  "$rows=@(Get-CimInstance Win32_Process | ForEach-Object {"
                  "[pscustomobject]@{pid=$_.ProcessId; ppid=$_.ParentProcessId; name=$_.Name; "
                  "created=if($_.CreationDate){$_.CreationDate.ToUniversalTime().ToString('o')}else{''}; "
                  "rss=$_.WorkingSetSize; cpu=$cpu[[int]$_.ProcessId]}}); "
                  "ConvertTo-Json -InputObject $rows -Compress")
        try:
            value = json.loads(output(['powershell.exe','-NoProfile','-NonInteractive','-Command',script], 15))
        except ValueError:
            raise RuntimeError('无法读取目标设备进程。') from None
        for p in value:
            if type(p.get('pid')) is not int or not p.get('created'):
                continue
            try:
                cpu = float(p['cpu']) / max(1, os.cpu_count() or 1) if p.get('cpu') is not None else None
                rss = int(p['rss']) if p.get('rss') is not None else None
            except (ValueError, TypeError):
                cpu, rss = None, None
            rows.append({'pid': p['pid'], 'ppid': p['ppid'], 'name': p['name'], 'cpu': cpu,
                         'memory': rss, 'identity': token(p['pid'], p['created'], p['name'])})
    else:
        value = output(['ps', '-axo', 'pid=,ppid=,pcpu=,rss=,lstart=,comm='], 10)
        if not value:
            raise RuntimeError('无法读取目标设备进程。')
        system = platform.system()
        for line in value.splitlines():
            p = line.split(None, 9)
            if len(p) != 10:
                continue
            try:
                pid, ppid = int(p[0]), int(p[1])
                cpu, rss = float(p[2]), int(p[3])*1024
            except ValueError:
                continue
            identity = None
            if system == 'Darwin':
                version = darwin_pidversion(pid)
                if version is not None:
                    identity = token(pid, version, 'darwin')
            elif system == 'Linux' and linux_pidfds():
                try:
                    fields = Path(f'/proc/{pid}/stat').read_bytes().rsplit(b')', 1)[1].split()
                    identity = token(pid, int(fields[19]), p[9])
                except (OSError, IndexError, ValueError):
                    pass
            rows.append({'pid': pid, 'ppid': ppid, 'name': p[9], 'cpu': cpu, 'memory': rss,
                         'identity': identity})
    return rows


def processes(query, rows=None):
    if not isinstance(query, str) or len(query) > 256:
        raise ValueError('进程查询无效。')
    rows = process_rows() if rows is None else list(rows)
    q = query.strip().casefold()
    if q:
        rows = [p for p in rows if q in p['name'].casefold() or q == str(p['pid'])]
    rows.sort(key=lambda p: (-(p['memory'] or 0), p['pid']))
    return {'total': len(rows), 'processes': rows[:300], 'protected_pid': os.getpid(),
            'cpu_note': ('原生区间采样：Windows 为整机占用率，Linux/macOS 为按逻辑核计的使用率；首次采样未知。'
                         if wevia_native_system.library() is not None else
                         'Windows 为整机占用率；Linux/macOS 为 ps 进程 CPU 使用率。')}


class ManagementSnapshots:
    def __init__(self, node):
        self.node = node
        self.values = {}
        self.pending = {}
        self.errors = {}

    def sample(self, name, read, *, age=None, catalog=None, force=False, refresh_stale=True):
        with self.node.lock:
            job = self.pending.get(name)
            if job is not None and job[0].done():
                future, fingerprint = self.pending.pop(name)
                try:
                    self.values[name] = (future.result(), time.time(), fingerprint)
                    self.errors.pop(name, None)
                except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
                    self.errors[name] = (str(error), time.time())
            value, stamp, fingerprint = self.values.get(name, (None, 0, None))
            warning, failed_at = self.errors.get(name, ('', 0))
            stale = age is not None and refresh_stale and time.time() - stamp >= age
            if name not in self.pending and (force or ((value is None or stale or fingerprint != catalog)
                                                       and time.time() - failed_at > 5)):
                self.pending[name] = (self.node.executor.submit(read), catalog)
            return value, {'sampled_at': stamp or None, 'refreshing': name in self.pending,
                           **({'warning': warning} if warning else {})}

    def environment(self, force=False):
        jobs = [job_status(self.node.state, kind) for kind in AGENTS]
        changes = tuple((job.get('id'), job.get('phase')) for job in jobs)
        with self.node.lock:
            previous = self.values.get('environment')
            if previous and any(job.get('phase') in ACTIVE for job in jobs):
                changes = previous[2]
        rows, status = self.sample('environment', environment, catalog=changes, force=force)
        return {**(rows or {'platform': platform.platform(), 'arch': platform.machine(), 'tools': []}), **status}

    def processes(self, query, force=False):
        if not isinstance(query, str) or len(query) > 256:
            raise ValueError('进程查询无效。')
        rows, status = self.sample('processes', process_rows, age=5, force=force, refresh_stale=not query.strip())
        return {**processes(query, rows or []), **status}


def terminate(pid, identity):
    if type(pid) is not int or pid <= 1 or pid == os.getpid() or not isinstance(identity, str):
        raise ValueError('不能结束系统或当前节点进程，请使用节点重启。')
    if identity.startswith('native-v1:'):
        match = re.fullmatch(r'native-v1:(\d{1,10}):(\d{1,20})', identity)
        if not match or int(match[1]) != pid:
            raise ValueError('进程 PID 或启动身份无效，请刷新列表。')
        return wevia_native_system.terminate(pid, int(match[2]))
    # Hold a Linux pidfd, when available, before checking identity. This avoids
    # signalling a replacement process even if the PID is reused afterwards.
    def verify_identity():
        current = next((p for p in process_rows() if p['pid'] == pid), None)
        if not current or current['identity'] != identity:
            raise ValueError('进程已退出或 PID 已复用，请刷新列表。')
    verify_identity()
    if WINDOWS:
        # Hold the actual process object, not just a PID that taskkill could
        # resolve to a replacement process after the identity check.
        from ctypes import wintypes
        kernel = ctypes.WinDLL('kernel32', use_last_error=True)
        kernel.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
        kernel.OpenProcess.restype = wintypes.HANDLE
        kernel.TerminateProcess.argtypes = (wintypes.HANDLE, wintypes.UINT)
        kernel.TerminateProcess.restype = wintypes.BOOL
        kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
        handle = kernel.OpenProcess(1, False, pid)
        if not handle:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            verify_identity()
            if not kernel.TerminateProcess(handle, 1):
                raise ctypes.WinError(ctypes.get_last_error())
        finally:
            kernel.CloseHandle(handle)
    elif platform.system() == 'Darwin':
        version = darwin_pidversion(pid)
        if version is None or token(pid, version, 'darwin') != identity:
            raise ValueError('进程已退出或 PID 已复用，请刷新列表。')
        # XNU checks both PID and pidversion while holding the process
        # reference, then applies the normal signal permission check.
        audit = (ctypes.c_uint32 * 8)()
        audit[5], audit[7] = pid, version
        error = darwin_libproc().proc_signal_with_audittoken(audit, signal.SIGTERM)
        if error:
            raise OSError(error, os.strerror(error))
    elif platform.system() == 'Linux' and linux_pidfds():
        descriptor = os.pidfd_open(pid)
        try:
            verify_identity()
            signal.pidfd_send_signal(descriptor, signal.SIGTERM)
        finally:
            os.close(descriptor)
    else:
        raise ValueError('当前系统无法按启动身份结束进程。')
    return {'accepted': True}


def peer_rows(node):
    with node.lock:
        node.receive()
        return [{'endpoint': key, 'name': ((p.get('result') or {}).get('node') or {}).get('name') or p.get('name') or key[:12],
                 'remark': p.get('name', ''), 'ssh_user': p['ssh_user'],
                 'connection': node.storage.peer_connection(key, p),
                 'checked': p.get('last_checked'), 'online': bool((p.get('result') or {}).get('node')),
                 'route': (p.get('result') or {}).get('route'), 'elapsed_ms': (p.get('result') or {}).get('elapsed_ms'),
                 'checking': key in node.jobs, 'error': p.get('error', '')}
                for key, p in node.peers.items()]


def network(node):
    if WINDOWS:
        command = ['powershell.exe','-NoProfile','-NonInteractive','-Command',
                   '[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); '
                   'Get-NetIPAddress | Select-Object InterfaceAlias,IPAddress,PrefixLength | Format-Table -AutoSize | Out-String -Width 200']
    elif platform.system() == 'Linux' and shutil.which('ip'):
        command = ['ip', '-brief', 'address']
    else:
        command = ['ifconfig']
    active = node.storage.status().get('jobs', [])
    return {'hostname': socket.gethostname(), 'interfaces': output(command)[:16000],
            'peers': peer_rows(node),
            'transfers': [{k: j.get(k) for k in ('id','name','bytes','total','speed','stage')}
                          for j in active if j.get('phase') == 'running']}


def wake(mac, broadcast):
    if not isinstance(mac, str) or not re.fullmatch(r'(?:[0-9a-fA-F]{2}[:-]){5}[0-9a-fA-F]{2}|[0-9a-fA-F]{12}', mac):
        raise ValueError('MAC 地址无效。')
    if not isinstance(broadcast, str):
        raise ValueError('广播地址无效。')
    address = str(ipaddress.IPv4Address(broadcast))
    if address == '0.0.0.0' or ipaddress.IPv4Address(address).is_multicast:
        raise ValueError('请选择有效 IPv4 广播地址。')
    packet = b'\xff'*6 + bytes.fromhex(mac.replace(':','').replace('-',''))*16
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
        sock.sendto(packet, (address, 9))
    return {'accepted': True, 'message': '唤醒包已发送；是否唤醒取决于目标设备及网络配置。'}


def ssh_host_keys(port):
    lines = output([ssh_program('ssh-keyscan'), '-T', '3', '-p', str(port), '127.0.0.1'], timeout=6)
    keys = set()
    for line in lines.splitlines():
        parts = line.split()
        if len(parts) == 3 and not line.startswith('#'):
            keys.add((parts[1], parts[2]))
    return keys


def switch_port(node, port):
    if type(port) is not int or not 1 <= port <= 65535:
        raise ValueError('SSH 端口无效。')
    def require_idle():
        if node.exit_requested or node.control is not None or node.update_in_progress() or node.storage.copying():
            raise ValueError('节点正在更新、复制或变更接入。')

    with node.lock:
        require_idle()
        previous, running = node.listen_port, node.receiver_status()[0]
        enabled, receiver = node.receiver_enabled, node.roost
        if not enabled and not running:
            wevia_update.write_json(node.receiver, {'enabled': False, 'port': port})
            node.listen_port = port
            return {'accepted': True, 'message': '已保存转发端口，接入仍然关闭。'}
        if port == previous and running:
            return {'accepted': True}
    # Clients pin the SSH host keys to the node ID, independently of its port.
    # Scan without holding the node lock or interrupting the existing receiver.
    keys = ssh_host_keys(port)
    if not keys:
        raise ValueError(f'未能从 127.0.0.1:{port} 读取 SSH 主机密钥，请检查 SSH 服务及 ssh-keyscan。')
    if running and previous != port:
        previous_keys = ssh_host_keys(previous)
        if not previous_keys or not previous_keys.issubset(keys):
            raise ValueError('无法确认新旧端口提供相同的 SSH 主机密钥，已保留原接入。')
    with node.lock:
        require_idle()
        if node.listen_port != previous or node.receiver_enabled != enabled or node.roost is not receiver:
            raise ValueError('接入状态已变化，请刷新后重试。')
        def change():
            time.sleep(2)
            node.close_receiver()
            try:
                node.start_receiver(port)
            except Exception as error:
                node.close_receiver()
                node.listen_port = previous
                node.receiver_enabled = enabled
                if enabled:
                    try:
                        node.start_receiver(previous)
                    except Exception as restore:
                        raise RuntimeError(f'接入切换失败：{error}；原端口恢复失败：{restore}') from restore
                raise RuntimeError(f'接入切换失败，已尝试恢复原端口：{error}') from error
        node.message = ''
        node.management_port = node.control = node.executor.submit(change)
    return {'accepted': True}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('state', type=Path)
    parser.add_argument('kind', choices=sorted(JOB_KINDS))
    parser.add_argument('identifier')
    parser.add_argument('action')
    args = parser.parse_args()
    run_job(args.state, args.kind, args.identifier, args.action)
