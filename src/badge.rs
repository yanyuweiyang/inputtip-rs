use crate::{
    editor::FieldRect,
    sense::{Mode, Punctuation},
};
use std::{
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::w,
};

const CLASS: *const u16 = w!("InputTipRust.Caret");
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Position {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}
fn scale(n: i32, dpi: u32) -> i32 {
    (n * dpi.clamp(72, 768) as i32 + 48) / 96
}
fn body_size(p: Punctuation, dpi: u32) -> (i32, i32) {
    (
        scale(if p == Punctuation::None { 34 } else { 48 }, dpi),
        scale(20, dpi),
    )
}
fn placement(field: FieldRect, work: RECT, dpi: u32, p: Punctuation) -> Position {
    let (bw, bh) = body_size(p, dpi);
    let pad = scale(3, dpi);
    let gap = scale(4, dpi);
    let (w, h) = (bw + pad * 2, bh + pad * 2);
    let min_bx = work.left + pad;
    let max_bx = min_bx.max(work.right.saturating_sub(bw + pad));
    let bx = field.left.saturating_add(gap).clamp(min_bx, max_bx);
    let above = field.top.saturating_sub(bh + gap);
    let by = if above >= work.top + pad {
        above
    } else {
        field.top.saturating_add(gap)
    };
    Position {
        x: bx
            .saturating_sub(pad)
            .clamp(work.left, work.left.max(work.right - w)),
        y: by
            .saturating_sub(pad)
            .clamp(work.top, work.top.max(work.bottom - h)),
        w,
        h,
    }
}
fn sdf_round_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let qx = (x - w * 0.5).abs() - (w * 0.5 - r);
    let qy = (y - h * 0.5).abs() - (h * 0.5 - r);
    qx.max(0.).hypot(qy.max(0.)) + qx.max(qy).min(0.) - r
}
fn smooth_edge(d: f32, width: f32) -> f32 {
    let t = ((-d / width) * 0.5 + 0.5).clamp(0., 1.);
    t * t * (3. - 2. * t)
}
fn blend(p: &mut u32, c: (u8, u8, u8), a: f32) {
    let sa = a.clamp(0., 1.);
    if sa <= 0. {
        return;
    }
    let s = (sa * 255.) as u32;
    let inv = 255 - s;
    let da = (*p >> 24) & 255;
    let sb = c.2 as u32 * s / 255;
    let sg = c.1 as u32 * s / 255;
    let sr = c.0 as u32 * s / 255;
    let db = *p & 255;
    let dg = (*p >> 8) & 255;
    let dr = (*p >> 16) & 255;
    let aa = (s + da * inv / 255).min(255);
    *p = (sb + db * inv / 255).min(aa)
        | ((sg + dg * inv / 255).min(aa) << 8)
        | ((sr + dr * inv / 255).min(aa) << 16)
        | (aa << 24)
}

#[cfg(windows)]
fn text_alpha(mode: Mode, width: i32, height: i32, dpi: u32) -> Vec<u8> {
    unsafe {
        let sw = width.max(1) * 4;
        let sh = height.max(1) * 4;
        let dc = CreateCompatibleDC(null_mut());
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: sw,
                biHeight: -sh,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            bmiColors: [RGBQUAD::default(); 1],
        };
        let mut bits = null_mut();
        let bm = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bm.is_null() || bits.is_null() {
            if !dc.is_null() {
                DeleteDC(dc);
            };
            return vec![0; (width * height).max(0) as usize];
        };
        let old = SelectObject(dc, bm);
        std::ptr::write_bytes(bits, 0, (sw * sh * 4) as usize);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, 0x00FFFFFF);
        let face = if mode == Mode::En {
            w!("Segoe UI")
        } else {
            w!("Microsoft YaHei UI")
        };
        let font = CreateFontW(
            -((12 * dpi as i32 + 48) / 96 * 4).max(8),
            0,
            0,
            0,
            FW_SEMIBOLD as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            ANTIALIASED_QUALITY as u32,
            0,
            face,
        );
        let of = SelectObject(dc, font);
        let mut r = RECT {
            left: 0,
            top: 0,
            right: sw,
            bottom: sh,
        };
        let mut t: Vec<u16> = mode.label().encode_utf16().collect();
        DrawTextW(
            dc,
            t.as_mut_ptr(),
            t.len() as i32,
            &mut r,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        let src = std::slice::from_raw_parts(bits.cast::<u8>(), (sw * sh * 4) as usize);
        let mut out = vec![0; (width * height).max(0) as usize];
        for y in 0..height.max(0) {
            for x in 0..width.max(0) {
                let mut sum = 0u32;
                for sy in 0..4 {
                    for sx in 0..4 {
                        sum += src[((y * 4 + sy) * sw + x * 4 + sx) as usize * 4] as u32
                    }
                }
                let cov = (sum as f32 / (16.0 * 255.0)).powf(0.85);
                out[(y * width + x) as usize] = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
        SelectObject(dc, of);
        DeleteObject(font);
        SelectObject(dc, old);
        DeleteObject(bm);
        DeleteDC(dc);
        out
    }
}
#[cfg(not(windows))]
fn text_alpha(_m: Mode, w: i32, h: i32, _d: u32) -> Vec<u8> {
    vec![0; (w * h).max(0) as usize]
}

pub(crate) fn render_badge_bitmap(
    mode: Mode,
    punct: Punctuation,
    dpi: u32,
) -> (Vec<u32>, i32, i32) {
    let (bw, bh) = body_size(punct, dpi);
    let pad = scale(3, dpi);
    let (w, h) = (bw + pad * 2, bh + pad * 2);
    let mut px = vec![0; (w * h) as usize];
    let dpi_scale = dpi.clamp(72, 768) as f32 / 96.0;
    let radius = (6.0 * dpi_scale).max(4.0);
    let shadow_dy = 0.85 * dpi_scale;
    let spread = (pad as f32).max(2.0);
    for y in 0..h {
        for x in 0..w {
            let xx = x as f32 - pad as f32 + 0.5;
            let yy = y as f32 - pad as f32 + 0.5;
            let d = sdf_round_rect(xx, yy, bw as f32, bh as f32, radius);
            let edge = smooth_edge(d, 0.85);
            let sd_shadow = sdf_round_rect(xx, yy - shadow_dy, bw as f32, bh as f32, radius);
            let shadow = (1.0 - ((sd_shadow + 0.4) / spread).clamp(0.0, 1.0)).powi(2) * 0.26;
            let p = &mut px[(y * w + x) as usize];
            blend(p, (8, 12, 18), shadow);
            let top = (yy / bh as f32).clamp(0., 1.);
            blend(
                p,
                (
                    34 - (14. * top) as u8,
                    50 - (14. * top) as u8,
                    66 - (16. * top) as u8,
                ),
                edge * 0.95,
            );
            let rim = (edge - smooth_edge(d + 1.0, 0.85)).max(0.);
            let rim_alpha = 0.22 * (1.0 - top) + 0.11 * top;
            blend(p, (255, 255, 255), rim * rim_alpha);
        }
    }
    let accent = match mode {
        Mode::Cn => (255, 157, 156),
        Mode::En => (174, 184, 255),
        Mode::Caps => (170, 213, 137),
        Mode::Unknown => (200, 204, 210),
    };
    let lw = if punct == Punctuation::None {
        bw
    } else {
        bw * 58 / 100
    };
    let alpha = text_alpha(mode, lw, bh, dpi);
    for y in 0..bh {
        for x in 0..lw {
            let a = alpha[(y * lw + x) as usize] as f32 / 255.;
            if a > 0. {
                blend(&mut px[((y + pad) * w + x + pad) as usize], accent, a)
            }
        }
    }
    if punct != Punctuation::None {
        let sx = pad + lw;
        for y in pad + bh * 24 / 100..pad + bh * 76 / 100 {
            for x in sx..(sx + scale(1, dpi).max(1)) {
                blend(
                    &mut px[(y * w + x.min(w - 1)) as usize],
                    (255, 255, 255),
                    0.16,
                )
            }
        }
        let cx = pad as f32 + lw as f32 + (bw - lw) as f32 * 0.5;
        let cy = pad as f32 + bh as f32 * 0.5;
        let (r, col, th) = match punct {
            Punctuation::Full => (
                3.0 * dpi_scale,
                (249, 203, 128),
                (1.25 * dpi_scale).max(1.1),
            ),
            Punctuation::Half => ((1.65 * dpi_scale).max(1.4), (156, 205, 255), 0.),
            Punctuation::None => unreachable!(),
        };
        for y in pad..pad + bh {
            for x in sx..pad + bw {
                let dist = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                let sd = if th > 0. {
                    (dist - r).abs() - th * 0.5
                } else {
                    dist - r
                };
                let a = smooth_edge(sd, 0.75);
                if a > 0. {
                    blend(&mut px[(y * w + x) as usize], col, a * 0.94)
                }
            }
        }
    }
    (px, w, h)
}

pub struct Badge {
    hwnd: HWND,
    last: Option<(Mode, Punctuation, Position, u32)>,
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
    pub fn show(&mut self, mode: Mode, punct: Punctuation, field: FieldRect, focus: HWND) {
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
            let pos = placement(field, info.rcWork, dx, punct);
            if self.last == Some((mode, punct, pos, dx)) {
                return;
            }
            let id = match mode {
                Mode::Cn => 1,
                Mode::En => 2,
                Mode::Caps => 3,
                Mode::Unknown => 0,
            };
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, id);
            if self.last.is_some_and(|(m, p, o, d)| {
                m == mode && p == punct && d == dx && o.w == pos.w && o.h == pos.h
            }) {
                if SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    pos.x,
                    pos.y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                ) != 0
                {
                    self.last = Some((mode, punct, pos, dx));
                }
                mark_paint(self.hwnd, mode);
                return;
            }
            let (bitmap, bw, bh) = render_badge_bitmap(mode, punct, dx);
            let dc = CreateCompatibleDC(null_mut());
        let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: bw,
                    biHeight: -bh,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                bmiColors: [RGBQUAD::default(); 1],
            };
            let mut bits = null_mut();
            let dib = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if dib.is_null() || bits.is_null() {
                if !dc.is_null() {
                    DeleteDC(dc);
                };
                return;
            }
            std::ptr::copy_nonoverlapping(
                bitmap.as_ptr().cast::<u8>(),
                bits.cast::<u8>(),
                bitmap.len() * 4,
            );
            let old = SelectObject(dc, dib);
            let mut dst = POINT { x: pos.x, y: pos.y };
            let size = SIZE { cx: bw, cy: bh };
            let src = POINT { x: 0, y: 0 };
            let blend_fn = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &mut dst,
                &size,
                dc,
                &src,
                0,
                &blend_fn,
                ULW_ALPHA,
            );
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            SelectObject(dc, old);
            DeleteObject(dib);
            DeleteDC(dc);
            self.last = Some((mode, punct, pos, dx));
            mark_paint(self.hwnd, mode)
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
fn mark_paint(_hwnd: HWND, _mode: Mode) {
    #[cfg(test)]
    unsafe {
        let id = match _mode {
            Mode::Cn => 1,
            Mode::En => 2,
            Mode::Caps => 3,
            Mode::Unknown => 0,
        };
        SetPropW(_hwnd, w!("InputTip.Bench.LastPaint"), id as *mut _);
    }
}
unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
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
        for punct in [Punctuation::None, Punctuation::Full, Punctuation::Half] {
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
                    punct,
                );
                assert!(p.x >= screen.left && p.x + p.w <= screen.right);
                assert!(p.y >= screen.top && p.y + p.h <= screen.bottom);
                assert!(p.y > y || p.y + p.h <= y)
            }
        }
    }
    #[test]
    fn bitmap_is_antialiased_premultiplied_and_punctuation_changes_right_panel() {
        let (n, nw, _) = render_badge_bitmap(Mode::Cn, Punctuation::None, 96);
        let (f, fw, fh) = render_badge_bitmap(Mode::Cn, Punctuation::Full, 96);
        let (h, hw, _) = render_badge_bitmap(Mode::Cn, Punctuation::Half, 96);
        assert_eq!(nw, 40);
        assert_eq!(fw, 54);
        assert_eq!(fw, hw);
        assert!(fw > nw);
        // Outer corners of the shadow canvas must stay fully transparent (no rectangular box).
        for &(x, y) in &[(0, 0), (fw - 1, 0), (0, fh - 1), (fw - 1, fh - 1)] {
            assert_eq!(f[(y * fw + x) as usize] >> 24, 0);
        }
        let mut translucent = 0;
        for &p in &f {
            let a = p >> 24;
            assert!((p & 255) <= a && ((p >> 8) & 255) <= a && ((p >> 16) & 255) <= a);
            if a > 0 && a < 255 {
                translucent += 1
            }
        }
        assert!(translucent > 8);
        assert!(
            f.iter()
                .skip(30)
                .zip(h.iter().skip(30))
                .any(|(a, b)| a != b)
        );
        assert!(n.len() < f.len())
    }
}
