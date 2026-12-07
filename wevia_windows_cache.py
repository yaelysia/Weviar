"""Remove a selected Windows cache while holding each traversed directory in place."""
import ctypes
from ctypes import wintypes
import os
import stat


_kernel = ctypes.WinDLL('kernel32', use_last_error=True)
_open = _kernel.CreateFileW
_open.argtypes = (wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
                  wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE)
_open.restype = wintypes.HANDLE
_kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
_INVALID = wintypes.HANDLE(-1).value


def remove_tree(path, *, root=True):
    # Sharing reads only prevents another writer from turning this directory into
    # a junction or exchanging it between lstat and traversal.
    handle = _open(str(path), 0x80, 1, None, 3, 0x02200000, None)
    if handle == _INVALID:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        attributes = path.lstat().st_file_attributes
        if attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT:
            if root:
                raise ValueError('缓存根目录是重解析点')
        else:
            for entry in path.iterdir():
                if entry.lstat().st_file_attributes & stat.FILE_ATTRIBUTE_DIRECTORY:
                    remove_tree(entry, root=False)
                else:
                    entry.unlink()
    finally:
        _kernel.CloseHandle(handle)
    os.rmdir(path)
