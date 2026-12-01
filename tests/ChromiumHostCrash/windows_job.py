"""Hold a Windows job open across host termination. Only imported on Windows."""

import ctypes
from ctypes import wintypes
from contextlib import contextmanager


kernel = ctypes.WinDLL("kernel32", use_last_error=True)


def api(name, result, *arguments):
    function = getattr(kernel, name)
    function.restype = result
    function.argtypes = arguments
    return function


create_job = api("CreateJobObjectW", wintypes.HANDLE, wintypes.LPVOID, wintypes.LPCWSTR)
set_job = api("SetInformationJobObject", wintypes.BOOL, wintypes.HANDLE, ctypes.c_int, wintypes.LPVOID, wintypes.DWORD)
assign_job = api("AssignProcessToJobObject", wintypes.BOOL, wintypes.HANDLE, wintypes.HANDLE)
in_job = api("IsProcessInJob", wintypes.BOOL, wintypes.HANDLE, wintypes.HANDLE, ctypes.POINTER(wintypes.BOOL))
open_process = api("OpenProcess", wintypes.HANDLE, wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
close_handle = api("CloseHandle", wintypes.BOOL, wintypes.HANDLE)


class BasicLimits(ctypes.Structure):
    _fields_ = [
        ("per_process_time", ctypes.c_int64), ("per_job_time", ctypes.c_int64),
        ("flags", wintypes.DWORD), ("min_working_set", ctypes.c_size_t),
        ("max_working_set", ctypes.c_size_t), ("active_processes", wintypes.DWORD),
        ("affinity", ctypes.c_size_t), ("priority", wintypes.DWORD),
        ("scheduling", wintypes.DWORD),
    ]


class ExtendedLimits(ctypes.Structure):
    _fields_ = [
        ("basic", BasicLimits), ("io_counters", ctypes.c_uint64 * 6),
        ("process_memory", ctypes.c_size_t), ("job_memory", ctypes.c_size_t),
        ("peak_process_memory", ctypes.c_size_t), ("peak_job_memory", ctypes.c_size_t),
    ]


@contextmanager
def process_handle(pid, rights):
    handle = open_process(rights, False, pid)
    if not handle:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        yield handle
    finally:
        close_handle(handle)


class WindowsJob:
    def __init__(self, pid):
        self.handle = create_job(None, None)
        if not self.handle:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            limits = ExtendedLimits()
            # Allow explicit breakaway so that the enclosing job doesn't conceal escaped children.
            # Kill-on-close is a fallback for fixture cleanup; this handle outlives the observation.
            limits.basic.flags = 0x0800 | 0x2000
            if not set_job(self.handle, 9, ctypes.byref(limits), ctypes.sizeof(limits)):
                raise ctypes.WinError(ctypes.get_last_error())
            with process_handle(pid, 0x0100 | 0x0001) as handle:  # SET_QUOTA | TERMINATE
                if not assign_job(self.handle, handle):
                    raise ctypes.WinError(ctypes.get_last_error())
        except BaseException:
            self.close()
            raise

    def close(self):
        close_handle(self.handle)


def membership(pid, job):
    """Query this specific job, or any enclosing job when there is no explicit test job."""
    with process_handle(pid, 0x1000) as handle:  # PROCESS_QUERY_LIMITED_INFORMATION
        result = wintypes.BOOL()
        if not in_job(handle, job.handle if job else None, ctypes.byref(result)):
            raise ctypes.WinError(ctypes.get_last_error())
        return bool(result.value)
