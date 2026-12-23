"""Measure IME-change to WM_PAINT completion on a private Windows EDIT control.
Argument: the release-mode Rust test executable from cargo test --release --no-run.
Only foreground-window selection is pinned; the regular event, sensor and paint paths run.
"""
import argparse
import ctypes as c
from ctypes import wintypes as w
import json
import math
import os
from pathlib import Path
import time
import uuid

from bench_idle import (api, close_desktop, create_desktop, create_window, destroy_window,
                        get_desktop, get_tid, host_window, post, pump, set_desktop,
                        set_focus, spawn, u)

imm = c.WinDLL("imm32", use_last_error=True)
new_context = api(imm, "ImmCreateContext", w.HANDLE)
associate = api(imm, "ImmAssociateContext", w.HANDLE, w.HWND, w.HANDLE)
dispose = api(imm, "ImmDestroyContext", w.BOOL, w.HANDLE)
set_open = api(imm, "ImmSetOpenStatus", w.BOOL, w.HANDLE, w.BOOL)
set_mode = api(imm, "ImmSetConversionStatus", w.BOOL, w.HANDLE, w.DWORD, w.DWORD)
get_prop = api(u, "GetPropW", w.HANDLE, w.HWND, w.LPCWSTR)
notify = api(u, "NotifyWinEvent", None, w.DWORD, w.HWND, c.c_long, c.c_long)
create_caret = api(u, "CreateCaret", w.BOOL, w.HWND, w.HBITMAP, c.c_int, c.c_int)
set_pos = api(u, "SetCaretPos", w.BOOL, c.c_int, c.c_int)
visible = api(u, "IsWindowVisible", w.BOOL, w.HWND)


def wait_for(check, seconds):
    deadline = time.perf_counter() + seconds
    while time.perf_counter() < deadline:
        pump()
        value = check()
        if value:
            return value
        time.sleep(.001)
    return None


def verify_editor_anchor(edit, parent, badge):
    get_rect = api(u, "GetWindowRect", w.BOOL, w.HWND, c.POINTER(w.RECT))
    def rect(hwnd):
        r = w.RECT()
        if not get_rect(hwnd, c.byref(r)):
            raise c.WinError(c.get_last_error())
        return r.left, r.top, r.right, r.bottom

    def stay_still(duration):
        start = time.perf_counter()
        while time.perf_counter() - start < duration:
            pump()
            if not visible(badge) or rect(badge) != initial:
                raise AssertionError("The focused editor badge moved or vanished")
            time.sleep(.004)

    initial = rect(badge)
    assert set_pos(170, 7)
    notify(0x800B, edit, -8, 0)
    stay_still(.35)
    assert api(u, "DestroyCaret", w.BOOL)()
    notify(0x800B, edit, -8, 0)
    stay_still(1.5)

    # The second field has a different top-left corner, on the same UI thread.
    second = create_window(0, "EDIT", "", 0x50010080, 78, 82, 180, 26, parent, None, None, None)
    button = create_window(0, "BUTTON", "Done", 0x50010000, 270, 82, 65, 26, parent, None, None, None)
    if not second or not button:
        raise c.WinError(c.get_last_error())
    try:
        set_focus(second)
        notify(0x8005, second, -4, 0)
        dx, dy = (rect(second)[i] - rect(edit)[i] for i in (0, 1))
        expected = (initial[0] + dx, initial[1] + dy)
        if not wait_for(lambda: visible(badge) and rect(badge)[:2] == expected, 2):
            raise AssertionError("The badge did not move to the second input")
        set_focus(button)
        notify(0x8005, button, -4, 0)
        if not wait_for(lambda: not visible(badge), 2):
            raise AssertionError("Badge remained on a non-editable control")
    finally:
        destroy_window(button)
        destroy_window(second)


def verify_scrolled_field(edit, parent, badge):
    """A focused child stays WS_VISIBLE even after scrolling out of a nested viewport."""
    pane = create_window(0, "STATIC", "", 0x52000000, 12, 18, 202, 34, parent, None, None, None)
    content = create_window(0, "STATIC", "", 0x50000000, 0, 0, 200, 104, pane, None, None, None)
    field = create_window(0, "EDIT", "", 0x50010080, 3, 3, 180, 25, content, None, None, None)
    move = api(u, "SetWindowPos", w.BOOL, w.HWND, w.HWND, c.c_int, c.c_int, c.c_int, c.c_int, w.UINT)
    rect = api(u, "GetWindowRect", w.BOOL, w.HWND, c.POINTER(w.RECT))
    def top_left(window):
        box=w.RECT()
        assert rect(window,c.byref(box))
        return box.left,box.top
    try:
        assert pane and content and field
        set_focus(field)
        notify(0x8005, field, -4, 0)
        def scroll(y):
            assert move(content, None, 0, y, 0, 0, 0x15)
            notify(0x8015, pane, -4, 0)
        scroll(70)
        assert wait_for(lambda: not visible(badge), 2), "Badge visible outside its grandparent"
        scroll(0)
        assert wait_for(lambda: visible(badge), 2), "Badge did not return with the editor"
        initial=top_left(badge)
        scroll(-11)
        # The visible part now begins at the viewport top, 3px above the old anchor.
        assert wait_for(lambda: top_left(badge)==(initial[0],initial[1]-3),2), "Partial editor not clipped"
        scroll(-60)
        assert wait_for(lambda: not visible(badge), 2), "Badge left at top of scrolled pane"
        scroll(0)
        assert wait_for(lambda: visible(badge) and top_left(badge)==initial, 2)
    finally:
        set_focus(edit)
        if pane: destroy_window(pane)


def run(exe, count, pointer_exe=None):
    original = None
    if pointer_exe:
        from check_cursor_pixels import installed, load, matches, select_cursor
        from bench_idle import close_handle, k
        lock = api(k, "OpenMutexW", w.HANDLE, w.DWORD, w.BOOL, w.LPCWSTR)(0x100000, False, r"Local\InputTipRust.Pointer.v1")
        if lock:
            close_handle(lock)
            raise RuntimeError("Close the existing cursor manager before the system cursor test")
        os.environ["INPUTTIP_BENCH_POINTER_EXE"] = str(pointer_exe.resolve())
        os.environ["INPUTTIP_BENCH_NATIVE"] = "1"  # this option inspects native cursor slots
    else:
        os.environ.pop("INPUTTIP_BENCH_POINTER_EXE", None)
        os.environ.pop("INPUTTIP_BENCH_NATIVE", None)
    name = "InputTipSwitch-" + uuid.uuid4().hex[:10]
    old = get_desktop(get_tid())
    desk = create_desktop(name, None, None, 0, 0x01FF, None)
    if not desk or not set_desktop(desk):
        raise c.WinError(c.get_last_error())
    parent = edit = context = previous_context = proc = None
    try:
        layout = api(u, "GetKeyboardLayout", w.HANDLE, w.DWORD)(get_tid())
        if int(layout) & 0x3ff != 4:
            raise RuntimeError("A Chinese keyboard layout is required")
        parent = create_window(0, "STATIC", "Latency fixture", 0x10CF0000, 70, 90, 400, 180, None, None, None, None)
        edit = create_window(0, "EDIT", "", 0x50010080, 12, 24, 240, 26, parent, None, None, None)
        api(u, "SetActiveWindow", w.HWND, w.HWND)(parent)
        set_focus(edit)
        context = new_context()
        if not parent or not edit or not context:
            raise c.WinError(c.get_last_error())
        previous_context = associate(edit, context)
        if not set_open(context, True) or not set_mode(context, 0, 0):
            raise RuntimeError("The fixture IME did not accept the initial English mode")
        if not create_caret(edit, None, 2, 18) or not set_pos(8, 2):
            raise RuntimeError("Native caret unavailable")
        pump()
        os.environ["INPUTTIP_BENCH_WINDOW"] = str(parent)
        if pointer_exe:
            original = installed()
            select_cursor(load(None, 32512))  # Select once. The test does not move the mouse.
        proc = spawn([exe, "--exact", "app::tests::controlled_editor", "--ignored"], name, exe.parent)
        badge = wait_for(lambda: host_window(desk, proc.pid, "InputTipRust.Caret"), 8)
        painted = lambda: get_prop(badge, "InputTip.Bench.LastPaint") if badge and visible(badge) else None
        if not wait_for(lambda: painted() == 2, 5):
            raise RuntimeError(f"English badge did not paint (last state {painted()})")
        latencies = []
        for index in range(count):
            native = index % 2 == 0
            start = time.perf_counter()
            if not set_mode(context, int(native), 0):
                raise RuntimeError("IME rejected a conversion switch")
            # Exercise the same out-of-process WinEvent callback used in an editor.
            if pointer_exe:
                notify(0x8029, edit, -4, 0)  # EVENT_OBJECT_IME_CHANGE
            else:
                set_pos(8 + (index % 7) * 8, 2)
                notify(0x800B, edit, -8, 0)  # EVENT_OBJECT_LOCATIONCHANGE, OBJID_CARET
            expected = 1 if native else 2
            if not wait_for(lambda: painted() == expected and (not pointer_exe or matches("CN" if native else "EN")), 2):
                raise RuntimeError(f"Switch {index + 1}: badge={painted()}, slots={installed() if pointer_exe else None}")
            latencies.append((time.perf_counter() - start) * 1000)
            # Let the IME settle timer finish before the next independent switch.
            end = time.perf_counter() + .18
            while time.perf_counter() < end:
                pump()
                time.sleep(.005)
        quiet = []
        current_cn = (count % 2 == 1)
        for _ in range(4):
            # No mouse/caret movement and no synthetic event: some IMEs only update a flag.
            current_cn = not current_cn
            expected = 1 if current_cn else 2
            started = time.perf_counter()
            if not set_mode(context, int(current_cn), 0):
                raise RuntimeError("IME rejected the quiet switch")
            if not wait_for(lambda: painted() == expected and (not pointer_exe or matches("CN" if current_cn else "EN")), .50):
                raise RuntimeError("Quiet IME transition remained stale for 500 ms")
            quiet.append((time.perf_counter()-started)*1000)
        verify_editor_anchor(edit, parent, badge)
        verify_scrolled_field(edit, parent, badge)
        samples = sorted(latencies)
        return dict(switches=count, correct=count, quiet_max_ms=round(max(quiet),1), p50_ms=round(samples[math.ceil(.5 * count) - 1], 1),
                    p95_ms=round(samples[math.ceil(.95 * count) - 1], 1), max_ms=round(max(samples), 1))
    finally:
        if proc and proc.is_running():
            host = host_window(desk, proc.pid, "InputTipRust.Host")
            if host:
                post(host, 0x10, 0, 0)
            if not wait_for(lambda: not proc.is_running(), 3):
                proc.terminate()
                proc.wait(3)
        if context and edit:
            associate(edit, previous_context)
            dispose(context)
        restored = original is None or installed() == original
        if parent:
            destroy_window(parent)
        set_desktop(old)
        close_desktop(desk)
        if not restored:
            raise AssertionError("Original cursor colours, dimensions or hotspots were not restored")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test_exe", type=Path)
    parser.add_argument("--count", type=int, default=60)
    parser.add_argument("--pointer-exe", type=Path, help="also verify the Windows cursor slots using the release EXE")
    args = parser.parse_args()
    if args.count < 1:
        parser.error("--count must be positive")
    print(json.dumps(run(args.test_exe.resolve(), args.count, args.pointer_exe)))
