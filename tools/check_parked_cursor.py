"""Verify the actual desktop cursor over a cached, non-edit control without moving the mouse.

Run on the interactive desktop with InputTip closed. The brief, non-activating window
places an EDIT to the right of the pointer; the pointer stays over its sibling.
"""
import ctypes as c
from ctypes import wintypes as w
from pathlib import Path
import subprocess
import sys
import time

from bench_idle import api, close_handle, create_window, destroy_window, get_tid, k, pump, u
from check_cursor_pixels import installed, load, sample, select_cursor

SETCURSOR, MOVE = 0x20, 0x200
wndproc = c.WINFUNCTYPE(c.c_ssize_t, w.HWND, w.UINT, w.WPARAM, w.LPARAM)
default_proc = api(u, "DefWindowProcW", c.c_ssize_t, w.HWND, w.UINT, w.WPARAM, w.LPARAM)


class WindowClass(c.Structure):
    _fields_ = [("style", w.UINT), ("proc", wndproc), ("class_extra", c.c_int),
                ("window_extra", c.c_int), ("module", w.HINSTANCE), ("icon", w.HANDLE),
                ("cursor", w.HANDLE), ("brush", w.HANDLE), ("menu", w.LPCWSTR), ("name", w.LPCWSTR)]


class CursorInfo(c.Structure):
    _fields_ = [("size", w.DWORD), ("flags", w.DWORD), ("handle", w.HANDLE), ("point", w.POINT)]


get_info = api(u, "GetCursorInfo", w.BOOL, c.POINTER(CursorInfo))
under_mouse = api(u, "WindowFromPoint", w.HWND, w.POINT)
copy_cursor = api(u, "CopyIcon", w.HANDLE, w.HANDLE)
destroy_cursor = api(u, "DestroyCursor", w.BOOL, w.HANDLE)
client_point = api(u, "ScreenToClient", w.BOOL, w.HWND, c.POINTER(w.POINT))


def shown():
    info = CursorInfo()
    info.size = c.sizeof(info)
    if not get_info(c.byref(info)) or info.flags != 1:
        raise RuntimeError("A visible mouse pointer is required")
    return info


def run(exe):
    api(u, "SetThreadDpiAwarenessContext", w.HANDLE, w.HANDLE)(w.HANDLE(-4))
    lock = api(k, "OpenMutexW", w.HANDLE, w.DWORD, w.BOOL, w.LPCWSTR)(
        0x100000, False, r"Local\InputTipRust.Pointer.v1")
    if lock:
        close_handle(lock)
        raise RuntimeError("Exit InputTip before this interactive test")

    original = installed()
    start = shown().point
    cached = None
    role = 32512
    move_handler = False
    samples = []
    expected_client = None

    def borrow_current_shape():
        nonlocal cached
        fresh = copy_cursor(load(None, role))
        if fresh:
            select_cursor(fresh)
            if cached:
                destroy_cursor(cached)
            cached = fresh

    @wndproc
    def handler(hwnd, message, wp, lp):
        if message == 0x21:  # WM_MOUSEACTIVATE
            return 3         # MA_NOACTIVATE
        if message == SETCURSOR and wp == hwnd:
            if not move_handler and ((lp >> 16) & 0xffff) == MOVE and lp & 0xffff == 1:
                borrow_current_shape()
            return 1
        if message == MOVE and move_handler and (lp & 0xffffffff) == expected_client:
            borrow_current_shape()
        return default_proc(hwnd, message, wp, lp)

    wc = WindowClass()
    wc.proc = handler
    wc.module = api(k, "GetModuleHandleW", w.HINSTANCE, w.LPCWSTR)(None)
    wc.brush = api(c.WinDLL("gdi32"), "GetStockObject", w.HANDLE, c.c_int)(2)
    wc.name = f"InputTip.ParkedCursorTest.{get_tid()}"
    if not api(u, "RegisterClassW", w.ATOM, c.POINTER(WindowClass))(c.byref(wc)):
        raise c.WinError(c.get_last_error())
    hwnd = create_window(0x08000088, wc.name, "InputTip pointer test", 0x90000000,
                         start.x - 35, start.y - 20, 185, 48, None, None, wc.module, None)
    if not hwnd:
        raise c.WinError(c.get_last_error())
    try:
        edit = create_window(0, "EDIT", "", 0x50800000, 88, 9, 85, 27, hwnd, None, wc.module, None)
        if not edit:
            raise c.WinError(c.get_last_error())
        pump()
        point = w.POINT(start.x, start.y)
        if not client_point(hwnd, c.byref(point)):
            raise c.WinError(c.get_last_error())
        expected_client = (point.x & 0xffff) | ((point.y & 0xffff) << 16)
        with subprocess.Popen([exe, "--cursor-worker", "--native-pointer"], stdin=subprocess.PIPE,
                              creationflags=subprocess.CREATE_NO_WINDOW) as worker:
            try:
                for move_handler, role in [(False, 32512), (True, 32649)]:
                    borrow_current_shape()
                    for command, state in [(1, "CN"), (2, "EN"), (3, "Caps")]:
                        began = time.perf_counter()
                        worker.stdin.write(bytes([command]))
                        worker.stdin.flush()
                        while True:
                            pump()
                            info = shown()
                            if (info.point.x, info.point.y) != (start.x, start.y):
                                raise RuntimeError("Mouse moved during test")
                            if under_mouse(info.point) != hwnd:
                                raise RuntimeError("Pointer is not over the non-edit client")
                            if info.handle in (cached, load(None, role)) and sample(info.handle)[0] == state:
                                break
                            if time.perf_counter() - began > .35:
                                raise AssertionError(f"Installed {installed()}, displayed {sample(info.handle)}, expected {state}")
                            time.sleep(.002)
                        samples.append(round(1000 * (time.perf_counter() - began), 1))
            finally:
                worker.stdin.close()
                deadline = time.monotonic() + 3
                while worker.poll() is None and time.monotonic() < deadline:
                    pump()
                    time.sleep(.002)
                worker.wait(1)
    finally:
        select_cursor(load(None, 32512))
        destroy_window(hwnd)
        if cached:
            destroy_cursor(cached)
        api(u, "UnregisterClassW", w.BOOL, w.LPCWSTR, w.HINSTANCE)(wc.name, wc.module)
    if installed() != original:
        raise AssertionError("Cursor roles were not restored")
    return samples


if __name__ == "__main__":
    print("Real desktop, fixed coordinates, cached arrow/hand CN/EN/Caps, ms:", run(Path(sys.argv[1]).resolve()))
