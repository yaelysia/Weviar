"""Small, cached host resource snapshots; never run probes in the HTTP handler."""
from contextlib import suppress
from functools import lru_cache
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
from subprocess import run as run_probe
import threading
import time

from wevia_platform import BACKGROUND
import wevia_native_system

INTERVAL = 15


def command(args, timeout=6):
    try:
        result = run_probe(args, stdin=subprocess.DEVNULL, capture_output=True,
                                encoding='utf-8', errors='replace', timeout=timeout, **BACKGROUND)
        return result.stdout if result.returncode == 0 else ''
    except (OSError, subprocess.SubprocessError):
        return ''


def integer(value):
    try:
        value = int(value)
        return value if value >= 0 else None
    except (ValueError, TypeError, OverflowError):
        return None


def memory(total, available):
    if total is None or available is None or total <= 0 or not 0 <= available <= total:
        return {}
    return {'total': total, 'available': available, 'used': total - available}


def volume(path, name=None):
    try:
        total, used, free = shutil.disk_usage(path)
        return {'path': str(path), 'name': name or str(path), 'total': total,
                'used': used, 'available': free}
    except OSError:
        return None


def cpu_ticks(line):
    fields = line.split()
    if not fields or fields[0] != 'cpu' or len(fields) < 5:
        raise ValueError('invalid CPU counters')
    ticks = [int(v) for v in fields[1:9]]
    return sum(ticks), sum(ticks[3:5])


def cpu_percent(first, second):
    elapsed, idle = second[0] - first[0], second[1] - first[1]
    if elapsed <= 0 or not 0 <= idle <= elapsed:
        return None
    return round(100 * (elapsed - idle) / elapsed, 1)


def linux_mounts(content):
    # Mounted local volumes, not every pseudo-filesystem or bind mount.
    result = {}
    for line in content.splitlines():
        left, sep, right = line.partition(' - ')
        fields, device = left.split(), right.split()
        if not sep or len(fields) < 6 or len(device) < 2:
            continue
        path = re.sub(r'\\([0-7]{3})', lambda m: chr(int(m[1], 8)), fields[4])
        if path != '/' and not (device[1].startswith('/dev/') or device[0] in ('zfs', 'bcachefs')):
            continue
        root = fields[3]
        key = device[1] if device[0] == 'zfs' else fields[2]
        # Prefer the volume root to a short bind alias of a nested directory.
        rank = (root.rstrip('/').count('/'), len(path), path)
        if key not in result or rank < result[key]:
            if root == '/' or os.path.isdir(path):
                result[key] = rank
    paths = {path for _, _, path in result.values()}
    return sorted(paths | {'/'}, key=lambda p: (p != '/', p))


def linux():
    result = {'cpu': {}, 'memory': {}, 'disks': []}
    with suppress(OSError, ValueError, IndexError):
        first = cpu_ticks(Path('/proc/stat').read_text().splitlines()[0])
        time.sleep(.25)
        second = cpu_ticks(Path('/proc/stat').read_text().splitlines()[0])
        result['cpu']['percent'] = cpu_percent(first, second)
    with suppress(OSError):
        info = Path('/proc/cpuinfo').read_text(errors='replace')
        match = re.search(r'^(?:model name|Hardware|Processor)\s*:\s*(.+)$', info, re.M)
        if match:
            result['cpu']['model'] = match[1].strip()
    with suppress(OSError, ValueError):
        info = {key: int(value) * 1024 for key, value in
                re.findall(r'^(\w+):\s+(\d+)\s+kB', Path('/proc/meminfo').read_text(), re.M)}
        result['memory'] = memory(info.get('MemTotal'), info.get('MemAvailable'))
    paths = ['/']
    with suppress(OSError):
        paths = linux_mounts(Path('/proc/self/mountinfo').read_text(errors='replace'))
    result['disks'] = [row for path in paths[:128] if (row := volume(path))]
    return result


WINDOWS_PROBE = """[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$ErrorActionPreference = 'Stop'
$r = @{}
try { $r.cpu = @(Get-CimInstance Win32_Processor | Select-Object Name,LoadPercentage,NumberOfLogicalProcessors) } catch {}
try { $r.os = Get-CimInstance Win32_OperatingSystem | Select-Object Caption,TotalVisibleMemorySize,FreePhysicalMemory } catch {}
try { $r.disks = @(Get-CimInstance Win32_LogicalDisk -Filter 'DriveType=3 OR DriveType=2' | Select-Object DeviceID,VolumeName,Size,FreeSpace) } catch {}
try { $r.gpu = @(Get-CimInstance Win32_VideoController | Select-Object Name) } catch {}
$r | ConvertTo-Json -Depth 4 -Compress
"""


def windows():
    try:
        data = json.loads(command(['powershell.exe', '-NoProfile', '-NonInteractive',
                                   '-Command', WINDOWS_PROBE], timeout=12).lstrip('\ufeff'))
    except ValueError:
        data = {}
    cpus = data.get('cpu') or []
    weights = [(integer(c.get('NumberOfLogicalProcessors')), integer(c.get('LoadPercentage'))) for c in cpus]
    valid = [(n, p) for n, p in weights if n and p is not None and p <= 100]
    cpu = {'model': ' / '.join(dict.fromkeys(c.get('Name') for c in cpus if c.get('Name')))}
    if valid and len(valid) == len(cpus):
        cpu['percent'] = round(sum(n * p for n, p in valid) / sum(n for n, _ in valid), 1)
    os_info = data.get('os') or {}
    total, free = integer(os_info.get('TotalVisibleMemorySize')), integer(os_info.get('FreePhysicalMemory'))
    disks = []
    for drive in data.get('disks') or []:
        total_bytes, available = integer(drive.get('Size')), integer(drive.get('FreeSpace'))
        path = drive.get('DeviceID')
        if path and total_bytes and available is not None and available <= total_bytes:
            disks.append({'path': path + '\\', 'name': drive.get('VolumeName') or path,
                          'total': total_bytes, 'available': available, 'used': total_bytes - available})
    return {'cpu': cpu, 'os': os_info.get('Caption'),
            'memory': memory(total * 1024 if total is not None else None, free * 1024 if free is not None else None),
            'disks': disks, 'gpus': [{'name': g['Name']} for g in data.get('gpu') or [] if g.get('Name')]}


def darwin():
    cpu = {'model': command(['sysctl', '-n', 'machdep.cpu.brand_string']).strip()
                    or command(['sysctl', '-n', 'hw.model']).strip()}
    top = command(['top', '-l', '2', '-s', '1', '-n', '0'], timeout=6)
    idle = re.findall(r'CPU usage:.*?([\d.]+)% idle', top)
    if len(idle) >= 2:
        cpu['percent'] = round(100 - float(idle[-1]), 1)
    total = integer(command(['sysctl', '-n', 'hw.memsize']).strip())
    vm = command(['vm_stat'])
    page = re.search(r'page size of (\d+) bytes', vm)
    pages = {k: int(v) for k, v in re.findall(r'^Pages ([^:]+):\s+(\d+)\.', vm, re.M)}
    available = (int(page[1]) * sum(pages.get(k, 0) for k in ('free', 'inactive', 'speculative'))
                 if page and 'free' in pages else None)
    disks = []
    for line in command(['df', '-klP']).splitlines()[1:]:
        fields = line.split(None, 5)
        if len(fields) == 6 and fields[0].startswith('/dev/'):
            row = volume(fields[5])
            if row:
                disks.append(row)
    if not disks:
        row = volume('/')
        if row:
            disks.append(row)
    return {'cpu': cpu, 'memory': memory(total, available), 'disks': disks}


def nvidia_gpus():
    binary = shutil.which('nvidia-smi')
    if not binary:
        return []
    output = command([binary, '--query-gpu=name,memory.total,memory.used,utilization.gpu',
                      '--format=csv,noheader,nounits'], timeout=4)
    result = []
    for line in output.splitlines():
        fields = [v.strip() for v in line.rsplit(',', 3)]
        if len(fields) != 4:
            continue
        name, total, used, load = fields
        total, used, load = integer(total), integer(used), integer(load)
        gpu = {'name': name, 'percent': load if load is not None and load <= 100 else None}
        if total and used is not None and used <= total:
            gpu['memory'] = memory(total * 1048576, (total - used) * 1048576)
        result.append(gpu)
    return result


@lru_cache(maxsize=2)
def other_gpu_names(system):
    names = []
    if system == 'Linux' and shutil.which('lspci'):
        for line in command(['lspci']).splitlines():
            match = re.match(r'^\S+\s+(?:VGA compatible controller|3D controller|Display controller):\s+(.+)', line)
            if match:
                names.append(match[1])
    elif system == 'Darwin':
        try:
            data = json.loads(command(['system_profiler', 'SPDisplaysDataType', '-json'], timeout=6))
            names = [row['sppci_model'] for row in data.get('SPDisplaysDataType', []) if row.get('sppci_model')]
        except (ValueError, AttributeError, TypeError):
            pass
    return list(dict.fromkeys(names))


def native_resources():
    value = wevia_native_system.snapshot()
    if value is None:
        return None
    return {'cpu': value['cpu'], 'memory': value['memory'], 'disks': value['volumes'],
            'gpus': value['gpus'], 'sampler': 'rust'}


def collect():
    system = platform.system()
    result = native_resources()
    if result is None:
        result = {'cpu': {}, 'memory': {}, 'disks': []}
        if system == 'Linux':
            result = linux()
        elif system == 'Windows':
            result = windows()
        elif system == 'Darwin':
            result = darwin()
    result['os'] = result.get('os') or f'{system} {platform.release()}'
    result['arch'] = platform.machine()
    result['cpu']['logical'] = os.cpu_count()
    result['cpu']['model'] = result['cpu'].get('model') or platform.processor() or None
    # Preserve native GPU names when no NVIDIA telemetry is available.
    gpus = nvidia_gpus()
    if system != 'Windows':
        result['gpus'] = [{'name': name} for name in other_gpu_names(system)]
    if gpus:
        other = [g for g in result.get('gpus', []) if 'nvidia' not in g['name'].lower()]
        result['gpus'] = gpus + other
    else:
        result.setdefault('gpus', [])
    result['sampled_at'] = time.time()
    return result


class Sampler:
    def __init__(self, probe=collect):
        self.probe = probe
        self.lock = threading.Lock()
        self.value = None
        self.next_sample = 0
        self.running = False

    def snapshot(self, force=False):
        with self.lock:
            if not self.running and (force or time.monotonic() >= self.next_sample):
                self.running = True
                threading.Thread(target=self.refresh, name='node-resources', daemon=True).start()
            return self.value

    def refresh(self):
        value = None
        try:
            value = valid_snapshot(self.probe())
        except Exception:
            # A platform probe failure must not take down the node or SSH.
            pass
        finally:
            with self.lock:
                if value is not None:
                    self.value = value
                self.next_sample = time.monotonic() + INTERVAL
                self.running = False


sampler = Sampler()


def valid_snapshot(value):
    """Bound remote data and keep it separate from advertised directory records."""
    if not isinstance(value, dict):
        return None
    stamp = value.get('sampled_at')
    if type(stamp) not in (float, int) or not 0 < stamp < 10 ** 11:
        return None

    def label(v, limit=256):
        return v[:limit] if isinstance(v, str) else None

    def amount(v, limit=2 ** 53 - 1):
        return v if type(v) is int and 0 <= v <= limit else None

    def usage(v):
        if not isinstance(v, dict):
            return {}
        return {key: amount(v.get(key)) for key in ('total', 'used', 'available')}

    def percent(v):
        return v if type(v) in (int, float) and 0 <= v <= 100 else None

    cpu = value.get('cpu')
    cpu = cpu if isinstance(cpu, dict) else {}
    result = {'sampled_at': stamp, 'os': label(value.get('os')), 'arch': label(value.get('arch')),
              'cpu': {'model': label(cpu.get('model')), 'logical': amount(cpu.get('logical'), 65536),
                      'percent': percent(cpu.get('percent'))},
              'memory': usage(value.get('memory')), 'gpus': [], 'disks': []}
    memory = value.get('memory')
    if isinstance(memory, dict):
        free, reclaimable = amount(memory.get('free')), amount(memory.get('reclaimable'))
        if free is not None and reclaimable is not None and free + reclaimable == result['memory'].get('available'):
            result['memory'].update(free=free, reclaimable=reclaimable)
    if value.get('gpu_classification') == 'discrete-v1':
        result['gpu_classification'] = 'discrete-v1'
        if value.get('gpu_status') in ('complete', 'partial', 'unavailable'):
            result['gpu_status'] = value['gpu_status']
        gpu_at = value.get('gpu_sampled_at')
        if type(gpu_at) in (float, int) and 0 < gpu_at < 1e11:
            result['gpu_sampled_at'] = gpu_at
    if value.get('sampler') == 'rust':
        result['sampler'] = 'rust'
    if isinstance(value.get('gpus'), list):
        for row in value['gpus'][:32]:
            if isinstance(row, dict) and label(row.get('name')):
                result['gpus'].append({'name': label(row['name']), 'percent': percent(row.get('percent')),
                                       'memory': usage(row.get('memory'))})
    if isinstance(value.get('disks'), list):
        for row in value['disks'][:128]:
            if isinstance(row, dict) and label(row.get('path'), 1024):
                result['disks'].append({'path': label(row['path'], 1024), 'name': label(row.get('name')),
                                        **usage(row)})
                if kind := label(row.get('filesystem'), 64):
                    result['disks'][-1]['filesystem'] = kind
    return result
