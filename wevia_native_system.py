"""In-process Rust system telemetry; the packaged library is versioned with the node."""
import ctypes
from functools import lru_cache
import json
import os
from pathlib import Path
import socket
import sys

from wevia_platform import ARCH, WINDOWS

ABI = 1
LIBRARY_NAME = ('workbench_terminal_prototype.dll' if WINDOWS else
                'libworkbench_terminal_prototype.dylib' if sys.platform == 'darwin' else
                'libworkbench_terminal_prototype.so')


def bind(path):
    lib = ctypes.CDLL(str(Path(path).resolve()))
    lib.wevia_system_abi.argtypes = ()
    lib.wevia_system_abi.restype = ctypes.c_uint32
    if lib.wevia_system_abi() != ABI:
        raise RuntimeError('不兼容的织域原生系统接口。')
    lib.wevia_system_snapshot.argtypes = ()
    lib.wevia_system_snapshot.restype = ctypes.c_void_p
    lib.wevia_system_processes.argtypes = (ctypes.c_uint32,)
    lib.wevia_system_processes.restype = ctypes.c_void_p
    lib.wevia_system_terminate.argtypes = (ctypes.c_uint32, ctypes.c_uint64)
    lib.wevia_system_terminate.restype = ctypes.c_int
    lib.wevia_system_linux_owner.argtypes = (ctypes.c_uint32, ctypes.c_uint16, ctypes.c_uint32, ctypes.c_uint16)
    lib.wevia_system_linux_owner.restype = ctypes.c_int
    lib.wevia_system_free.argtypes = (ctypes.c_void_p,)
    lib.wevia_system_free.restype = None
    return lib


@lru_cache(maxsize=1)
def library():
    # Source checkouts and old development packages can still use the existing
    # Python implementation. A present but invalid bundled library is an error.
    path = Path(__file__).resolve().parent / 'terminal-bin' / ARCH / LIBRARY_NAME
    return bind(path) if path.is_file() else None


def read_json(lib, name, *args):
    ptr = getattr(lib, name)(*args)
    if not ptr:
        raise RuntimeError('原生系统采样失败。')
    try:
        return json.loads(ctypes.string_at(ptr))
    finally:
        lib.wevia_system_free(ptr)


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


def linux_owner(client, server):
    lib = library()
    if lib is None or sys.platform != 'linux':
        return None
    def addr(value):
        return int.from_bytes(socket.inet_aton(value), sys.byteorder)
    return lib.wevia_system_linux_owner(addr(client[0]), client[1], addr(server[0]), server[1]) == 1
