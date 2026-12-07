"""Identify the existing Windows receiver by its executable before reusing it."""
import ctypes
import os
import re
from ctypes import wintypes
from pathlib import Path
import subprocess


kernel = ctypes.WinDLL('kernel32', use_last_error=True)
kernel.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
kernel.OpenProcess.restype = wintypes.HANDLE
kernel.QueryFullProcessImageNameW.argtypes = (
    wintypes.HANDLE, wintypes.DWORD, wintypes.LPWSTR, ctypes.POINTER(wintypes.DWORD))
kernel.QueryFullProcessImageNameW.restype = wintypes.BOOL
kernel.WaitForSingleObject.argtypes = (wintypes.HANDLE, wintypes.DWORD)
kernel.WaitForSingleObject.restype = wintypes.DWORD
kernel.TerminateProcess.argtypes = (wintypes.HANDLE, wintypes.UINT)
kernel.TerminateProcess.restype = wintypes.BOOL
kernel.CloseHandle.argtypes = (wintypes.HANDLE,)


kernel.GetProcessTimes.argtypes = (wintypes.HANDLE, *(ctypes.POINTER(wintypes.FILETIME),) * 4)
kernel.GetProcessTimes.restype = wintypes.BOOL


def process_stamp(pid):
    handle = kernel.OpenProcess(0x101000, False, pid)  # QUERY_LIMITED_INFORMATION | SYNCHRONIZE
    if not handle:
        return None
    try:
        start, end, system, user = (wintypes.FILETIME() for _ in range(4))
        if kernel.WaitForSingleObject(handle, 0) != 258:
            return None
        if kernel.GetProcessTimes(handle, *(ctypes.byref(t) for t in (start, end, system, user))):
            return str((start.dwHighDateTime << 32) | start.dwLowDateTime)
        return None
    finally:
        kernel.CloseHandle(handle)


def desktop_session():
    session = wintypes.DWORD()
    if not kernel.ProcessIdToSessionId(os.getpid(), ctypes.byref(session)):
        raise ctypes.WinError(ctypes.get_last_error())
    return session.value != 0


class ExistingReceiver:
    def __init__(self, pid, program):
        self.pid = pid
        self.handle = kernel.OpenProcess(0x101001, False, pid)
        if not self.handle:
            raise ctypes.WinError(ctypes.get_last_error())
        buffer = ctypes.create_unicode_buffer(32768)
        length = wintypes.DWORD(len(buffer))
        found = kernel.QueryFullProcessImageNameW(self.handle, 0, buffer, ctypes.byref(length))
        image = Path(buffer.value).resolve() if found else None
        if (image is None or image.parent != program.resolve().parent or
                not re.fullmatch(r'pigeons(?:-v[0-9]+\.[0-9]+\.[0-9]+)?\.exe', image.name, re.I) or
                self.poll() is not None):
            self.close()
            raise ValueError('节点接入进程已变化。')

    def poll(self):
        return None if kernel.WaitForSingleObject(self.handle, 0) == 258 else 0

    def terminate(self):
        if not kernel.TerminateProcess(self.handle, 0) and self.poll() is None:
            raise ctypes.WinError(ctypes.get_last_error())

    kill = terminate

    def wait(self, timeout=None):
        when = 0xffffffff if timeout is None else int(timeout * 1000)
        if kernel.WaitForSingleObject(self.handle, when) == 258:
            raise subprocess.TimeoutExpired(self.pid, timeout)

    def close(self):
        kernel.CloseHandle(self.handle)
