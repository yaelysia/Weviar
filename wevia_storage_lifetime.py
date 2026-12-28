"""Storage start gate and inherited writer leases (also readable by Rust)."""
from contextlib import suppress
import ctypes
import errno
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
import uuid

from wevia_platform import WINDOWS, BACKGROUND, fcntl, read_json, write_json as _write_json
from wevia_process import wait_unreaped, close_process_group


def write_json(path, value):
    _write_json(path, value)
    with path.open('r+b') as file:
        os.fsync(file.fileno())
    if not WINDOWS:
        descriptor = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(descriptor)
        finally:
            os.close(descriptor)


def identity(pid):
    if sys.platform.startswith('linux'):
        try:
            fields = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()
        except FileNotFoundError:
            return None
        if fields[0] in ('Z', 'X'):
            return None
        return {'pid': pid, 'birth': fields[19], 'boot': Path('/proc/sys/kernel/random/boot_id').read_text().strip()}
    if sys.platform == 'darwin':
        class BSD(ctypes.Structure):
            _fields_ = [('fields', ctypes.c_uint32 * 12), ('comm', ctypes.c_char * 16),
                        ('name', ctypes.c_char * 32), ('rest', ctypes.c_uint32 * 6),
                        ('seconds', ctypes.c_uint64), ('microseconds', ctypes.c_uint64)]
        info = BSD()
        library = ctypes.CDLL('/usr/lib/libproc.dylib', use_errno=True)
        library.proc_pidinfo.argtypes = (ctypes.c_int, ctypes.c_int, ctypes.c_uint64, ctypes.c_void_p, ctypes.c_int)
        if library.proc_pidinfo(pid, 3, 0, ctypes.byref(info), ctypes.sizeof(info)) != ctypes.sizeof(info):
            error = ctypes.get_errno()
            if error == errno.ESRCH:
                return None
            raise OSError(error, '无法查询进程出生身份')
        if info.fields[1] == 5:  # SZOMB
            return None
        return {'pid': pid, 'birth': f'{info.seconds}:{info.microseconds}', 'boot': 'darwin'}
    if WINDOWS:
        from wevia_windows_process import kernel
        from ctypes import wintypes
        handle = kernel.OpenProcess(0x101000, False, pid)
        if not handle:
            if ctypes.get_last_error() == 87:
                return None
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            start, end, system, user = (wintypes.FILETIME() for _ in range(4))
            if kernel.WaitForSingleObject(handle, 0) != 258:
                return None
            if not kernel.GetProcessTimes(handle, *(ctypes.byref(v) for v in (start, end, system, user))):
                raise ctypes.WinError(ctypes.get_last_error())
            return {'pid': pid, 'birth': str((start.dwHighDateTime << 32) | start.dwLowDateTime), 'boot': 'windows'}
        finally:
            kernel.CloseHandle(handle)
    raise OSError('此系统不支持复制进程身份恢复')


def same(expected, actual):
    return actual is not None and all(expected.get(k) is not None and expected.get(k) == actual.get(k)
                                      for k in ('pid', 'birth', 'boot'))


def signal_identity(expected, force=False):
    pid = expected['pid']
    if not isinstance(pid, int) or pid <= 1:
        raise ValueError('无效的复制进程编号')
    if sys.platform.startswith('linux'):
        try:
            descriptor = os.pidfd_open(pid)
        except ProcessLookupError:
            return
        try:
            if same(expected, identity(pid)):
                signal.pidfd_send_signal(descriptor, signal.SIGKILL if force else signal.SIGTERM)
        finally:
            os.close(descriptor)
    elif sys.platform == 'darwin':
        from wevia_manage_system import darwin_libproc, darwin_pidversion
        version = darwin_pidversion(pid)
        if version is None or not same(expected, identity(pid)):
            return
        audit = (ctypes.c_uint32 * 8)()
        audit[5], audit[7] = pid, version
        error = darwin_libproc().proc_signal_with_audittoken(audit, signal.SIGKILL if force else signal.SIGTERM)
        if error and error != errno.ESRCH:
            raise OSError(error, os.strerror(error))
    elif WINDOWS:
        from wevia_windows_process import kernel
        from ctypes import wintypes
        handle = kernel.OpenProcess(0x1001, False, pid)
        if not handle:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            values = [wintypes.FILETIME() for _ in range(4)]
            if not kernel.GetProcessTimes(handle, *(ctypes.byref(v) for v in values)):
                raise ctypes.WinError(ctypes.get_last_error())
            created = str((values[0].dwHighDateTime << 32) | values[0].dwLowDateTime)
            if expected.get('birth') == created and not kernel.TerminateProcess(handle, 1):
                raise ctypes.WinError(ctypes.get_last_error())
        finally:
            kernel.CloseHandle(handle)
    else:
        raise OSError('无法按出生身份取消复制进程')


def open_lease(path):
    if not WINDOWS:
        file = path.open('a+b', buffering=0)
        fcntl.flock(file, fcntl.LOCK_EX)
        return file
    import msvcrt
    from ctypes import wintypes
    kernel = ctypes.WinDLL('kernel32', use_last_error=True)
    kernel.CreateFileW.argtypes = (wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
                                  wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE)
    kernel.CreateFileW.restype = wintypes.HANDLE
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    handle = kernel.CreateFileW(str(path), 0xC0000000, 1 | 4, None, 4, 0x80, None)
    if handle == wintypes.HANDLE(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        fd = msvcrt.open_osfhandle(handle, os.O_RDWR | os.O_BINARY)
    except BaseException:
        kernel.CloseHandle(handle)
        raise
    return os.fdopen(fd, 'r+b', buffering=0)


def lease_busy(path):
    try:
        with path.open('r+b', buffering=0) as lease:
            if not WINDOWS:
                try:
                    fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    return True
        return False
    except FileNotFoundError:
        return False
    except OSError as error:
        if WINDOWS and error.winerror == 32:
            return True
        raise


class Writer:
    def __init__(self, command, folder, log):
        self.folder, self.process, self.closed = folder, None, False
        self.nonce = uuid.uuid4().hex
        self.path = folder / f'writer-{self.nonce}.json'
        self.record = {'version': 1, 'nonce': self.nonce, 'stage': 'prepared',
                       'lease': f'writer-{self.nonce}.lease', 'kind': 'copy'}
        if (folder / 'cancel').exists():
            raise InterruptedError('复制已取消')
        write_json(self.path, self.record)
        with open_lease(folder / self.record['lease']) as lease:
            launcher = [sys.executable, '-B', str(Path(__file__).resolve()), str(folder), self.nonce, *command]
            options = dict(stdin=subprocess.PIPE, stdout=lease, stderr=log, **BACKGROUND)
            if WINDOWS:
                from wevia_windows_job import JobProcess
                self.process = JobProcess(launcher, gated=True, **options)
            else:
                self.process = subprocess.Popen(launcher, start_new_session=True, **options)
        try:
            deadline = time.monotonic() + 5
            while not (folder / f'writer-{self.nonce}.ready').exists():
                if self.poll() is not None or time.monotonic() >= deadline or (folder / 'cancel').exists():
                    raise OSError('复制启动进程未就绪')
                time.sleep(.02)
            ready = read_json(folder / f'writer-{self.nonce}.ready')
            if ready.get('nonce') != self.nonce or ready.get('pid') != self.process.pid:
                raise ValueError('复制启动身份不匹配')
            self.record.update(stage='armed', identity=ready)
            write_json(self.path, self.record)
            if (folder / 'cancel').exists():
                raise InterruptedError('复制已取消')
            self.process.stdin.write(self.nonce.encode('ascii'))
            self.process.stdin.close()
        except BaseException:
            self.close()
            raise

    def poll(self):
        if WINDOWS:
            return self.process.poll()
        if self.closed:
            return self.process.returncode
        if wait_unreaped(self.process, 0):
            # Stop descendants before the sole wait releases the leader PID.
            # macOS kqueue reports exit, while wait() supplies its actual code.
            self.close()
            return self.process.returncode
        return None

    def cancel(self):
        if not self.closed:
            if WINDOWS:
                self.process.close_job()
            else:
                with suppress(ProcessLookupError):
                    os.kill(self.process.pid, signal.SIGTERM)
                deadline = time.monotonic() + 4
                while self.poll() is None and time.monotonic() < deadline:
                    time.sleep(.04)
            self.close()

    def close(self):
        if self.closed or self.process is None:
            return
        self.closed = True
        if self.process.stdin and not self.process.stdin.closed:
            self.process.stdin.close()
        if WINDOWS:
            self.process.close_job()
        else:
            with suppress(ChildProcessError):
                close_process_group(self.process, timeout=0)
        self.process.wait()
        self.record['stage'] = 'finished'
        write_json(self.path, self.record)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


def launch(folder, nonce, command):
    if len(nonce) != 32 or any(c not in '0123456789abcdef' for c in nonce):
        raise ValueError('复制启动标识无效')
    path = folder / f'writer-{nonce}.json'
    record = read_json(path)
    if record.get('nonce') != nonce or record.get('stage') != 'prepared':
        raise ValueError('复制启动记录无效')
    ready = dict(identity(os.getpid()), nonce=nonce)
    write_json(folder / f'writer-{nonce}.ready', ready)
    frame = bytearray()
    while len(frame) < 32:
        data = os.read(0, 32 - len(frame))
        if not data:
            return 1
        frame.extend(data)
    record = read_json(path)
    if frame != nonce.encode('ascii') or record.get('identity') != ready or record.get('stage') != 'armed' or (folder / 'cancel').exists():
        return 1
    if WINDOWS:
        return subprocess.call(command, stdin=subprocess.DEVNULL, **BACKGROUND)
    with open(os.devnull, 'rb') as stream:
        os.dup2(stream.fileno(), 0)
    os.execvpe(command[0], command, os.environ)


def recover(folder, row):
    active, error = False, None
    cancel = (folder / 'cancel').exists()
    for path in folder.glob('writer-*.json'):
        try:
            record = read_json(path)
            lease = record['lease']
            if not isinstance(lease, str) or '/' in lease or '\\' in lease or lease == '..':
                raise ValueError('复制租约无效')
            busy = lease_busy(folder / lease)
            # close() already waited for this writer. Its old PID may have
            # been reused by a protected process, but the lease still matters.
            if record.get('stage') == 'finished':
                active |= busy
                continue
            expected = record.get('identity') or {}
            live = same(expected, identity(expected['pid'])) if 'pid' in expected else False
            active |= busy or live
            if cancel and live:
                sent = record.get('cancel_sent')
                signal_identity(expected, force=sent is not None and time.time() - sent >= 4)
                if sent is None:
                    record['cancel_sent'] = time.time()
                    write_json(path, record)
        except (OSError, ValueError, KeyError, TypeError, AttributeError) as failure:
            active, error = True, str(failure)
    helper = folder / 'helper.json'
    if helper.exists():
        try:
            receipt = read_json(helper)
            if receipt.get('started') and not receipt.get('terminal'):
                active, error = True, '等待接收设备确认复制已停止。'
        except (OSError, ValueError, TypeError, AttributeError) as failure:
            active, error = True, str(failure)
    if active:
        row.update(phase='running', lifecycle='unknown' if error else 'recovering', cancel_requested=cancel)
        if error:
            row['lifecycle_error'] = error
    else:
        row['lifecycle'] = 'finished'
        row.pop('lifecycle_error', None)
    return active


def legacy(folder, row):
    interrupted = (row.get('failure') or {}).get('code') == 'interrupted' or row.get('error') == '复制进程已中断。已写入的文件保留，可查看文件明细。'
    if row.get('phase') != 'running' and not interrupted:
        return False
    if sys.platform.startswith('linux'):
        try:
            metadata = (folder / 'transfer.log').stat()
        except FileNotFoundError:
            metadata = None
        if metadata:
            for process in Path('/proc').iterdir():
                if not process.name.isdecimal():
                    continue
                try:
                    if process.stat().st_uid != os.geteuid():
                        continue
                    writable = False
                    for descriptor in (process / 'fd').iterdir():
                        other = descriptor.stat()
                        if (other.st_ino, other.st_dev) != (metadata.st_ino, metadata.st_dev):
                            continue
                        flags = (process / 'fdinfo' / descriptor.name).read_text()
                        if any(line.startswith('flags:') and int(line.split()[1], 8) & 3 for line in flags.splitlines()):
                            writable = True
                            break
                    if writable:
                        current = identity(int(process.name))
                        if current:
                            nonce = uuid.uuid4().hex
                            write_json(folder / f'writer-{nonce}.json', dict(version=1, nonce=nonce, stage='armed',
                                kind='legacy', lease='transfer.log', identity=current))
                            row['lifetime_version'] = 1
                            return recover(folder, row)
                except (FileNotFoundError, PermissionError, ProcessLookupError):
                    continue
        uptime = float(Path('/proc/uptime').read_text().split()[0])
        if row.get('created', time.time()) < time.time() - uptime - 1:
            return False
    if row.get('phase') == 'running' and row.get('started'):
        row.update(lifecycle='unknown', lifecycle_error='旧复制任务没有写者身份记录，暂时无法确认已停止。',
                   cancel_requested=(folder / 'cancel').exists())
        return True
    return False


def receipt(folder):
    journal = folder / 'job.json'
    row = read_json(journal, {})
    if row.get('phase') not in ('running', 'complete', 'cancelled', 'error'):
        row = None
    interrupted = row and ((row.get('failure') or {}).get('code') == 'interrupted' or
                          row.get('error') == '复制进程已中断。已写入的文件保留，可查看文件明细。')
    if row and row.get('lifetime_version') != 1 and row['phase'] != 'running' and not interrupted:
        return row
    lock_path = folder / 'worker.lock'
    if row is None and not lock_path.exists():
        return None
    with lock_path.open('a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return row or dict(phase='running', name='复制任务（状态暂不可读）', lifecycle='unknown', created=0)
        row = read_json(journal, {})
        if row.get('phase') not in ('running', 'complete', 'cancelled', 'error'):
            unknown = dict(phase='running', name='复制任务（状态暂不可读）', lifecycle='unknown', created=0)
            return unknown if recover(folder, unknown) else None
        original = dict(row)
        active = recover(folder,row) if row.get('lifetime_version') == 1 else legacy(folder,row)
        if not active and row['phase'] == 'running' and (row.get('started') or time.time()-row.get('attempt_started',row.get('created',0))>15):
            message='复制进程已中断。已写入的文件保留，可查看文件明细。'
            row.update(phase='cancelled' if (folder/'cancel').exists() else 'error', error=message,
                       failure={'code':'interrupted','message':message})
            if row.get('cloud_month'):
                import wevia_cloud
                row['cloud_bytes']=wevia_cloud.measure_file(folder/'transfer.log')
        if row['phase'] == 'running' and row.get('lifecycle') == 'finished':
            row['lifecycle']='active'
        if original != row:
            write_json(journal,row)
        return row


if __name__ == '__main__':
    sys.exit(launch(Path(sys.argv[1]), sys.argv[2], sys.argv[3:]))
