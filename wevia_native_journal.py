"""Read complete activity records from the actual open task journal."""
import ctypes
import json

import wevia_native_system


@wevia_native_system.bind_once
def bind(lib):
    ptr = ctypes.c_void_p
    wevia_native_system.declare(lib.wevia_journal_open, ctypes.c_size_t, ctypes.c_uint64, ctypes.c_uint64,
                                restype=ptr)
    wevia_native_system.declare(lib.wevia_journal_activity, ptr, restype=ptr)
    wevia_native_system.declare(lib.wevia_journal_drop, ptr, restype=None)


def activity_events(stream, offset, end):
    lib = wevia_native_system.library()
    if lib is None:
        return None
    return _events(bind(lib), stream, offset, end)


def _events(lib, stream, offset, end):
    cursor = lib.wevia_journal_open(wevia_native_system.file_handle(stream), offset, end)
    if not cursor:
        raise OSError('无法打开会话事件流')
    try:
        while True:
            ptr = lib.wevia_journal_activity(cursor)
            page = json.loads(wevia_native_system.take_bytes(lib, ptr, OSError, '读取会话事件流失败'))
            yield page['events'], page['offset']
            if page['done']:
                break
    finally:
        lib.wevia_journal_drop(cursor)
