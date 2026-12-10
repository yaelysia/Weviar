"""Run a subprocess and its descendants in a Windows kill-on-close job."""
import ctypes
from ctypes import wintypes as w
import subprocess


k = ctypes.WinDLL('kernel32', use_last_error=True)
size = ctypes.c_size_t


class BasicLimits(ctypes.Structure):
    _fields_ = [('process_time', ctypes.c_longlong), ('job_time', ctypes.c_longlong),
                ('flags', w.DWORD), ('working_min', size), ('working_max', size),
                ('processes', w.DWORD), ('affinity', size), ('priority', w.DWORD), ('schedule', w.DWORD)]


class JobLimits(ctypes.Structure):
    _fields_ = [('basic', BasicLimits), ('io', ctypes.c_ulonglong * 6),
                ('process_limit', size), ('job_limit', size), ('process_peak', size), ('job_peak', size)]


class ThreadEntry(ctypes.Structure):
    _fields_ = [('size', w.DWORD), ('usage', w.DWORD), ('tid', w.DWORD), ('pid', w.DWORD),
                ('base_priority', w.LONG), ('delta_priority', w.LONG), ('flags', w.DWORD)]


def api(name, result, *args):
    func = getattr(k, name)
    func.restype, func.argtypes = result, args
    return func


create_job = api('CreateJobObjectW', w.HANDLE, w.LPVOID, w.LPCWSTR)
set_limits = api('SetInformationJobObject', w.BOOL, w.HANDLE, ctypes.c_int, w.LPVOID, w.DWORD)
assign_job = api('AssignProcessToJobObject', w.BOOL, w.HANDLE, w.HANDLE)
snapshot = api('CreateToolhelp32Snapshot', w.HANDLE, w.DWORD, w.DWORD)
first = api('Thread32First', w.BOOL, w.HANDLE, ctypes.POINTER(ThreadEntry))
next_thread = api('Thread32Next', w.BOOL, w.HANDLE, ctypes.POINTER(ThreadEntry))
open_thread = api('OpenThread', w.HANDLE, w.DWORD, w.BOOL, w.DWORD)
resume = api('ResumeThread', w.DWORD, w.HANDLE)
close = api('CloseHandle', w.BOOL, w.HANDLE)


def resume_main_thread(pid):
    # Popen releases the primary thread handle. A suspended process still has only its initial thread.
    snap = snapshot(4, 0)  # TH32CS_SNAPTHREAD
    if snap == w.HANDLE(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        entry = ThreadEntry(size=ctypes.sizeof(ThreadEntry))
        found = first(snap, ctypes.byref(entry))
        while found:
            if entry.pid == pid:
                thread = open_thread(2, False, entry.tid)  # THREAD_SUSPEND_RESUME
                if not thread:
                    raise ctypes.WinError(ctypes.get_last_error())
                try:
                    if resume(thread) == 0xffffffff:
                        raise ctypes.WinError(ctypes.get_last_error())
                    return
                finally:
                    close(thread)
            found = next_thread(snap, ctypes.byref(entry))
        raise OSError('无法找到挂起进程的主线程')
    finally:
        close(snap)


class JobProcess(subprocess.Popen):
    def __init__(self, *args, gated=False, **kwargs):
        handle = create_job(None, None)
        if not handle:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            limits = JobLimits()
            limits.basic.flags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            if not set_limits(handle, 9, ctypes.byref(limits), ctypes.sizeof(limits)):
                raise ctypes.WinError(ctypes.get_last_error())
            if not gated:
                kwargs['creationflags'] = kwargs.get('creationflags', 0) | 4  # CREATE_SUSPENDED
            # A gated launcher reads no command before the caller sends GO.
            # Starting it unsuspended lets pipe EOF close the assignment window.
            super().__init__(*args, **kwargs)
            try:
                if not assign_job(handle, int(self._handle)):
                    raise ctypes.WinError(ctypes.get_last_error())
                if not gated:
                    resume_main_thread(self.pid)
            except BaseException:
                self.kill()
                self.wait()
                raise
        except BaseException:
            close(handle)
            raise
        self.job = handle

    def close_job(self):
        if self.job:
            close(self.job)
            self.job = None
