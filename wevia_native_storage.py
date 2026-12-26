"""In-process adapters to the packaged Rust storage runtime."""
import ctypes
import json
import weakref

import wevia_native_system as native

Reserve = ctypes.CFUNCTYPE(ctypes.c_bool, ctypes.c_size_t)
Count = ctypes.POINTER(ctypes.c_size_t)
file_handle = native.file_handle


@native.bind_once
def bind(lib):
    ptr = ctypes.c_void_p
    text = ctypes.c_char_p
    size = ctypes.c_size_t
    native.declare(lib.wevia_storage_scan_traffic, ctypes.c_ssize_t, ctypes.c_uint64, ctypes.c_int64,
                   ctypes.c_double, ctypes.c_double, ctypes.c_bool, restype=ptr)
    native.declare(lib.wevia_storage_index_open, ctypes.c_ssize_t, size, Reserve, Count, restype=ptr)
    if hasattr(lib, 'wevia_storage_disk_open'):
        native.declare(lib.wevia_storage_disk_open, ctypes.c_ssize_t, Count, restype=ptr)
    native.declare(lib.wevia_storage_index_drop, ptr, restype=None)
    native.declare(lib.wevia_storage_view_new, ptr, text, Count, restype=ptr)
    native.declare(lib.wevia_storage_view_drop, ptr, restype=None)
    native.declare(lib.wevia_storage_view_page, ptr, ptr, text, size, size, restype=ptr)
    native.declare(lib.wevia_storage_stream_page, ctypes.c_ssize_t, text, text, size, size, restype=ptr)


def scan_traffic(stream, offset, count, created, now, finished=False):
    lib = native.library()
    if lib is None:
        return None
    ptr = bind(lib).wevia_storage_scan_traffic(file_handle(stream), offset, count if count is not None else -1,
                                              created, now, finished)
    return json.loads(native.take_bytes(lib, ptr, OSError, '无法读取存储传输日志。'))


class DirectoryIndex:
    def __init__(self, lib, handle, count, disk_backend=False):
        self.lib, self.handle, self.count = lib, handle, count
        self.disk_backend = disk_backend
        weakref.finalize(self, lib.wevia_storage_index_drop, handle)

    @classmethod
    def read(cls, lib, stream, budget, reserve):
        count = ctypes.c_size_t()
        lib = bind(lib)
        cb, errors = native.callback(Reserve, lambda size: bool(reserve(size)), failure=False)
        handle = lib.wevia_storage_index_open(file_handle(stream), budget, cb, ctypes.byref(count))
        if errors:
            if handle:
                lib.wevia_storage_index_drop(handle)
            raise errors[0]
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
