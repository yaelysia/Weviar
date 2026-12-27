"""In-process Rust system telemetry; the packaged library is versioned with the node."""
import ctypes
from functools import lru_cache, wraps
import json
import os
from pathlib import Path
import socket
import sys

from wevia_platform import ARCH, WINDOWS

ABI = 3
LIBRARY_NAME = ('workbench_terminal_prototype.dll' if WINDOWS else
                'libworkbench_terminal_prototype.dylib' if sys.platform == 'darwin' else
                'libworkbench_terminal_prototype.so')


def declare(function, *argtypes, restype):
    function.argtypes = argtypes
    function.restype = restype


def bind_once(configure):
    """Return the library after lazy setup, with a separate cache for each feature."""
    @lru_cache(maxsize=1)
    @wraps(configure)
    def bind(lib):
        configure(lib)
        return lib
    return bind


def callback(kind, operation, *, failure=None, json_result=False):
    """Return a synchronous C callback and its error slot. Keep JSON alive until the next call."""
    buffer, errors = None, []

    @kind
    def invoke(*args):
        nonlocal buffer
        if errors:
            return failure
        try:
            value = operation(*args)
            if not json_result:
                return value
            buffer = ctypes.create_string_buffer(json.dumps(value).encode())
            return ctypes.addressof(buffer)
        except BaseException as exc:
            errors.append(exc)
            return failure

    return invoke, errors


def bind(path):
    lib = ctypes.CDLL(str(Path(path).resolve()))
    declare(lib.wevia_system_abi, restype=ctypes.c_uint32)
    if lib.wevia_system_abi() != ABI:
        raise RuntimeError('不兼容的织域原生系统接口。')
    declare(lib.wevia_system_snapshot, restype=ctypes.c_void_p)
    declare(lib.wevia_system_processes, ctypes.c_uint32, restype=ctypes.c_void_p)
    declare(lib.wevia_system_terminate, ctypes.c_uint32, ctypes.c_uint64, restype=ctypes.c_int)
    declare(lib.wevia_system_owner, ctypes.c_uint32, ctypes.c_uint16, ctypes.c_uint32, ctypes.c_uint16,
            restype=ctypes.c_int)
    declare(lib.wevia_system_free, ctypes.c_void_p, restype=None)
    return lib


@lru_cache(maxsize=1)
def library():
    # Source checkouts and old development packages can still use the existing
    # Python implementation. A present but invalid bundled library is an error.
    path = Path(__file__).resolve().parent / 'terminal-bin' / ARCH / LIBRARY_NAME
    return bind(path) if path.is_file() else None


def file_handle(stream):
    handle = stream.fileno()
    if os.name == 'nt':
        import msvcrt
        return msvcrt.get_osfhandle(handle)
    return handle


def take_bytes(lib, ptr, error_type, message):
    """Copy and release an owned Rust CString, never a handle or a borrowed callback buffer."""
    if not ptr:
        raise error_type(message)
    try:
        # c_void_p results are addresses. Preserve string_at's pre-read audit
        # hook even when copying directly through a NUL-terminated char* view.
        if isinstance(ptr, int):
            sys.audit('ctypes.string_at', ptr, -1)
            return ctypes.c_char_p(ptr).value
        return ctypes.string_at(ptr)
    finally:
        lib.wevia_system_free(ptr)


def read_json(lib, name, *args, errors=()):
    ptr = getattr(lib, name)(*args)
    if errors:
        if ptr:
            lib.wevia_system_free(ptr)
        raise errors[0]
    # The ABI always returns a UTF-8 CString.
    return json.loads(take_bytes(lib, ptr, RuntimeError, '原生系统采样失败。').decode())


def snapshot():
    lib = library()
    return read_json(lib, 'wevia_system_snapshot') if lib is not None else None


def process_rows():
    lib = library()
    return read_json(lib, 'wevia_system_processes', os.cpu_count() or 1) if lib is not None else None


def terminate(pid, stamp):
    lib = library()
    if lib is None or not 1 < pid <= 0x7fffffff or not 0 <= stamp <= 0xffffffffffffffff:
        raise ValueError('原生进程身份无效，请刷新列表。')
    code = lib.wevia_system_terminate(pid, stamp)
    if code == 0:
        return {'accepted': True}
    if code == 1:
        raise ValueError('进程已退出或 PID 已复用，请刷新列表。')
    if code == 3:
        raise ValueError('当前系统无法按启动身份结束进程。')
    raise PermissionError('目标账户无权结束该进程，或进程已退出。')


def socket_owner(client, server):
    lib = library()
    if lib is None:
        return None
    def addr(value):
        return int.from_bytes(socket.inet_aton(value), sys.byteorder)
    return lib.wevia_system_owner(addr(client[0]), client[1], addr(server[0]), server[1]) == 1
