"""Check a stationary mouse over non-activating topmost popups on Windows.

Close InputTip before running this script with the release EXE. It briefly opens
neutral windows under the current pointer. Only cursor-sized patches are measured.
"""
import argparse
import ctypes as c
from ctypes import wintypes as w
from pathlib import Path
import subprocess
import time

import numpy as np

from bench_idle import api, close_handle, create_window, destroy_window, k, pump, u
from check_cursor_frame import Pixels, get_foreground, monitor_patch, position_window, redraw, update
from check_cursor_pixels import installed, load, select_cursor
from check_parked_cursor import WindowClass, copy_cursor, default_proc, destroy_cursor, shown, under_mouse, wndproc


def run(exe, private=False):
    api(u, "SetThreadDpiAwarenessContext", w.HANDLE, w.HANDLE)(w.HANDLE(-4))
    lock = api(k, "OpenMutexW", w.HANDLE, w.DWORD, w.BOOL, w.LPCWSTR)(
        0x100000, False, r"Local\InputTipRust.Pointer.v1")
    if lock:
        close_handle(lock)
        raise RuntimeError("Exit the running cursor manager first")
    prior = installed()
    foreground = get_foreground()
    p = w.POINT()
    if not api(u, "GetCursorPos", w.BOOL, c.POINTER(w.POINT))(c.byref(p)):
        raise c.WinError(c.get_last_error())
    register = api(u, "RegisterClassW", w.ATOM, c.POINTER(WindowClass))
    unregister = api(u, "UnregisterClassW", w.BOOL, w.LPCWSTR, w.HINSTANCE)
    show = api(u, "ShowWindow", w.BOOL, w.HWND, c.c_int)
    popup = partial = base = None
    cached = None
    initial_box = None
    streams = []
    events = []

    @wndproc
    def procedure(hwnd, msg, wp, lp):
        if msg == 0x20 and wp == hwnd and cached:  # WM_SETCURSOR
            select_cursor(cached)
            return 1
        if msg == 0x21:  # WM_MOUSEACTIVATE
            return 3   # MA_NOACTIVATE
        return default_proc(hwnd, msg, wp, lp)

    wc = WindowClass()
    wc.name = f"InputTip.NotificationTest.{time.time_ns()}"
    wc.proc = procedure
    wc.module = api(k, "GetModuleHandleW", w.HINSTANCE, w.LPCWSTR)(None)
    wc.cursor = load(None, 32512)
    wc.brush = api(c.WinDLL("gdi32"), "GetStockObject", w.HANDLE, c.c_int)(0)
    if not register(c.byref(wc)):
        raise c.WinError(c.get_last_error())

    def window(label, x, y, width, height, extra_style=0):
        hwnd = create_window(0x08000088 | extra_style, wc.name, label, 0x80000000,
                             x, y, width, height, None, None, wc.module, None)
        if not hwnd:
            raise c.WinError(c.get_last_error())
        return hwnd

    def raise_popup(hwnd):
        if not position_window(hwnd, w.HWND(-1), 0, 0, 0, 0, 0x53):
            raise c.WinError(c.get_last_error())

    def observe(label, mode, hit, *, pin=False, native=False, duration=.16):
        nonlocal initial_box
        desktop, display = streams
        before = time.monotonic()
        limit = before + 1.25
        first = None
        seen = display.count
        next_raise = before
        tick = w.RECT(6, 5, 12, 11)
        while time.monotonic() < limit:
            now = time.monotonic()
            if pin and now >= next_raise:
                raise_popup(popup)
                next_raise = now + .055
            redraw(hit, c.byref(tick), True)
            update(hit)
            pump()
            info = shown()
            if (info.point.x, info.point.y) != (p.x, p.y):
                raise RuntimeError(f"Mouse moved during {label}")
            if get_foreground() != foreground or under_mouse(p) != hit:
                raise RuntimeError(f"Focus or hit target changed during {label}")
            if display.count > seen and display.colour == mode and desktop.colour is None:
                if first is None:
                    first = (now, display.count)
                elif now - first[0] >= duration and display.count > first[1]:
                    patch = display.patch
                    ys, xs = np.nonzero(patch.max(axis=2) - patch.min(axis=2) > 30)
                    if not len(xs):
                        raise AssertionError(f"No coloured pixels during {label}")
                    box = np.array([xs.min(), ys.min(), xs.max(), ys.max()])
                    if initial_box is None:
                        initial_box = box
                    elif np.max(np.abs(box - initial_box)) > 2:
                        raise AssertionError(f"{label}: pointer clipped or resized: {box} vs {initial_box}")
                    events.append((label, mode, round(1000 * (first[0] - before))))
                    return
            else:
                first = None
            time.sleep(.004)
        raise AssertionError(f"{label}: expected {mode}, screen={display.colour}, "
                             f"desktop={desktop.colour}, native={native}, frames={display.count - seen}")

    try:
        base = window("InputTip pointer test", p.x - 95, p.y - 65, 270, 170)
        popup = window("InputTip notification test", p.x - 65, p.y - 44, 165, 116)
        # This popup overlaps only the body of the arrow and also passes mouse
        # input through. Looking only at the window under the hotspot misses it.
        partial = window("InputTip partial cover", p.x + 4, p.y - 12, 70, 88, 0x80020)
        opacity = api(u, "SetLayeredWindowAttributes", w.BOOL, w.HWND, w.DWORD, c.c_ubyte, w.DWORD)
        if not opacity(partial, 0, 250, 2):
            raise c.WinError(c.get_last_error())
        raise_popup(base)
        pump()
        select_cursor(wc.cursor)
        params, x, y = monitor_patch(p)
        for include in (False, True):
            streams.append(Pixels(params, x, y, include))
        si = subprocess.STARTUPINFO()
        si.dwFlags |= 0x80  # STARTF_FORCEOFFFEEDBACK
        with subprocess.Popen([exe, "--cursor-worker"], stdin=subprocess.PIPE,
                              startupinfo=si, creationflags=subprocess.CREATE_NO_WINDOW) as worker:
            def mode(byte):
                worker.stdin.write(bytes([byte]))
                worker.stdin.flush()

            try:
                mode(1)
                observe("initial", "CN", base)
                if private:
                    cached = copy_cursor(load(None, 32512))
                    if not cached:
                        raise c.WinError(c.get_last_error())
                    select_cursor(cached)
                raise_popup(partial)
                observe("partial click-through cover", "CN", base)
                show(partial, 0)
                raise_popup(popup)
                observe("popup opens over stationary mouse", "CN", popup)
                mode(2)
                observe("mode change over popup", "EN", popup)
                observe("popup repeatedly raises itself", "EN", popup, pin=True, native=not private)
                mode(1)
                observe("mode change over persistent popup", "CN", popup, pin=True, native=not private)
                show(popup, 0)
                observe("popup dismissed", "CN", base)
                mode(2)
                observe("normal rendering resumed", "EN", base)
            finally:
                worker.stdin.close()
                until = time.monotonic() + 3
                while worker.poll() is None and time.monotonic() < until:
                    pump()
                    time.sleep(.003)
                worker.wait(1)
    finally:
        for stream in streams:
            stream.close()
        if cached:
            select_cursor(load(None, 32512))
            destroy_cursor(cached)
            cached = None
        if partial:
            destroy_window(partial)
        if popup:
            destroy_window(popup)
        if base:
            destroy_window(base)
        unregister(wc.name, wc.module)
    if installed() != prior:
        raise AssertionError("Original system cursor slots were not restored")
    return events


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--private", action="store_true", help="simulate a client retaining a private cursor")
    args = parser.parse_args()
    print(run(args.exe.resolve(), args.private))
