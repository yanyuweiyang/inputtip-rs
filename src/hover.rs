//! Re-evaluate the visible cursor after Windows' shared cursor artwork has changed.
use std::{mem::size_of, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{GetLastError, HWND, LPARAM, POINT, SetLastError},
    Graphics::Gdi::MapWindowPoints,
    System::{
        SystemServices::{MK_CONTROL, MK_SHIFT},
        Threading::{AttachThreadInput, GetCurrentThreadId},
    },
    UI::{
        Controls::WM_MOUSELEAVE,
        HiDpi::{
            DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            GetWindowDpiAwarenessContext, SetThreadDpiAwarenessContext,
        },
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_CONTROL, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_SHIFT,
            VK_XBUTTON1, VK_XBUTTON2,
        },
        WindowsAndMessaging::*,
    },
};

pub(crate) struct DpiScope(DPI_AWARENESS_CONTEXT);
impl DpiScope {
    pub(crate) fn enter(context: DPI_AWARENESS_CONTEXT) -> Self {
        Self(unsafe { SetThreadDpiAwarenessContext(context) })
    }
}
impl Drop for DpiScope {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

fn visible() -> Option<CURSORINFO> {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    (unsafe { GetCursorInfo(&mut info) } != 0
        && info.flags == CURSOR_SHOWING
        && !info.hCursor.is_null())
    .then_some(info)
}

fn busy(thread: u32) -> bool {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        GetGUIThreadInfo(thread, &mut info) != 0
            && (!info.hwndCapture.is_null()
                || info.flags
                    & (GUI_INMOVESIZE | GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE)
                    != 0)
    }
}

fn down(key: u16) -> bool {
    unsafe { GetAsyncKeyState(i32::from(key)) < 0 }
}

fn packed(p: POINT) -> Option<LPARAM> {
    let x = i16::try_from(p.x).ok()? as u16;
    let y = i16::try_from(p.y).ok()? as u16;
    Some(((u32::from(y) << 16) | u32::from(x)) as LPARAM)
}

fn tell(hwnd: HWND, msg: u32, w: usize, l: LPARAM) -> Option<usize> {
    let mut result = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            w,
            l,
            SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
            25,
            &mut result,
        )
    };
    (ok != 0).then_some(result)
}

fn still_over(hwnd: HWND, p: POINT) -> bool {
    let mut now = POINT::default();
    unsafe {
        GetCursorPos(&mut now) != 0 && now.x == p.x && now.y == p.y && WindowFromPoint(now) == hwnd
    }
}

// A blocked/hidden cursor or moving mouse defers this operation. Retrying does not
// reinstall the global cursor slots.
pub fn refresh(managed: impl Fn(HCURSOR) -> bool) -> bool {
    refresh_stationary(managed, false).is_some()
}

pub fn reselect() -> bool {
    refresh_stationary(|_| false, true).is_some()
}

pub fn interacting_at(point: POINT) -> bool {
    unsafe {
        if [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
            .into_iter()
            .any(down)
            || busy(0)
        {
            return true;
        }
        let hwnd = WindowFromPoint(point);
        if hwnd.is_null() {
            return false;
        }
        IsHungAppWindow(hwnd) != 0 || busy(GetWindowThreadProcessId(hwnd, null_mut()))
    }
}

fn refresh_stationary(managed: impl Fn(HCURSOR) -> bool, set_cursor_only: bool) -> Option<()> {
    unsafe {
        let _physical = DpiScope::enter(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hit_hwnd = WindowFromPoint(visible()?.ptScreenPos);
        let mut hwnd = hit_hwnd;
        let thread = GetWindowThreadProcessId(hwnd, null_mut());
        if hwnd.is_null() || thread == 0 {
            return None;
        }
        let interacting = || {
            [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
                .into_iter()
                .any(down)
                || busy(0)
                || busy(thread)
        };
        if interacting() {
            return None;
        }
        let _recipient = DpiScope::enter(GetWindowDpiAwarenessContext(hwnd));
        let initial = visible()?;
        let screen = initial.ptScreenPos;
        let stable = || still_over(hit_hwnd, screen) && !interacting();
        if !stable() {
            return None;
        }
        let xy = packed(screen)?;
        let mut hit = tell(hwnd, WM_NCHITTEST, 0, xy)? as isize;
        if hit == HTTRANSPARENT as isize {
            let mut target = hwnd;
            for _ in 0..8 {
                let parent = GetParent(target);
                if parent.is_null() || parent == target {
                    break;
                }
                target = parent;
                let parent_hit = tell(target, WM_NCHITTEST, 0, xy)? as isize;
                if parent_hit > 0 {
                    hwnd = target;
                    hit = parent_hit;
                    break;
                }
                if parent_hit != HTTRANSPARENT as isize {
                    hit = parent_hit;
                    break;
                }
            }
        }
        if hit <= 0 {
            return None;
        }
        let client = hit == HTCLIENT as isize;
        let cause = if client { WM_MOUSEMOVE } else { WM_NCMOUSEMOVE };
        let reason = ((cause as usize) << 16) | (hit as usize & 0xffff);
        let (param, coords) = if client {
            let mut point = screen;
            SetLastError(0);
            if MapWindowPoints(null_mut(), hwnd, &mut point, 1) == 0 && GetLastError() != 0 {
                return None;
            }
            let mut keys = 0;
            if down(VK_SHIFT) {
                keys |= MK_SHIFT;
            }
            if down(VK_CONTROL) {
                keys |= MK_CONTROL;
            }
            (keys as usize, packed(point)?)
        } else {
            (hit as usize, xy)
        };

        // Some controls only replace a private cursor on region entry. WM_SETCURSOR
        // followed by WM_MOUSEMOVE at the same coordinates leaves that stale copy intact.
        // Recreate the boundary for managed shapes only. The real pointer never moves.
        let reenter = client && managed(initial.hCursor);
        if !stable() {
            return None;
        }
        if reenter {
            tell(hwnd, WM_MOUSELEAVE, 0, 0)?;
            // A leave handler may destroy its window or temporarily clear the cursor.
            // Use the point and window for this check, not the now-optional cursor handle.
            if !stable() {
                return None;
            }
            tell(hwnd, cause, param, coords)?;
            if !stable() {
                return None;
            }
            tell(hwnd, WM_SETCURSOR, hwnd as usize, reason as LPARAM)?;
        } else {
            tell(hwnd, WM_SETCURSOR, hwnd as usize, reason as LPARAM)?;
            if !set_cursor_only && stable() && visible()?.hCursor == initial.hCursor {
                tell(hwnd, cause, param, coords)?;
            }
        }
        Some(())
    }
}

/// Ask USER32 to select the current role for the display while the hovered
/// control retains an old private image. Detaching immediately leaves cursor
/// ownership with the client; subsequent mouse selection can require another refresh.
pub fn present_private(expected: HCURSOR, image: HCURSOR) -> bool {
    unsafe {
        let Some(info) = visible() else {
            return false;
        };
        if image.is_null() || info.hCursor != expected {
            return false;
        }
        let hwnd = WindowFromPoint(info.ptScreenPos);
        if hwnd.is_null() || IsHungAppWindow(hwnd) != 0 {
            return false;
        }
        let target = GetWindowThreadProcessId(hwnd, null_mut());
        let caller = GetCurrentThreadId();
        if target == 0 || busy(target) {
            return false;
        }
        // Joining active input queues while a drag, modifier chord or keystroke
        // is in progress can disturb the client. Retry once the keys are up.
        if (1..=254).any(|vk| GetAsyncKeyState(vk) < 0) {
            return false;
        }
        if target != caller && AttachThreadInput(caller, target, 1) == 0 {
            return false;
        }
        let matches = GetCursor() == expected;
        if matches {
            SetCursor(image);
        }
        if target != caller {
            AttachThreadInput(caller, target, 0);
        }
        matches
    }
}
