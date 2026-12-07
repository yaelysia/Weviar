"""Native Windows file locks for the node-hosted Claude component."""
import ctypes
from ctypes import wintypes
import msvcrt
import os
import time


LOCK_SH = 1
LOCK_EX = 2
LOCK_NB = 4
LOCK_UN = 8


class Overlapped(ctypes.Structure):
    _fields_ = [('internal', ctypes.c_size_t), ('high', ctypes.c_size_t),
                ('offset', wintypes.DWORD), ('offset_high', wintypes.DWORD), ('event', wintypes.HANDLE)]


kernel = ctypes.WinDLL('kernel32', use_last_error=True)
lock_file = kernel.LockFileEx
lock_file.argtypes = (wintypes.HANDLE, wintypes.DWORD, wintypes.DWORD,
                      wintypes.DWORD, wintypes.DWORD, ctypes.POINTER(Overlapped))
lock_file.restype = wintypes.BOOL
unlock_file = kernel.UnlockFileEx
unlock_file.argtypes = (wintypes.HANDLE, wintypes.DWORD, wintypes.DWORD,
                        wintypes.DWORD, ctypes.POINTER(Overlapped))
unlock_file.restype = wintypes.BOOL


def flock(file, mode):
    handle = msvcrt.get_osfhandle(file.fileno())
    offset = ctypes.byref(Overlapped())
    if mode & LOCK_UN:
        accepted = unlock_file(handle, 0, 1, 0, offset)
    else:
        flags = (2 if mode & LOCK_EX else 0) | (1 if mode & LOCK_NB else 0)
        accepted = lock_file(handle, flags, 0, 1, 0, offset)
    if not accepted:
        error = ctypes.get_last_error()
        if error == 33:
            raise BlockingIOError('File lock is held')
        raise ctypes.WinError(error)


def replace_file(source, target):
    """Keep the old file readable while Windows readers release their handles."""
    deadline = time.monotonic() + 1
    while True:
        try:
            os.replace(source, target)
            return
        except PermissionError as error:
            if error.winerror not in (5, 32, 33) or time.monotonic() >= deadline:
                raise
            time.sleep(.02)
