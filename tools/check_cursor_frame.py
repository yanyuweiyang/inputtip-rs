"""Check cursor colours in Windows Graphics Capture frames of a synthetic, empty editor.

Run on the interactive desktop with InputTip closed. Requires windows-capture and
its Python dependencies. Only a cursor-sized patch over the empty fixture is analysed;
no frames are saved.
"""
import argparse
import ctypes as c
from ctypes import wintypes as w
from pathlib import Path
import subprocess
import time

import numpy as np
from windows_capture import WindowsCapture
from bench_idle import api, close_handle, create_window, destroy_window, k, pump, u
from check_cursor_pixels import installed, load, sample, select_cursor
from check_parked_cursor import (MOVE, SETCURSOR, WindowClass, copy_cursor,
                                 default_proc, destroy_cursor, shown, under_mouse, wndproc)

LEAVE = 0x02A3
position_window = api(u, "SetWindowPos", w.BOOL, w.HWND, w.HWND,
                      c.c_int, c.c_int, c.c_int, c.c_int, w.UINT)
redraw = api(u, "InvalidateRect", w.BOOL, w.HWND, c.POINTER(w.RECT), w.BOOL)
update = api(u, "UpdateWindow", w.BOOL, w.HWND)
get_foreground = api(u, "GetForegroundWindow", w.HWND)
subproc = c.WINFUNCTYPE(c.c_ssize_t, w.HWND, w.UINT, w.WPARAM, w.LPARAM, c.c_size_t, c.c_size_t)
common = c.WinDLL("comctl32", use_last_error=True)
subclass = api(common, "SetWindowSubclass", w.BOOL, w.HWND, subproc, c.c_size_t, c.c_size_t)
unsubclass = api(common, "RemoveWindowSubclass", w.BOOL, w.HWND, subproc, c.c_size_t)
next_proc = api(common, "DefSubclassProc", c.c_ssize_t, w.HWND, w.UINT, w.WPARAM, w.LPARAM)


class Pixels:
    """Reduce a small BGRA patch to a hue while the capture frame is still mapped."""
    def __init__(self, target, x, y, with_cursor):
        self.count = 0
        self.colour = None
        self.ink_aspect = None
        self.centre = (x, y)
        self.capture = WindowsCapture(cursor_capture=with_cursor, **target)
        def on_frame(frame, _):
            x, y = self.centre
            patch = frame.frame_buffer[max(0, y-48):y+96, max(0, x-48):x+96, :3].astype(np.int16)
            blue, green, red = patch.transpose(2, 0, 1)
            masks = [v > np.maximum(a, b) + 30
                     for v, a, b in [(red, green, blue), (blue, red, green), (green, red, blue)]]
            votes = [int(np.count_nonzero(mask)) for mask in masks]
            most = int(np.argmax(votes))
            if votes[most] >= max(5, sum(votes) * .70):
                yy, xx = np.nonzero(masks[most])
                self.ink_aspect = (xx.max()-xx.min()+1) / (yy.max()-yy.min()+1)
                self.colour = ("CN", "EN", "Caps")[most]
            else:
                self.ink_aspect = self.colour = None
            self.patch = patch
            self.count += 1
        self.capture.frame_handler = on_frame
        self.capture.closed_handler = lambda: None
        self.control = self.capture.start_free_threaded()

    def close(self):
        self.control.stop()


def monitor_patch(start):
    # Work in physical screen pixels. Only the patch over our own neutral fixture is measured.
    monitors = []
    callback = c.WINFUNCTYPE(w.BOOL, w.HANDLE, w.HDC, c.POINTER(w.RECT), w.LPARAM)
    @callback
    def record(_, __, rect, ___):
        r = rect.contents
        monitors.append((r.left, r.top, r.right, r.bottom))
        return True
    enum = api(u, "EnumDisplayMonitors", w.BOOL, w.HDC, c.POINTER(w.RECT), callback, w.LPARAM)
    if not enum(None, None, record, 0):
        raise c.WinError(c.get_last_error())
    for index, (left, top, right, bottom) in enumerate(monitors, 1):
        if left <= start.x < right and top <= start.y < bottom:
            return {"monitor_index": index}, start.x-left, start.y-top
    raise RuntimeError("No monitor found under the pointer")


ROLE_BOXES = {}


def assert_hardware_cursor(patch, info, role):
    # Pure hardware cursors never create a desktop overlay window, follow the
    # active Windows pointer size consistently across states, and keep crisp edges.
    if api(u, "FindWindowW", w.HWND, w.LPCWSTR, w.LPCWSTR)("InputTipRust.PointerInk", None):
        raise AssertionError("Obsolete PointerInk overlay window is still present")
    chroma = patch.max(axis=2) - patch.min(axis=2)
    ys, xs = np.nonzero(chroma > 30)
    if not len(xs):
        raise AssertionError("No coloured hardware cursor pixels found")
    bw, bh = int(xs.max() - xs.min() + 1), int(ys.max() - ys.min() + 1)
    if bw < 6 or bh < 16:
        raise AssertionError(f"Hardware cursor role {role} unexpectedly small: {(bw, bh)}")
    ref = ROLE_BOXES.setdefault(role, (bw, bh))
    if abs(bw - ref[0]) > 2 or abs(bh - ref[1]) > 2:
        raise AssertionError(f"Hardware cursor role {role} size {(bw, bh)} != reference {ref}")
    pad = patch[max(0, ys.min() - 2):ys.max() + 3, max(0, xs.min() - 2):xs.max() + 3]
    max_dx = float(np.abs(np.diff(pad, axis=1)).max()) if pad.shape[1] > 1 else 0.0
    if max_dx < 75:
        raise AssertionError(f"Hardware cursor role {role} looks blurry: max_dx={max_dx:.1f}")
    width, height, hx, hy = sample(info.handle)[1]
    if not (0 <= hx < width and 0 <= hy < height):
        raise AssertionError(f"Unexpected cursor hotspot {(hx, hy)} for {(width, height)}")


def assert_single_pointer(desktop, display):
    # On this neutral fixture all saturated pixels are pointer ink. In particular,
    # the two capture paths must not include a second, enlarged cursor.
    ink = desktop.max(axis=2) - desktop.min(axis=2) > 30
    changed = np.abs(display - desktop).max(axis=2) > 28
    if not changed.any():
        return
    y, x = np.nonzero(ink)
    ry, rx = np.nonzero(changed)
    margin = max(2, int(np.ceil((y.max()-y.min()+1)/14)))
    if (rx.min() < x.min()-margin or rx.max() > x.max()+margin or
            ry.min() < y.min()-margin or ry.max() > y.max()+margin):
        raise AssertionError(f"Extra native pixels {rx.min(),ry.min(),rx.max(),ry.max()} and "
                             f"desktop ink {x.min(),y.min(),x.max(),y.max()} do not align")


def run(exe, shared, native=False, opaque=False):
    api(u, "SetThreadDpiAwarenessContext", w.HANDLE, w.HANDLE)(w.HANDLE(-4))
    lock = api(k, "OpenMutexW", w.HANDLE, w.DWORD, w.BOOL, w.LPCWSTR)(
        0x100000, False, r"Local\InputTipRust.Pointer.v1")
    if lock:
        close_handle(lock)
        raise RuntimeError("Exit InputTip before the desktop cursor test")
    original = installed()
    initial_focus = get_foreground()
    start = w.POINT()
    if not api(u, "GetCursorPos", w.BOOL, c.POINTER(w.POINT))(c.byref(start)):
        raise c.WinError(c.get_last_error())
    dirty = True
    latched = False
    cached = None
    role = 32513
    opaque_sources = {}
    captures = []
    results = []

    def choose():
        nonlocal dirty, cached
        if dirty or shared:
            handle = load(None, role)
            new = None if shared else copy_cursor(opaque_sources.get(role, handle))
            if not handle or (not shared and not new):
                raise c.WinError(c.get_last_error())
            select_cursor(new or handle)
            if cached:
                destroy_cursor(cached)
            cached = new
            dirty = False
        elif cached:
            select_cursor(cached)

    def pointer_event(message):
        nonlocal dirty
        if message == LEAVE and not latched:
            dirty = True
        elif message in (SETCURSOR, MOVE):
            choose()
            return True
        return False

    @wndproc
    def handler(hwnd, msg, wp, lp):
        if msg == 0x21:
            return 3  # MA_NOACTIVATE
        if pointer_event(msg):
            return 1
        return default_proc(hwnd, msg, wp, lp)

    @subproc
    def edit_handler(hwnd, msg, wp, lp, _id, _data):
        if pointer_event(msg):
            return 1
        return next_proc(hwnd, msg, wp, lp)

    wc = WindowClass()
    wc.proc = handler
    wc.module = api(k, "GetModuleHandleW", w.HINSTANCE, w.LPCWSTR)(None)
    wc.name = f"InputTip.FrameTest.{time.time_ns()}"
    wc.brush = api(c.WinDLL("gdi32"), "GetStockObject", w.HANDLE, c.c_int)(2)
    if not api(u, "RegisterClassW", w.ATOM, c.POINTER(WindowClass))(c.byref(wc)):
        raise c.WinError(c.get_last_error())
    hwnd = create_window(0x08000088, wc.name, "InputTip cursor frame check", 0x90000000,
                         start.x-76, start.y-48, 264, 104, None, None, wc.module, None)
    edit = None
    try:
        if not hwnd:
            raise c.WinError(c.get_last_error())
        edit = create_window(0, "EDIT", "", 0x50800000, 18, 14, 144, 70, hwnd, None, wc.module, None)
        if not edit or not subclass(edit, edit_handler, 1, 0):
            raise c.WinError(c.get_last_error())
        pump()
        target, x, y = monitor_patch(start)
        for with_cursor in (False, True):
            captures.append(Pixels(target, x, y, with_cursor))
        background, composited = captures
        tick = w.RECT(235, 5, 241, 11)  # Neutral area outside the measured patch.

        def parked(recipient):
            # Setup may take a moment. Start each trial at the actual stationary point
            # over the field, and reject any displacement during the measured switch.
            until = time.perf_counter() + 4
            previous = None
            since = time.perf_counter()
            while time.perf_counter() < until:
                pump()
                point = w.POINT()
                api(u, "GetCursorPos", w.BOOL, c.POINTER(w.POINT))(c.byref(point))
                xy = (point.x, point.y)
                if xy != previous or under_mouse(point) != recipient:
                    previous, since = xy, time.perf_counter()
                elif time.perf_counter()-since >= .10:
                    where, px, py = monitor_patch(point)
                    if where != target:
                        raise RuntimeError("Pointer changed monitor")
                    for stream in captures:
                        stream.centre = (px, py)
                    return xy
                time.sleep(.005)
            hit = under_mouse(point)
            cls = c.create_unicode_buffer(128)
            api(u, "GetClassNameW", c.c_int, w.HWND, w.LPWSTR, c.c_int)(hit, cls, len(cls))
            box = w.RECT()
            api(u,"GetWindowRect",w.BOOL,w.HWND,c.POINTER(w.RECT))(recipient,c.byref(box))
            raise RuntimeError(f"Mouse did not settle: hit={cls.value}/{hit}, expected={recipient}, "
                               f"xy={previous}, initial={(start.x,start.y)}, rect={(box.left,box.top,box.right,box.bottom)}")

        def window_class(target):
            if not target:
                return ""
            buf = c.create_unicode_buffer(64)
            api(u, "GetClassNameW", c.c_int, w.HWND, w.LPWSTR, c.c_int)(target, buf, len(buf))
            return buf.value

        def check_working_animation(position):
            # Only the hardware working cursor can animate over this empty fixture.
            frames = set()
            until = time.monotonic() + .65
            while time.monotonic() < until:
                redraw(hwnd, c.byref(tick), True)
                update(hwnd)
                pump()
                info = shown()
                hit = under_mouse(info.point)
                if ((info.point.x, info.point.y) != position
                        or (hit != hwnd and window_class(hit) != "InputTipRust.CursorPulse")):
                    raise RuntimeError("Pointer moved during the animation check")
                if background.colour is None and composited.colour == "EN":
                    frames.add(composited.patch.astype(np.uint8).tobytes())
                    if len(frames) >= 3:
                        return
                time.sleep(.009)
            raise AssertionError("The parked working cursor did not animate")

        def observe(expected, recipient, seconds, position):
            began = time.perf_counter()
            seen = composited.count
            first = None
            while time.perf_counter() - began < seconds:
                redraw(hwnd, c.byref(tick), True)
                update(hwnd)
                pump()
                info = shown()
                if (info.point.x, info.point.y) != position:
                    raise RuntimeError("Mouse moved during measurement")
                hit = under_mouse(info.point)
                if hit != recipient and window_class(hit) != "InputTipRust.CursorPulse":
                    raise RuntimeError("The expected test control is no longer under the pointer")
                if get_foreground() != initial_focus:
                    raise RuntimeError("Foreground window changed during measurement")
                aspect = composited.ink_aspect
                correct_shape = aspect is not None and (aspect < .49 if recipient == edit else aspect >= .49)
                plane_ok = background.colour is None
                if latched and cached and (info.handle != cached and info.handle != load(None, role)):
                    raise AssertionError("The frozen native cursor was unexpectedly replaced")
                if (background.count and plane_ok and composited.count > seen
                        and composited.colour == expected and correct_shape):
                    if first is None:
                        first = (time.perf_counter(), composited.count)
                    elif time.perf_counter()-first[0] >= .12 and composited.count > first[1]:
                        assert_hardware_cursor(composited.patch, info, role)
                        return round((first[0]-began)*1000, 1)
                else:
                    first = None
                time.sleep(.005)
            raise AssertionError(f"expected {expected}, frame={composited.colour}, "
                                 f"no-cursor frame={background.colour}, counts="
                                 f"{composited.count}/{background.count}, "
                                 f"windows cursor={sample(shown().handle)[0]}, slots={installed()}")

        if opaque:
            # Take genuinely solid client-owned copies from the native presentation.
            # They remain selected through multiple subsequent mode changes.
            with subprocess.Popen([exe, "--cursor-worker"],stdin=subprocess.PIPE,
                                  creationflags=subprocess.CREATE_NO_WINDOW) as seed:
                seed.stdin.write(bytes([2]))
                seed.stdin.flush()
                until=time.monotonic()+3
                while not all(m=="EN" for m,_ in installed()):
                    if time.monotonic()>until:raise AssertionError("Cannot seed opaque cursor copies")
                    pump()
                    time.sleep(.004)
                try:
                    for rid in (32512,32513,32649):
                        opaque_sources[rid]=copy_cursor(load(None,rid))
                        assert sample(opaque_sources[rid])[0]=="EN"
                finally:
                    seed.stdin.close()
                    until=time.monotonic()+3
                    while seed.poll() is None and time.monotonic()<until:pump();time.sleep(.002)
                    seed.wait(1)
        args = [exe, "--cursor-worker"]
        with subprocess.Popen(args, stdin=subprocess.PIPE,
                              creationflags=subprocess.CREATE_NO_WINDOW) as worker:
            try:
                for name, role, x, recipient in (("inside EDIT", 32513, 18, edit),
                                                 ("outside EDIT", 32512, 170, hwnd),
                                                 ("link hand", 32649, 170, hwnd),
                                                 ("working in background", 32650, 170, hwnd)):
                    if opaque and role not in opaque_sources:
                        continue  # CopyIcon takes a static frame of an animated cursor.
                    latched = False
                    position_window(edit, None, x, 14, 144, 70, 0x14)
                    pump()
                    # Calibrate both capture paths with an explicitly selected coloured pointer.
                    worker.stdin.write(b"\x02")
                    worker.stdin.flush()
                    end = time.monotonic()+2
                    while time.monotonic() < end:
                        if all(m == "EN" for m, _ in installed()):
                            break
                        pump()
                        time.sleep(.003)
                    dirty = True
                    choose()
                    observe("EN", recipient, 3, parked(recipient))
                    # Reproduce the phone video: keep the old hardware cursor selected for
                    # every subsequent change, even on a leave/enter notification.
                    latched = not shared
                    if role == 32650:
                        check_working_animation(parked(recipient))
                    for command, colour in ((1, "CN"), (2, "EN"), (1, "CN"), (3, "Caps"), (2, "EN")):
                        if opaque:
                            origin = parked(recipient)
                            physical = api(u,'SetPhysicalCursorPos',w.BOOL,c.c_int,c.c_int)
                            if under_mouse(w.POINT(origin[0]+1,origin[1])) != recipient:
                                raise RuntimeError("Insufficient room for the cursor round trip")
                            assert physical(origin[0]+1,origin[1])
                            pump();time.sleep(.016)
                            mid=shown().point
                            if (mid.x,mid.y)!=(origin[0]+1,origin[1]) or under_mouse(mid)!=recipient:
                                raise RuntimeError('User moved cursor during one-pixel roundtrip')
                            assert physical(*origin)
                            pump()
                        position = parked(recipient)
                        worker.stdin.write(bytes([command]))
                        worker.stdin.flush()
                        elapsed = observe(colour, recipient, .9, position)
                        if opaque and colour!='EN':
                            physical(*position)
                            observe(colour,recipient,.75,position)
                        results.append((name, colour, elapsed))
                if opaque:
                    worker.stdin.write(bytes([0]))
                    worker.stdin.flush()
                    until = time.monotonic() + 2
                    while time.monotonic() < until:
                        redraw(hwnd, c.byref(tick), True)
                        update(hwnd)
                        pump()
                        if background.colour is None and composited.colour == "EN" and shown().handle == cached:
                            break
                        time.sleep(.004)
                    else:
                        raise AssertionError("Hardware pointer did not reappear after releasing the cached cursor")
            finally:
                worker.stdin.close()
                end = time.monotonic()+3
                while worker.poll() is None and time.monotonic() < end:
                    pump()
                    time.sleep(.002)
                worker.wait(1)
    finally:
        for capture in captures:
            capture.close()
        if edit:
            unsubclass(edit, edit_handler, 1)
        select_cursor(load(None, 32512))
        if hwnd:
            destroy_window(hwnd)
        if cached:
            destroy_cursor(cached)
        for handle in opaque_sources.values():
            destroy_cursor(handle)
        api(u, "UnregisterClassW", w.BOOL, w.LPCWSTR, w.HINSTANCE)(wc.name, wc.module)
    if installed() != original:
        raise AssertionError("The original Windows cursor roles were not restored")
    return results


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--shared", action="store_true", help="use shared Windows cursor handles")
    parser.add_argument("--native", action="store_true", help="verify the native fallback separately")
    parser.add_argument("--opaque",action="store_true",help="keep a previously coloured private cursor selected")
    args = parser.parse_args()
    if args.opaque and (args.shared or args.native):
        parser.error("--opaque is a private-copy test for desktop rendering")
    print(run(args.exe.resolve(), args.shared, args.native, args.opaque))
