use crate::{editor::FieldRect, sense::Mode};
use std::{
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::w,
};

const CLASS: *const u16 = w!("InputTipRust.Caret");
fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    r | (g << 8) | (b << 16)
}

#[derive(Clone, Copy, PartialEq)]
struct Position {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

fn placement(field: FieldRect, work: RECT, dpi: u32) -> Position {
    let scale = |n| (n * dpi.clamp(72, 768) as i32 + 48) / 96;
    let (w, h, gap) = (scale(31), scale(19), scale(4));
    let x = field
        .left
        .saturating_add(gap)
        .clamp(work.left, work.left.max(work.right - w));
    let above = field.top.saturating_sub(h + gap);
    let y = if above >= work.top {
        above
    } else {
        field.top.saturating_add(gap)
    };
    Position {
        x,
        y: y.clamp(work.top, work.top.max(work.bottom - h)),
        w,
        h,
    }
}

pub struct Badge {
    hwnd: HWND,
    last: Option<(Mode, Position)>,
}
impl Badge {
    pub fn new() -> std::io::Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE,
                CLASS,
                w!("输入状态"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            SetLayeredWindowAttributes(hwnd, 0, 250, LWA_ALPHA);
            Ok(Self { hwnd, last: None })
        }
    }
    pub fn hide(&mut self) {
        if self.last.take().is_some() {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }
    pub fn show(&mut self, mode: Mode, field: FieldRect, focus: HWND) {
        unsafe {
            let bounds = RECT {
                left: field.left,
                top: field.top,
                right: field.right,
                bottom: field.bottom,
            };
            let monitor = MonitorFromRect(&bounds, MONITOR_DEFAULTTONULL);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if monitor.is_null() || GetMonitorInfoW(monitor, &mut info) == 0 {
                self.hide();
                return;
            }
            let mut dx = 96;
            let mut dy = 96;
            if windows_sys::Win32::UI::HiDpi::GetDpiForMonitor(monitor, 0, &mut dx, &mut dy) != 0 {
                dx = GetDpiForWindow(focus).max(96);
            }
            let pos = placement(field, info.rcWork, dx);
            if self.last == Some((mode, pos)) {
                return;
            }
            let id = match mode {
                Mode::Cn => 1,
                Mode::En => 2,
                Mode::Caps => 3,
                Mode::Unknown => 0,
            };
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, id);
            if self
                .last
                .is_none_or(|(_, old)| old.w != pos.w || old.h != pos.h)
            {
                let radius = (pos.h / 2).max(4);
                let region = CreateRoundRectRgn(0, 0, pos.w + 1, pos.h + 1, radius, radius);
                if !region.is_null() && SetWindowRgn(self.hwnd, region, 0) == 0 {
                    DeleteObject(region);
                }
            }
            if SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                pos.x,
                pos.y,
                pos.w,
                pos.h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            ) != 0
            {
                self.last = Some((mode, pos));
            }
            InvalidateRect(self.hwnd, null(), 0);
        }
    }
}
impl Drop for Badge {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let mut rect = RECT::default();
                GetClientRect(hwnd, &mut rect);
                let value = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
                let (mode, accent) = match value {
                    1 => (Mode::Cn, rgb(255, 157, 156)),
                    3 => (Mode::Caps, rgb(170, 213, 137)),
                    2 => (Mode::En, rgb(174, 182, 255)),
                    _ => (Mode::Unknown, rgb(200, 204, 210)),
                };
                let back = CreateSolidBrush(rgb(24, 39, 50));
                FillRect(dc, &rect, back);
                DeleteObject(back);
                let font = CreateFontW(
                    -(rect.bottom * 12 / 19),
                    0,
                    0,
                    0,
                    600,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.into(),
                    0,
                    0,
                    ANTIALIASED_QUALITY.into(),
                    0,
                    w!("Microsoft YaHei UI"),
                );
                let prev = SelectObject(dc, font);
                SetBkMode(dc, TRANSPARENT as i32);
                SetTextColor(dc, accent);
                let mut text: Vec<u16> = mode.label().encode_utf16().collect();
                DrawTextW(
                    dc,
                    text.as_mut_ptr(),
                    text.len() as i32,
                    &mut rect,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                SelectObject(dc, prev);
                DeleteObject(font);
                EndPaint(hwnd, &paint);
                #[cfg(test)]
                SetPropW(hwnd, w!("InputTip.Bench.LastPaint"), value as *mut _);
                0
            }
            WM_ERASEBKGND => 1,
            WM_NCHITTEST => HTTRANSPARENT as LRESULT,
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn placement_on_negative_coordinate_monitor_with_mixed_dpi() {
        let screen = RECT {
            left: -1920,
            top: -80,
            right: 0,
            bottom: 1000,
        };
        for (x, y) in [(-1, -80), (-1919, 992), (-1, 500)] {
            let p = placement(
                FieldRect {
                    left: x,
                    top: y,
                    right: x + 120,
                    bottom: y + 30,
                },
                screen,
                144,
            );
            assert!(p.x >= screen.left && p.x + p.w <= screen.right);
            assert!(p.y >= screen.top && p.y + p.h <= screen.bottom);
            assert!(p.y > y || p.y + p.h <= y);
        }
    }
}
