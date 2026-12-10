"""In-process adapters to the packaged Rust storage runtime."""
import ctypes
from functools import lru_cache
import json
import os
import weakref

import wevia_native_system as native

Reserve = ctypes.CFUNCTYPE(ctypes.c_bool, ctypes.c_size_t)
Count = ctypes.POINTER(ctypes.c_size_t)


@lru_cache(maxsize=1)
def bind(lib):
    lib.wevia_storage_scan_traffic.argtypes = (
        ctypes.c_ssize_t, ctypes.c_uint64, ctypes.c_int64, ctypes.c_double, ctypes.c_double, ctypes.c_bool)
    lib.wevia_storage_scan_traffic.restype = ctypes.c_void_p
    lib.wevia_storage_index_open.argtypes = (ctypes.c_ssize_t, ctypes.c_size_t, Reserve, Count)
    lib.wevia_storage_index_open.restype = ctypes.c_void_p
    if hasattr(lib, 'wevia_storage_disk_open'):
        lib.wevia_storage_disk_open.argtypes = (ctypes.c_ssize_t, Count)
        lib.wevia_storage_disk_open.restype = ctypes.c_void_p
    lib.wevia_storage_index_drop.argtypes = (ctypes.c_void_p,)
    lib.wevia_storage_index_drop.restype = None
    lib.wevia_storage_view_new.argtypes = (ctypes.c_void_p, ctypes.c_char_p, Count)
    lib.wevia_storage_view_new.restype = ctypes.c_void_p
    lib.wevia_storage_view_drop.argtypes = (ctypes.c_void_p,)
    lib.wevia_storage_view_drop.restype = None
    lib.wevia_storage_view_page.argtypes = (
        ctypes.c_void_p, ctypes.c_void_p, ctypes.c_char_p, ctypes.c_size_t, ctypes.c_size_t)
    lib.wevia_storage_view_page.restype = ctypes.c_void_p
    lib.wevia_storage_stream_page.argtypes = (
        ctypes.c_ssize_t, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_size_t, ctypes.c_size_t)
    lib.wevia_storage_stream_page.restype = ctypes.c_void_p
    return lib


def file_handle(stream):
    if os.name == 'nt':
        import msvcrt
        return msvcrt.get_osfhandle(stream.fileno())
    return stream.fileno()


def scan_traffic(stream, offset, count, created, now, finished=False):
    lib = native.library()
    if lib is None:
        return None
    ptr = bind(lib).wevia_storage_scan_traffic(file_handle(stream), offset, count if count is not None else -1,
                                              created, now, finished)
    if not ptr:
        raise OSError('无法读取存储传输日志。')
    try:
        return json.loads(ctypes.string_at(ptr))
    finally:
        lib.wevia_system_free(ptr)


class DirectoryIndex:
    def __init__(self, lib, handle, count, disk_backend=False):
        self.lib, self.handle, self.count = lib, handle, count
        self.disk_backend = disk_backend
        weakref.finalize(self, lib.wevia_storage_index_drop, handle)

    @classmethod
    def read(cls, lib, stream, budget, reserve):
        count = ctypes.c_size_t()
        lib = bind(lib)
        handle = lib.wevia_storage_index_open(file_handle(stream), budget, Reserve(reserve), ctypes.byref(count))
        if handle:
            return cls(lib, handle, count.value)
        if count.value:
            raise ValueError('Rclone 返回了无效的目录清单。')
        return None

    @classmethod
    def read_disk(cls, lib, stream):
        lib = bind(lib)
        if not hasattr(lib, 'wevia_storage_disk_open'):
            return None
        count = ctypes.c_size_t()
        handle = lib.wevia_storage_disk_open(file_handle(stream), ctypes.byref(count))
        return cls(lib, handle, count.value, disk_backend=True) if handle else None

    def __len__(self):
        return self.count

    def view(self, query, sort, descending):
        request = json.dumps(dict(query=query, sort=sort, descending=descending)).encode()
        count = ctypes.c_size_t()
        handle = self.lib.wevia_storage_view_new(self.handle, request, ctypes.byref(count))
        if not handle:
            raise ValueError('Rclone 返回了无效的目录排序字段。')
        return DirectoryView(self, handle, count.value)


class DirectoryView:
    def __init__(self, index, handle, count):
        self.index, self.handle, self.count = index, handle, count
        weakref.finalize(self, index.lib.wevia_storage_view_drop, handle)

    def __len__(self):
        return self.count

    def page(self, boundary, consumed, limit):
        return native.read_json(self.index.lib, 'wevia_storage_view_page', self.index.handle, self.handle,
                                json.dumps(boundary).encode(), min(consumed, self.count), limit)


class DirectoryStream:
    def __init__(self, lib, stream, view):
        query, sort, order = view
        self.lib, self.stream = bind(lib), stream
        self.request = json.dumps(dict(query=query, sort=sort, descending=order == 'desc')).encode()

    def page(self, boundary, consumed, limit):
        return native.read_json(self.lib, 'wevia_storage_stream_page', file_handle(self.stream),
                                self.request, json.dumps(boundary).encode(), min(consumed, (1 << 63)-1), limit)
