"""Exercise two windowless Qt text editors without switching the user's desktop."""
import ctypes as c
from ctypes import wintypes as w
import os, sys, time, uuid
from pathlib import Path
from bench_idle import api, u, create_desktop, close_desktop, get_desktop, set_desktop, get_tid, host_window, post, spawn

def run(exe):
    name = "InputTipQt-" + uuid.uuid4().hex[:8]
    before = get_desktop(get_tid())
    desk = create_desktop(name, None, None, 0, 0x1ff, None)
    if not desk or not set_desktop(desk):
        raise c.WinError(c.get_last_error())
    from PySide6.QtCore import QPoint, Qt
    from PySide6.QtWidgets import QApplication, QWidget, QTextEdit, QPushButton, QLabel
    from PySide6.QtGui import QTextCursor
    import shiboken6
    app = QApplication([])
    window = QWidget()
    window.setGeometry(100, 100, 620, 340)
    editors = [QTextEdit(window), QTextEdit(window)]
    for edit, x, y in zip(editors, (20, 230), (30, 175)):
        edit.setGeometry(x, y, 350, 110)
        edit.setPlainText("Qt control\nsecond line\nthird line")
    button = QPushButton("Close", window)
    button.setGeometry(460, 295, 90, 28)
    window.show()
    app.processEvents()
    hwnd = int(window.winId())
    api(u, "SetActiveWindow", w.HWND, w.HWND)(hwnd)
    api(u, "SetFocus", w.HWND, w.HWND)(hwnd)
    window.activateWindow()
    editors[0].setFocus()
    app.processEvents()
    os.environ["INPUTTIP_BENCH_WINDOW"] = str(hwnd)
    os.environ.pop("INPUTTIP_BENCH_POINTER_EXE",None)
    proc = spawn([exe, "--exact","app::tests::controlled_editor","--ignored"],name,exe.parent)
    visible = api(u, "IsWindowVisible", w.BOOL, w.HWND)
    get_rect = api(u, "GetWindowRect", w.BOOL, w.HWND,c.POINTER(w.RECT))
    def wait(check, seconds=4):
        deadline = time.monotonic()+seconds
        while time.monotonic()<deadline:
            app.processEvents()
            result=check()
            if result: return result
            time.sleep(.005)
        return None
    def rect(h):
        r=w.RECT()
        if h and visible(h) and get_rect(h,c.byref(r)):
            return r.left,r.top,r.right,r.bottom
    def matches(h,edit):
        r=rect(h)
        p=edit.mapToGlobal(QPoint(0,0))
        d=window.devicePixelRatioF()
        return r and abs(r[0]-p.x()*d)<25*d and abs(r[3]-p.y()*d)<15*d
    try:
        badge=wait(lambda:host_window(desk,proc.pid,"InputTipRust.Caret"))
        assert badge, "test host did not start"
        for idx,edit in enumerate(editors):
            edit.setFocus()
            if not wait(lambda:matches(badge,edit)):
                raise AssertionError(f"Qt editor {idx}: no matching field badge; rect={rect(badge)}, editor={edit.mapToGlobal(QPoint())}, dpi={window.devicePixelRatioF()}, focus={app.focusWidget() is edit}")
            initial=rect(badge)
            edit.moveCursor(QTextCursor.MoveOperation.End)
            edit.selectAll()
            stop=time.monotonic()+1.5
            while time.monotonic()<stop:
                app.processEvents()
                assert rect(badge)==initial, "Qt selection moved or hid badge"
                time.sleep(.01)
        # A loading view can reuse the editor's native top-level HWND.
        loading = QLabel("正在进入", window)
        loading.setGeometry(120, 120, 120, 36)
        loading.setFocusPolicy(Qt.FocusPolicy.StrongFocus)
        loading.show()
        loading.setFocus()
        for edit in editors:
            edit.hide()
        assert wait(lambda: not visible(badge), 2), "Badge remained on loading text"
        stop = time.monotonic() + 1.4
        while time.monotonic() < stop:
            app.processEvents()
            assert not visible(badge), "Badge reappeared on loading text"
            time.sleep(.01)
        loading.hide()
        editors[0].show()
        editors[0].setFocus()
        assert wait(lambda: matches(badge, editors[0])), "Badge missing after loading"
        button.setFocus()
        assert wait(lambda:not visible(badge)), "Qt button kept the editor's badge"
        print("Qt: both windowless QTextEdit fields anchored, selection stable, blur hides badge")
    finally:
        host=host_window(desk,proc.pid,"InputTipRust.Host")
        if host:post(host,0x10,0,0)
        if not wait(lambda:not proc.is_running(),4):proc.terminate();proc.wait(3)
        window.close()
        shiboken6.delete(window)
        app.quit()
        shiboken6.delete(app)
        set_desktop(before)
        close_desktop(desk)
if __name__=="__main__": run(Path(sys.argv[1]).resolve())
