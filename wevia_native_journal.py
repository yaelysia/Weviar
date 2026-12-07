"""Read complete activity records from the actual open task journal."""
import ctypes
from functools import lru_cache
import json
import os

import wevia_native_system


@lru_cache(maxsize=1)
def bind(lib):
    ptr = ctypes.c_void_p
    lib.wevia_journal_open.argtypes = (ctypes.c_size_t, ctypes.c_uint64, ctypes.c_uint64)
    lib.wevia_journal_open.restype = ptr
    lib.wevia_journal_activity.argtypes = (ptr,)
    lib.wevia_journal_activity.restype = ptr
    lib.wevia_journal_drop.argtypes = (ptr,)
    lib.wevia_journal_drop.restype = None
    return lib


def activity_events(stream, offset, end):
    lib = wevia_native_system.library()
    if lib is None:
        return None
    return _events(bind(lib), stream, offset, end)


def _events(lib, stream, offset, end):
    handle = stream.fileno()
    if os.name == 'nt':
        import msvcrt
        handle = msvcrt.get_osfhandle(handle)
    cursor = lib.wevia_journal_open(handle, offset, end)
    if not cursor:
        raise OSError('无法打开会话事件流')
    try:
        while True:
            ptr = lib.wevia_journal_activity(cursor)
            if not ptr:
                raise OSError('读取会话事件流失败')
            try:
                page = json.loads(ctypes.string_at(ptr))
            finally:
                lib.wevia_system_free(ptr)
            yield page['events'], page['offset']
            if page['done']:
                break
    finally:
        lib.wevia_journal_drop(cursor)
