"""Build immutable Rust panel frames in the packaged node process."""
from copy import deepcopy
import ctypes
from functools import lru_cache
import json
import threading
import weakref

import wevia_native_system as native


_encode = json.JSONEncoder(ensure_ascii=False, sort_keys=True, separators=(',', ':')).encode


@lru_cache(maxsize=1)
def _bind(lib):
    ptr = ctypes.c_void_p
    lib.wevia_panel_apply.argtypes = (ptr, ctypes.c_char_p, ctypes.c_size_t)
    lib.wevia_panel_apply.restype = ptr
    lib.wevia_panel_event.argtypes = (ptr, ptr)
    lib.wevia_panel_event.restype = ptr
    lib.wevia_panel_drop.argtypes = (ptr,)
    lib.wevia_panel_drop.restype = None
    return lib


class NativeFrame:
    def __init__(self, lib, handle):
        self.lib = lib
        self.handle = handle
        self.lock = threading.Lock()
        self.snapshot = self.patch_from = self.patch = None

    def __del__(self):
        self.lib.wevia_panel_drop(self.handle)

    def event(self, previous):
        with self.lock:
            if previous is None and self.snapshot is not None:
                return self.snapshot
            if previous is not None and self.patch_from is not None and self.patch_from() is previous:
                return self.patch
            ptr = self.lib.wevia_panel_event(self.handle, previous.handle if previous is not None else None)
            if not ptr:
                raise RuntimeError('生成面板事件失败。')
            try:
                data = ctypes.string_at(ptr)
            finally:
                self.lib.wevia_system_free(ptr)
            if previous is None:
                self.snapshot = data
            else:
                # Never retain a chain of old frames on behalf of the sampler.
                self.patch_from, self.patch = weakref.ref(previous), data
            return data


class Publisher:
    def __init__(self, lib):
        self.lib = _bind(lib)
        self.baseline = {}

    def capture(self, value, previous):
        # Only the sampler owns the comparison baseline. Its inputs can contain
        # live dictionaries; freeze changed fields before encoding or retaining them.
        before = self.baseline if previous is not None else {}
        changed = {k: v for k, v in value.items() if k not in before or v != before[k]}
        removed = before.keys() - value.keys()
        if not changed and not removed and previous is not None:
            return previous
        changed = deepcopy(changed)
        parts = []
        for key, item in changed.items():
            parts.extend((_encode(key), _encode(item)))
        for key in removed:
            parts.extend((_encode(key), ''))
        edits = '\n'.join(parts).encode('utf-8', errors='backslashreplace')
        handle = self.lib.wevia_panel_apply(previous.handle if previous is not None else None, edits, len(edits))
        if not handle:
            raise RuntimeError('生成面板快照失败。')
        self.baseline = {**before, **changed}
        for key in removed:
            del self.baseline[key]
        return NativeFrame(self.lib, handle)


def capture_function():
    lib = native.library()
    return Publisher(lib).capture if lib is not None else None
