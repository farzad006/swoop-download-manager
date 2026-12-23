"""Runs a command on a Windows desktop of its own, so that the windows of a test
don't pop up on the screen or take the keyboard away from whoever is working.

    python tools/scripts/hidden_desktop.py [--log windows.jsonl] [--limit 120] <command> [args…]

--log    writes down when each window appears, changes its title or goes, one
         JSON object a line: {"t": <unix ms>, "window": …, "title": …,
         "visible": …, "size": [w, h]}. The command finds the file's name in
         the variable WINDOWS_LOG.
--limit  ends the command after this many seconds (default 120)

Everything the command started ends with it. The exit code is the command's.
"""

import ctypes
import json
import os
import subprocess
import sys
import threading
import time
from ctypes import wintypes as w

user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

NAME = f"swoop-test-{os.getpid()}"
GENERIC_ALL = 0x10000000
CREATE_SUSPENDED = 0x4
KILL_ON_JOB_CLOSE = 0x2000
EXTENDED_LIMITS = 9
WAIT_TIMEOUT = 0x102


class StartupInfo(ctypes.Structure):
    _fields_ = [
        ("cb", w.DWORD), ("reserved", w.LPWSTR), ("desktop", w.LPWSTR), ("title", w.LPWSTR),
        ("x", w.DWORD), ("y", w.DWORD), ("xsize", w.DWORD), ("ysize", w.DWORD),
        ("xchars", w.DWORD), ("ychars", w.DWORD), ("fill", w.DWORD), ("flags", w.DWORD),
        ("show", w.WORD), ("reserved2", w.WORD), ("reserved3", ctypes.c_void_p),
        ("stdin", w.HANDLE), ("stdout", w.HANDLE), ("stderr", w.HANDLE),
    ]


class ProcessInfo(ctypes.Structure):
    _fields_ = [("process", w.HANDLE), ("thread", w.HANDLE), ("pid", w.DWORD), ("tid", w.DWORD)]


class JobLimits(ctypes.Structure):
    _fields_ = [
        ("process_time", ctypes.c_int64), ("job_time", ctypes.c_int64), ("flags", w.DWORD),
        ("min_set", ctypes.c_size_t), ("max_set", ctypes.c_size_t), ("active", w.DWORD),
        ("affinity", ctypes.c_size_t), ("priority", w.DWORD), ("scheduling", w.DWORD),
        ("io", ctypes.c_uint64 * 6),
        ("process_memory", ctypes.c_size_t), ("job_memory", ctypes.c_size_t),
        ("peak_process", ctypes.c_size_t), ("peak_job", ctypes.c_size_t),
    ]


EnumProc = ctypes.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
for f, result, args in [
    (user32.CreateDesktopW, w.HANDLE, [w.LPCWSTR, w.LPCWSTR, ctypes.c_void_p, w.DWORD, w.DWORD, ctypes.c_void_p]),
    (user32.EnumDesktopWindows, w.BOOL, [w.HANDLE, EnumProc, w.LPARAM]),
    (user32.GetWindowTextW, ctypes.c_int, [w.HWND, w.LPWSTR, ctypes.c_int]),
    (user32.GetClassNameW, ctypes.c_int, [w.HWND, w.LPWSTR, ctypes.c_int]),
    (user32.IsWindowVisible, w.BOOL, [w.HWND]),
    (user32.GetWindowRect, w.BOOL, [w.HWND, ctypes.POINTER(w.RECT)]),
    (kernel32.CreateJobObjectW, w.HANDLE, [ctypes.c_void_p, w.LPCWSTR]),
    (kernel32.SetInformationJobObject, w.BOOL, [w.HANDLE, ctypes.c_int, ctypes.c_void_p, w.DWORD]),
    (kernel32.AssignProcessToJobObject, w.BOOL, [w.HANDLE, w.HANDLE]),
    (kernel32.TerminateJobObject, w.BOOL, [w.HANDLE, w.UINT]),
    (kernel32.CreateProcessW, w.BOOL, [w.LPCWSTR, w.LPWSTR, ctypes.c_void_p, ctypes.c_void_p, w.BOOL, w.DWORD, ctypes.c_void_p, w.LPCWSTR, ctypes.POINTER(StartupInfo), ctypes.POINTER(ProcessInfo)]),
    (kernel32.ResumeThread, w.DWORD, [w.HANDLE]),
    (kernel32.WaitForSingleObject, w.DWORD, [w.HANDLE, w.DWORD]),
    (kernel32.GetExitCodeProcess, w.BOOL, [w.HANDLE, ctypes.POINTER(w.DWORD)]),
]:
    f.restype, f.argtypes = result, args


def check(ok):
    if not ok:
        raise ctypes.WinError(ctypes.get_last_error())
    return ok


def watch(desktop, path, done):
    """Notes every change of the application windows on the desktop."""
    known = {}
    text = ctypes.create_unicode_buffer(300)
    with open(path, "w", encoding="utf-8") as out:
        while not done.is_set():
            now, seen = time.time() * 1000, {}

            def look(hwnd, _):
                user32.GetClassNameW(hwnd, text, 300)
                kind = text.value
                # Tauri's windows, and the browsers' own.
                if kind == "Tauri Window" or kind.startswith("Chrome_WidgetWin"):
                    user32.GetWindowTextW(hwnd, text, 300)
                    r = w.RECT()
                    user32.GetWindowRect(hwnd, ctypes.byref(r))
                    seen[hwnd] = (text.value, bool(user32.IsWindowVisible(hwnd)), [r.right - r.left, r.bottom - r.top], kind)
                return True

            user32.EnumDesktopWindows(desktop, EnumProc(look), 0)
            for hwnd in {*seen, *known}:
                if seen.get(hwnd) != known.get(hwnd):
                    title, visible, size, kind = seen.get(hwnd) or ("", False, [0, 0], "gone")
                    out.write(json.dumps({"t": round(now, 1), "window": hwnd, "title": title, "visible": visible, "size": size, "kind": kind}) + "\n")
            out.flush()
            known = seen
            time.sleep(0.004)


def main():
    args, log, limit = sys.argv[1:], None, 120.0
    while args and args[0].startswith("--"):
        name = args.pop(0)
        if name == "--log":
            log = os.environ["WINDOWS_LOG"] = os.path.abspath(args.pop(0))
        elif name == "--limit":
            limit = float(args.pop(0))
        else:
            sys.exit(f"unknown option {name}")
    if not args:
        sys.exit(__doc__)

    desktop = check(user32.CreateDesktopW(NAME, None, None, 0, GENERIC_ALL, None))
    job = check(kernel32.CreateJobObjectW(None, None))
    limits = JobLimits(flags=KILL_ON_JOB_CLOSE)
    check(kernel32.SetInformationJobObject(job, EXTENDED_LIMITS, ctypes.byref(limits), ctypes.sizeof(limits)))

    start = StartupInfo(desktop=f"WinSta0\\{NAME}")
    start.cb = ctypes.sizeof(start)
    made = ProcessInfo()
    line = ctypes.create_unicode_buffer(subprocess.list2cmdline(args))
    check(kernel32.CreateProcessW(None, line, None, None, True, CREATE_SUSPENDED, None, None, ctypes.byref(start), ctypes.byref(made)))
    check(kernel32.AssignProcessToJobObject(job, made.process))
    kernel32.ResumeThread(made.thread)

    done = threading.Event()
    if log:
        threading.Thread(target=watch, args=(desktop, log, done), daemon=True).start()
    late = kernel32.WaitForSingleObject(made.process, int(limit * 1000)) == WAIT_TIMEOUT
    done.set()
    code = w.DWORD(1)
    if late:
        print(f"ended after {limit:g} seconds", file=sys.stderr)
    else:
        kernel32.GetExitCodeProcess(made.process, ctypes.byref(code))
    kernel32.TerminateJobObject(job, 1)
    time.sleep(0.1)
    sys.exit(code.value)


if __name__ == "__main__":
    main()
