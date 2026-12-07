"""Rust directory state and canonical snapshot digest for the packaged node."""
import ctypes
from functools import lru_cache
import json

import wevia_native_system as native


@lru_cache(maxsize=1)
def _bind(lib):
    ptr = ctypes.c_void_p
    lib.wevia_directory_new.argtypes = (ctypes.c_char_p,)
    lib.wevia_directory_new.restype = ptr
    lib.wevia_directory_drop.argtypes = (ptr,)
    lib.wevia_directory_drop.restype = None
    lib.wevia_directory_apply.argtypes = (ptr, ctypes.c_char_p)
    lib.wevia_directory_apply.restype = ptr
    return lib


class Directory:
    def __init__(self, lib, rows):
        self.local = None
        self.lib = _bind(lib)
        self.handle = lib.wevia_directory_new(json.dumps(list(rows.values())).encode())
        if not self.handle:
            raise ValueError('初始化共享目录失败。')

    def __del__(self):
        self.lib.wevia_directory_drop(self.handle)

    def apply(self, local, owner, protected, incoming, direct):
        capabilities = local.get('capabilities')
        signature = (owner, local.get('name'), local.get('platform'),
                     tuple(capabilities) if isinstance(capabilities, list) else None)
        if incoming is None and direct is None and signature == self.local:
            return None
        public = {k: local.get(k) for k in ('name', 'platform', 'capabilities')}
        data = json.dumps({'local': public, 'owner': owner, 'protected': protected, 'incoming': incoming,
                           'direct': direct}, ensure_ascii=False).encode()
        snap = native.read_json(self.lib, 'wevia_directory_apply', self.handle, data)
        if snap is not None and 'error' in snap:
            raise ValueError(snap['error'])
        self.local = signature
        return snap


def open_directory(rows):
    lib = native.library()
    return Directory(lib, rows) if lib is not None else None
