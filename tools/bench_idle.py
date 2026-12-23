"""Compare idle CPU on an invisible desktop. Pass an extracted official ZIP and a release EXE.
Requires Windows and psutil. Switches no desktop, types no keys, and installs nothing.
"""
import argparse
import ctypes as c
from ctypes import wintypes as w
import json
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import time
import uuid
import psutil


def api(dll, name, ret, *args):
    fn = getattr(dll, name)
    fn.restype, fn.argtypes = ret, args
    return fn


u = c.WinDLL("user32", use_last_error=True)
k = c.WinDLL("kernel32", use_last_error=True)
create_desktop = api(u, "CreateDesktopW", w.HANDLE, w.LPCWSTR, w.LPCWSTR, w.LPVOID, w.DWORD, w.DWORD, w.LPVOID)
set_desktop = api(u, "SetThreadDesktop", w.BOOL, w.HANDLE)
close_desktop = api(u, "CloseDesktop", w.BOOL, w.HANDLE)
get_desktop = api(u, "GetThreadDesktop", w.HANDLE, w.DWORD)
get_tid = api(k, "GetCurrentThreadId", w.DWORD)
close_handle = api(k, "CloseHandle", w.BOOL, w.HANDLE)
create_window = api(u, "CreateWindowExW", w.HWND, w.DWORD, w.LPCWSTR, w.LPCWSTR,
                    w.DWORD, c.c_int, c.c_int, c.c_int, c.c_int, w.HWND, w.HMENU, w.HINSTANCE, w.LPVOID)
destroy_window = api(u, "DestroyWindow", w.BOOL, w.HWND)
foreground = api(u, "GetForegroundWindow", w.HWND)
set_foreground = api(u, "SetForegroundWindow", w.BOOL, w.HWND)
set_focus = api(u, "SetFocus", w.HWND, w.HWND)
peek = api(u, "PeekMessageW", w.BOOL, c.POINTER(w.MSG), w.HWND, w.UINT, w.UINT, w.UINT)
dispatch = api(u, "DispatchMessageW", c.c_ssize_t, c.POINTER(w.MSG))
enum_cb = c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
enum_windows = api(u, "EnumDesktopWindows", w.BOOL, w.HANDLE, enum_cb, w.LPARAM)
get_pid = api(u, "GetWindowThreadProcessId", w.DWORD, w.HWND, c.POINTER(w.DWORD))
get_class = api(u, "GetClassNameW", c.c_int, w.HWND, w.LPWSTR, c.c_int)
post = api(u, "PostMessageW", w.BOOL, w.HWND, w.UINT, w.WPARAM, w.LPARAM)


class Startup(c.Structure):
    _fields_ = [("cb", w.DWORD), ("reserved", w.LPWSTR), ("desktop", w.LPWSTR), ("title", w.LPWSTR),
                *[(s, w.DWORD) for s in ("x", "y", "cx", "cy", "cols", "rows", "fill", "flags")],
                ("show", w.WORD), ("reserved2len", w.WORD), ("reserved2", w.LPVOID),
                *[(s, w.HANDLE) for s in ("stdin", "stdout", "stderr")]]


class ProcessInfo(c.Structure):
    _fields_ = [("process", w.HANDLE), ("thread", w.HANDLE), ("pid", w.DWORD), ("tid", w.DWORD)]


create_process = api(k, "CreateProcessW", w.BOOL, w.LPCWSTR, w.LPWSTR, w.LPVOID, w.LPVOID,
                     w.BOOL, w.DWORD, w.LPVOID, w.LPCWSTR, c.POINTER(Startup), c.POINTER(ProcessInfo))


def spawn(command, desktop, cwd):
    si, pi = Startup(), ProcessInfo()
    si.cb = c.sizeof(si)
    si.desktop = desktop
    line = c.create_unicode_buffer(subprocess.list2cmdline([str(s) for s in command]))
    if not create_process(str(command[0]), line, None, None, False, 0x08000000, None, str(cwd),
                          c.byref(si), c.byref(pi)):
        raise c.WinError(c.get_last_error())
    close_handle(pi.thread)
    close_handle(pi.process)
    return psutil.Process(pi.pid)


def host_window(desktop, pid, name):
    matches = []
    @enum_cb
    def visit(hwnd, _):
        owner = w.DWORD()
        get_pid(hwnd, c.byref(owner))
        if owner.value == pid:
            buf = c.create_unicode_buffer(128)
            get_class(hwnd, buf, len(buf))
            if buf.value == name:
                matches.append(hwnd)
        return True
    enum_windows(desktop, visit, 0)
    return matches[0] if matches else None


def pump():
    msg = w.MSG()
    while peek(c.byref(msg), None, 0, 0, 1):
        dispatch(c.byref(msg))


def usage(proc):
    members = [proc] + proc.children(recursive=True)
    times, memory = 0.0, 0
    for member in members:
        cpu = member.cpu_times()
        times += cpu.user + cpu.system
        memory += member.memory_info().private
    return times, memory / (1024 ** 2), tuple(p.pid for p in members)


def measure(label, command, desktop, name, parent, seconds, cwd):
    proc = spawn(command, name, cwd)
    cls = "AutoHotkey" if label == "AHK" else "InputTipRust.Host"
    try:
        end = time.monotonic() + 12
        while not host_window(desktop, proc.pid, cls):
            pump()
            if not proc.is_running() or time.monotonic() > end:
                raise RuntimeError(f"{label}: main window did not start")
            time.sleep(.05)
        for _ in range(30):
            pump()
            time.sleep(.1)
        start_cpu, _, ids = usage(proc)
        memory = []
        start = time.monotonic()
        focus_samples = 0
        total = 0
        print(f"{label}: measuring {seconds}s", flush=True)
        while time.monotonic() - start < seconds:
            pump()
            _, mb, current_ids = usage(proc)
            if current_ids != ids:
                raise RuntimeError(f"{label}: process tree changed")
            memory.append(mb)
            focus_samples += foreground() == parent
            total += 1
            time.sleep(min(.25, max(0, seconds - (time.monotonic() - start))))
        cpu = usage(proc)[0] - start_cpu
        wall = time.monotonic() - start
        return dict(name=label, seconds=round(wall, 3), cpu_ms=round(cpu * 1000, 3),
                    median_private_MiB=round(statistics.median(memory), 2),
                    processes=len(ids), fixture_foreground=f"{focus_samples}/{total}")
    finally:
        if proc.is_running():
            hwnd = host_window(desktop, proc.pid, cls)
            if hwnd:
                post(hwnd, 0x10, 0, 0)  # WM_CLOSE
            try:
                proc.wait(3)
            except psutil.TimeoutExpired:
                proc.terminate()
                proc.wait(3)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("old_src", type=Path, help="InputTip 3.6.12 ZIP's src directory")
    ap.add_argument("rust_exe", type=Path)
    ap.add_argument("--seconds", type=int, default=300)
    args = ap.parse_args()
    if args.seconds < 1:
        ap.error("--seconds must be positive")
    name = "InputTipBench-" + uuid.uuid4().hex[:10]
    old = get_desktop(get_tid())
    desk = create_desktop(name, None, None, 0, 0x01FF, None)
    if not desk or not set_desktop(desk):
        raise c.WinError(c.get_last_error())
    parent = None
    try:
        parent = create_window(0, "STATIC", "InputTip idle fixture", 0x10CF0000,
                               100, 100, 500, 180, None, None, None, None)
        edit = create_window(0, "EDIT", "", 0x50010080, 16, 20, 400, 32, parent, None, None, None)
        if not parent or not edit:
            raise c.WinError(c.get_last_error())
        set_foreground(parent)
        set_focus(edit)
        pump()
        with tempfile.TemporaryDirectory(prefix="inputtip-zip-bench-") as tmp:
            src = Path(tmp) / "src"
            # A locally used ZIP can contain personal configuration and executable AHK plugins.
            shutil.copytree(args.old_src, src, ignore=shutil.ignore_patterns("data", "InputTip.ini"))
            shutil.copy2(args.old_src.parent / "InputTip.bat", src.parent / "InputTip.bat")
            data = src / "data"
            data.mkdir(exist_ok=True)
            # Only use a fresh throwaway config. No auto-switch rules, updates or system cursor changes.
            (data / "config.ini").write_text(
                "[Settings]\nversion-zip=3.6.12\ncheckUpdateOnStartup=0\nrunCodeWithAdmin=0\n"
                "launchAtStartup=0\ncursorActive=0\ncaretSymbolType=3\nsymbolJABActive=0\n"
                "enableKeyStats=0\npollInterval=20\n"
                "[Window.CaretSymbol.Rule.2026-01-01.00001]\ntrigger=show\n"
                "[Window.CaretSymbol.Rule.2026-01-01.00002]\ntrigger=capture\ncapture=GUI\n",
                encoding="utf-16")
            cases = [("AHK", [src / "AutoHotkey" / "AutoHotkey64.exe", "/ErrorStdOut", src / "InputTip.ahk"], src),
                     ("Rust", [args.rust_exe.resolve(), "--no-pointer"], args.rust_exe.resolve().parent)]
            for label, command, cwd in cases:
                result = measure(label, command, desk, name, parent, args.seconds, cwd)
                print(json.dumps(result), flush=True)
    finally:
        if parent:
            destroy_window(parent)
        set_desktop(old)
        close_desktop(desk)


if __name__ == "__main__":
    main()
